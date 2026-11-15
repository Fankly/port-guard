//! The typed request/response surface.
//!
//! Requests and responses are JSON inside the [`crate::frame`] envelope. The
//! method set is deliberately small and closed: the service never accepts a
//! command string, a path, or a free-form system call from the app.

use anyhow::{Result, ensure};
use port_guard_events::{
    AlertQuery, AlertRow, EventQuery, EventSummary, RetentionPolicy, ScanConfig, Severity,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bumped only for incompatible changes. The app refuses to talk to a service
/// whose protocol differs, rather than guessing at field meanings.
pub const PROTOCOL_VERSION: u32 = 1;
/// Oldest service protocol this app build can still talk to.
pub const MIN_SUPPORTED_PROTOCOL: u32 = 1;

pub const EVENT_PAGE_LIMIT: u32 = 500;
pub const ALERT_PAGE_LIMIT: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Hello,
    Status,
    Diagnose,
    QueryEvents,
    QueryAlerts,
    AckAlerts,
    GetSettings,
    PlanApply,
    Apply,
    Clear,
    SetSettings,
    GrantUser,
    /// Placeholder for a name this build does not know. Never dispatched.
    Unknown,
}

impl Serialize for Method {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Method {
    /// Unknown method names are accepted here and rejected later with an
    /// `unsupported` error. Failing at the JSON layer would turn a version skew
    /// into a generic "invalid request" and lose the request id.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::ALL
            .iter()
            .copied()
            .find(|method| method.as_str() == raw)
            .unwrap_or(Self::Unknown))
    }
}

impl Method {
    pub const ALL: &'static [Method] = &[
        Self::Hello,
        Self::Status,
        Self::Diagnose,
        Self::QueryEvents,
        Self::QueryAlerts,
        Self::AckAlerts,
        Self::GetSettings,
        Self::PlanApply,
        Self::Apply,
        Self::Clear,
        Self::SetSettings,
        Self::GrantUser,
    ];

    /// A method this build does not implement, kept so the response can carry
    /// the request id and a specific error code.
    pub fn is_known(self) -> bool {
        self != Self::Unknown
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hello => "hello",
            Self::Status => "status",
            Self::Diagnose => "diagnose",
            Self::QueryEvents => "query_events",
            Self::QueryAlerts => "query_alerts",
            Self::AckAlerts => "ack_alerts",
            Self::GetSettings => "get_settings",
            Self::PlanApply => "plan_apply",
            Self::Apply => "apply",
            Self::Clear => "clear",
            Self::SetSettings => "set_settings",
            Self::GrantUser => "grant_user",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|method| method.as_str() == value)
            .ok_or_else(|| anyhow::anyhow!("未知方法: {value}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Service is not installed or not running.
    NotInstalled,
    /// Caller credentials are insufficient for this method.
    NotAuthorized,
    /// The request was well-framed but the arguments are invalid.
    InvalidRequest,
    /// Policy validation failed; `message` names the offending rule.
    InvalidPolicy,
    /// Applying or rolling back the policy failed.
    ApplyFailed,
    /// Another mutating request is in flight.
    Busy,
    /// The platform cannot provide this capability.
    Unsupported,
    /// Nothing else matched.
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::NotAuthorized => "not_authorized",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidPolicy => "invalid_policy",
            Self::ApplyFailed => "apply_failed",
            Self::Busy => "busy",
            Self::Unsupported => "unsupported",
            Self::Internal => "internal",
        }
    }

    /// Whether the app should retry the same request.
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Busy)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for RpcError {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// Echoed back verbatim by the response. The client correlates on this.
    pub id: u64,
    pub method: Method,
    /// Method-specific arguments. Validated by the service, never trusted.
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: u64, data: Value) -> Self {
        Self {
            id,
            data: Some(data),
            error: None,
        }
    }

    pub fn failed(id: u64, error: RpcError) -> Self {
        Self {
            id,
            data: None,
            error: Some(error),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }

    pub fn into_result(self) -> Result<Value, RpcError> {
        match (self.data, self.error) {
            (Some(data), None) => Ok(data),
            (_, Some(error)) => Err(error),
            (None, None) => Err(RpcError::new(
                ErrorCode::Internal,
                "响应既没有数据也没有错误",
            )),
        }
    }
}

/// What this service build can actually do on this host. The app uses it to
/// render the settings page honestly instead of assuming both platforms match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCapabilities {
    pub protocol: u32,
    pub platform: String,
    pub service_version: String,
    /// `pflog` on macOS, `wfp` on Windows, `none` when nothing is installed.
    pub collector: String,
    /// False when the collector cannot see the whole port set, which is always
    /// true on macOS because PF has no `match` action.
    pub observes_all_inbound: bool,
    /// False when exact state removal is unavailable for this OS version.
    pub can_remove_existing_state: bool,
    /// True when the collector is a fallback that only reports blocks.
    pub allow_events_reliable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub capabilities: ServiceCapabilities,
    /// `running`, `degraded`, `stopped`, `error`.
    pub collector_state: String,
    pub collector_message: String,
    pub policy_version: Option<String>,
    /// True only after the rules were mounted and read back.
    pub policy_mounted: bool,
    pub last_event_ms: Option<u64>,
    pub last_heartbeat_ms: u64,
    pub started_ms: u64,
    pub events_today: u64,
    pub dropped_events: u64,
    pub undecodable_events: u64,
    pub late_events: u64,
    pub open_gaps: u32,
    pub database_bytes: u64,
    pub retention: RetentionPolicy,
    pub scan: ScanConfig,
    pub trusted_users: Vec<String>,
}

/// `plan_apply` returns this; `apply` requires the token back.
///
/// The token binds the confirmation to one exact policy body, so a UI that
/// displays a diff cannot be tricked into applying a different rule set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyPlan {
    pub token: String,
    pub policy_version: String,
    pub warnings: Vec<String>,
    /// Human-readable diff lines, already localized for display.
    pub diff: Vec<String>,
    /// Ports whose existing state would be cleared after applying.
    pub state_clear_ports: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResult {
    pub policy_version: String,
    pub applied_ms: u64,
    pub mounted: bool,
    pub warnings: Vec<String>,
    /// Per-port state removal outcome. Empty when nothing needed clearing.
    pub state_clear: Vec<PortStateOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortStateOutcome {
    pub port: u16,
    pub removed: u32,
    /// `ok`, `unsupported`, `partial`, `failed`.
    pub status: String,
    pub detail: String,
}

/// One row of `diagnose`: always a status and a remedy, never just a boolean.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    /// Stable machine id, e.g. `collector`, `rules`, `clock`, `permissions`.
    pub id: String,
    pub label: String,
    /// `ok`, `warn`, `error`, `unsupported`.
    pub status: String,
    pub message: String,
    pub remedy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub retention: RetentionPolicy,
    pub scan: ScanConfig,
    pub notify_blocked: bool,
    pub notify_min_severity: Severity,
    pub observe_all_inbound: bool,
}

/// Params for `query_events`. Mirrors [`EventQuery`] but with the cursor as an
/// opaque string, which is all the UI should ever hold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryEventsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(default)]
    pub limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl QueryEventsParams {
    /// Converts to the query type, rejecting anything the UI should not send.
    pub fn to_query(&self) -> Result<EventQuery> {
        ensure!(
            self.limit <= EVENT_PAGE_LIMIT,
            "每页条数不能超过 {EVENT_PAGE_LIMIT}"
        );
        let protocol = match &self.protocol {
            Some(value) => Some(port_guard_events::Protocol::parse(value)?),
            None => None,
        };
        let action = match &self.action {
            Some(value) => Some(port_guard_events::Action::parse(value)?),
            None => None,
        };
        let direction = match &self.direction {
            Some(value) => Some(port_guard_events::Direction::parse(value)?),
            None => None,
        };
        let cursor = match &self.cursor {
            Some(text) => Some(port_guard_events::Cursor::decode(text)?),
            None => None,
        };
        let query = EventQuery {
            from_ms: self.from_ms,
            to_ms: self.to_ms,
            source_ip: self.source_ip.clone(),
            local_port: self.local_port,
            protocol,
            action,
            direction,
            limit: if self.limit == 0 { 100 } else { self.limit },
            cursor,
        };
        query.validate()?;
        Ok(query)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryEventsResult {
    pub rows: Vec<port_guard_events::EventRow>,
    pub next_cursor: Option<String>,
    pub summary: EventSummary,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryAlertsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub include_acked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default)]
    pub limit: u32,
}

fn default_true() -> bool {
    true
}

impl QueryAlertsParams {
    pub fn to_query(&self) -> Result<AlertQuery> {
        ensure!(
            self.limit <= ALERT_PAGE_LIMIT,
            "每页告警数不能超过 {ALERT_PAGE_LIMIT}"
        );
        let severity = match &self.severity {
            Some(value) => Some(Severity::parse(value)?),
            None => None,
        };
        Ok(AlertQuery {
            since_ms: self.since_ms,
            include_acked: self.include_acked,
            severity,
            limit: if self.limit == 0 { 50 } else { self.limit },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryAlertsResult {
    pub rows: Vec<AlertRow>,
    pub unacked: u32,
}

fn params_value<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(Into::into)
}

impl Request {
    pub fn new(id: u64, method: Method, params: Value) -> Self {
        Self { id, method, params }
    }

    /// Typed parameter extraction. `deny_unknown_fields` on the params structs
    /// means a typo in the app fails loudly instead of being ignored.
    pub fn parse_params<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(self.params.clone())
            .map_err(|error| anyhow::anyhow!("参数无效: {error}"))
    }

    pub fn hello(id: u64) -> Self {
        Self::new(id, Method::Hello, Value::Null)
    }

    pub fn status(id: u64) -> Self {
        Self::new(id, Method::Status, Value::Null)
    }

    pub fn diagnose(id: u64) -> Self {
        Self::new(id, Method::Diagnose, Value::Null)
    }

    pub fn query_events(id: u64, params: &QueryEventsParams) -> Result<Self> {
        Ok(Self::new(id, Method::QueryEvents, params_value(params)?))
    }

    pub fn query_alerts(id: u64, params: &QueryAlertsParams) -> Result<Self> {
        Ok(Self::new(id, Method::QueryAlerts, params_value(params)?))
    }

    pub fn ack_alerts(id: u64, ids: &[String]) -> Result<Self> {
        ensure!(!ids.is_empty(), "至少选择一条告警");
        ensure!(ids.len() <= 500, "一次最多确认 500 条告警");
        Ok(Self::new(
            id,
            Method::AckAlerts,
            serde_json::json!({ "ids": ids }),
        ))
    }
}

/// Validates that a version pair is compatible. Called on `hello` so a stale
/// service produces a clear "upgrade the service" error instead of odd failures.
pub fn check_protocol(service_protocol: u32) -> Result<()> {
    ensure!(
        service_protocol >= MIN_SUPPORTED_PROTOCOL,
        "后台服务协议版本 {service_protocol} 过旧，请升级后台服务"
    );
    ensure!(
        service_protocol == PROTOCOL_VERSION,
        "后台服务协议版本 {service_protocol} 与界面 {PROTOCOL_VERSION} 不一致"
    );
    Ok(())
}

/// The `ids` array for `ack_alerts`, validated.
pub fn ack_ids(params: &Value) -> Result<Vec<String>> {
    let ids: Vec<String> = serde_json::from_value(
        params
            .get("ids")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("缺少 ids"))?,
    )?;
    ensure!(!ids.is_empty(), "至少选择一条告警");
    ensure!(ids.len() <= 500, "一次最多确认 500 条告警");
    for id in &ids {
        ensure!(!id.is_empty() && id.len() <= 256, "告警 id 不合法");
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_names_round_trip_and_are_stable() {
        for method in Method::ALL {
            assert_eq!(Method::parse(method.as_str()).unwrap(), *method);
        }
        // These strings are the wire contract; changing one is a protocol bump.
        assert_eq!(Method::QueryEvents.as_str(), "query_events");
        assert_eq!(Method::PlanApply.as_str(), "plan_apply");
        assert!(Method::parse("exec").is_err());
        // An unknown name must still deserialize, so the response can carry the
        // request id and a specific `unsupported` code.
        let decoded: Method = serde_json::from_str("\"exec\"").unwrap();
        assert_eq!(decoded, Method::Unknown);
        assert!(!decoded.is_known());
        assert_eq!(
            serde_json::to_string(&Method::QueryEvents).unwrap(),
            "\"query_events\""
        );
    }

    #[test]
    fn error_codes_are_snake_case_and_only_busy_retries() {
        assert_eq!(ErrorCode::NotAuthorized.as_str(), "not_authorized");
        assert_eq!(ErrorCode::ApplyFailed.as_str(), "apply_failed");
        assert!(ErrorCode::Busy.is_retryable());
        for code in [
            ErrorCode::NotAuthorized,
            ErrorCode::InvalidRequest,
            ErrorCode::InvalidPolicy,
            ErrorCode::ApplyFailed,
            ErrorCode::Unsupported,
            ErrorCode::Internal,
        ] {
            assert!(!code.is_retryable(), "{code:?} must not auto-retry");
        }
    }

    #[test]
    fn a_response_carries_either_data_or_an_error() {
        let ok = Response::ok(1, serde_json::json!({"a": 1}));
        assert_eq!(ok.into_result().unwrap()["a"], 1);
        let failed = Response::failed(2, RpcError::new(ErrorCode::Busy, "正在应用"));
        let error = failed.into_result().unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
        assert!(error.to_string().contains("busy"));
    }

    #[test]
    fn a_response_with_neither_is_an_internal_error_not_a_silent_success() {
        let empty = Response {
            id: 1,
            data: None,
            error: None,
        };
        assert_eq!(empty.into_result().unwrap_err().code, ErrorCode::Internal);
    }

    #[test]
    fn event_params_round_trip_through_json() {
        let params = QueryEventsParams {
            from_ms: Some(1_000),
            local_port: Some(8080),
            action: Some("block".into()),
            limit: 50,
            ..Default::default()
        };
        let encoded = serde_json::to_value(&params).unwrap();
        let decoded: QueryEventsParams = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, params);
        let query = decoded.to_query().unwrap();
        assert_eq!(query.limit, 50);
        assert_eq!(query.action, Some(port_guard_events::Action::Block));
    }

    #[test]
    fn event_params_reject_unknown_fields_and_bad_values() {
        let unknown: Result<QueryEventsParams, _> =
            serde_json::from_value(serde_json::json!({"limit": 10, "sql": "DROP TABLE x"}));
        assert!(unknown.is_err(), "unknown fields must be rejected");

        let bad_protocol = QueryEventsParams {
            protocol: Some("icmp".into()),
            ..Default::default()
        };
        assert!(bad_protocol.to_query().is_err());

        let too_many = QueryEventsParams {
            limit: EVENT_PAGE_LIMIT + 1,
            ..Default::default()
        };
        assert!(too_many.to_query().is_err());

        let bad_cursor = QueryEventsParams {
            cursor: Some("not-hex".into()),
            ..Default::default()
        };
        assert!(bad_cursor.to_query().is_err());
    }

    #[test]
    fn default_limit_is_applied_server_side() {
        let params = QueryEventsParams::default();
        assert_eq!(params.to_query().unwrap().limit, 100);
        let alerts = QueryAlertsParams::default();
        assert_eq!(alerts.to_query().unwrap().limit, 50);
    }

    #[test]
    fn alert_params_accept_a_severity_filter() {
        let params: QueryAlertsParams =
            serde_json::from_value(serde_json::json!({"severity": "critical"})).unwrap();
        assert_eq!(
            params.to_query().unwrap().severity,
            Some(Severity::Critical)
        );
        let params: QueryAlertsParams =
            serde_json::from_value(serde_json::json!({"severity": "urgent"})).unwrap();
        assert!(params.to_query().is_err());
    }

    #[test]
    fn ack_params_bound_the_batch() {
        let request = Request::ack_alerts(1, &["a".into(), "b".into()]).unwrap();
        assert_eq!(ack_ids(&request.params).unwrap(), vec!["a", "b"]);

        assert!(Request::ack_alerts(1, &[]).is_err());
        let too_many: Vec<String> = (0..501).map(|index| index.to_string()).collect();
        assert!(Request::ack_alerts(1, &too_many).is_err());

        assert!(ack_ids(&serde_json::json!({})).is_err());
        assert!(ack_ids(&serde_json::json!({"ids": [""]})).is_err());
        assert!(ack_ids(&serde_json::json!({"ids": "x"})).is_err());
    }

    #[test]
    fn protocol_compatibility_is_explicit() {
        check_protocol(PROTOCOL_VERSION).unwrap();
        assert!(check_protocol(0).is_err());
        assert!(check_protocol(PROTOCOL_VERSION + 1).is_err());
    }

    #[test]
    fn typed_params_reject_garbage_with_a_readable_message() {
        let request = Request::new(
            7,
            Method::QueryEvents,
            serde_json::json!({"fromMs": "yesterday"}),
        );
        let error = request
            .parse_params::<QueryEventsParams>()
            .unwrap_err()
            .to_string();
        assert!(error.contains("参数无效"), "{error}");
    }
}
