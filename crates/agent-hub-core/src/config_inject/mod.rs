mod antigravity_config;
mod claude_settings;
mod codex_toml;

pub use antigravity_config::{
    detect_antigravity_override, inject_antigravity_config, read_antigravity_gateway_status,
    remove_antigravity_config, AGY_PROXY_PREFIX,
};
pub use claude_settings::{
    detect_claude_cloud_conflict, inject_claude_settings, read_claude_base_url,
    remove_claude_settings,
};
pub use codex_toml::{
    codex_model_catalog, inject_codex_config, read_codex_gateway_status, remove_codex_config,
};

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Disambiguates backups written within the same second. Without it, parallel
/// config writes for the same file (tests run in threads; two app instances can
/// race too) target one `<name>.<ts>.bak` and the second copy fails on Windows
/// with a sharing violation.
static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The provider agent-hub's local proxy should route requests to. Both
/// adapters take this same shape; only the on-disk encoding differs.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProviderConfig {
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub haiku_model: Option<String>,
    #[serde(default)]
    pub sonnet_model: Option<String>,
    #[serde(default)]
    pub opus_model: Option<String>,
    /// Selectable catalog models configured on this provider (written to
    /// Claude Code's `modelPicker` and Codex's `agent-hub-models.json`).
    #[serde(default)]
    pub models: Vec<String>,
    /// Display name of the upstream provider (shown in model picker notes).
    #[serde(default)]
    pub provider_name: Option<String>,
    /// Codex-only: when true (opt-in), keep ChatGPT account auth on the
    /// `[model_providers.agent-hub]` table (`requires_openai_auth = true`) if
    /// `~/.codex/auth.json` has a ChatGPT sign-in. Defaults to false (pure
    /// WireLoom gateway mode, matching Magpie's `Always magpie`).
    #[serde(default)]
    pub codex_keep_chatgpt_auth: bool,
}

/// Copies `path` to
/// `<agent-hub>/backups/<filename>.<unix-ts>-<pid>-<seq>.bak` before any
/// in-place edit, so a "restore original config" action always has
/// something to restore from. No-op if the file doesn't exist yet.
pub fn backup_before_edit(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let backups = crate::backups_dir()?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_path = backups.join(format!("{file_name}.{ts}-{}-{seq}.bak", std::process::id()));
    std::fs::copy(path, backup_path)?;
    Ok(())
}
