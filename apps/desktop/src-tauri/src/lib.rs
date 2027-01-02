pub use print_bridge_runtime::{
    agent_guard, document, download, html, logs, office, printing, queue, remote_client,
    remote_store, remote_worker, server, state, task_history, test_print,
};
mod autostart;
pub mod cli;
pub mod cli_integration;
pub mod commands;
mod main_window;
mod product_cli;
mod update_check;
pub use print_bridge_core::{config, ip_whitelist, protocol, remote_protocol};
pub mod tray;

use config::AgentConfig;
use print_bridge_cli::{CommandExecutor, CommandService};
use print_bridge_runtime::{RuntimeBuilder, RuntimeCommandExecutor, RuntimePaths};
use state::AgentState;
#[cfg(test)]
use std::io;
use std::sync::Arc;
use tauri::Manager;

/// 只由开机自启项传入，手动启动时即使启用了自启也应显示主窗口。
pub const AUTOSTART_ARG: &str = "--autostart";

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeMode {
    Gui,
    Headless,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimePlatform {
    Windows,
    Macos,
    Linux,
    Other,
}

#[cfg(target_os = "macos")]
const fn should_show_main_window_on_reopen(has_visible_windows: bool) -> bool {
    !has_visible_windows
}

/// 原生 WebView fallback 已因无法统一证明其资源隔离而禁用。
#[cfg(test)]
const fn uses_gui_webview_fallback(mode: RuntimeMode, platform: RuntimePlatform) -> bool {
    let _ = (mode, platform);
    false
}

#[cfg(test)]
fn existing_agent_startup_error(status: agent_guard::AgentPortStatus) -> Option<io::Error> {
    match status {
        agent_guard::AgentPortStatus::Available => None,
        agent_guard::AgentPortStatus::PrintBridge(agent) => Some(io::Error::new(
            io::ErrorKind::AlreadyExists,
            agent_guard::already_running_message(&agent),
        )),
        agent_guard::AgentPortStatus::OccupiedByOther { addr } => Some(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("local service port is already occupied at {addr}"),
        )),
    }
}

/// 启动 Tauri 应用、本地服务和后台打印 worker。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .manage(main_window::Controller::default())
        .manage(update_check::Updates::default())
        .plugin(tauri_plugin_log::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .arg(AUTOSTART_ARG)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let app_config_dir = app.path().app_config_dir()?;
            std::fs::create_dir_all(&app_config_dir)?;
            let config_path = app_config_dir.join("config.json");
            let config = AgentConfig::load(&config_path)?;
            if config.app.autostart {
                if let Err(error) = autostart::migrate() {
                    tauri_plugin_log::log::warn!("failed to migrate autostart: {error}");
                }
            }
            tray::setup_tray(app, config.app.language)?;
            #[cfg(target_os = "macos")]
            app.set_dock_visibility(false);
            let printing = print_backend()?;
            let paths = RuntimePaths::new(
                config_path,
                app_config_dir.clone(),
                app_config_dir.join("run"),
            );
            let runtime = RuntimeBuilder::new(paths)
                .print_backend(printing)
                .build()
                .map_err(std::io::Error::other)?;
            let handle =
                tauri::async_runtime::block_on(runtime.start()).map_err(std::io::Error::other)?;
            let state: AgentState = handle.state();
            let executor: Arc<dyn CommandExecutor> = Arc::new(RuntimeCommandExecutor::new(
                state.clone(),
                handle.listen_addr(),
            ));
            app.manage(Arc::new(CommandService::new(
                Some(executor.clone()),
                executor,
            )));
            app.manage(state);
            app.manage(handle);
            let autostart = std::env::args_os()
                .nth(1)
                .is_some_and(|arg| arg == AUTOSTART_ARG);
            main_window::started(app.handle(), autostart);
            tauri::async_runtime::spawn(update_check::run(
                app.handle().clone(),
                app_config_dir.join("update-reminder.json"),
            ));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            main_window::main_ready,
            main_window::resolve_main_close,
            update_check::check_for_update,
            update_check::install_update,
            commands::get_config,
            commands::get_local_networks,
            commands::generate_device_id,
            commands::save_config,
            commands::export_config_file,
            commands::preview_config_import,
            commands::import_config_file,
            commands::heartbeat_status,
            commands::test_heartbeat,
            commands::retry_heartbeat,
            commands::test_remote_connection,
            commands::get_logs,
            commands::get_task_history,
            commands::get_task_history_events,
            commands::clear_task_history,
            commands::run_doctor,
            commands::export_diagnostic_report,
            commands::printer_status,
            commands::tracking_events,
            commands::list_printers,
            commands::list_papers,
            commands::is_debug_build,
            commands::get_cli_integration_status,
            commands::install_cli_integration,
            commands::uninstall_cli_integration,
            commands::inspect_profiles,
            commands::print_profile_test,
            commands::print_test
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|_app, _event| {
        main_window::handle_event(_app, &_event);
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } = _event
        {
            if should_show_main_window_on_reopen(has_visible_windows) {
                main_window::open(_app, None);
            }
        }
    });
}

/// 从当前进程参数运行 CLI，供独立二进制入口调用。
pub fn run_cli_from_env() -> i32 {
    cli::run_cli_from_env()
}

/// Windows 仅由桌面 Agent 启动自身的独立打印模式。
fn print_backend() -> tauri::Result<Box<dyn printing::PrintBackend + Send + Sync>> {
    #[cfg(windows)]
    {
        Ok(printing::windows_backend(std::env::current_exe()?))
    }
    #[cfg(not(windows))]
    {
        Ok(printing::default_backend())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_guard::{AgentPortStatus, RunningAgent};

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reopen_without_visible_windows_shows_main_window() {
        assert!(should_show_main_window_on_reopen(false));
        assert!(!should_show_main_window_on_reopen(true));
    }

    #[test]
    fn gui_runtime_never_uses_webview_fallback() {
        for platform in [
            RuntimePlatform::Windows,
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Other,
        ] {
            assert!(!uses_gui_webview_fallback(RuntimeMode::Gui, platform));
        }
    }

    #[test]
    fn headless_runtime_never_uses_webview_fallback() {
        for platform in [
            RuntimePlatform::Windows,
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Other,
        ] {
            assert!(!uses_gui_webview_fallback(RuntimeMode::Headless, platform));
        }
    }

    #[test]
    fn existing_agent_startup_error_allows_available_port() {
        assert!(existing_agent_startup_error(AgentPortStatus::Available).is_none());
    }

    #[test]
    fn existing_agent_startup_error_blocks_print_bridge_agent() {
        let error = existing_agent_startup_error(AgentPortStatus::PrintBridge(RunningAgent {
            addr: "127.0.0.1:17890".parse().unwrap(),
        }))
        .unwrap();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            error.to_string(),
            "PrintBridge Agent is already running at 127.0.0.1:17890"
        );
    }

    #[test]
    fn existing_agent_startup_error_blocks_other_occupied_port() {
        let error = existing_agent_startup_error(AgentPortStatus::OccupiedByOther {
            addr: "127.0.0.1:17890".parse().unwrap(),
        })
        .unwrap();

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(
            error.to_string(),
            "local service port is already occupied at 127.0.0.1:17890"
        );
    }
}
