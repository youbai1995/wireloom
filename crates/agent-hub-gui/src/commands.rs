use agent_hub_core::cli_manager::{self, InstallProgress, InstalledInfo};
use agent_hub_core::config_inject::{
    detect_antigravity_override, detect_claude_cloud_conflict, inject_antigravity_config,
    inject_claude_settings, inject_codex_config, remove_antigravity_config,
    remove_claude_settings, remove_codex_config, ProviderConfig as InjectProviderConfig,
    AGY_PROXY_PREFIX,
};
use agent_hub_core::desktop_apps::{self, DesktopAppInfo};
use agent_hub_core::launch_config::{self, LaunchConfig};
use agent_hub_core::mcp::{self, McpAgentInfo, McpServer, McpServerInput};
use agent_hub_core::proxy::{self, ActiveSelection, ProviderPreset, ProviderProfile};
use agent_hub_core::request_log::{self, RequestLogPage, RequestLogStats};
use agent_hub_core::session::{
    self, DailyUsage, SessionAgentInfo, SessionDetail, SessionSummary,
};
use agent_hub_core::skill::{
    self, InstalledSkill, SkillAgentInfo, SkillTargets, UnifiedSkill,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::state::AppState;

#[derive(Serialize)]
pub struct CliStatus {
    pub id: &'static str,
    pub display_name: &'static str,
    pub installed: Option<InstalledInfo>,
    pub supports_gateway: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway_drift: Option<String>,
}

async fn run_blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("后台任务执行失败: {e}"))?
}

#[tauri::command]
pub async fn get_claude_desktop_gateway_status(
    state: State<'_, AppState>,
) -> Result<desktop_apps::claude_desktop_config::DesktopGatewayStatus, String> {
    desktop_apps::claude_desktop_config::status(state.proxy_port().await).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn configure_claude_desktop_gateway(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<(), String> {
    let port = match state.proxy_port().await {
        Some(port) => port,
        None => state.restart_proxy().await.map_err(|e| e.to_string())?,
    };
    let provider =
        proxy::preview_desktop_provider(Some(&provider_id)).map_err(|e| e.to_string())?;
    desktop_apps::claude_desktop_config::sync(&provider, port).map_err(|e| e.to_string())?;
    proxy::set_desktop_provider(&provider_id, true).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn restore_claude_desktop_gateway() -> Result<(), String> {
    desktop_apps::claude_desktop_config::restore().map_err(|e| e.to_string())?;
    proxy::disable_desktop().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_claude_desktop_status(force: Option<bool>) -> Option<DesktopAppInfo> {
    let force = force.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if force {
            desktop_apps::detect_claude_desktop_fresh()
        } else {
            desktop_apps::detect_claude_desktop()
        }
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub fn claude_desktop_unsupported_reason() -> Option<&'static str> {
    desktop_apps::claude_desktop_unsupported_reason()
}

#[tauri::command]
pub async fn install_claude_desktop(
    app: AppHandle,
    mirror_url: Option<String>,
) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::install_claude_desktop(tx, mirror_url)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_claude_desktop(app: AppHandle) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::import_claude_desktop(tx)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_claude_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::launch_claude_desktop().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn get_deepseek_desktop_status(force: Option<bool>) -> Option<DesktopAppInfo> {
    let force = force.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if force {
            desktop_apps::detect_deepseek_desktop_fresh()
        } else {
            desktop_apps::detect_deepseek_desktop()
        }
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn get_deepseek_desktop_gateway_status(
    state: State<'_, AppState>,
) -> Result<desktop_apps::deepseek_config::DeepSeekGatewayStatus, String> {
    desktop_apps::deepseek_config::status(state.proxy_port().await).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn configure_deepseek_desktop_gateway(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<(), String> {
    let port = match state.proxy_port().await {
        Some(port) => port,
        None => state.restart_proxy().await.map_err(|e| e.to_string())?,
    };
    let provider =
        proxy::preview_deepseek_provider(Some(&provider_id)).map_err(|e| e.to_string())?;
    desktop_apps::deepseek_config::sync(&provider, port).map_err(|e| e.to_string())?;
    proxy::set_deepseek_provider(&provider_id, true).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn restore_deepseek_desktop_gateway() -> Result<(), String> {
    desktop_apps::deepseek_config::restore().map_err(|e| e.to_string())?;
    proxy::disable_deepseek().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn deepseek_desktop_unsupported_reason() -> Option<&'static str> {
    desktop_apps::deepseek_unsupported_reason()
}

#[tauri::command]
pub async fn install_deepseek_desktop(app: AppHandle) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::install_deepseek_desktop(tx)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_deepseek_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::launch_deepseek_desktop().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn get_antigravity_desktop_status(force: Option<bool>) -> Option<DesktopAppInfo> {
    let force = force.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if force {
            desktop_apps::detect_antigravity_desktop_fresh()
        } else {
            desktop_apps::detect_antigravity_desktop()
        }
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub fn antigravity_desktop_unsupported_reason() -> Option<&'static str> {
    desktop_apps::antigravity_desktop_unsupported_reason()
}

#[tauri::command]
pub async fn install_antigravity_desktop(
    app: AppHandle,
    mirror_url: Option<String>,
) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::install_antigravity_desktop(tx, mirror_url)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_antigravity_desktop(app: AppHandle) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::import_antigravity_desktop(tx)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_antigravity_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::launch_antigravity_desktop().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn get_cursor_desktop_status(force: Option<bool>) -> Option<DesktopAppInfo> {
    let force = force.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if force {
            desktop_apps::detect_cursor_desktop_fresh()
        } else {
            desktop_apps::detect_cursor_desktop()
        }
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub fn cursor_desktop_unsupported_reason() -> Option<&'static str> {
    desktop_apps::cursor_desktop_unsupported_reason()
}

#[tauri::command]
pub async fn install_cursor_desktop(
    app: AppHandle,
    mirror_url: Option<String>,
) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::install_cursor_desktop(tx, mirror_url)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_cursor_desktop(app: AppHandle) -> Result<String, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::import_cursor_desktop(tx)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_cursor_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::launch_cursor_desktop().map_err(|e| e.to_string())).await
}

fn detect_gateway_drift(tool: &dyn cli_manager::CliTool, proxy_port: Option<u16>) -> Option<String> {
    if !tool.supports_gateway() {
        return None;
    }
    let port = proxy_port?;
    if !matches!(proxy::active_provider_for(tool.id()), Ok(Some(_))) {
        return None;
    }
    let paths = tool.config_paths();
    let expected_base = proxy::proxy_base_url(port);
    match tool.id() {
        "claude-code" => {
            if let Some(cloud_conflict) = detect_claude_cloud_conflict(&paths.config_file) {
                return Some(cloud_conflict);
            }
            let actual = agent_hub_core::config_inject::read_claude_base_url(&paths.config_file);
            if actual.as_deref() == Some(expected_base.as_str()) {
                None
            } else {
                Some(
                    actual
                        .map(|u| format!("当前配置指向 {u}"))
                        .unwrap_or_else(|| "当前配置未指向 WireLoom 代理".to_string()),
                )
            }
        }
        "codex" => {
            let expected_codex = format!("{expected_base}/v1");
            let (provider, base_url) =
                agent_hub_core::config_inject::read_codex_gateway_status(&paths.config_file);
            if provider.as_deref() == Some("agent-hub")
                && base_url.as_deref() == Some(expected_codex.as_str())
            {
                None
            } else {
                let desc = match (provider, base_url) {
                    (Some(p), Some(u)) => format!("当前指向 {p} ({u})"),
                    (Some(p), None) => format!("当前指向 {p}"),
                    _ => "当前配置未指向 WireLoom 代理".to_string(),
                };
                Some(desc)
            }
        }
        "antigravity" => {
            let expected_agy = format!("{expected_base}{AGY_PROXY_PREFIX}");
            if let Some(override_conflict) = detect_antigravity_override(&expected_agy) {
                return Some(override_conflict);
            }
            let (enabled, url) =
                agent_hub_core::config_inject::read_antigravity_gateway_status(&paths.config_file);
            if enabled && url.as_deref() == Some(expected_agy.as_str()) {
                None
            } else {
                let desc = match (enabled, url) {
                    (true, Some(u)) => format!("当前配置指向 {u}"),
                    (false, _) => "当前配置未启用网关".to_string(),
                    _ => "当前配置未指向 WireLoom 代理".to_string(),
                };
                Some(desc)
            }
        }
        _ => None,
    }
}

#[tauri::command]
pub async fn list_cli_status(state: State<'_, AppState>) -> Result<Vec<CliStatus>, String> {
    let proxy_port = state.proxy_port().await;
    Ok(tokio::task::spawn_blocking(move || {
        cli_manager::registry()
            .into_iter()
            .map(|tool| {
                let gateway_drift = detect_gateway_drift(tool.as_ref(), proxy_port);
                CliStatus {
                    id: tool.id(),
                    display_name: tool.display_name(),
                    installed: tool.detect(),
                    supports_gateway: tool.supports_gateway(),
                    gateway_drift,
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default())
}

#[tauri::command]
pub async fn reclaim_cli_gateway(
    state: State<'_, AppState>,
    tool_id: String,
) -> Result<(), String> {
    let provider = proxy::active_provider_for(&tool_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "该工具尚未选择并启用代理供应商".to_string())?;
    let port = match state.proxy_port().await {
        Some(port) => port,
        None => state.restart_proxy().await.map_err(|e| e.to_string())?,
    };
    inject_provider_config(&tool_id, &provider, port)
}

#[tauri::command]
pub async fn list_common_desktop_apps() -> Vec<desktop_apps::CommonDesktopAppStatus> {
    tokio::task::spawn_blocking(desktop_apps::list_common_desktop_apps)
        .await
        .unwrap_or_default()
}

#[tauri::command]
pub async fn launch_common_desktop_app(id: String) -> Result<(), String> {
    run_blocking(move || desktop_apps::launch_common_desktop_app(&id).map_err(|e| e.to_string()))
        .await
}

/// Installs the named tool (`"claude-code"` | `"codex"`) into agent-hub's
/// private directory, streaming progress lines back to the UI as
/// `install-progress` events so a multi-minute download doesn't look
/// frozen.
#[tauri::command]
pub async fn install_cli_tool(app: AppHandle, tool_id: String) -> Result<InstalledInfo, String> {
    let tool = cli_manager::registry()
        .into_iter()
        .find(|t| t.id() == tool_id)
        .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

    let tx = spawn_progress_forwarder(app);
    tool.install(tx).await.map_err(|e| e.to_string())
}

/// Deletes a self-managed install (e.g. Codex's cached binary under
/// agent-hub's own directory). Refuses for externally-managed installs
/// (e.g. Claude Code, or a Codex found on PATH) — see `CliTool::uninstall`.
#[tauri::command]
pub async fn uninstall_cli_tool(tool_id: String) -> Result<(), String> {
    let tool = cli_manager::registry()
        .into_iter()
        .find(|t| t.id() == tool_id)
        .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

    tool.uninstall().await.map_err(|e| e.to_string())
}

/// Re-downloads and atomically replaces the tool installation in WireLoom's
/// managed directory. The previous installation is kept intact until the new
/// download, SHA-512 integrity check, and extraction succeed, so a network
/// failure never leaves the user without a working CLI.
#[tauri::command]
pub async fn reinstall_cli_tool(app: AppHandle, tool_id: String) -> Result<InstalledInfo, String> {
    let tool = cli_manager::registry()
        .into_iter()
        .find(|t| t.id() == tool_id)
        .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

    let tx = spawn_progress_forwarder(app);
    tool.reinstall(tx).await.map_err(|e| e.to_string())
}

fn spawn_progress_forwarder(app: AppHandle) -> tokio::sync::mpsc::UnboundedSender<InstallProgress> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<InstallProgress>();
    tokio::spawn(async move {
        while let Some(progress) = rx.recv().await {
            let _ = app.emit("install-progress", &progress);
        }
    });
    tx
}

#[tauri::command]
pub fn list_providers() -> Result<Vec<ProviderProfile>, String> {
    proxy::list_providers().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_provider_presets() -> Vec<ProviderPreset> {
    proxy::presets()
}

#[tauri::command]
pub fn get_active_selection() -> Result<ActiveSelection, String> {
    proxy::active_selection().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_provider(input: proxy::ProviderInput) -> Result<ProviderProfile, String> {
    proxy::add_provider(input).map_err(|e| e.to_string())
}

async fn resync_injected_configs_for_provider(
    state: &State<'_, AppState>,
    provider_id: &str,
) -> Result<(), String> {
    if let Some(port) = state.proxy_port().await {
        for tool_id in ["claude-code", "codex", "antigravity"] {
            if let Ok(Some(effective)) = proxy::active_provider_for(tool_id) {
                if effective.id == provider_id {
                    inject_provider_config(tool_id, &effective, port)?;
                }
            }
        }
        if let Ok(Some(active)) = proxy::desktop_provider() {
            if active.id == provider_id
                && desktop_apps::claude_desktop_config::status(Some(port))
                    .is_ok_and(|s| s.configured || s.url.is_some())
            {
                desktop_apps::claude_desktop_config::sync(&active, port)
                    .map_err(|e| format!("failed to update Claude Desktop config: {e}"))?;
            }
        }
        if let Ok(Some(active)) = proxy::deepseek_provider() {
            if active.id == provider_id {
                desktop_apps::deepseek_config::sync(&active, port)
                    .map_err(|e| format!("failed to update DeepSeek Harness config: {e}"))?;
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn update_provider(
    state: State<'_, AppState>,
    id: String,
    input: proxy::ProviderInput,
) -> Result<ProviderProfile, String> {
    let updated = proxy::update_provider(&id, input).map_err(|e| e.to_string())?;

    // Editing the provider a tool is *currently* using must not silently do
    // nothing. The proxy re-reads providers on every request, so it picks the
    // change up on its own — but the tool's config file was written at
    // activation time and would keep serving the old model/tiers. No proxy
    // restart is needed to fix that; only the injected file is stale.
    resync_injected_configs_for_provider(&state, &id).await?;

    Ok(updated)
}

#[tauri::command]
pub fn delete_provider(id: String, force: Option<bool>) -> Result<(), String> {
    if force.unwrap_or(false) {
        if let Ok(active) = proxy::active_selection() {
            if active.enabled.claude_code && active.claude_code.as_deref() == Some(id.as_str()) {
                let _ = restore_cli_config("claude-code".to_string());
                let _ = proxy::clear_active("claude-code");
            }
            if active.enabled.codex && active.codex.as_deref() == Some(id.as_str()) {
                let _ = restore_cli_config("codex".to_string());
                let _ = proxy::clear_active("codex");
            }
            if active.enabled.antigravity && active.antigravity.as_deref() == Some(id.as_str()) {
                let _ = restore_cli_config("antigravity".to_string());
                let _ = proxy::clear_active("antigravity");
            }
            if active.claude_desktop.enabled
                && active.claude_desktop.provider_id.as_deref() == Some(id.as_str())
            {
                let _ = desktop_apps::claude_desktop_config::restore();
                let _ = proxy::disable_desktop();
            }
            if active.deepseek_desktop.enabled
                && active.deepseek_desktop.provider_id.as_deref() == Some(id.as_str())
            {
                let _ = desktop_apps::deepseek_config::restore();
                let _ = proxy::disable_deepseek();
            }
        }
    }
    proxy::delete_provider(&id).map_err(|e| e.to_string())
}

/// Pings a provider endpoint (`GET {base_url}/models`) and returns the
/// round-trip latency in ms, so the user can sanity-check a `base_url`/key
/// before switching a tool onto it.
#[tauri::command]
pub async fn test_provider_connection(
    base_url: String,
    api_key: String,
    protocol: Option<String>,
    proxy_url: Option<String>,
) -> Result<u128, String> {
    let kind = proxy::ProviderProtocol::parse(protocol.as_deref().unwrap_or(""));
    proxy::test_connection_with_options(&base_url, &api_key, kind, proxy_url.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// The model ids the provider advertises, so the user can tick which ones
/// Claude Desktop should offer. Same endpoint as the connection test, but the
/// body is parsed and returned.
#[tauri::command]
pub async fn fetch_provider_models(
    base_url: String,
    api_key: String,
    protocol: Option<String>,
    proxy_url: Option<String>,
) -> Result<Vec<String>, String> {
    let kind = proxy::ProviderProtocol::parse(protocol.as_deref().unwrap_or(""));
    proxy::fetch_models_with_options(&base_url, &api_key, kind, proxy_url.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Same upstream `/models` request as `fetch_provider_models`, returning each
/// model together with any vendor, capability, and billing metadata advertised
/// by the provider.
#[tauri::command]
pub async fn fetch_provider_models_catalog(
    base_url: String,
    api_key: String,
    protocol: Option<String>,
    proxy_url: Option<String>,
) -> Result<Vec<proxy::FetchedModel>, String> {
    let kind = proxy::ProviderProtocol::parse(protocol.as_deref().unwrap_or(""));
    proxy::fetch_models_catalog_with_options(&base_url, &api_key, kind, proxy_url.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Fetches the live `/models` catalog for one saved provider, merges new models
/// and metadata into `providers.json`, and re-syncs any active tool configs
/// pointed at that provider.
#[tauri::command]
pub async fn sync_provider_models(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<proxy::SyncProviderModelsResult, String> {
    let provider = proxy::list_providers()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| format!("未找到供应商: {provider_id}"))?;

    let protocol = provider.protocol_kind();
    let proxy_opt = (!provider.proxy_url.trim().is_empty()).then_some(provider.proxy_url.as_str());
    let fetched = proxy::fetch_models_catalog_with_options(
        &provider.base_url,
        &provider.api_key,
        protocol,
        proxy_opt,
    )
    .await
    .map_err(|e| e.to_string())?;

    let _guard = state.lock_provider_sync().await;
    let result = proxy::apply_synced_catalogs(vec![(provider_id.clone(), fetched)])
        .map_err(|e| e.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| format!("未找到供应商: {provider_id}"))?;

    if result.changed {
        let _ = resync_injected_configs_for_provider(&state, &result.provider_id).await;
    }
    Ok(result)
}

/// Concurrently refreshes `/models` for all saved providers in the background,
/// silently skipping unreachable ones, and writes any changes atomically.
#[tauri::command]
pub async fn sync_all_provider_models(
    state: State<'_, AppState>,
) -> Result<Vec<proxy::SyncProviderModelsResult>, String> {
    let providers = proxy::list_providers().map_err(|e| e.to_string())?;
    if providers.is_empty() {
        return Ok(Vec::new());
    }

    let mut set = tokio::task::JoinSet::new();
    for provider in providers {
        if provider.base_url.trim().is_empty() {
            continue;
        }
        set.spawn(async move {
            let protocol = provider.protocol_kind();
            let proxy_opt =
                (!provider.proxy_url.trim().is_empty()).then_some(provider.proxy_url.as_str());
            let fetched = proxy::fetch_models_catalog_with_options(
                &provider.base_url,
                &provider.api_key,
                protocol,
                proxy_opt,
            )
            .await;
            (provider.id, fetched)
        });
    }

    let mut updates = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((id, Ok(fetched))) = joined {
            updates.push((id, fetched));
        }
    }

    if updates.is_empty() {
        return Ok(Vec::new());
    }

    let _guard = state.lock_provider_sync().await;
    let results = proxy::apply_synced_catalogs(updates).map_err(|e| e.to_string())?;
    for res in &results {
        if res.changed {
            let _ = resync_injected_configs_for_provider(&state, &res.provider_id).await;
        }
    }
    Ok(results)
}

/// Runs the three-layer provider discovery pipeline (local TCP LISTEN port
/// probing + existing CLI/GUI tool configs & env vars + `providers.d/*.json`).
/// In hybrid mode (`auto_import = true`), auth-free live local proxies and
/// valid `providers.d` declarations are automatically imported into
/// `providers.json`, while remaining sources are returned for one-click import.
#[tauri::command]
pub async fn discover_providers(
    state: State<'_, AppState>,
    auto_import: Option<bool>,
    include_dismissed: Option<bool>,
    include_configured: Option<bool>,
) -> Result<proxy::DiscoveryReport, String> {
    let self_port = state.proxy_port().await;
    proxy::discover_providers_with_options(proxy::DiscoveryOptions {
        self_proxy_port: self_port,
        auto_import: auto_import.unwrap_or(true),
        include_dismissed: include_dismissed.unwrap_or(false),
        include_configured: include_configured.unwrap_or(false),
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())
}

/// Imports user-selected discovered providers into `providers.json` and
/// performs a best-effort `/models` fetch for any entry that didn't already
/// include a model list (e.g. configs imported from Claude Code / Codex /
/// CC Switch, or local proxies where the user just supplied an API key).
/// When `overwrite_existing` is true, matching providers are upgraded in place
/// and any active tool configs pointed at them are re-synced immediately.
#[tauri::command]
pub async fn import_discovered_providers(
    state: State<'_, AppState>,
    mut inputs: Vec<proxy::ProviderInput>,
    overwrite_existing: Option<bool>,
) -> Result<Vec<ProviderProfile>, String> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }

    // Best-effort live model catalog enrichment for entries without models.
    let mut set = tokio::task::JoinSet::new();
    for (idx, input) in inputs.iter().enumerate() {
        if !input.models.is_empty() || input.base_url.trim().is_empty() {
            continue;
        }
        let base_url = input.base_url.clone();
        let api_key = input.api_key.clone();
        let protocol = proxy::ProviderProtocol::parse(&input.protocol);
        let proxy_url = (!input.proxy_url.trim().is_empty()).then(|| input.proxy_url.clone());
        set.spawn(async move {
            let fetched = tokio::time::timeout(
                std::time::Duration::from_secs(4),
                proxy::fetch_models_catalog_with_options(
                    &base_url,
                    &api_key,
                    protocol,
                    proxy_url.as_deref(),
                ),
            )
            .await;
            (idx, fetched)
        });
    }

    while let Some(joined) = set.join_next().await {
        if let Ok((idx, Ok(Ok(catalog)))) = joined {
            if let Some(input) = inputs.get_mut(idx) {
                for item in catalog {
                    if !item.meta.is_empty() {
                        input.model_meta.insert(item.id.clone(), item.meta);
                    }
                    input.models.push(item.id);
                }
                if input.model.trim().is_empty() {
                    input.model = input.models.first().cloned().unwrap_or_default();
                }
            }
        }
    }

    let overwrite = overwrite_existing.unwrap_or(false);
    let profiles = {
        let _guard = state.lock_provider_sync().await;
        if overwrite {
            proxy::upsert_discovered_providers(inputs).map_err(|e| e.to_string())?
        } else {
            proxy::import_discovered_providers(inputs).map_err(|e| e.to_string())?
        }
    };
    if overwrite {
        for p in &profiles {
            let _ = resync_injected_configs_for_provider(&state, &p.id).await;
        }
    }
    Ok(profiles)
}

#[tauri::command]
pub fn dismiss_discovered_provider(fingerprint: String) -> Result<(), String> {
    proxy::dismiss_discovered_source(&fingerprint).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_dismissed_discovery() -> Result<usize, String> {
    proxy::clear_dismissed_discovery().map_err(|e| e.to_string())
}

fn allowed_external_url(url: &str) -> bool {
    if url.contains(|c: char| c.is_control() || c == '"' || c == '\'') {
        return false;
    }
    tauri::Url::parse(url)
        .map(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some())
        .unwrap_or(false)
}

/// Opens an `http`/`https` URL in the default browser without passing it to a shell.
#[tauri::command]
pub fn open_external(url: String) -> Result<(), String> {
    if !allowed_external_url(&url) {
        return Err(format!("拒绝打开非法链接: {url}"));
    }
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(operation.as_ptr()),
                PCWSTR(target.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            return Err(format!(
                "无法打开浏览器（ShellExecuteW 错误码：{}）",
                result.0 as isize
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod external_url_tests {
    use super::allowed_external_url;

    #[test]
    fn allows_url_query_characters_without_shell_interpretation() {
        assert!(allowed_external_url(
            "https://example.com/keys?a=1&b=%20#frag"
        ));
        assert!(allowed_external_url("http://example.com/中文"));
    }

    #[test]
    fn rejects_non_web_urls_and_controls() {
        assert!(!allowed_external_url("file:///C:/Windows/system.ini"));
        assert!(!allowed_external_url("javascript:alert(1)"));
        assert!(!allowed_external_url("https://example.com/\nname"));
        assert!(!allowed_external_url("https://example.com/\"name"));
        assert!(!allowed_external_url(""));
    }
}

/// Shared by `activate_provider` and `set_provider_enabled(true)`: records
/// the choice, restarts the local proxy (so it picks the new active
/// provider up on its next request), then rewrites that tool's own config
/// file to point at the proxy.
/// Writes one tool's config file so it points at the local proxy on `port`,
/// using `provider`'s model (and, for Claude Code, its tier overrides).
fn inject_provider_config(
    tool_id: &str,
    provider: &ProviderProfile,
    port: u16,
) -> Result<(), String> {
    let tool = cli_manager::registry()
        .into_iter()
        .find(|t| t.id() == tool_id)
        .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

    let same_tier = Some(provider.model.clone());
    let inject_cfg = InjectProviderConfig {
        base_url: proxy::proxy_base_url(port),
        model: provider.model.clone(),
        haiku_model: provider.haiku_model.clone().or_else(|| same_tier.clone()),
        sonnet_model: provider.sonnet_model.clone().or_else(|| same_tier.clone()),
        opus_model: provider.opus_model.clone().or(same_tier),
        models: provider.models.clone(),
        provider_name: Some(provider.name.clone()),
    };
    let paths = tool.config_paths();
    let result = match tool.id() {
        "claude-code" => inject_claude_settings(&paths.config_file, &inject_cfg),
        "codex" => inject_codex_config(&paths.config_file, &inject_cfg),
        "antigravity" => inject_antigravity_config(&paths.config_file, &inject_cfg),
        other => Err(anyhow::anyhow!("tool does not support gateway: {other}")),
    };
    result.map_err(|e| format!("failed to update {} config: {e}", tool.display_name()))
}

async fn apply_provider(state: &AppState, tool_id: &str, provider_id: &str) -> Result<u16, String> {
    let provider = proxy::set_active(tool_id, provider_id).map_err(|e| e.to_string())?;

    // The proxy reads providers on every request; keep its port stable for Desktop.
    let port = match state.proxy_port().await {
        Some(port) => port,
        None => state.restart_proxy().await.map_err(|e| e.to_string())?,
    };
    inject_provider_config(tool_id, &provider, port)?;

    Ok(port)
}

/// Ensures active CLI tools whose config files are currently managed by
/// agent-hub point at `port` (e.g. when the previous session's port was
/// occupied at startup and the proxy fell back to a new ephemeral port).
/// Never touches a config file that isn't already pointing at agent-hub, nor
/// rewrites a file whose port already matches.
pub fn sync_active_cli_proxy_port(port: u16) {
    let expected_url = proxy::proxy_base_url(port);
    if let Ok(Some(provider)) = proxy::active_provider_for("claude-code") {
        if let Some(tool) = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == "claude-code")
        {
            let path = tool.config_paths().config_file;
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let env = val.get("env").and_then(|e| e.as_object());
                    let is_ours = env
                        .and_then(|e| e.get("ANTHROPIC_AUTH_TOKEN"))
                        .and_then(|v| v.as_str())
                        == Some("agent-hub-managed");
                    let url_matches = env
                        .and_then(|e| e.get("ANTHROPIC_BASE_URL"))
                        .and_then(|v| v.as_str())
                        .map(|u| u.trim_end_matches('/') == expected_url)
                        .unwrap_or(false);
                    let needs_picker = val.get("modelPicker").is_none();
                    let has_stale_anthropic_model =
                        env.and_then(|e| e.get("ANTHROPIC_MODEL")).is_some();
                    if is_ours && (!url_matches || needs_picker || has_stale_anthropic_model) {
                        let _ = inject_provider_config("claude-code", &provider, port);
                    }
                }
            }
        }
    }
    if let Ok(Some(provider)) = proxy::active_provider_for("codex") {
        if let Some(tool) = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == "codex")
        {
            let path = tool.config_paths().config_file;
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let expected_codex_url = format!("{expected_url}/v1");
                let has_legacy_chat = raw.contains("wire_api = \"chat\"");
                let missing_catalog = !raw.contains("model_catalog_json");
                let missing_ws_flag = !raw.contains("supports_websockets = false");
                let auth_mismatch = raw.contains("requires_openai_auth = true");
                if raw.contains("model_provider = \"agent-hub\"")
                    && (!raw.contains(&expected_codex_url)
                        || has_legacy_chat
                        || missing_catalog
                        || missing_ws_flag
                        || auth_mismatch)
                {
                    let _ = inject_provider_config("codex", &provider, port);
                } else if has_legacy_chat && raw.contains("[model_providers.agent-hub]") {
                    let _ = remove_codex_config(&path);
                }
            }
        }
    }
    if let Ok(Some(provider)) = proxy::active_provider_for("antigravity") {
        if let Some(tool) = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == "antigravity")
        {
            let path = tool.config_paths().config_file;
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let is_ours = val
                        .pointer("/gateway/apiKey")
                        .and_then(|v| v.as_str())
                        == Some("agent-hub-managed");
                    let expected_agy_url = format!("{expected_url}{AGY_PROXY_PREFIX}");
                    let url_matches = val
                        .pointer("/gateway/url")
                        .and_then(|v| v.as_str())
                        .map(|u| u.trim_end_matches('/') == expected_agy_url)
                        .unwrap_or(false);
                    let missing_list_source = val.pointer("/models/listSource").is_none();
                    if is_ours && (!url_matches || missing_list_source) {
                        let _ = inject_provider_config("antigravity", &provider, port);
                    }
                }
            }
        }
    }
    if let Ok(Some(provider)) = proxy::desktop_provider() {
        if let Ok(status) = desktop_apps::claude_desktop_config::status(Some(port)) {
            if !status.configured && status.url.is_some() {
                let _ = desktop_apps::claude_desktop_config::sync(&provider, port);
            }
        }
    }
    if let Ok(Some(provider)) = proxy::deepseek_provider() {
        if let Ok(status) = desktop_apps::deepseek_config::status(Some(port)) {
            if !status.configured && status.url.is_some() {
                let _ = desktop_apps::deepseek_config::sync(&provider, port);
            }
        }
    }
}

/// Points a tool (`"claude-code"` | `"codex"`) at a saved provider.
#[tauri::command]
pub async fn activate_provider(
    state: State<'_, AppState>,
    tool_id: String,
    provider_id: String,
) -> Result<u16, String> {
    apply_provider(&state, &tool_id, &provider_id).await
}

/// Updates the active model for a CLI or Desktop tool (`"claude-code"` |
/// `"codex"` | `"claude-desktop"` | `"deepseek-desktop"`), writing the new
/// model into the tool's config file if its provider routing is currently
/// enabled.
#[tauri::command]
pub async fn set_cli_tool_model(
    state: State<'_, AppState>,
    tool_id: String,
    model: String,
) -> Result<(), String> {
    let provider = proxy::set_tool_model(&tool_id, &model).map_err(|e| e.to_string())?;
    let active = proxy::active_selection().map_err(|e| e.to_string())?;
    let is_enabled = match tool_id.as_str() {
        "claude-code" => active.enabled.claude_code,
        "codex" => active.enabled.codex,
        "antigravity" => active.enabled.antigravity,
        "claude-desktop" => active.claude_desktop.enabled,
        "deepseek-desktop" => active.deepseek_desktop.enabled,
        _ => false,
    };
    if is_enabled {
        let port = match state.proxy_port().await {
            Some(port) => port,
            None => state.restart_proxy().await.map_err(|e| e.to_string())?,
        };
        match tool_id.as_str() {
            "claude-code" | "codex" | "antigravity" => {
                inject_provider_config(&tool_id, &provider, port)?
            }
            "claude-desktop" => desktop_apps::claude_desktop_config::sync(&provider, port)
                .map_err(|e| format!("failed to update Claude Desktop config: {e}"))?,
            "deepseek-desktop" => desktop_apps::deepseek_config::sync(&provider, port)
                .map_err(|e| format!("failed to update DeepSeek Harness config: {e}"))?,
            _ => {}
        }
    }
    Ok(())
}

/// The per-tool proxy switch: turning it off removes agent-hub's injected
/// keys from that tool's config file (so it falls straight back to
/// official login) without forgetting which provider was selected; turning
/// it back on re-applies that same remembered provider, no re-picking
/// needed.
#[tauri::command]
pub async fn set_provider_enabled(
    state: State<'_, AppState>,
    tool_id: String,
    enabled: bool,
) -> Result<(), String> {
    if enabled {
        let selection = proxy::active_selection().map_err(|e| e.to_string())?;
        let provider_id = match tool_id.as_str() {
            "claude-code" => selection.claude_code,
            "codex" => selection.codex,
            "antigravity" => selection.antigravity,
            other => return Err(format!("unknown tool: {other}")),
        }
        .ok_or_else(|| "请先选择一个供应商".to_string())?;

        apply_provider(&state, &tool_id, &provider_id).await?;
    } else {
        let tool = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == tool_id)
            .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

        let path = tool.config_paths().config_file;
        let result = match tool.id() {
            "claude-code" => remove_claude_settings(&path),
            "codex" => remove_codex_config(&path),
            "antigravity" => remove_antigravity_config(&path),
            other => Err(anyhow::anyhow!("unknown tool: {other}")),
        };
        result.map_err(|e| e.to_string())?;

        proxy::set_enabled(&tool_id, false).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_proxy_status(state: State<'_, AppState>) -> Result<Option<u16>, String> {
    Ok(state.proxy_port().await)
}

/// Launches the named tool (`"claude-code"` | `"codex"`) in a new, detached
/// terminal window. `working_dir` (if non-empty) wins over that tool's
/// saved default working directory; either way the tool's saved extra
/// command-line args and env vars (see `get_launch_config`/
/// `set_launch_config`) are always applied. Requires the tool to already
/// be installed.
fn append_managed_gateway_env(
    tool_id: &str,
    proxy_port: Option<u16>,
    env: &mut Vec<(String, String)>,
) {
    let Some(port) = proxy_port else {
        return;
    };
    if tool_id != "claude-code" {
        return;
    }
    if !matches!(proxy::active_provider_for("claude-code"), Ok(Some(_))) {
        return;
    }
    if !env
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("ANTHROPIC_BASE_URL"))
    {
        env.push(("ANTHROPIC_BASE_URL".into(), proxy::proxy_base_url(port)));
    }
    if !env
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN"))
    {
        env.push(("ANTHROPIC_AUTH_TOKEN".into(), "agent-hub-managed".into()));
    }
}

#[tauri::command]
pub async fn launch_cli_terminal(
    state: State<'_, AppState>,
    tool_id: String,
    working_dir: Option<String>,
) -> Result<(), String> {
    let proxy_port = state.proxy_port().await;
    run_blocking(move || {
        let tool = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == tool_id)
            .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

        let installed = tool
            .detect()
            .ok_or_else(|| format!("{} is not installed", tool.display_name()))?;

        let config = launch_config::get_launch_config(&tool_id).map_err(|e| e.to_string())?;

        let dir = working_dir
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.working_dir.clone().filter(|s| !s.trim().is_empty()))
            .map(|s| s.trim().to_string());

        if let Some(ref d) = dir {
            let _ = launch_config::record_recent_project(d);
        }
        let dir_path = dir.map(std::path::PathBuf::from);

        let mut env: Vec<(String, String)> = config
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        append_managed_gateway_env(&tool_id, proxy_port, &mut env);

        agent_hub_core::terminal::launch_terminal(
            &installed.executable_path,
            dir_path.as_deref(),
            &config.args,
            &env,
        )
        .map_err(|e| e.to_string())
    })
    .await
}

/// Reads the saved extra launch args/env/default-working-dir for a tool
/// (`"claude-code"` | `"codex"`). All-empty if never configured.
#[tauri::command]
pub fn get_launch_config(tool_id: String) -> Result<LaunchConfig, String> {
    launch_config::get_launch_config(&tool_id).map_err(|e| e.to_string())
}

/// Saves the extra launch args/env/default-working-dir for a tool. Applied
/// on every future `launch_cli_terminal` call for that tool until changed
/// again.
#[tauri::command]
pub fn set_launch_config(tool_id: String, config: LaunchConfig) -> Result<(), String> {
    launch_config::set_launch_config(&tool_id, config).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_recent_projects() -> Result<Vec<String>, String> {
    launch_config::list_recent_projects().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_cli_working_dir(
    tool_id: String,
    working_dir: Option<String>,
) -> Result<LaunchConfig, String> {
    launch_config::set_working_dir(&tool_id, working_dir).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn remove_recent_project(path: String) -> Result<Vec<String>, String> {
    launch_config::remove_recent_project(&path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_project_folder(initial_dir: Option<String>) -> Result<Option<String>, String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("选择项目文件夹");
    if let Some(dir) = initial_dir.filter(|s| !s.trim().is_empty()) {
        let path = std::path::PathBuf::from(dir.trim());
        if path.is_dir() {
            dialog = dialog.set_directory(path);
        }
    }
    Ok(dialog
        .pick_folder()
        .await
        .map(|handle| handle.path().to_string_lossy().to_string()))
}

/// Reverts the named tool's config file to how it looked before agent-hub
/// started managing it (clears our injected keys; a timestamped backup from
/// before the first edit is also kept under `~/.agent-hub/backups`). This
/// never touches the tool's own official-login credentials — agent-hub's
/// injection only ever adds env/config keys pointing at the local proxy, it
/// never deletes the OAuth/API-key session files Claude Code or Codex keep
/// elsewhere — so reverting hands control straight back to whatever
/// official login was already there.
#[tauri::command]
pub fn restore_cli_config(tool_id: String) -> Result<(), String> {
    let tool = cli_manager::registry()
        .into_iter()
        .find(|t| t.id() == tool_id)
        .ok_or_else(|| format!("unknown tool: {tool_id}"))?;

    let path = tool.config_paths().config_file;
    let result = match tool.id() {
        "claude-code" => remove_claude_settings(&path),
        "codex" => remove_codex_config(&path),
        "antigravity" => remove_antigravity_config(&path),
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    };
    result.map_err(|e| e.to_string())?;

    // Best-effort: keep providers.json's "active" bookkeeping in sync so
    // the UI stops claiming a provider is active once its injected config
    // has actually been removed. Not fatal if this fails — the config file
    // itself (the part that actually matters) is already reverted above.
    let _ = proxy::clear_active(&tool_id);
    Ok(())
}

/// The Codex *desktop* app (Microsoft Store on Windows / a native .app on
/// macOS) — separate from the Codex CLI above. It shares the exact same
/// `~/.codex/config.toml` the CLI reads, so once a provider is activated
/// for `"codex"` the desktop app picks it up automatically; no separate
/// provider wiring is needed here.
#[tauri::command]
pub async fn get_codex_desktop_status(force: Option<bool>) -> Option<DesktopAppInfo> {
    let force = force.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if force {
            desktop_apps::detect_codex_desktop_fresh()
        } else {
            desktop_apps::detect_codex_desktop()
        }
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn install_codex_desktop(app: AppHandle) -> Result<DesktopAppInfo, String> {
    let tx = spawn_progress_forwarder(app);
    desktop_apps::install_codex_desktop(tx)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn uninstall_codex_desktop() -> Result<(), String> {
    desktop_apps::uninstall_codex_desktop()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_codex_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::launch_codex_desktop().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn restart_codex_desktop() -> Result<(), String> {
    run_blocking(|| desktop_apps::restart_codex_desktop().map_err(|e| e.to_string())).await
}

/// Current agent-hub app version (from `tauri.conf.json`), shown next to
/// the "检查更新" button so the user knows what they're comparing against.
#[tauri::command]
pub fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Pushes the current MCP registry into all detected/configured tools' native
/// config files. Called after every add/update/delete so on-disk configs
/// always match what the UI shows.
fn sync_mcp_to_tools(removed: &[&str]) -> Result<(), String> {
    mcp::sync_all_to_tools(removed).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_mcp_agents() -> Result<Vec<McpAgentInfo>, String> {
    run_blocking(|| mcp::list_mcp_agents().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn list_skill_agents() -> Result<Vec<SkillAgentInfo>, String> {
    run_blocking(|| skill::list_skill_agents().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn list_session_agents() -> Vec<SessionAgentInfo> {
    tokio::task::spawn_blocking(session::list_session_agents)
        .await
        .unwrap_or_default()
}

#[tauri::command]
pub async fn list_mcp_servers() -> Result<Vec<McpServer>, String> {
    run_blocking(|| mcp::list_servers().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn add_mcp_server(input: McpServerInput) -> Result<McpServer, String> {
    run_blocking(move || {
        let server = mcp::add_server(input).map_err(|e| e.to_string())?;
        sync_mcp_to_tools(&[])?;
        Ok(server)
    })
    .await
}

#[tauri::command]
pub async fn update_mcp_server(id: String, input: McpServerInput) -> Result<McpServer, String> {
    run_blocking(move || {
        let old_name = mcp::list_servers()
            .ok()
            .and_then(|list| list.into_iter().find(|s| s.id == id).map(|s| s.name));
        let server = mcp::update_server(&id, input).map_err(|e| e.to_string())?;
        let removed: Vec<&str> = old_name
            .as_deref()
            .filter(|old| *old != server.name)
            .into_iter()
            .collect();
        sync_mcp_to_tools(&removed)?;
        Ok(server)
    })
    .await
}

#[tauri::command]
pub async fn set_mcp_presence(name: String, tool_id: String, on: bool) -> Result<McpServer, String> {
    run_blocking(move || mcp::set_presence(&name, &tool_id, on).map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn delete_mcp_server(id: String) -> Result<(), String> {
    run_blocking(move || {
        let old_name = mcp::list_servers()
            .ok()
            .and_then(|list| list.into_iter().find(|s| s.id == id).map(|s| s.name));
        mcp::delete_server(&id).map_err(|e| e.to_string())?;
        let removed: Vec<&str> = old_name.as_deref().into_iter().collect();
        sync_mcp_to_tools(&removed)?;
        Ok(())
    })
    .await
}

/// Installs a skill from a local folder (must contain `SKILL.md`), copying
/// it into agent-hub's SSOT and syncing to the enabled tools.
#[tauri::command]
pub async fn install_skill_from_folder(
    path: String,
    targets: SkillTargets,
) -> Result<InstalledSkill, String> {
    run_blocking(move || {
        skill::install_from_local(std::path::Path::new(&path), targets).map_err(|e| e.to_string())
    })
    .await
}

/// Installs a skill from a GitHub repo subdirectory. `branch` defaults to
/// `main` and `subdir` may be empty to treat the repo root as the skill.
#[tauri::command]
pub async fn install_skill_from_github(
    owner: String,
    repo: String,
    branch: String,
    subdir: String,
    targets: SkillTargets,
) -> Result<InstalledSkill, String> {
    let branch = if branch.trim().is_empty() {
        "main".to_string()
    } else {
        branch
    };
    skill::install_from_github(&owner, &repo, &branch, &subdir, targets)
        .await
        .map_err(|e| e.to_string())
}

/// The unified "全局 Skill 管理" list: every registry skill merged with every
/// skill found live in a tool's `skills/` dir, each with real per-tool
/// presence. Drives the toggle grid.
#[tauri::command]
pub async fn list_all_skills() -> Result<Vec<UnifiedSkill>, String> {
    run_blocking(|| skill::list_all().map_err(|e| e.to_string())).await
}

/// Per-agent toggle: turn a skill on/off for one tool. Auto-adopts an
/// on-disk-only skill into the SSOT first so nothing is lost.
#[tauri::command]
pub async fn set_skill_presence(
    directory: String,
    tool_id: String,
    on: bool,
) -> Result<InstalledSkill, String> {
    run_blocking(move || skill::set_presence(&directory, &tool_id, on).map_err(|e| e.to_string()))
        .await
}

/// Removes a managed skill from every tool's `skills/` dir, from the SSOT,
/// and from agent-hub's registry.
#[tauri::command]
pub async fn uninstall_skill(directory: String) -> Result<(), String> {
    run_blocking(move || skill::uninstall(&directory).map_err(|e| e.to_string())).await
}

/// Lists a CLI agent's on-disk conversation history (`"claude-code"` |
/// `"codex"`), newest first. Reads the agent's own session files — agent-hub
/// never writes them.
#[tauri::command]
pub async fn list_sessions(agent_id: String) -> Result<Vec<SessionSummary>, String> {
    run_blocking(move || session::list_sessions(&agent_id).map_err(|e| e.to_string())).await
}

/// Full message history of one session, for the detail view.
#[tauri::command]
pub async fn get_session_detail(
    agent_id: String,
    session_id: String,
) -> Result<SessionDetail, String> {
    run_blocking(move || {
        session::get_session_detail(&agent_id, &session_id).map_err(|e| e.to_string())
    })
    .await
}

/// Reopens a past session in a fresh terminal by launching the agent with its
/// resume flag (`claude --resume <id>` / `codex resume <id>`). Runs in the
/// session's original working directory when known, and still applies the
/// tool's saved launch env/args (see `launch_cli_terminal`).
#[tauri::command]
pub async fn resume_session(
    state: State<'_, AppState>,
    agent_id: String,
    session_id: String,
    working_dir: Option<String>,
) -> Result<(), String> {
    let proxy_port = state.proxy_port().await;
    run_blocking(move || {
        let tool = cli_manager::registry()
            .into_iter()
            .find(|t| t.id() == agent_id)
            .ok_or_else(|| format!("unknown tool: {agent_id}"))?;

        let installed = tool
            .detect()
            .ok_or_else(|| format!("{} is not installed", tool.display_name()))?;

        let config = launch_config::get_launch_config(&agent_id).map_err(|e| e.to_string())?;

        let dir = working_dir
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.working_dir.clone().filter(|s| !s.trim().is_empty()))
            .map(std::path::PathBuf::from);

        let mut args = session::resume_args(&agent_id, &session_id).map_err(|e| e.to_string())?;
        args.extend(config.args.iter().cloned());

        let mut env: Vec<(String, String)> = config
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        append_managed_gateway_env(&agent_id, proxy_port, &mut env);

        agent_hub_core::terminal::launch_terminal(
            &installed.executable_path,
            dir.as_deref(),
            &args,
            &env,
        )
        .map_err(|e| e.to_string())
    })
    .await
}

/// Per-day token usage for the statistics dashboard. `agent_id` is
/// `"claude-code"`, `"codex"`, or `"all"`; days are returned oldest first.
#[tauri::command]
pub async fn daily_token_usage(agent_id: String) -> Result<Vec<DailyUsage>, String> {
    run_blocking(move || session::daily_usage(&agent_id).map_err(|e| e.to_string())).await
}

/// One page of the proxy's request log, newest first. `limit` is clamped so a
/// UI bug can't ask for the whole log at once.
#[tauri::command]
pub async fn request_log_page(offset: usize, limit: usize) -> Result<RequestLogPage, String> {
    run_blocking(move || request_log::page(offset, limit.clamp(1, 200)).map_err(|e| e.to_string()))
        .await
}

#[tauri::command]
pub async fn request_log_stats() -> Result<RequestLogStats, String> {
    run_blocking(|| request_log::stats().map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn clear_request_log() -> Result<(), String> {
    run_blocking(|| request_log::clear().map_err(|e| e.to_string())).await
}
