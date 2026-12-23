mod anthropic;
mod convert;
pub mod discovery;
mod openai;
mod providers;
mod responses;
mod server;

pub use discovery::{
    discover_providers, discover_providers_with_options, DiscoveredProvider, DiscoveryDiagnostics,
    DiscoveryKind, DiscoveryOptions, DiscoveryReport,
};
pub use providers::{
    active_provider_for, active_selection, add_provider, apply_synced_catalogs, build_http_client,
    clear_active, clear_dismissed_discovery, codex_keep_chatgpt_auth, deepseek_provider,
    delete_provider, desktop_provider, desktop_selected_provider, disable_deepseek,
    disable_desktop, dismiss_discovered_source, fetch_models, fetch_models_catalog_with_options,
    fetch_models_with_options, fetch_models_with_protocol, import_discovered_providers,
    is_loopback_url, list_providers, normalize_base_url_key, presets, preview_deepseek_provider,
    preview_desktop_provider, set_active, set_codex_keep_chatgpt_auth, set_deepseek_provider,
    set_desktop_provider, set_enabled, set_tool_model, test_connection,
    test_connection_with_options, test_connection_with_protocol, update_provider,
    upsert_discovered_providers, ActiveSelection, DesktopSelection, EnabledFlags, FetchedModel,
    ModelMetadata, ProviderInput, ProviderPreset, ProviderProfile, ProviderProtocol,
    SyncProviderModelsResult, ToolModelSelection, PROXY_PORT_FILE_NAME,
};
pub use server::{proxy_base_url, run_proxy, ProxyHandle, WIRELOOM_PROXY_HEADER};
