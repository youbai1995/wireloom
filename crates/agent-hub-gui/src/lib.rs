mod commands;
mod state;

use state::AppState;
use tauri::{Emitter, Manager};

pub fn run() {
    tauri::Builder::default()
        // Registered first on purpose: the plugin's guard runs during
        // `Builder::build()`, before the window is created and before `.setup()`
        // below. A duplicate launch therefore never reaches `restart_proxy()`,
        // so it can't clobber `~/.agent-hub/proxy.port` or leave an orphan proxy.
        // Our callback runs in the *existing* process, which just surfaces its
        // window again; the duplicate exits on its own.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::list_cli_status,
            commands::reclaim_cli_gateway,
            commands::get_claude_desktop_status,
            commands::get_claude_desktop_gateway_status,
            commands::configure_claude_desktop_gateway,
            commands::restore_claude_desktop_gateway,
            commands::claude_desktop_unsupported_reason,
            commands::install_claude_desktop,
            commands::import_claude_desktop,
            commands::launch_claude_desktop,
            commands::get_deepseek_desktop_status,
            commands::get_deepseek_desktop_gateway_status,
            commands::configure_deepseek_desktop_gateway,
            commands::restore_deepseek_desktop_gateway,
            commands::deepseek_desktop_unsupported_reason,
            commands::install_deepseek_desktop,
            commands::launch_deepseek_desktop,
            commands::get_antigravity_desktop_status,
            commands::antigravity_desktop_unsupported_reason,
            commands::install_antigravity_desktop,
            commands::import_antigravity_desktop,
            commands::launch_antigravity_desktop,
            commands::get_cursor_desktop_status,
            commands::cursor_desktop_unsupported_reason,
            commands::install_cursor_desktop,
            commands::import_cursor_desktop,
            commands::launch_cursor_desktop,
            commands::list_common_desktop_apps,
            commands::launch_common_desktop_app,
            commands::install_cli_tool,
            commands::uninstall_cli_tool,
            commands::reinstall_cli_tool,
            commands::get_proxy_status,
            commands::restore_cli_config,
            commands::launch_cli_terminal,
            commands::get_launch_config,
            commands::set_launch_config,
            commands::list_recent_projects,
            commands::set_cli_working_dir,
            commands::remove_recent_project,
            commands::pick_project_folder,
            commands::list_providers,
            commands::list_provider_presets,
            commands::get_active_selection,
            commands::add_provider,
            commands::update_provider,
            commands::delete_provider,
            commands::test_provider_connection,
            commands::fetch_provider_models,
            commands::fetch_provider_models_catalog,
            commands::sync_provider_models,
            commands::sync_all_provider_models,
            commands::discover_providers,
            commands::import_discovered_providers,
            commands::dismiss_discovered_provider,
            commands::clear_dismissed_discovery,
            commands::open_external,
            commands::activate_provider,
            commands::set_cli_tool_model,
            commands::set_provider_enabled,
            commands::get_codex_desktop_status,
            commands::install_codex_desktop,
            commands::uninstall_codex_desktop,
            commands::launch_codex_desktop,
            commands::restart_codex_desktop,
            commands::list_mcp_agents,
            commands::list_mcp_servers,
            commands::add_mcp_server,
            commands::update_mcp_server,
            commands::set_mcp_presence,
            commands::delete_mcp_server,
            commands::list_skill_agents,
            commands::install_skill_from_folder,
            commands::install_skill_from_github,
            commands::list_all_skills,
            commands::set_skill_presence,
            commands::uninstall_skill,
            commands::list_session_agents,
            commands::list_sessions,
            commands::get_session_detail,
            commands::resume_session,
            commands::daily_token_usage,
            commands::request_log_page,
            commands::request_log_stats,
            commands::clear_request_log,
            commands::app_version,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                // If the proxy had to bind a new ephemeral port, refresh any CLI or
                // Desktop config already managed by Agent Hub so it points at the new
                // port; untouched or externally modified profiles are left alone.
                match state.restart_proxy().await {
                    Ok(port) => {
                        commands::sync_active_cli_proxy_port(port);
                        // Run hybrid auto-discovery in the background without holding
                        // `provider_sync` across slow port probes, so manual UI actions
                        // and model syncs never stall on startup discovery.
                        if let Ok(report) =
                            agent_hub_core::proxy::discover_providers(Some(port), true).await
                        {
                            if !report.auto_imported.is_empty() || !report.candidates.is_empty() {
                                let _ = handle.emit("providers-discovered", &report);
                            }
                        }
                    }
                    Err(err) => eprintln!("failed to start local proxy: {err}"),
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
