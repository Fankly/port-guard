//! Client for the privileged `port-guard-service` process.
//!
//! The desktop shell never touches PF/WFP directly. It talks to the service
//! over the local socket (macOS) or named pipe (Windows) using the typed
//! protocol in `port-guard-ipc`, and the service decides authorization from
//! kernel-reported peer credentials. This module only carries requests; it
//! never elevates the desktop process.

use crate::store::{PreviewState, Rule};
use port_guard_ipc::{
    ApplyPlan, ApplyResult, DEFAULT_MAX_FRAME_BYTES, Diagnostic, Method, QueryAlertsParams,
    QueryAlertsResult, QueryEventsParams, QueryEventsResult, Request, Response, RpcError,
    ServiceStatus, read_json_frame, write_json_frame,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Overrides the socket/pipe path. Used by development builds and tests so a
/// `--dev` service or a temporary listener can be reached without root.
pub const SERVICE_SOCKET_ENV: &str = "PORT_GUARD_SERVICE_SOCKET";
pub const MACOS_SOCKET: &str = "/var/run/port-guard/service.sock";
#[cfg(windows)]
pub const WINDOWS_PIPE: &str = r"\\.\pipe\port-guard-service";
#[cfg(not(windows))]
pub const WINDOWS_PIPE: &str = "";
const DEV_SOCKET: &str = ".port-guard-dev/service.sock";
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum ServiceError {
    /// No service is listening: not installed, not started, or wrong socket.
    Unavailable(String),
    Io(String),
    Protocol(String),
    Rpc(RpcError),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "后台服务未运行：{message}"),
            Self::Io(message) => write!(f, "与后台服务通信失败：{message}"),
            Self::Protocol(message) => write!(f, "后台服务响应无效：{message}"),
            Self::Rpc(error) => write!(f, "{}", error.message),
        }
    }
}

impl std::error::Error for ServiceError {}

/// What the settings page needs to render honest service status.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceOverview {
    pub available: bool,
    pub socket: String,
    pub platform: String,
    pub status: Option<ServiceStatus>,
    pub diagnostics: Option<Vec<Diagnostic>>,
    pub error: Option<String>,
    /// Path of the bundled sidecar binary that `install_service` can install.
    pub service_binary: Option<String>,
    pub install_supported: bool,
}

/// Candidate endpoints in priority order. An explicit override is exclusive so
/// a test or developer session cannot accidentally reach the system service.
pub fn socket_candidates() -> Vec<PathBuf> {
    if let Some(value) = std::env::var_os(SERVICE_SOCKET_ENV)
        && !value.is_empty()
    {
        return vec![PathBuf::from(value)];
    }
    #[cfg(windows)]
    {
        vec![PathBuf::from(WINDOWS_PIPE)]
    }
    #[cfg(not(windows))]
    {
        let mut candidates = vec![PathBuf::from(MACOS_SOCKET)];
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join(DEV_SOCKET));
        }
        candidates
    }
}

pub struct ServiceClient {
    path: PathBuf,
}

impl ServiceClient {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Connects to the first endpoint that accepts a connection.
    pub fn connect_default() -> Result<Self, ServiceError> {
        let candidates = socket_candidates();
        let mut last_error = String::from("未找到服务端点");
        for path in &candidates {
            match Stream::connect(path) {
                Ok(_) => return Ok(Self { path: path.clone() }),
                Err(error) => last_error = error,
            }
        }
        Err(ServiceError::Unavailable(format!(
            "{last_error}（尝试过：{}）",
            candidates
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join("、")
        )))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn call(&self, method: Method, params: Value) -> Result<Value, ServiceError> {
        let mut stream = Stream::connect(&self.path).map_err(ServiceError::Unavailable)?;
        let request = Request::new(1, method, params);
        write_json_frame(&mut stream, &request, DEFAULT_MAX_FRAME_BYTES)
            .map_err(|error| ServiceError::Io(error.to_string()))?;
        let response: Response = read_json_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES)
            .map_err(|error| ServiceError::Protocol(error.to_string()))?;
        if response.id != request.id {
            return Err(ServiceError::Protocol(format!(
                "响应 id {} 与请求 id {} 不一致",
                response.id, request.id
            )));
        }
        response.into_result().map_err(ServiceError::Rpc)
    }

    fn call_typed<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        params: Value,
    ) -> Result<T, ServiceError> {
        let value = self.call(method, params)?;
        serde_json::from_value(value)
            .map_err(|error| ServiceError::Protocol(format!("无法解析响应: {error}")))
    }
}

/// A connected stream. Unix sockets get real timeouts; on Windows the named
/// pipe is opened as a regular read/write file.
enum Stream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    #[cfg(windows)]
    Pipe(std::fs::File),
}

impl Stream {
    fn connect(path: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        {
            let stream =
                std::os::unix::net::UnixStream::connect(path).map_err(|error| error.to_string())?;
            let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
            let _ = stream.set_write_timeout(Some(CALL_TIMEOUT));
            Ok(Self::Unix(stream))
        }
        #[cfg(windows)]
        {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|error| error.to_string())?;
            Ok(Self::Pipe(file))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err("当前平台不支持本机服务通信".into())
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buf),
            #[cfg(windows)]
            Self::Pipe(file) => file.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buf),
            #[cfg(windows)]
            Self::Pipe(file) => file.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
            #[cfg(windows)]
            Self::Pipe(file) => file.flush(),
        }
    }
}

/// Converts the UI's saved rules into the service's `policy` argument.
///
/// All rules are included (disabled ones with `enabled: false`) so the policy
/// version hash and the plan diff reflect the whole configuration, not only the
/// enabled subset.
pub fn policy_params(state: &PreviewState) -> Result<Value, String> {
    if state.rules.is_empty() {
        return Err("还没有任何端口规则，无法应用到系统防火墙".into());
    }
    if !state.rules.iter().any(|rule| rule.enabled) {
        return Err("没有启用的端口规则，无法应用到系统防火墙".into());
    }
    if state.preferences.interface.trim().is_empty() {
        return Err("网络接口不能为空".into());
    }
    if state.preferences.log_interface.trim().is_empty() {
        return Err("日志接口不能为空".into());
    }
    let services: Vec<Value> = state.rules.iter().map(rule_service).collect();
    Ok(json!({
        "policy": {
            "interface": state.preferences.interface,
            "logInterface": state.preferences.log_interface,
            "services": services,
        }
    }))
}

fn rule_service(rule: &Rule) -> Value {
    json!({
        "id": rule.id,
        "port": rule.port,
        "protocols": rule.protocols,
        "allow": rule.sources.iter().map(|source| source.address.clone()).collect::<Vec<_>>(),
        "enabled": rule.enabled,
    })
}

fn apply_params(state: &PreviewState, confirm_token: &str) -> Result<Value, String> {
    let mut params = policy_params(state)?;
    params["confirmToken"] = Value::String(confirm_token.to_owned());
    Ok(params)
}

/// Path of the sidecar service binary bundled with the app, if this build has
/// one. Tauri places external binaries next to the main executable.
///
/// The result is eventually handed to `osascript … with administrator
/// privileges`, so it must only ever name a file this application shipped. The
/// candidate is therefore restricted to the bundle's own executable directory
/// and must be a regular file — never a symlink, which an unprivileged user
/// could point at anything in a writable location.
pub fn sidecar_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let directory = exe.parent()?;
    let names: &[&str] = if cfg!(windows) {
        &["port-guard-service.exe"]
    } else {
        &["port-guard-service"]
    };
    names
        .iter()
        .map(|name| directory.join(name))
        .find(|path| is_regular_file(path))
}

/// True when `path` is a regular file, following no symlinks.
fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

pub fn overview() -> ServiceOverview {
    let socket = socket_candidates()
        .first()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let service_binary = sidecar_binary();
    let install_supported = cfg!(target_os = "macos") && service_binary.is_some();
    match ServiceClient::connect_default() {
        Ok(client) => {
            let status = client
                .call_typed::<ServiceStatus>(Method::Status, Value::Null)
                .and_then(|status| {
                    port_guard_ipc::check_protocol(status.capabilities.protocol)
                        .map_err(|error| ServiceError::Protocol(error.to_string()))?;
                    Ok(status)
                });
            match status {
                Ok(status) => {
                    let diagnostics = client
                        .call_typed::<Vec<Diagnostic>>(Method::Diagnose, Value::Null)
                        .ok();
                    ServiceOverview {
                        available: true,
                        socket: client.path().display().to_string(),
                        platform: std::env::consts::OS.to_string(),
                        status: Some(status),
                        diagnostics,
                        error: None,
                        service_binary: service_binary.map(|path| path.display().to_string()),
                        install_supported,
                    }
                }
                Err(error) => ServiceOverview {
                    available: false,
                    socket,
                    platform: std::env::consts::OS.to_string(),
                    status: None,
                    diagnostics: None,
                    error: Some(error.to_string()),
                    service_binary: service_binary.map(|path| path.display().to_string()),
                    install_supported,
                },
            }
        }
        Err(error) => ServiceOverview {
            available: false,
            socket,
            platform: std::env::consts::OS.to_string(),
            status: None,
            diagnostics: None,
            error: Some(error.to_string()),
            service_binary: service_binary.map(|path| path.display().to_string()),
            install_supported,
        },
    }
}

pub fn plan_apply(state: &PreviewState) -> Result<ApplyPlan, String> {
    let params = policy_params(state)?;
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    client
        .call_typed(Method::PlanApply, params)
        .map_err(|error| error.to_string())
}

pub fn apply(state: &PreviewState, confirm_token: &str) -> Result<ApplyResult, String> {
    if confirm_token.trim().is_empty() {
        return Err("缺少确认令牌".into());
    }
    let params = apply_params(state, confirm_token)?;
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    client
        .call_typed(Method::Apply, params)
        .map_err(|error| error.to_string())
}

pub fn clear() -> Result<u64, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    let value = client
        .call(Method::Clear, json!({}))
        .map_err(|error| error.to_string())?;
    Ok(value.get("cleared").and_then(Value::as_u64).unwrap_or(0))
}

pub fn query_events(params: &QueryEventsParams) -> Result<QueryEventsResult, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    let request = Request::query_events(1, params).map_err(|error| error.to_string())?;
    let value = client
        .call(Method::QueryEvents, request.params)
        .map_err(|error| error.to_string())?;
    serde_json::from_value(value).map_err(|error| format!("无法解析事件响应：{error}"))
}

pub fn query_alerts(params: &QueryAlertsParams) -> Result<QueryAlertsResult, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    let request = Request::query_alerts(1, params).map_err(|error| error.to_string())?;
    let value = client
        .call(Method::QueryAlerts, request.params)
        .map_err(|error| error.to_string())?;
    serde_json::from_value(value).map_err(|error| format!("无法解析告警响应：{error}"))
}

pub fn ack_alerts(ids: &[String]) -> Result<u64, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    let request = Request::ack_alerts(1, ids).map_err(|error| error.to_string())?;
    let value = client
        .call(Method::AckAlerts, request.params)
        .map_err(|error| error.to_string())?;
    Ok(value.get("acked").and_then(Value::as_u64).unwrap_or(0))
}

pub fn get_settings() -> Result<Value, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    client
        .call(Method::GetSettings, Value::Null)
        .map_err(|error| error.to_string())
}

pub fn set_settings(settings: &Value) -> Result<Value, String> {
    let client = ServiceClient::connect_default().map_err(|error| error.to_string())?;
    client
        .call(Method::SetSettings, settings.clone())
        .map_err(|error| error.to_string())
}

/// Escapes a value for an AppleScript string literal.
///
/// AppleScript strings do not process `\n` inside literals, but they do treat a
/// backslash as an escape introducer, so both `\\` and `"` must be doubled.
fn applescript_quote(value: &str) -> String {
    // AppleScript treats the backslash as an escape introducer, so it must be
    // doubled *before* quotes are escaped; a single pass would double the
    // backslashes this second step introduces.
    let escaped_backslashes = value.replace('\\', "\\\\");
    escaped_backslashes.replace('"', "\\\"")
}

/// Builds the AppleScript that runs `program` with `arguments` as administrator.
///
/// Kept separate from the process spawn so the exact script text can be asserted
/// in tests without an authorization dialog.
///
/// The script never interpolates the program path or arguments as shell syntax.
/// It passes them as AppleScript string literals, and lets `quoted form of`
/// produce the shell quoting. A path containing `"`, `;`, `$(...)` or a newline
/// therefore stays a single word instead of becoming a command.
#[cfg(target_os = "macos")]
fn admin_script(program: &Path, arguments: &[String]) -> String {
    let program = applescript_quote(&program.display().to_string());
    let arguments = arguments
        .iter()
        .map(|argument| format!("\"{}\"", applescript_quote(argument)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "set programPath to \"{program}\"\n\
         set argumentList to {{{arguments}}}\n\
         set commandText to quoted form of programPath\n\
         repeat with anArgument in argumentList\n\
         set commandText to commandText & space & quoted form of anArgument\n\
         end repeat\n\
         do shell script commandText with administrator privileges"
    )
}

/// Runs the service binary with macOS administrator authorization.
///
/// The binary and its arguments reach `do shell script` as already-quoted words,
/// so no argument is ever re-parsed as shell syntax.
#[cfg(target_os = "macos")]
fn run_as_admin(program: &Path, arguments: &[String]) -> Result<String, String> {
    let script = admin_script(program, arguments);
    let output = std::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&script)
        .output()
        .map_err(|error| format!("无法启动管理员授权：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let message = if stderr.is_empty() { stdout } else { stderr };
        return Err(if message.is_empty() {
            "管理员授权被取消或执行失败".to_string()
        } else {
            message
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Installs and starts the LaunchDaemon from the bundled sidecar binary.
pub fn install_service() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let binary = sidecar_binary().ok_or_else(|| {
            "未找到随应用打包的后台服务程序；开发环境请先构建 sidecar".to_string()
        })?;
        let uid = unsafe { libc::getuid() };
        run_as_admin(
            &binary,
            &[
                "--install".to_string(),
                "--user".to_string(),
                uid.to_string(),
            ],
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = applescript_quote;
        Err("当前平台的后台服务安装尚未启用；Windows 需要先完成 WFP 执行层与服务注册".into())
    }
}

/// Stops and removes the LaunchDaemon.
pub fn uninstall_service() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let installed = Path::new("/Library/Application Support/Port Guard/port-guard-service");
        let binary = if installed.is_file() {
            installed.to_path_buf()
        } else {
            sidecar_binary().ok_or_else(|| "未找到已安装的后台服务程序".to_string())?
        };
        run_as_admin(&binary, &["--uninstall".to_string()])
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = applescript_quote;
        Err("当前平台的后台服务卸载尚未启用".into())
    }
}

impl ServiceClient {
    /// Test seam: connect to a specific candidate list.
    #[cfg(test)]
    fn connect_default_with(candidates: &[PathBuf]) -> Result<Self, ServiceError> {
        let mut last_error = String::from("未找到服务端点");
        for path in candidates {
            match Stream::connect(path) {
                Ok(_) => return Ok(Self { path: path.clone() }),
                Err(error) => last_error = error,
            }
        }
        Err(ServiceError::Unavailable(last_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Operation, Preferences, Source};

    fn state() -> PreviewState {
        PreviewState {
            rules: vec![Rule {
                id: "web".into(),
                name: "Web".into(),
                port: 8080,
                protocols: vec!["tcp".into()],
                sources: vec![Source {
                    address: "192.168.1.10".into(),
                    label: "办公电脑".into(),
                }],
                enabled: true,
                updated_at: "2026-12-15 10:00".into(),
            }],
            operations: Vec::<Operation>::new(),
            preferences: Preferences {
                interface: "en0".into(),
                log_interface: "pflog0".into(),
                retention: "7".into(),
                launch_at_login: false,
                notify_blocked: false,
                notify_log_gap: true,
            },
        }
    }

    #[test]
    fn policy_params_map_rules_and_preferences() {
        let mut state = state();
        state.rules.push(Rule {
            id: "ssh".into(),
            name: "SSH".into(),
            port: 22,
            protocols: vec!["tcp".into()],
            sources: vec![Source {
                address: "192.168.1.11".into(),
                label: "同事".into(),
            }],
            enabled: false,
            updated_at: "2026-12-15 10:00".into(),
        });
        let params = policy_params(&state).unwrap();
        assert_eq!(params["policy"]["interface"], "en0");
        assert_eq!(params["policy"]["logInterface"], "pflog0");
        let services = params["policy"]["services"].as_array().unwrap();
        assert_eq!(services.len(), 2);
        assert_eq!(services[0]["allow"][0], "192.168.1.10");
        assert_eq!(services[1]["enabled"], false);
    }

    #[test]
    fn policy_params_refuse_empty_or_all_disabled_configuration() {
        let mut state = state();
        state.rules[0].enabled = false;
        let error = policy_params(&state).unwrap_err();
        assert!(error.contains("没有启用的端口规则"), "{error}");

        let mut empty = state;
        empty.rules.clear();
        assert!(
            policy_params(&empty)
                .unwrap_err()
                .contains("还没有任何端口规则")
        );
    }

    #[test]
    fn apply_params_carry_the_confirmation_token() {
        let params = apply_params(&state(), "dev.portguard-abc").unwrap();
        assert_eq!(params["confirmToken"], "dev.portguard-abc");
        assert!(apply(&state(), "  ").unwrap_err().contains("确认令牌"));
    }

    #[cfg(unix)]
    #[test]
    fn client_round_trips_over_a_unix_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request: Request = read_json_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).unwrap();
            assert_eq!(request.method, Method::Status);
            let response = Response::ok(request.id, json!({"ok": true}));
            write_json_frame(&mut stream, &response, DEFAULT_MAX_FRAME_BYTES).unwrap();
        });
        let client = ServiceClient::at(&path);
        let value = client.call(Method::Status, Value::Null).unwrap();
        assert_eq!(value["ok"], true);
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn client_reports_rpc_errors_without_losing_the_message() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request: Request = read_json_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).unwrap();
            let response = Response::failed(
                request.id,
                RpcError::new(port_guard_ipc::ErrorCode::InvalidPolicy, "规则校验失败"),
            );
            write_json_frame(&mut stream, &response, DEFAULT_MAX_FRAME_BYTES).unwrap();
        });
        let error = ServiceClient::at(&path)
            .call(Method::PlanApply, json!({}))
            .unwrap_err();
        assert!(error.to_string().contains("规则校验失败"), "{error}");
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn missing_socket_is_reported_as_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let error = ServiceClient::connect_default_with(&[directory.path().join("none.sock")])
            .err()
            .unwrap();
        assert!(matches!(error, ServiceError::Unavailable(_)));
        assert!(error.to_string().contains("后台服务未运行"));
    }

    #[test]
    fn shell_and_applescript_quoting_are_safe() {
        assert_eq!(applescript_quote(r#"a"b\c"#), r#"a\"b\\c"#);
    }

    /// Regression: the elevation script used to be
    /// `do shell script "<path> --install ..."`, so a path containing `"` closed
    /// the AppleScript string and everything after it became new script text —
    /// which `do shell script` then ran as root.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_hostile_binary_path_cannot_add_script_commands() {
        let hostile = Path::new(r#"/tmp/x" & (do shell script "touch /tmp/pwned") & ""#);
        let script = admin_script(hostile, &["--install".to_string()]);

        // The path may only appear inside a single quoted string literal; every
        // `"` in it must be escaped, so the literal never terminates early.
        assert!(
            !script.contains(r#""/tmp/x" &"#),
            "unescaped quote leaked into the script:\n{script}"
        );
        assert!(
            script.contains(r#"/tmp/x\" & (do shell script \"touch /tmp/pwned\") & \"""#),
            "the hostile path must stay inside the literal:\n{script}"
        );
        // Exactly one real statement executes: the final `do shell script`.
        assert_eq!(
            script.matches("do shell script ").count(),
            2,
            "only the intended invocation plus the quoted payload may match:\n{script}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn install_arguments_are_passed_as_separate_words() {
        let script = admin_script(
            Path::new("/Applications/Port Guard.app/Contents/MacOS/port-guard-service"),
            &[
                "--install".to_string(),
                "--user".to_string(),
                "501".to_string(),
            ],
        );
        assert!(script.contains(r#"set argumentList to {"--install", "--user", "501"}"#));
        assert!(script.contains("quoted form of anArgument"));
        assert!(
            !script.contains("--install --user"),
            "arguments must not be pre-joined into a shell string"
        );
    }

    #[test]
    fn a_symlinked_sidecar_is_not_accepted() {
        // A symlink can be planted where the app looks; resolving it would hand
        // an arbitrary target to the privileged installer.
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("elsewhere");
        std::fs::write(&real, b"not the service").unwrap();
        let link = directory.path().join("port-guard-service");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&real, &link).unwrap();

        assert!(!is_regular_file(&link), "a symlink must be refused");
        assert!(is_regular_file(&real), "a regular file is accepted");
        assert!(!is_regular_file(&directory.path().join("missing")));
    }
}
