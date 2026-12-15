//! Typed IPC surface for the Tauri WebView.
//!
//! Commands persist app settings, render isolated previews, read the host
//! firewall, and talk to the privileged background service. The desktop
//! process itself never elevates or loads rules.

use crate::store::{PreviewState, Store};
use port_guard_desktop::service_client::{self, ServiceOverview};
use port_guard_ipc::{
    ApplyPlan, ApplyResult, QueryAlertsParams, QueryAlertsResult, QueryEventsParams,
    QueryEventsResult,
};
use serde::Serialize;
use tauri::State;

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

async fn blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(describe)?
}

#[tauri::command]
pub fn load_state(store: State<'_, Store>) -> Result<Option<PreviewState>, String> {
    store.load().map_err(describe)
}

#[tauri::command]
pub fn save_state(store: State<'_, Store>, payload: PreviewState) -> Result<(), String> {
    store.save(&payload).map_err(describe)
}

#[tauri::command]
pub fn reset_state(store: State<'_, Store>) -> Result<(), String> {
    store.reset().map_err(describe)
}

#[tauri::command]
pub async fn read_system_rules() -> Result<port_guard_desktop::system_rules::Inventory, String> {
    tauri::async_runtime::spawn_blocking(port_guard_desktop::system_rules::read_system_rules)
        .await
        .map_err(describe)
}

#[tauri::command]
pub async fn read_access_logs(
    store: State<'_, Store>,
) -> Result<port_guard_desktop::access_logs::LogSnapshot, String> {
    let path = store.path().to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        let store = Store::open(path).map_err(describe)?;
        port_guard_desktop::access_logs::read_access_logs(&store).map_err(describe)
    })
    .await
    .map_err(describe)?
}

/// Render the PF anchor body for the given rules. This is preview-only output;
/// it cannot attach the anchor or enable PF.
#[tauri::command]
pub fn preview_policy(payload: PreviewState) -> Result<String, String> {
    if std::env::consts::OS != "macos" {
        return Err("PF 规则预览仅支持 macOS；Windows WFP 尚未接入".into());
    }
    let compiled = crate::store::compiled_policy(&payload).map_err(describe)?;
    Ok(compiled.render())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub version: String,
    pub platform: String,
    pub arch: String,
    pub database: String,
    pub runtime: String,
}

#[tauri::command]
pub fn app_info(store: State<'_, Store>) -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        platform: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        database: store.path().display().to_string(),
        runtime: "tauri-webview".to_string(),
    }
}

#[tauri::command]
pub async fn service_overview() -> Result<ServiceOverview, String> {
    blocking(|| Ok(service_client::overview())).await
}

#[tauri::command]
pub async fn plan_apply_rules(payload: PreviewState) -> Result<ApplyPlan, String> {
    blocking(move || service_client::plan_apply(&payload)).await
}

#[tauri::command]
pub async fn apply_rules(
    payload: PreviewState,
    confirm_token: String,
) -> Result<ApplyResult, String> {
    blocking(move || service_client::apply(&payload, &confirm_token)).await
}

#[tauri::command]
pub async fn clear_rules() -> Result<u64, String> {
    blocking(service_client::clear).await
}

#[tauri::command]
pub async fn query_service_events(
    params: QueryEventsParams,
) -> Result<QueryEventsResult, String> {
    blocking(move || service_client::query_events(&params)).await
}

#[tauri::command]
pub async fn query_service_alerts(
    params: QueryAlertsParams,
) -> Result<QueryAlertsResult, String> {
    blocking(move || service_client::query_alerts(&params)).await
}

#[tauri::command]
pub async fn ack_service_alerts(ids: Vec<String>) -> Result<u64, String> {
    blocking(move || service_client::ack_alerts(&ids)).await
}

#[tauri::command]
pub async fn install_service() -> Result<String, String> {
    blocking(service_client::install_service).await
}

#[tauri::command]
pub async fn uninstall_service() -> Result<String, String> {
    blocking(service_client::uninstall_service).await
}

#[tauri::command]
pub async fn send_notification(title: String, body: String) -> Result<(), String> {
    if title.trim().is_empty() || body.trim().is_empty() {
        return Err("通知标题和内容不能为空".into());
    }
    blocking(move || port_guard_desktop::notifications::send(&title, &body)).await
}
