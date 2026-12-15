//! Shared JSON command transport for the local browser service.
use crate::service_client;
use crate::store::{PreviewState, Store, compiled_policy};
use port_guard_ipc::{QueryAlertsParams, QueryEventsParams};
use serde_json::{Value, json};

pub fn invoke(store: &Store, command: &str, args: Value) -> Result<Value, String> {
    (|| -> Result<Value, String> {
        Ok(match command {
            "load_state" => serde_json::to_value(store.load().map_err(describe)?).map_err(describe)?,
            "save_state" => {
                let state: PreviewState =
                    serde_json::from_value(args["payload"].clone()).map_err(describe)?;
                store.save(&state).map_err(describe)?;
                Value::Null
            }
            "reset_state" => {
                store.reset().map_err(describe)?;
                Value::Null
            }
            "read_system_rules" => {
                serde_json::to_value(crate::system_rules::read_system_rules()).map_err(describe)?
            }
            "read_access_logs" => {
                serde_json::to_value(crate::access_logs::read_access_logs(store).map_err(describe)?)
                    .map_err(describe)?
            }
            "preview_policy" => {
                if std::env::consts::OS != "macos" {
                    return Err("PF 规则预览仅支持 macOS；Windows WFP 尚未接入".into());
                }
                let state: PreviewState =
                    serde_json::from_value(args["payload"].clone()).map_err(describe)?;
                json!(compiled_policy(&state).map_err(describe)?.render())
            }
            "app_info" => json!({
                "version": env!("CARGO_PKG_VERSION"),
                "platform": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "database": store.path().display().to_string(),
                "runtime": "rust-http",
            }),
            "service_overview" => serde_json::to_value(service_client::overview()).map_err(describe)?,
            "plan_apply_rules" => {
                let state: PreviewState =
                    serde_json::from_value(args["payload"].clone()).map_err(describe)?;
                serde_json::to_value(service_client::plan_apply(&state)?).map_err(describe)?
            }
            "apply_rules" => {
                let state: PreviewState =
                    serde_json::from_value(args["payload"].clone()).map_err(describe)?;
                let token = args["confirmToken"]
                    .as_str()
                    .ok_or_else(|| "缺少确认令牌".to_string())?;
                serde_json::to_value(service_client::apply(&state, token)?).map_err(describe)?
            }
            "clear_rules" => json!({ "cleared": service_client::clear()? }),
            "query_service_events" => {
                let params: QueryEventsParams =
                    serde_json::from_value(args["params"].clone()).map_err(describe)?;
                serde_json::to_value(service_client::query_events(&params)?).map_err(describe)?
            }
            "query_service_alerts" => {
                let params: QueryAlertsParams =
                    serde_json::from_value(args["params"].clone()).map_err(describe)?;
                serde_json::to_value(service_client::query_alerts(&params)?).map_err(describe)?
            }
            "ack_service_alerts" => {
                let ids: Vec<String> =
                    serde_json::from_value(args["ids"].clone()).map_err(describe)?;
                json!({ "acked": service_client::ack_alerts(&ids)? })
            }
            "install_service" => json!({ "message": service_client::install_service()? }),
            "uninstall_service" => json!({ "message": service_client::uninstall_service()? }),
            "send_notification" => {
                let title = args["title"].as_str().unwrap_or("").trim();
                let body = args["body"].as_str().unwrap_or("").trim();
                if title.is_empty() || body.is_empty() {
                    return Err("通知标题和内容不能为空".into());
                }
                crate::notifications::send(title, body)?;
                Value::Null
            }
            _ => return Err(format!("未知命令：{command}")),
        })
    })()
}

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}
