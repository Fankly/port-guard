#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
use port_guard_desktop::store;

use tauri::Manager;

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let directory = app
                .path()
                .app_data_dir()
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            std::fs::create_dir_all(&directory)?;
            let store = store::Store::open(directory.join("port-guard.sqlite3"))
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            app.manage(store);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::load_state,
            commands::save_state,
            commands::reset_state,
            commands::preview_policy,
            commands::app_info,
            commands::read_system_rules,
            commands::read_access_logs,
            commands::service_overview,
            commands::plan_apply_rules,
            commands::apply_rules,
            commands::clear_rules,
            commands::query_service_events,
            commands::query_service_alerts,
            commands::ack_service_alerts,
            commands::install_service,
            commands::uninstall_service,
            commands::send_notification,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Port Guard");
}
