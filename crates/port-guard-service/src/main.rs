//! `port-guard-service` entry point.
//!
//! Usage:
//!
//! ```text
//! port-guard-service --dev            # unprivileged, file-backed, for UI work
//! port-guard-service --check          # print capabilities and exit
//! port-guard-service                  # real service (needs root / SYSTEM)
//! ```
//!
//! `--dev` exists so the app and its tests can develop against a real socket and
//! real protocol without root, and so a reviewer can exercise every method
//! without touching PF. It never mounts rules and never claims to collect.

use anyhow::{Context, Result, bail};
use port_guard_events::{Detector, RetentionPolicy, ScanConfig, Severity};
use port_guard_ipc::{PeerIdentity, ServiceCapabilities, Settings, TrustedUsers};
use port_guard_service::pipeline::Pipeline;
use port_guard_service::service::{Peer, ServiceContext};
use port_guard_service::{collector::ObservationScope, pipeline::SharedState, transport};
use port_guard_store::EventStore;
use std::path::PathBuf;
use std::sync::Arc;

/// macOS default socket. `/var/run` is cleared on reboot, which is correct for a
/// service that also recreates its pflog interface on start.
#[cfg(target_os = "macos")]
const MACOS_SOCKET: &str = "/var/run/port-guard/service.sock";
#[cfg(target_os = "macos")]
const MACOS_DATA: &str = "/Library/Application Support/Port Guard";
#[cfg(windows)]
const WINDOWS_DATA: &str = r"C:\ProgramData\Port Guard";
const DEV_DATA: &str = ".port-guard-dev";

fn main() {
    if let Err(error) = run() {
        eprintln!("port-guard-service: {error:#}");
        std::process::exit(1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Service,
    Dev,
    Check,
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--install") {
        let user = parse_install_args(&args[1..])?;
        return install_service(user);
    }
    if args == ["--uninstall"] {
        return uninstall_service();
    }
    let mode = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => Mode::Service,
        ["--dev"] => Mode::Dev,
        ["--check"] => Mode::Check,
        ["--help"] | ["-h"] => {
            println!(
                "port-guard-service\n\n  --dev               以普通用户权限运行，独立数据目录，用于界面联调\n  --check             打印本机能力后退出\n  --install [--user UID]  安装并启动系统后台服务（需要管理员权限，macOS）\n  --uninstall         停止并移除系统后台服务（需要管理员权限，macOS）\n  （无参数）          以服务方式运行，需要管理员权限"
            );
            return Ok(());
        }
        other => bail!("未知参数: {other:?}；可用 --dev、--check、--install、--uninstall、--help"),
    };

    let platform: Arc<dyn port_guard_service::Platform> = if mode == Mode::Dev {
        // `--dev` never collects: advertising the real collector would make the
        // UI promise logs that will never arrive.
        Arc::new(port_guard_service::platform::UnsupportedPlatform {
            reason: "开发模式不采集真实流量".into(),
        })
    } else {
        Arc::from(port_guard_service::platform::current())
    };
    if mode == Mode::Check {
        let capabilities: ServiceCapabilities = platform.capabilities();
        println!("{}", serde_json::to_string_pretty(&capabilities)?);
        return Ok(());
    }

    let (data_dir, socket) = locations(mode)?;
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("无法创建数据目录 {}", data_dir.display()))?;

    let store = Arc::new(EventStore::open(data_dir.join("events.sqlite3"))?);
    let trusted = load_trusted_users(&store, mode)?;
    let settings = load_settings(&store);
    let scope = ObservationScope::default();
    let state = Arc::new(SharedState::new(scope.clone()));

    // The pipeline owns the queue and the threads; the context owns the
    // collector. They share one `SharedState`, so counts written by the ingest
    // thread are the ones `status` reports.
    let mut pipeline = Pipeline::with_state(state.clone());
    let initial_reason = if mode == Mode::Dev {
        "开发模式不采集真实流量"
    } else {
        "尚未应用端口规则，采集未启动"
    };
    pipeline.set_initial_health(initial_reason);
    let context = ServiceContext::new(
        store.clone(),
        Peer {
            // The real peer identity arrives with each connection; this value is
            // never used to authorize a request.
            identity: PeerIdentity::default(),
        },
        trusted,
        settings.clone(),
        state.clone(),
        platform,
        data_dir.clone(),
        Arc::new(pipeline.sink()),
    );
    for warning in context.restore_settings()? {
        eprintln!("设置恢复警告: {warning}");
    }

    // The ingest thread is independent of any collector: it starts now so that
    // `apply` only has to plug a collector in, and a restart of the collector
    // does not restart the writer.
    let detector = Detector::new(settings.scan)?;
    pipeline.start_ingest(store.clone(), detector)?;
    pipeline.start_housekeeping(store.clone(), settings.retention)?;

    // A startup gap row makes "no events yet" distinguishable from "not looking".
    store.open_gap(
        port_guard_service::pipeline::now_ms(),
        "startup",
        initial_reason,
        0,
    )?;

    if mode == Mode::Dev {
        eprintln!("开发模式：普通用户权限、规则不会挂载、不采集真实流量");
    }
    eprintln!(
        "数据目录 {} · 采集器 {} · 版本 {}",
        data_dir.display(),
        context.capabilities().collector,
        env!("CARGO_PKG_VERSION")
    );

    let listener = transport::Listener::bind(&socket)
        .with_context(|| format!("无法监听 {}", socket.display()))?;
    eprintln!("等待连接：{}", socket.display());
    port_guard_service::server::serve(&context, listener)?;

    // Stop the collector first so the queue stops growing, then drain writers.
    context.shutdown();
    pipeline.shutdown();
    store.checkpoint()?;
    Ok(())
}

/// Parses `--user UID` after `--install`. The user id is the account that
/// launched the installer; the service grants it admin rights in the store.
fn parse_install_args(args: &[String]) -> Result<Option<String>> {
    match args {
        [] => Ok(None),
        [flag, user] if flag == "--user" => {
            let trimmed = user.trim();
            if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
                bail!("--user 需要合法的用户标识");
            }
            Ok(Some(trimmed.to_owned()))
        }
        other => bail!("未知的安装参数: {other:?}"),
    }
}

#[cfg(target_os = "macos")]
fn install_service(user: Option<String>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const DATA_DIR: &str = "/Library/Application Support/Port Guard";
    const PLIST: &str = "/Library/LaunchDaemons/dev.portguard.service.plist";
    const LABEL: &str = "dev.portguard.service";
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("--install 需要管理员权限");
    }
    let source = std::env::current_exe().context("无法确定当前程序路径")?;
    let data_dir = PathBuf::from(DATA_DIR);
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("无法创建数据目录 {}", data_dir.display()))?;
    let target = data_dir.join("port-guard-service");
    if source != target {
        std::fs::copy(&source, &target).context("无法复制后台服务程序")?;
    }
    let mut permissions = std::fs::metadata(&target)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&target, permissions)?;

    let store = EventStore::open(data_dir.join("events.sqlite3"))?;
    if let Some(user) = user.as_deref() {
        let mut trusted = Vec::new();
        if let Some(existing) = store.get_state("trusted_users")? {
            trusted.extend(
                existing
                    .split(',')
                    .filter(|entry| !entry.is_empty() && *entry != user)
                    .map(str::to_owned),
            );
        }
        trusted.push(user.to_owned());
        store.set_state(
            "trusted_users",
            &trusted.join(","),
            port_guard_service::pipeline::now_ms(),
        )?;
    }

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array><string>{}</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ProcessType</key><string>Background</string>
    <key>StandardOutPath</key><string>{}/service.log</string>
    <key>StandardErrorPath</key><string>{}/service.err.log</string>
</dict>
</plist>
"#,
        target.display(),
        data_dir.display(),
        data_dir.display()
    );
    std::fs::write(PLIST, plist).with_context(|| format!("无法写入 {PLIST}"))?;
    let _ = Command::new("/usr/sbin/chown")
        .args(["root:wheel", PLIST])
        .status();
    let _ = Command::new("/bin/chmod").args(["644", PLIST]).status();

    // Replace an older instance if one is loaded. Failure is expected when the
    // service is not installed yet.
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &format!("system/{LABEL}")])
        .status();
    let status = Command::new("/bin/launchctl")
        .args(["bootstrap", "system", PLIST])
        .status()
        .context("无法运行 launchctl")?;
    if !status.success() {
        bail!("launchctl bootstrap 失败，请检查 {PLIST}");
    }
    println!("后台服务已安装并启动（{LABEL}）");
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall_service() -> Result<()> {
    use std::process::Command;

    const PLIST: &str = "/Library/LaunchDaemons/dev.portguard.service.plist";
    const LABEL: &str = "dev.portguard.service";
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("--uninstall 需要管理员权限");
    }
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &format!("system/{LABEL}")])
        .status();
    let _ = std::fs::remove_file(PLIST);
    // Remove only the anchor this software owns; never flush global state.
    let _ = Command::new("/sbin/pfctl")
        .args(["-a", "dev.portguard", "-F", "all"])
        .status();
    let _ = std::fs::remove_file("/etc/pf.anchors/dev.portguard");
    let target = PathBuf::from("/Library/Application Support/Port Guard/port-guard-service");
    if target.exists() {
        std::fs::remove_file(&target).context("无法移除后台服务程序")?;
    }
    println!("后台服务已停止并移除；事件数据库和日志保留在数据目录");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_service(_user: Option<String>) -> Result<()> {
    bail!("系统后台服务安装目前只支持 macOS；Windows 需要先完成 WFP 执行层和 Windows 服务注册")
}

#[cfg(not(target_os = "macos"))]
fn uninstall_service() -> Result<()> {
    bail!("系统后台服务卸载目前只支持 macOS")
}

fn locations(mode: Mode) -> Result<(PathBuf, PathBuf)> {
    match mode {
        Mode::Dev => {
            let root = std::env::current_dir().context("无法确定工作目录")?;
            let directory = root.join(DEV_DATA);
            Ok((directory.clone(), directory.join("service.sock")))
        }
        _ => {
            #[cfg(target_os = "macos")]
            {
                Ok((PathBuf::from(MACOS_DATA), PathBuf::from(MACOS_SOCKET)))
            }
            #[cfg(windows)]
            {
                Ok((
                    PathBuf::from(WINDOWS_DATA),
                    PathBuf::from(WINDOWS_DATA).join("service.pipe"),
                ))
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                bail!("Port Guard 后台服务只支持 macOS 与 Windows")
            }
        }
    }
}

/// The invoking process's identity in the same form the transport reports for a
/// peer: the effective uid on Unix.
pub fn current_identity() -> String {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { geteuid() };
        uid.to_string()
    }
    #[cfg(windows)]
    {
        std::env::var("USERNAME").unwrap_or_else(|_| "dev".into())
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

fn load_trusted_users(store: &EventStore, mode: Mode) -> Result<TrustedUsers> {
    let mut trusted = TrustedUsers::default();
    if let Some(value) = store.get_state("trusted_users")? {
        for user in value.split(',').filter(|user| !user.is_empty()) {
            trusted = trusted.with(user);
        }
    }
    if mode == Mode::Dev && trusted.users.is_empty() {
        // Developer convenience only: `--dev` runs as the invoking user. Peers
        // are identified by uid on macOS and by SID on Windows, so the trusted
        // entry must be in that same form, not `$USER`.
        trusted = trusted.with(current_identity());
    }
    Ok(trusted)
}

/// Persisted settings win over defaults, but a corrupt row falls back to the
/// default and is reported by `restore_settings`, not fatal.
fn load_settings(store: &EventStore) -> Settings {
    let mut settings = Settings {
        retention: RetentionPolicy::default(),
        scan: ScanConfig::default(),
        notify_blocked: false,
        notify_min_severity: Severity::Warn,
        observe_all_inbound: false,
    };
    if let Ok(Some(value)) = store.get_state("retention_days")
        && let Ok(days) = value.parse::<u64>()
        && let Ok(policy) = RetentionPolicy::new(days, settings.retention.max_db_bytes())
    {
        settings.retention = policy;
    }
    settings
}
