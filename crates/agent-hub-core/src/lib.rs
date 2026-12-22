pub mod cli_manager;
pub mod config_inject;
pub mod desktop_apps;
pub mod download_util;
pub mod launch_config;
pub mod mcp;
pub mod process_util;
pub mod proxy;
pub mod request_log;
pub mod session;
pub mod skill;
pub mod terminal;

use std::path::PathBuf;

/// Root directory for all agent-hub-managed state: `~/.agent-hub`.
pub fn home_dir() -> anyhow::Result<PathBuf> {
    let base = directories::BaseDirs::new()
        .ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?;
    let dir = base.home_dir().join(".agent-hub");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn tools_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("tools");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn backups_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("backups");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// SSOT directory for installed skills: `~/.agent-hub/skills/<directory>/`.
/// Each subdirectory is one skill (containing its `SKILL.md`); enabled
/// skills are copied from here into each tool's own `skills/` directory.
pub fn skills_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("skills");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Drop-in directory where external tools or scripts can declare upstream
/// providers as standalone `*.json` files without editing `providers.json`:
/// `~/.agent-hub/providers.d/`.
pub fn providers_dropin_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("providers.d");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
