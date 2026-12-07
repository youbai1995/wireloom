use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A `KEY=VALUE` environment variable entry. Kept as a struct (rather than
/// stashing them straight in a `HashMap`) so the UI can preserve the order
/// the user typed them in, and so duplicate keys don't silently collapse
/// while editing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
}

/// Extra command-line arguments, environment variables, and a default
/// working directory to apply whenever a tool is launched via
/// `launch_cli_terminal`. Persisted per tool id (`"claude-code"` |
/// `"codex"`) so it's remembered across app restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LaunchConfig {
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    #[serde(default)]
    pub working_dir: Option<String>,
}

const MAX_RECENT_PROJECTS: usize = 20;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LaunchConfigFile {
    #[serde(default)]
    tools: HashMap<String, LaunchConfig>,
    #[serde(default)]
    recent_projects: Vec<String>,
}

fn file_path_in(dir: &Path) -> PathBuf {
    dir.join("launch_config.json")
}

fn load_file_in(dir: &Path) -> anyhow::Result<LaunchConfigFile> {
    let path = file_path_in(dir);
    if !path.exists() {
        return Ok(LaunchConfigFile::default());
    }
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// Writes via a temp-file-then-rename so a crash or power loss mid-write
/// can never leave the file truncated/corrupted — same convention as
/// `proxy::providers`'s `providers.json`.
fn save_file_in(dir: &Path, file: &LaunchConfigFile) -> anyhow::Result<()> {
    let path = file_path_in(dir);
    let mut tmp_path = path.clone();
    tmp_path.set_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(file)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

/// The launch config for a tool (`"claude-code"` | `"codex"`), or the
/// all-empty default if nothing's been configured yet.
pub fn get_launch_config(tool_id: &str) -> anyhow::Result<LaunchConfig> {
    get_launch_config_in(&crate::home_dir()?, tool_id)
}

fn get_launch_config_in(dir: &Path, tool_id: &str) -> anyhow::Result<LaunchConfig> {
    Ok(load_file_in(dir)?
        .tools
        .get(tool_id)
        .cloned()
        .unwrap_or_default())
}

pub fn set_launch_config(tool_id: &str, config: LaunchConfig) -> anyhow::Result<()> {
    set_launch_config_in(&crate::home_dir()?, tool_id, config)
}

fn push_recent(list: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    list.retain(|item| item != trimmed);
    list.insert(0, trimmed.to_string());
    list.truncate(MAX_RECENT_PROJECTS);
}

fn set_launch_config_in(dir: &Path, tool_id: &str, mut config: LaunchConfig) -> anyhow::Result<()> {
    let mut file = load_file_in(dir)?;
    config.working_dir = config
        .working_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref wd) = config.working_dir {
        push_recent(&mut file.recent_projects, wd);
    }
    file.tools.insert(tool_id.to_string(), config);
    save_file_in(dir, &file)
}

pub fn list_recent_projects() -> anyhow::Result<Vec<String>> {
    list_recent_projects_in(&crate::home_dir()?)
}

fn list_recent_projects_in(dir: &Path) -> anyhow::Result<Vec<String>> {
    Ok(load_file_in(dir)?.recent_projects)
}

pub fn record_recent_project(path: &str) -> anyhow::Result<Vec<String>> {
    record_recent_project_in(&crate::home_dir()?, path)
}

fn record_recent_project_in(dir: &Path, path: &str) -> anyhow::Result<Vec<String>> {
    let mut file = load_file_in(dir)?;
    push_recent(&mut file.recent_projects, path);
    save_file_in(dir, &file)?;
    Ok(file.recent_projects)
}

pub fn remove_recent_project(path: &str) -> anyhow::Result<Vec<String>> {
    remove_recent_project_in(&crate::home_dir()?, path)
}

fn remove_recent_project_in(dir: &Path, path: &str) -> anyhow::Result<Vec<String>> {
    let trimmed = path.trim();
    let mut file = load_file_in(dir)?;
    file.recent_projects.retain(|item| item != trimmed);
    save_file_in(dir, &file)?;
    Ok(file.recent_projects)
}

pub fn set_working_dir(tool_id: &str, working_dir: Option<String>) -> anyhow::Result<LaunchConfig> {
    set_working_dir_in(&crate::home_dir()?, tool_id, working_dir)
}

fn set_working_dir_in(
    dir: &Path,
    tool_id: &str,
    working_dir: Option<String>,
) -> anyhow::Result<LaunchConfig> {
    let mut file = load_file_in(dir)?;
    let mut cfg = file.tools.get(tool_id).cloned().unwrap_or_default();
    cfg.working_dir = working_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref wd) = cfg.working_dir {
        push_recent(&mut file.recent_projects, wd);
    }
    file.tools.insert(tool_id.to_string(), cfg.clone());
    save_file_in(dir, &file)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agent-hub-test-launch-config-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn defaults_to_empty_when_never_configured() {
        let dir = TempDir::new();
        let config = get_launch_config_in(&dir.0, "claude-code").unwrap();
        assert!(config.args.is_empty());
        assert!(config.env.is_empty());
        assert!(config.working_dir.is_none());
    }

    #[test]
    fn set_then_get_roundtrips() {
        let dir = TempDir::new();
        let config = LaunchConfig {
            args: vec!["--model".into(), "claude-sonnet-4-6".into()],
            env: vec![EnvVar {
                key: "FOO".into(),
                value: "bar".into(),
            }],
            working_dir: Some("/tmp/project".into()),
        };
        set_launch_config_in(&dir.0, "claude-code", config).unwrap();

        let loaded = get_launch_config_in(&dir.0, "claude-code").unwrap();
        assert_eq!(loaded.args, vec!["--model", "claude-sonnet-4-6"]);
        assert_eq!(loaded.env[0].key, "FOO");
        assert_eq!(loaded.working_dir, Some("/tmp/project".into()));
    }

    #[test]
    fn tools_are_stored_independently() {
        let dir = TempDir::new();
        set_launch_config_in(
            &dir.0,
            "claude-code",
            LaunchConfig {
                args: vec!["--a".into()],
                env: vec![],
                working_dir: None,
            },
        )
        .unwrap();
        set_launch_config_in(
            &dir.0,
            "codex",
            LaunchConfig {
                args: vec!["--b".into()],
                env: vec![],
                working_dir: None,
            },
        )
        .unwrap();

        assert_eq!(
            get_launch_config_in(&dir.0, "claude-code").unwrap().args,
            vec!["--a"]
        );
        assert_eq!(
            get_launch_config_in(&dir.0, "codex").unwrap().args,
            vec!["--b"]
        );
    }

    #[test]
    fn recent_projects_dedupes_reorders_caps_and_deletes() {
        let dir = TempDir::new();
        for i in 0..25 {
            record_recent_project_in(&dir.0, &format!("D:/proj/{i}")).unwrap();
        }
        let list = list_recent_projects_in(&dir.0).unwrap();
        assert_eq!(list.len(), MAX_RECENT_PROJECTS);
        assert_eq!(list[0], "D:/proj/24");

        // Re-selecting an older item moves it to the top without duplicating.
        let list = record_recent_project_in(&dir.0, "D:/proj/10").unwrap();
        assert_eq!(list.len(), MAX_RECENT_PROJECTS);
        assert_eq!(list[0], "D:/proj/10");

        // Setting working_dir updates both tool config and recent list.
        let cfg = set_working_dir_in(&dir.0, "claude-code", Some("D:/proj/alpha".into())).unwrap();
        assert_eq!(cfg.working_dir.as_deref(), Some("D:/proj/alpha"));
        assert_eq!(list_recent_projects_in(&dir.0).unwrap()[0], "D:/proj/alpha");

        // Removing a recent project deletes only that entry.
        let after_del = remove_recent_project_in(&dir.0, "D:/proj/alpha").unwrap();
        assert!(!after_del.contains(&"D:/proj/alpha".to_string()));
    }
}
