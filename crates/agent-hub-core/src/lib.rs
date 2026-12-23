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

use std::path::{Path, PathBuf};

/// Legacy state directory used by WireLoom <= v0.1.4 (and potentially shared
/// with sibling `agent-hub` / CodeMaker tools). Never written to by newer
/// WireLoom builds — only read during one-time migration and discovery.
pub const LEGACY_HOME_DIR_NAME: &str = ".agent-hub";

/// Dedicated root directory for all WireLoom-managed state: `~/.wireloom`.
///
/// Isolating WireLoom into `~/.wireloom` prevents collisions on
/// `providers.json`, `proxy.port`, `backups/`, and tokens with sibling tools
/// that write to `~/.agent-hub`. On first launch when `~/.wireloom` does not
/// exist yet and `~/.agent-hub` does, WireLoom performs a one-time read-only
/// copy of user state files while intentionally skipping `proxy.port` so
/// WireLoom binds its own port cleanly.
pub fn home_dir() -> anyhow::Result<PathBuf> {
    let base = directories::BaseDirs::new()
        .ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?;
    home_dir_in(base.home_dir())
}

fn home_dir_in(user_home: &Path) -> anyhow::Result<PathBuf> {
    let dir = user_home.join(".wireloom");
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
        let legacy = user_home.join(LEGACY_HOME_DIR_NAME);
        if legacy.is_dir() {
            migrate_legacy_home(&legacy, &dir);
        }
    }
    Ok(dir)
}

fn migrate_legacy_home(legacy: &Path, dst: &Path) {
    for file_name in [
        "providers.json",
        "launch_config.json",
        "desktop-gateway-token",
        "mcp.json",
        "skills.json",
    ] {
        let src = legacy.join(file_name);
        let target = dst.join(file_name);
        if src.is_file() && !target.exists() {
            let _ = std::fs::copy(&src, &target);
        }
    }
    for dir_name in ["skills", "tools", "providers.d"] {
        let src = legacy.join(dir_name);
        let target = dst.join(dir_name);
        if src.is_dir() && !target.exists() {
            let _ = copy_dir_recursive(&src, &target);
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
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

/// SSOT directory for installed skills: `~/.wireloom/skills/<directory>/`.
/// Each subdirectory is one skill (containing its `SKILL.md`); enabled
/// skills are copied from here into each tool's own `skills/` directory.
pub fn skills_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("skills");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Drop-in directory where external tools or scripts can declare upstream
/// providers as standalone `*.json` files without editing `providers.json`:
/// `~/.wireloom/providers.d/`.
pub fn providers_dropin_dir() -> anyhow::Result<PathBuf> {
    let dir = home_dir()?.join("providers.d");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod home_dir_tests {
    use super::*;

    #[test]
    fn migrates_legacy_agent_hub_once_without_copying_proxy_port_or_modifying_legacy() {
        let root = std::env::temp_dir().join(format!("wireloom-home-test-{}", uuid::Uuid::new_v4()));
        let legacy = root.join(LEGACY_HOME_DIR_NAME);
        std::fs::create_dir_all(legacy.join("skills").join("demo")).unwrap();
        std::fs::write(legacy.join("providers.json"), r#"{"providers":[]}"#).unwrap();
        std::fs::write(legacy.join("proxy.port"), "10354").unwrap();
        std::fs::write(legacy.join("skills").join("demo").join("SKILL.md"), "# demo").unwrap();

        let dir = home_dir_in(&root).unwrap();
        assert_eq!(dir, root.join(".wireloom"));
        assert!(dir.join("providers.json").is_file());
        assert!(dir.join("skills").join("demo").join("SKILL.md").is_file());
        // Must NOT copy proxy.port so WireLoom never collides with legacy port files.
        assert!(!dir.join("proxy.port").exists());
        // Legacy directory remains untouched.
        assert!(legacy.join("providers.json").is_file());
        assert!(legacy.join("proxy.port").is_file());

        // Deleting a migrated file in ~/.wireloom must not re-copy from legacy on subsequent calls.
        std::fs::remove_file(dir.join("providers.json")).unwrap();
        let _ = home_dir_in(&root).unwrap();
        assert!(!dir.join("providers.json").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
