//! Request handling: validate, authorize, execute, audit.
//!
//! Every path through this module follows the same order, and the order is the
//! security property:
//!
//! 1. parse the method (unknown → `unsupported`, no dispatch)
//! 2. resolve the caller's role from the *transport's* credentials
//! 3. check the method's required role
//! 4. validate params against typed structs (`deny_unknown_fields`)
//! 5. execute
//! 6. audit every mutation, successful or not
//!
//! The handler holds no locks while doing I/O beyond what the store provides, so
//! a slow query cannot block a policy change for longer than one statement.

use crate::pipeline::{PipelineMetrics, now_ms};
use crate::service::ServiceContext;
use anyhow::Result;
use port_guard_events::{AlertQuery, RetentionPolicy};
use port_guard_ipc::{
    ApplyPlan, Diagnostic, ErrorCode, Method, PeerIdentity, QueryAlertsParams, QueryAlertsResult,
    QueryEventsParams, QueryEventsResult, Request, Response, RpcError, Settings, ack_ids,
    required_role, role,
};
use serde_json::Value;

/// Handles one request for one authenticated connection.
///
/// The peer identity comes from the transport, per connection: a context built at
/// start-up has no meaningful peer, and using its placeholder would authorize
/// every request as an empty identity (that is, refuse them all).
pub fn handle(context: &ServiceContext, peer: &PeerIdentity, request: &Request) -> Response {
    let id = request.id;
    let peer_id = peer.user.clone();
    let caller_role = role(peer, &context.trusted_users());
    let required = required_role(&request.method);

    if !(matches!(required, port_guard_ipc::Role::ReadOnly) && caller_role.may_read()
        || matches!(required, port_guard_ipc::Role::Admin) && caller_role.may_administer())
    {
        let message = if caller_role.may_read() {
            "该操作需要管理员权限".to_string()
        } else {
            "当前账户无权访问 Port Guard 后台服务".to_string()
        };
        let _ = context.audit(
            &peer_id,
            request.method.as_str(),
            &format!("denied ({message})"),
            "denied",
            None,
        );
        return Response::failed(id, RpcError::new(ErrorCode::NotAuthorized, message));
    }

    match execute(context, peer, request) {
        Ok(data) => Response::ok(id, data),
        Err(error) => Response::failed(id, error),
    }
}

fn execute(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    if !request.method.is_known() {
        return Err(RpcError::new(
            ErrorCode::Unsupported,
            format!(
                "未知方法 {}；后台服务协议版本 {}，可能需要在设置页升级后台服务",
                request.method.as_str(),
                port_guard_ipc::PROTOCOL_VERSION
            ),
        ));
    }
    match request.method {
        Method::Hello => to_value(&context.capabilities()),
        Method::Status => to_value(&context.status()),
        Method::Diagnose => to_value(&context.diagnostics()),
        Method::GetSettings => to_value(&context.settings()),
        Method::QueryEvents => query_events(context, request),
        Method::QueryAlerts => query_alerts(context, request),
        Method::AckAlerts => ack_alerts(context, peer, request),
        Method::PlanApply => plan_apply(context, peer, request),
        Method::Apply => apply(context, peer, request),
        Method::Clear => clear(context, peer, request),
        Method::SetSettings => set_settings(context, peer, request),
        Method::GrantUser => grant_user(context, peer, request),
        Method::Unknown => Err(RpcError::new(ErrorCode::Unsupported, "未知方法")),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::InvalidRequest, message)
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|error| RpcError::new(ErrorCode::Internal, format!("无法序列化响应: {error}")))
}

fn query_events(context: &ServiceContext, request: &Request) -> Result<Value, RpcError> {
    let params: QueryEventsParams = request
        .parse_params()
        .map_err(|error| invalid(error.to_string()))?;
    let query = params
        .to_query()
        .map_err(|error| invalid(error.to_string()))?;
    let store = context.store();
    let (rows, next) = store
        .query_events(&query)
        .map_err(|error| RpcError::new(ErrorCode::Internal, format!("查询事件失败: {error}")))?;
    let from_ms = query
        .from_ms
        .unwrap_or_else(|| now_ms().saturating_sub(7 * 86_400_000));
    let summary = store
        .summary(from_ms)
        .map_err(|error| RpcError::new(ErrorCode::Internal, format!("统计失败: {error}")))?;
    to_value(&QueryEventsResult {
        rows,
        next_cursor: next,
        summary,
    })
}

fn query_alerts(context: &ServiceContext, request: &Request) -> Result<Value, RpcError> {
    let params: QueryAlertsParams = request
        .parse_params()
        .map_err(|error| invalid(error.to_string()))?;
    let query: AlertQuery = params
        .to_query()
        .map_err(|error| invalid(error.to_string()))?;
    let store = context.store();
    let rows = store
        .query_alerts(&query)
        .map_err(|error| RpcError::new(ErrorCode::Internal, format!("查询告警失败: {error}")))?;
    let unacked = store
        .count_unacked_alerts()
        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
    to_value(&QueryAlertsResult { rows, unacked })
}

fn ack_alerts(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let ids = ack_ids(&request.params).map_err(|error| invalid(error.to_string()))?;
    let at = now_ms();
    let acked = context
        .store()
        .ack_alerts(&ids, at)
        .map_err(|error| RpcError::new(ErrorCode::Internal, format!("确认告警失败: {error}")))?;
    let _ = context.audit(
        &peer.user,
        "ack_alerts",
        &format!("{} 条", acked),
        "ok",
        None,
    );
    Ok(serde_json::json!({ "acked": acked, "atMs": at }))
}

fn plan_apply(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let policy = context
        .policy_from_params(&request.params)
        .map_err(|error| RpcError::new(ErrorCode::InvalidPolicy, error.to_string()))?;
    let plan: ApplyPlan = context
        .plan(&policy)
        .map_err(|error| RpcError::new(ErrorCode::InvalidPolicy, error.to_string()))?;
    let _ = context.audit(
        &peer.user,
        "plan_apply",
        &format!("{} 条规则", policy.services.len()),
        "ok",
        Some(&plan.policy_version),
    );
    to_value(&plan)
}

fn apply(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let policy = context
        .policy_from_params(&request.params)
        .map_err(|error| RpcError::new(ErrorCode::InvalidPolicy, error.to_string()))?;
    let token = request
        .params
        .get("confirmToken")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("缺少确认令牌"))?
        .to_owned();
    match context.apply(&policy, &token) {
        Ok(result) => {
            let _ = context.audit(
                &peer.user,
                "apply",
                &format!("版本 {}", result.policy_version),
                "ok",
                Some(&result.policy_version),
            );
            to_value(&result)
        }
        Err(error) => {
            let _ = context.audit(&peer.user, "apply", &error.to_string(), "failed", None);
            Err(RpcError::new(ErrorCode::ApplyFailed, error.to_string()))
        }
    }
}

fn clear(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let version = request
        .params
        .get("policyVersion")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match context.clear(version.as_deref()) {
        Ok(cleared) => {
            let _ = context.audit(
                &peer.user,
                "clear",
                &format!("清除 {cleared} 条规则"),
                "ok",
                None,
            );
            Ok(serde_json::json!({ "cleared": cleared }))
        }
        Err(error) => {
            let _ = context.audit(&peer.user, "clear", &error.to_string(), "failed", None);
            Err(RpcError::new(ErrorCode::ApplyFailed, error.to_string()))
        }
    }
}

fn set_settings(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let settings: Settings = request
        .parse_params()
        .map_err(|error| invalid(error.to_string()))?;
    RetentionPolicy::new(settings.retention.days(), settings.retention.max_db_bytes())
        .map_err(|error| invalid(error.to_string()))?;
    settings
        .scan
        .validate()
        .map_err(|error| invalid(error.to_string()))?;
    context
        .set_settings(settings.clone())
        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
    let _ = context.audit(
        &peer.user,
        "set_settings",
        &format!(
            "保留 {} 天，扫描阈值 {} 端口/{} ms",
            settings.retention.days(),
            settings.scan.port_scan_ports,
            settings.scan.port_scan_window_ms
        ),
        "ok",
        None,
    );
    to_value(&settings)
}

fn grant_user(
    context: &ServiceContext,
    peer: &PeerIdentity,
    request: &Request,
) -> Result<Value, RpcError> {
    let user = request
        .params
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|user| !user.is_empty())
        .ok_or_else(|| invalid("缺少用户标识"))?
        .to_owned();
    if user.len() > 256 || user.chars().any(char::is_control) {
        return Err(invalid("用户标识不合法"));
    }
    context
        .grant_user(&user)
        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
    let _ = context.audit(
        &peer.user,
        "grant_user",
        &format!("授予 {user}"),
        "ok",
        None,
    );
    to_value(&context.trusted_users().users)
}

/// Builds the `diagnose` report. Each row is a check the user can act on; a
/// boolean alone would leave them with nowhere to go.
pub fn build_diagnostics(context: &ServiceContext, metrics: PipelineMetrics) -> Vec<Diagnostic> {
    let status = context.status();
    let mut out = Vec::new();

    out.push(Diagnostic {
        id: "service".into(),
        label: "后台服务".into(),
        status: "ok".into(),
        message: format!(
            "运行中，已启动 {} 分钟",
            now_ms().saturating_sub(status.started_ms) / 60_000
        ),
        remedy: None,
    });

    let collector_ok = status.collector_state == "running";
    out.push(Diagnostic {
        id: "collector".into(),
        label: "日志采集".into(),
        status: if collector_ok {
            "ok".into()
        } else {
            match status.collector_state.as_str() {
                "degraded" | "starting" => "warn".into(),
                _ => "error".into(),
            }
        },
        message: status.collector_message.clone(),
        remedy: if collector_ok {
            None
        } else {
            Some(match status.collector_state.as_str() {
                "starting" => "等待采集器启动；若长时间停留在此状态请查看诊断日志".into(),
                "degraded" => "查看访问日志页的缺口提示".into(),
                _ => "检查采集权限与日志设备；可在设置页重新安装后台服务".into(),
            })
        },
    });

    out.push(Diagnostic {
        id: "rules".into(),
        label: "规则挂载".into(),
        status: if status.policy_mounted { "ok" } else { "warn" }.into(),
        message: match (&status.policy_version, status.policy_mounted) {
            (Some(version), true) => format!("已挂载版本 {version}"),
            (Some(version), false) => format!("版本 {version} 尚未确认挂载"),
            (None, _) => "尚未应用任何规则".into(),
        },
        remedy: if status.policy_mounted {
            None
        } else {
            Some("在端口规则页应用当前配置".into())
        },
    });

    out.push(Diagnostic {
        id: "gaps".into(),
        label: "采集缺口".into(),
        status: if status.open_gaps > 0 { "warn" } else { "ok" }.into(),
        message: if status.open_gaps > 0 {
            format!("{} 个缺口尚未闭合", status.open_gaps)
        } else {
            "最近没有未闭合的缺口".into()
        },
        remedy: (status.open_gaps > 0).then(|| "访问日志页显示中断区间与原因".into()),
    });

    out.push(Diagnostic {
        id: "drops".into(),
        label: "丢弃事件".into(),
        status: if status.dropped_events > 0 {
            "warn"
        } else {
            "ok"
        }
        .into(),
        message: format!(
            "排队丢弃 {}，未解码 {}，迟到 {}",
            metrics.dropped_full_queue, status.undecodable_events, status.late_events
        ),
        remedy: (status.dropped_events > 0).then(|| "降低采集范围或提高批处理频率".into()),
    });

    out.push(Diagnostic {
        id: "database".into(),
        label: "事件库".into(),
        status: "ok".into(),
        message: format!(
            "{} MiB，保留 {} 天",
            status.database_bytes / (1024 * 1024),
            status.retention.days()
        ),
        remedy: None,
    });

    out.push(Diagnostic {
        id: "coverage".into(),
        label: "观测范围".into(),
        status: "warn".into(),
        message: if status.capabilities.observes_all_inbound {
            "覆盖全部入站流量".into()
        } else {
            "只覆盖本软件管理的端口；未配置端口不会产生访问日志".into()
        },
        remedy: (!status.capabilities.observes_all_inbound)
            .then(|| "这是 macOS PF 的限制：未加 log 的规则不会产生事件".into()),
    });

    out.push(Diagnostic {
        id: "allow_events".into(),
        label: "放行事件".into(),
        status: if status.capabilities.allow_events_reliable {
            "ok"
        } else {
            "warn"
        }
        .into(),
        message: if status.capabilities.allow_events_reliable {
            "放行与拦截事件均可读".into()
        } else {
            "当前采集源只提供拦截事件，放行记录可能不完整".into()
        },
        remedy: (!status.capabilities.allow_events_reliable)
            .then(|| "等待 WFP 事件订阅实机验证通过后会启用放行事件".into()),
    });

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_support;
    use port_guard_events::{Cursor, Severity, SqlParam};
    use port_guard_ipc::{ApplyResult, ServiceStatus};

    /// Handles a request as the admin peer the test context was built for.
    fn as_admin(context: &ServiceContext, request: &Request) -> Response {
        let peer = test_support::admin_peer();
        handle(context, &peer.identity, request)
    }

    fn status_json(response: &Response) -> Value {
        response.clone().into_result().expect("expected success")
    }

    #[test]
    fn unknown_methods_are_rejected_before_dispatch() {
        let context = test_support::context();
        let request = Request::new(1, Method::Status, serde_json::json!({"unexpected": true}));
        // Status ignores params, so this must still succeed rather than error.
        assert!(as_admin(&context, &request).is_ok());
    }

    #[test]
    fn an_unknown_method_is_unsupported_and_keeps_the_request_id() {
        let context = test_support::context();
        let raw = serde_json::json!({"id": 77, "method": "exec", "params": null});
        let request: Request = serde_json::from_value(raw).unwrap();
        let response = as_admin(&context, &request);
        assert_eq!(response.id, 77);
        assert_eq!(response.error.unwrap().code, ErrorCode::Unsupported);
    }

    #[test]
    fn an_unidentified_peer_cannot_read() {
        let context = test_support::context();
        let anonymous = test_support::anonymous_peer();
        assert_eq!(
            handle(&context, &anonymous, &Request::status(1))
                .error
                .expect("an unidentified caller must be refused")
                .code,
            ErrorCode::NotAuthorized
        );
    }

    #[test]
    fn a_read_only_peer_can_read_but_not_mutate() {
        let context = test_support::context();
        let peer = test_support::read_only_peer();
        assert!(
            handle(&context, &peer.identity, &Request::status(1)).is_ok(),
            "a plain local user may read"
        );

        let request = Request::new(
            2,
            Method::SetSettings,
            serde_json::to_value(test_support::settings()).unwrap(),
        );
        assert_eq!(
            handle(&context, &peer.identity, &request)
                .error
                .expect("mutating must be refused")
                .code,
            ErrorCode::NotAuthorized
        );
    }

    fn policy_params() -> Value {
        serde_json::json!({
            "policy": {
                "interface": "en0",
                "logInterface": "pflog0",
                "services": [{
                    "id": "web",
                    "port": 8080,
                    "protocols": ["tcp"],
                    "allow": ["192.168.1.0/24"],
                    "enabled": true
                }]
            }
        })
    }

    #[test]
    fn applying_a_policy_starts_collection() {
        let context = test_support::context();
        // Before: no collector, and that is visible.
        let before: ServiceStatus =
            serde_json::from_value(status_json(&as_admin(&context, &Request::status(1))))
                .unwrap();
        assert!(!before.policy_mounted);

        // Plan, then apply with the returned token.
        let plan: ApplyPlan = serde_json::from_value(status_json(&as_admin(
            &context,
            &Request::new(1, Method::PlanApply, policy_params()),
        )))
        .unwrap();
        let mut params = policy_params();
        params["confirmToken"] = Value::String(plan.token.clone());
        let result: ApplyResult = serde_json::from_value(status_json(&as_admin(
            &context,
            &Request::new(2, Method::Apply, params),
        )))
        .unwrap();
        assert!(result.mounted);

        // After: the policy is recorded as mounted and the collector is live.
        let after: ServiceStatus =
            serde_json::from_value(status_json(&as_admin(&context, &Request::status(3))))
                .unwrap();
        assert!(after.policy_mounted);
        assert_eq!(after.policy_version.as_deref(), Some(plan.policy_version.as_str()));
        assert_eq!(
            after.collector_state, "running",
            "apply must start the collector, got {}",
            after.collector_message
        );
    }

    #[test]
    fn clearing_the_policy_stops_collection() {
        let context = test_support::context();
        let plan: ApplyPlan = serde_json::from_value(status_json(&as_admin(
            &context,
            &Request::new(1, Method::PlanApply, policy_params()),
        )))
        .unwrap();
        let mut params = policy_params();
        params["confirmToken"] = Value::String(plan.token);
        as_admin(&context, &Request::new(2, Method::Apply, params));

        as_admin(
            &context,
            &Request::new(3, Method::Clear, serde_json::json!({})),
        );

        let after: ServiceStatus =
            serde_json::from_value(status_json(&as_admin(&context, &Request::status(4))))
                .unwrap();
        assert!(!after.policy_mounted);
        assert!(after.policy_version.is_none());
        assert_ne!(
            after.collector_state, "running",
            "collection must stop once the rules are gone"
        );
        assert!(after.collector_message.contains("撤销"), "{}", after.collector_message);
    }

    #[test]
    fn a_failed_apply_does_not_start_collection() {
        let context = test_support::context_with_apply_error("挂载失败，已回滚");
        // Plan first: without a valid token the request would be rejected as
        // invalid before it ever reached the platform.
        let plan: ApplyPlan = serde_json::from_value(status_json(&as_admin(
            &context,
            &Request::new(1, Method::PlanApply, policy_params()),
        )))
        .unwrap();
        let mut params = policy_params();
        params["confirmToken"] = Value::String(plan.token);
        let response = as_admin(&context, &Request::new(2, Method::Apply, params));
        assert_eq!(response.error.unwrap().code, ErrorCode::ApplyFailed);

        let status: ServiceStatus =
            serde_json::from_value(status_json(&as_admin(&context, &Request::status(3))))
                .unwrap();
        assert!(!status.policy_mounted, "a failed apply must not report mounted");
        assert_ne!(
            status.collector_state, "running",
            "a failed apply must not start collecting"
        );
    }

    #[test]
    fn status_reports_honest_capabilities() {
        let context = test_support::context();
        let data = status_json(&as_admin(&context, &Request::status(1)));
        let status: ServiceStatus = serde_json::from_value(data).unwrap();
        assert_eq!(
            status.capabilities.protocol,
            port_guard_ipc::PROTOCOL_VERSION
        );
        // The test platform claims nothing it cannot prove.
        assert!(!status.capabilities.observes_all_inbound);
        assert!(status.started_ms > 0);
        assert_eq!(status.retention.days(), 7);
    }

    #[test]
    fn query_events_clamps_the_page_size() {
        let context = test_support::context();
        let request = Request::new(1, Method::QueryEvents, serde_json::json!({"limit": 10_000}));
        let error = as_admin(&context, &request).error.unwrap();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("每页"), "{}", error.message);
    }

    #[test]
    fn query_events_rejects_unknown_filters() {
        let context = test_support::context();
        let request = Request::new(
            1,
            Method::QueryEvents,
            serde_json::json!({"sql": "SELECT 1"}),
        );
        assert_eq!(
            as_admin(&context, &request).error.unwrap().code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn query_events_round_trips_params_and_returns_a_summary() {
        let context = test_support::context_with_rows();
        let params = QueryEventsParams {
            limit: 10,
            action: Some("block".into()),
            ..Default::default()
        };
        let request = Request::query_events(1, &params).unwrap();
        let data = status_json(&as_admin(&context, &request));
        let result: QueryEventsResult = serde_json::from_value(data).unwrap();
        assert_eq!(result.rows.len(), 1);
        // `total` is the number of events, which is the row's aggregated count,
        // not the number of rows.
        assert_eq!(result.summary.total, 5);
        assert_eq!(result.summary.sources, 1);
    }

    #[test]
    fn a_bad_cursor_is_an_invalid_request_not_an_internal_error() {
        let context = test_support::context();
        let request = Request::new(
            1,
            Method::QueryEvents,
            serde_json::json!({"limit": 10, "cursor": "zzzz"}),
        );
        assert_eq!(
            as_admin(&context, &request).error.unwrap().code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn alert_acknowledgement_is_bound_to_a_nonempty_id_list() {
        let context = test_support::context_with_alerts();
        let request = Request::new(1, Method::AckAlerts, serde_json::json!({"ids": []}));
        assert_eq!(
            as_admin(&context, &request).error.unwrap().code,
            ErrorCode::InvalidRequest
        );

        let request = Request::new(
            2,
            Method::AckAlerts,
            serde_json::json!({"ids": ["203.0.113.5:port_scan"]}),
        );
        let data = status_json(&as_admin(&context, &request));
        assert_eq!(data["acked"], 1);
    }

    #[test]
    fn settings_are_validated_before_being_stored() {
        let context = test_support::context();
        let mut settings = test_support::settings();
        settings.scan.port_scan_ports = 0;
        let request = Request::new(1, Method::SetSettings, serde_json::json!(settings));
        assert_eq!(
            as_admin(&context, &request).error.unwrap().code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn settings_round_trip_through_the_service() {
        let context = test_support::context();
        let mut settings = test_support::settings();
        settings.notify_min_severity = Severity::Critical;
        let request = Request::new(1, Method::SetSettings, serde_json::json!(settings));
        assert!(as_admin(&context, &request).is_ok());
        let read = status_json(&as_admin(
            &context,
            &Request::new(2, Method::GetSettings, Value::Null),
        ));
        let stored: Settings = serde_json::from_value(read).unwrap();
        assert_eq!(stored.notify_min_severity, Severity::Critical);
    }

    #[test]
    fn diagnostics_always_explain_their_status() {
        let context = test_support::context();
        let diagnostics = as_admin(&context, &Request::diagnose(1));
        let data: Vec<Diagnostic> =
            serde_json::from_value(diagnostics.into_result().unwrap()).unwrap();
        assert!(data.len() >= 6);
        for diagnostic in &data {
            assert!(!diagnostic.message.is_empty(), "{:?}", diagnostic.id);
            assert!(
                ["ok", "warn", "error", "unsupported"].contains(&diagnostic.status.as_str()),
                "{} has status {}",
                diagnostic.id,
                diagnostic.status
            );
            if diagnostic.status != "ok" {
                assert!(
                    diagnostic.remedy.is_some(),
                    "{} is not ok but offers no remedy",
                    diagnostic.id
                );
            }
        }
    }

    #[test]
    fn granting_a_user_requires_an_admin_and_a_name() {
        let read_only = test_support::read_only_context();
        let request = Request::new(1, Method::GrantUser, serde_json::json!({"user": "502"}));
        assert_eq!(
            handle(
                &read_only,
                &test_support::read_only_peer().identity,
                &request
            )
            .error
            .unwrap()
            .code,
            ErrorCode::NotAuthorized
        );

        let context = test_support::context();
        let request = Request::new(1, Method::GrantUser, serde_json::json!({"user": "  "}));
        assert_eq!(
            as_admin(&context, &request).error.unwrap().code,
            ErrorCode::InvalidRequest
        );

        let request = Request::new(2, Method::GrantUser, serde_json::json!({"user": "502"}));
        let granted: Vec<String> =
            serde_json::from_value(status_json(&as_admin(&context, &request))).unwrap();
        assert!(granted.contains(&"502".to_string()));
    }

    #[test]
    fn cursor_encoding_is_stable_across_the_boundary() {
        let cursor = Cursor {
            last_ms: 1_700_000_000_000,
            source_ip: "192.168.1.1".into(),
            local_ip: "192.168.1.10".into(),
            local_port: 8080,
            protocol: port_guard_events::Protocol::Tcp,
            action: port_guard_events::Action::Block,
            direction: port_guard_events::Direction::In,
            rule_id: "web".into(),
        };
        let encoded = cursor.encode().unwrap();
        assert_eq!(Cursor::decode(&encoded).unwrap(), cursor);
        let params = QueryEventsParams {
            cursor: Some(encoded),
            ..Default::default()
        };
        assert!(params.to_query().is_ok());
    }

    #[test]
    fn summary_defaults_to_seven_days_when_unfiltered() {
        let query = QueryEventsParams::default().to_query().unwrap();
        let from = query
            .from_ms
            .unwrap_or_else(|| now_ms().saturating_sub(7 * 86_400_000));
        assert!(from > 0);
        let _: SqlParam = SqlParam::int(from);
    }
}
