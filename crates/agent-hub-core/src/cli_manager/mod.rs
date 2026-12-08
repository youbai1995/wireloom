mod antigravity;
mod claude;
mod codex;
mod npm;
mod npm_cli;

pub use antigravity::AntigravityTool;
pub use claude::ClaudeCodeTool;
pub use codex::CodexTool;
pub use npm_cli::{GeminiCliTool, OpenClawTool, OpenCodeTool};

use std::path::PathBuf;

#[derive(Debug, Clone, serde::Serialize)]
pub struct InstalledInfo {
    pub version: String,
    pub executable_path: PathBuf,
    /// True if this install was found outside of agent-hub's own managed
    /// directory (e.g. the user ran the official installer themselves, or a
    /// system package manager put it on PATH). We never overwrite these.
    pub externally_managed: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ConfigPaths {
    /// Primary config file this tool reads its provider/model settings from.
    pub config_file: PathBuf,
}

/// A step in an ongoing install, streamed to the UI so long-running
/// downloads/installer scripts don't look frozen.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstallProgress {
    pub tool_id: &'static str,
    pub message: String,
}

pub type ProgressSink = tokio::sync::mpsc::UnboundedSender<InstallProgress>;

#[async_trait::async_trait]
pub trait CliTool: Send + Sync {
    /// Stable identifier, e.g. "claude-code" / "codex".
    fn id(&self) -> &'static str;

    /// Human-readable name for display in the UI.
    fn display_name(&self) -> &'static str;

    /// Look for an existing installation, either one agent-hub manages
    /// itself or one already present on the system (PATH / well-known
    /// install locations). Returns `None` if not found at all.
    fn detect(&self) -> Option<InstalledInfo>;

    /// Download and install the tool into agent-hub's private directory
    /// (never the user's global PATH). Emits progress messages as it goes.
    async fn install(&self, progress: ProgressSink) -> anyhow::Result<InstalledInfo>;

    /// Re-download and atomically replace the tool in agent-hub's private
    /// directory without deleting the working installation before the new
    /// download + verification succeeds.
    async fn reinstall(&self, progress: ProgressSink) -> anyhow::Result<InstalledInfo> {
        self.install(progress).await
    }

    /// Where this tool's provider/model config file lives, so
    /// `config_inject` knows what to edit.
    fn config_paths(&self) -> ConfigPaths;

    /// Removes an installation this tool manages itself. Must return an
    /// error (not silently no-op) if the current install is externally
    /// managed — agent-hub never deletes files it didn't put there itself.
    async fn uninstall(&self) -> anyhow::Result<()>;

    /// Whether Agent Hub injects local proxy settings into this tool's config.
    fn supports_gateway(&self) -> bool {
        false
    }
}

/// All CLI tools agent-hub knows how to manage. Adding a new tool (e.g.
/// Gemini CLI) means implementing `CliTool` and appending it here.
pub fn registry() -> Vec<Box<dyn CliTool>> {
    vec![
        Box::new(ClaudeCodeTool),
        Box::new(CodexTool),
        Box::new(AntigravityTool),
        Box::new(GeminiCliTool),
        Box::new(OpenCodeTool),
        Box::new(OpenClawTool),
    ]
}
