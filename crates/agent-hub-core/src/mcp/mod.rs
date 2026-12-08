//! MCP (Model Context Protocol) server management.
//!
//! agent-hub keeps its own registry of MCP servers in
//! `~/.agent-hub/mcp.json`, merges them with any MCP servers discovered live
//! in each tool's native config file (`~/.claude.json`, `~/.codex/config.toml`,
//! Claude Desktop's `claude_desktop_config.json`, Cursor's `~/.cursor/mcp.json`,
//! Cursor's `~/.cursor/mcp.json`, Trae's `~/.trae/mcp.json`, etc.), and lets
//! the user toggle/edit/sync them across tools.

mod sync;

pub use sync::{
    sync_claude_mcp, sync_claude_mcp_removing, sync_codex_mcp, sync_codex_mcp_removing,
    sync_json_mcp_removing,
};

use crate::cli_manager::CliTool;
use crate::launch_config::EnvVar;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

/// How a given MCP server is reached. `stdio` spawns a local process and
/// talks over its stdin/stdout; `http`/`sse` connect to a remote URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    Stdio,
    Http,
    Sse,
}

impl Default for McpTransport {
    fn default() -> Self {
        McpTransport::Stdio
    }
}

/// Which tools a server should be synced into, keyed by tool id.
pub type McpTargets = BTreeMap<String, bool>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpConfigFormat {
    /// JSON object with top-level `"mcpServers"` map (Claude Code, Claude Desktop, Cursor, Trae, …).
    McpServersJson,
    /// Codex TOML with `[mcp_servers.<name>]` tables.
    CodexToml,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpAgentInfo {
    pub id: String,
    pub display_name: String,
    pub config_file: String,
    pub installed: bool,
}

pub struct McpTargetSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub format: McpConfigFormat,
    pub config_path: PathBuf,
    pub installed: bool,
    pub always_surface: bool,
}

pub fn known_mcp_target_specs() -> anyhow::Result<Vec<McpTargetSpec>> {
    let home = directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("无法定位用户主目录"))?;

    let claude_installed =
        crate::cli_manager::ClaudeCodeTool.detect().is_some() || home.join(".claude").is_dir();
    let codex_installed = crate::cli_manager::CodexTool.detect().is_some()
        || crate::desktop_apps::detect_codex_desktop().is_some()
        || home.join(".codex").is_dir();

    let mut specs = vec![
        McpTargetSpec {
            id: "claude-code",
            display_name: "Claude Code",
            format: McpConfigFormat::McpServersJson,
            config_path: home.join(".claude.json"),
            installed: claude_installed,
            always_surface: true,
        },
        McpTargetSpec {
            id: "codex",
            display_name: "Codex",
            format: McpConfigFormat::CodexToml,
            config_path: home.join(".codex").join("config.toml"),
            installed: codex_installed,
            always_surface: true,
        },
    ];

    let claude_desktop_cfg = {
        #[cfg(windows)]
        {
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData/Roaming"))
                .join("Claude")
                .join("claude_desktop_config.json")
        }
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Application Support/Claude/claude_desktop_config.json")
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            home.join(".config/Claude/claude_desktop_config.json")
        }
    };
    let claude_desktop_installed = crate::desktop_apps::detect_claude_desktop().is_some()
        || claude_desktop_cfg.parent().is_some_and(|p| p.is_dir());
    specs.push(McpTargetSpec {
        id: "claude-desktop",
        display_name: "Claude Desktop",
        format: McpConfigFormat::McpServersJson,
        config_path: claude_desktop_cfg,
        installed: claude_desktop_installed,
        always_surface: false,
    });

    let antigravity_cfg = home.join(".gemini").join("config").join("mcp_config.json");
    let antigravity_installed = crate::cli_manager::AntigravityTool.detect().is_some()
        || crate::desktop_apps::detect_antigravity_desktop().is_some()
        || home.join(".gemini").join("config").is_dir()
        || home.join(".gemini").join("antigravity").is_dir()
        || home.join(".gemini").join("antigravity-cli").is_dir();
    specs.push(McpTargetSpec {
        id: "antigravity",
        display_name: "Antigravity",
        format: McpConfigFormat::McpServersJson,
        config_path: antigravity_cfg,
        installed: antigravity_installed,
        always_surface: false,
    });

    let extra_json_tools = [
        ("cursor", "Cursor", ".cursor", "mcp.json"),
        ("trae", "Trae", ".trae", "mcp.json"),
        ("codebuddy", "CodeBuddy", ".codebuddy", "mcp.json"),
    ];
    for (id, name, dot_dir, file_name) in extra_json_tools {
        let dir = home.join(dot_dir);
        let cfg = dir.join(file_name);
        specs.push(McpTargetSpec {
            id,
            display_name: name,
            format: McpConfigFormat::McpServersJson,
            config_path: cfg,
            installed: dir.is_dir(),
            always_surface: false,
        });
    }

    Ok(specs)
}

pub fn list_mcp_agents() -> anyhow::Result<Vec<McpAgentInfo>> {
    let specs = known_mcp_target_specs()?;
    let any_installed = specs.iter().any(|s| s.installed);
    let mut out = Vec::new();
    for s in specs {
        if (any_installed && s.installed) || (!any_installed && s.always_surface) {
            out.push(McpAgentInfo {
                id: s.id.to_string(),
                display_name: s.display_name.to_string(),
                config_file: s.config_path.display().to_string(),
                installed: s.installed,
            });
        }
    }
    Ok(out)
}

pub fn default_targets() -> McpTargets {
    let mut map = McpTargets::new();
    if let Ok(agents) = list_mcp_agents() {
        for a in agents {
            if a.installed {
                map.insert(a.id, true);
            }
        }
    }
    if map.is_empty() {
        map.insert("claude-code".to_string(), true);
        map.insert("codex".to_string(), true);
    }
    map
}

/// Syncs the current MCP registry into all detected/configured tools' native
/// config files.
pub fn sync_all_to_tools(removed: &[&str]) -> anyhow::Result<()> {
    let servers = list_managed_servers()?;
    let specs = known_mcp_target_specs()?;
    for spec in specs {
        let any_enabled_for_tool = servers
            .iter()
            .any(|s| s.targets.get(spec.id).copied().unwrap_or(false));
        if !spec.installed && !spec.config_path.exists() && !any_enabled_for_tool {
            continue;
        }
        if !spec.config_path.exists() && !any_enabled_for_tool && removed.is_empty() {
            continue;
        }
        match spec.format {
            McpConfigFormat::McpServersJson => {
                sync::sync_json_mcp_removing(&spec.config_path, spec.id, &servers, removed)
                    .map_err(|e| anyhow::anyhow!("写入 {} MCP 配置失败: {e}", spec.display_name))?;
            }
            McpConfigFormat::CodexToml => {
                sync::sync_codex_mcp_removing(&spec.config_path, &servers, removed)
                    .map_err(|e| anyhow::anyhow!("写入 {} MCP 配置失败: {e}", spec.display_name))?;
            }
        }
    }
    Ok(())
}

/// One MCP server definition. `name` doubles as the key written into each
/// tool's config, so it must be unique across the registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_targets")]
    pub targets: McpTargets,
    /// True when stored in `~/.agent-hub/mcp.json`; false when discovered live
    /// from a tool's config file (`~/.claude.json`, `~/.cursor/mcp.json`, etc.).
    #[serde(default = "default_true", skip_deserializing)]
    pub managed: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpFile {
    #[serde(default)]
    servers: Vec<McpServer>,
}

fn file_path_in(dir: &Path) -> PathBuf {
    dir.join("mcp.json")
}

fn load_file_in(dir: &Path) -> anyhow::Result<McpFile> {
    let path = file_path_in(dir);
    if !path.exists() {
        return Ok(McpFile::default());
    }
    let raw = std::fs::read_to_string(path)?;
    let mut file: McpFile = serde_json::from_str(&raw).unwrap_or_default();
    for s in &mut file.servers {
        s.managed = true;
    }
    Ok(file)
}

fn save_file_in(dir: &Path, file: &McpFile) -> anyhow::Result<()> {
    let path = file_path_in(dir);
    let mut tmp_path = path.clone();
    tmp_path.set_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(file)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

fn load_file() -> anyhow::Result<McpFile> {
    load_file_in(&crate::home_dir()?)
}

pub fn list_managed_servers() -> anyhow::Result<Vec<McpServer>> {
    Ok(load_file()?.servers)
}

struct DiscoveredEntry {
    transport: McpTransport,
    command: String,
    args: Vec<String>,
    env: Vec<EnvVar>,
    url: String,
}

fn parse_json_mcp_file(path: &Path) -> Vec<(String, DiscoveredEntry)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(mcp_obj) = root.get("mcpServers").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, val) in mcp_obj {
        let Some(obj) = val.as_object() else {
            continue;
        };
        if obj.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let url = obj
            .get("url")
            .or_else(|| obj.get("serverUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let command = obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let transport = if !url.is_empty() || ty.eq_ignore_ascii_case("http") || ty.eq_ignore_ascii_case("streamablehttp") || ty.eq_ignore_ascii_case("streamable-http") {
            if ty.eq_ignore_ascii_case("sse") {
                McpTransport::Sse
            } else {
                McpTransport::Http
            }
        } else if ty.eq_ignore_ascii_case("sse") {
            McpTransport::Sse
        } else {
            McpTransport::Stdio
        };
        if transport == McpTransport::Stdio && command.is_empty() {
            continue;
        }
        let args = obj
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let env = obj
            .get("env")
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| {
                        v.as_str().map(|s| EnvVar {
                            key: k.clone(),
                            value: s.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push((
            name.clone(),
            DiscoveredEntry {
                transport,
                command,
                args,
                env,
                url,
            },
        ));
    }
    out
}

fn parse_codex_mcp_file(path: &Path) -> Vec<(String, DiscoveredEntry)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(doc) = raw.parse::<DocumentMut>() else {
        return Vec::new();
    };
    let Some(table) = doc.get("mcp_servers").and_then(|i| i.as_table()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, item) in table.iter() {
        // Skip Codex's built-in internal node_repl runtime entry
        if name == "node_repl" {
            continue;
        }
        let Some(sub) = item.as_table() else {
            continue;
        };
        let url = sub
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let command = sub
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let transport = if !url.is_empty() {
            McpTransport::Http
        } else {
            McpTransport::Stdio
        };
        if transport == McpTransport::Stdio && command.is_empty() {
            continue;
        }
        let args = sub
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut env = Vec::new();
        if let Some(env_tbl) = sub.get("env").and_then(|v| v.as_inline_table()) {
            for (k, v) in env_tbl.iter() {
                if let Some(s) = v.as_str() {
                    env.push(EnvVar {
                        key: k.to_string(),
                        value: s.to_string(),
                    });
                }
            }
        } else if let Some(env_tbl) = sub.get("env").and_then(|v| v.as_table()) {
            for (k, v) in env_tbl.iter() {
                if let Some(s) = v.as_str() {
                    env.push(EnvVar {
                        key: k.to_string(),
                        value: s.to_string(),
                    });
                }
            }
        }
        out.push((
            name.to_string(),
            DiscoveredEntry {
                transport,
                command,
                args,
                env,
                url,
            },
        ));
    }
    out
}

/// Lists all MCP servers: merges agent-hub's own registry (`~/.agent-hub/mcp.json`)
/// with live servers discovered in each known tool's native MCP config file,
/// reporting real per-tool presence in `targets`.
pub fn list_servers() -> anyhow::Result<Vec<McpServer>> {
    let mut by_name: BTreeMap<String, McpServer> = BTreeMap::new();

    for mut s in load_file()?.servers {
        s.managed = true;
        // Start with recorded targets, then overlay live presence below
        by_name.insert(s.name.clone(), s);
    }

    if let Ok(specs) = known_mcp_target_specs() {
        for spec in specs {
            if !spec.config_path.exists() {
                continue;
            }
            let entries = match spec.format {
                McpConfigFormat::McpServersJson => parse_json_mcp_file(&spec.config_path),
                McpConfigFormat::CodexToml => parse_codex_mcp_file(&spec.config_path),
            };
            for (name, disc) in entries {
                let slot = by_name.entry(name.clone()).or_insert_with(|| McpServer {
                    id: format!("discovered:{name}"),
                    name: name.clone(),
                    transport: disc.transport,
                    command: disc.command,
                    args: disc.args,
                    env: disc.env,
                    url: disc.url,
                    targets: McpTargets::new(),
                    managed: false,
                });
                slot.targets.insert(spec.id.to_string(), true);
            }
        }
    }

    Ok(by_name.into_values().collect())
}

/// Turns an MCP server on/off for a single tool. If the server was only
/// discovered on disk (not yet in `~/.agent-hub/mcp.json`), it is automatically
/// adopted into agent-hub's registry first so its definition is preserved.
pub fn set_presence(name: &str, tool_id: &str, on: bool) -> anyhow::Result<McpServer> {
    let all = list_servers()?;
    let current = all
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("MCP 服务器不存在: {name}"))?;

    let dir = crate::home_dir()?;
    let mut file = load_file_in(&dir)?;
    let idx = if let Some(i) = file.servers.iter().position(|s| s.name == name) {
        i
    } else {
        let adopted = McpServer {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: current.name,
            transport: current.transport,
            command: current.command,
            args: current.args,
            env: current.env,
            url: current.url,
            targets: current.targets,
            managed: true,
        };
        file.servers.push(adopted);
        file.servers.len() - 1
    };

    file.servers[idx].targets.insert(tool_id.to_string(), on);
    let updated = file.servers[idx].clone();
    save_file_in(&dir, &file)?;
    sync_all_to_tools(&[])?;
    Ok(updated)
}

/// The fields a caller supplies when adding or editing a server. `id` is
/// assigned by the store on add, so it isn't part of the input.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerInput {
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_targets")]
    pub targets: McpTargets,
}

fn validate(input: &McpServerInput) -> anyhow::Result<()> {
    if input.name.trim().is_empty() {
        anyhow::bail!("MCP 服务器名称不能为空");
    }
    match input.transport {
        McpTransport::Stdio => {
            if input.command.trim().is_empty() {
                anyhow::bail!("stdio 传输方式必须填写启动命令");
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            if input.url.trim().is_empty() {
                anyhow::bail!("http/sse 传输方式必须填写 URL");
            }
        }
    }
    Ok(())
}

pub fn add_server(input: McpServerInput) -> anyhow::Result<McpServer> {
    add_server_in(&crate::home_dir()?, input)
}

fn add_server_in(dir: &Path, input: McpServerInput) -> anyhow::Result<McpServer> {
    validate(&input)?;
    let mut file = load_file_in(dir)?;
    if file.servers.iter().any(|s| s.name == input.name) {
        anyhow::bail!("已存在同名 MCP 服务器: {}", input.name);
    }
    let server = McpServer {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name: input.name,
        transport: input.transport,
        command: input.command,
        args: input.args,
        env: input.env,
        url: input.url,
        targets: input.targets,
        managed: true,
    };
    file.servers.push(server.clone());
    save_file_in(dir, &file)?;
    Ok(server)
}

pub fn update_server(id: &str, input: McpServerInput) -> anyhow::Result<McpServer> {
    update_server_in(&crate::home_dir()?, id, input)
}

fn update_server_in(dir: &Path, id: &str, input: McpServerInput) -> anyhow::Result<McpServer> {
    validate(&input)?;
    let mut file = load_file_in(dir)?;

    // Support editing a discovered server (`id == "discovered:<name>"`) by
    // adopting it into `mcp.json` on save.
    let discovered_name = id.strip_prefix("discovered:");
    if file
        .servers
        .iter()
        .any(|s| s.name == input.name && s.id != id && Some(s.name.as_str()) != discovered_name)
    {
        anyhow::bail!("已存在同名 MCP 服务器: {}", input.name);
    }

    if let Some(entry) = file
        .servers
        .iter_mut()
        .find(|s| s.id == id || Some(s.name.as_str()) == discovered_name)
    {
        entry.name = input.name;
        entry.transport = input.transport;
        entry.command = input.command;
        entry.args = input.args;
        entry.env = input.env;
        entry.url = input.url;
        entry.targets = input.targets;
        entry.managed = true;
        let updated = entry.clone();
        save_file_in(dir, &file)?;
        return Ok(updated);
    }

    if discovered_name.is_some() {
        let server = McpServer {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: input.name,
            transport: input.transport,
            command: input.command,
            args: input.args,
            env: input.env,
            url: input.url,
            targets: input.targets,
            managed: true,
        };
        file.servers.push(server.clone());
        save_file_in(dir, &file)?;
        return Ok(server);
    }

    anyhow::bail!("MCP 服务器不存在: {id}")
}

pub fn delete_server(id: &str) -> anyhow::Result<()> {
    delete_server_in(&crate::home_dir()?, id)
}

fn delete_server_in(dir: &Path, id: &str) -> anyhow::Result<()> {
    let mut file = load_file_in(dir)?;
    let before = file.servers.len();
    file.servers.retain(|s| s.id != id);
    if file.servers.len() == before && !id.starts_with("discovered:") {
        anyhow::bail!("MCP 服务器不存在: {id}");
    }
    save_file_in(dir, &file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("agent-hub-test-mcp-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn stdio_input(name: &str) -> McpServerInput {
        McpServerInput {
            name: name.into(),
            transport: McpTransport::Stdio,
            command: "npx".into(),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            env: vec![],
            url: String::new(),
            targets: default_targets(),
        }
    }

    #[test]
    fn add_list_update_delete_roundtrip() {
        let dir = TempDir::new();
        let s = add_server_in(&dir.0, stdio_input("context7")).unwrap();
        assert_eq!(load_file_in(&dir.0).unwrap().servers.len(), 1);

        let mut edit = stdio_input("context7");
        edit.args = vec!["-y".into(), "@upstash/context7-mcp@latest".into()];
        update_server_in(&dir.0, &s.id, edit).unwrap();
        let reloaded = &load_file_in(&dir.0).unwrap().servers[0];
        assert_eq!(
            reloaded.args.last().unwrap(),
            "@upstash/context7-mcp@latest"
        );

        delete_server_in(&dir.0, &s.id).unwrap();
        assert!(load_file_in(&dir.0).unwrap().servers.is_empty());
    }

    #[test]
    fn rejects_duplicate_names() {
        let dir = TempDir::new();
        add_server_in(&dir.0, stdio_input("dup")).unwrap();
        let err = add_server_in(&dir.0, stdio_input("dup")).unwrap_err();
        assert!(err.to_string().contains("同名"));
    }

    #[test]
    fn stdio_requires_command() {
        let dir = TempDir::new();
        let mut input = stdio_input("bad");
        input.command = String::new();
        let err = add_server_in(&dir.0, input).unwrap_err();
        assert!(err.to_string().contains("命令"));
    }

    #[test]
    fn http_requires_url() {
        let dir = TempDir::new();
        let input = McpServerInput {
            name: "remote".into(),
            transport: McpTransport::Http,
            command: String::new(),
            args: vec![],
            env: vec![],
            url: String::new(),
            targets: default_targets(),
        };
        let err = add_server_in(&dir.0, input).unwrap_err();
        assert!(err.to_string().contains("URL"));
    }
}
