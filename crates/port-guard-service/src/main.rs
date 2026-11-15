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
                "port-guard-service\n\n  --dev     以普通用户权限运行，独立数据目录，用于界面联调\n  --check   打印本机能力后退出\n  （无参数）以服务方式运行，需要管理员权限"
            );
            return Ok(());
        }
        other => bail!("未知参数: {other:?}；可用 --dev、--check、--help"),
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
