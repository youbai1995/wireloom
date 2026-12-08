//! Writes agent-hub's enabled MCP servers into each tool's native
//! config, and removes the ones it manages when they're disabled/deleted.
//!
//! The contract mirrors `config_inject`: agent-hub owns exactly the server
//! names present in its own registry. On every sync it first strips all of
//! those names from the tool's config, then re-writes the subset enabled
//! for that tool. Any server the user added to the tool by hand (a name
//! not in agent-hub's registry) is left untouched.

use super::{McpServer, McpTransport};
use crate::config_inject::backup_before_edit;
use serde_json::{json, Map, Value};
use std::path::Path;
use toml_edit::{value, Array, DocumentMut, Item, Table, Value as TomlValue};

/// Syncs into Claude Code's `~/.claude.json` (`mcpServers` object).
pub fn sync_claude_mcp(config_file: &Path, servers: &[McpServer]) -> anyhow::Result<()> {
    sync_claude_mcp_removing(config_file, servers, &[])
}

/// Syncs into Claude Code's `~/.claude.json` (`mcpServers` object), also
/// stripping any server names in `removed`.
pub fn sync_claude_mcp_removing(
    config_file: &Path,
    servers: &[McpServer],
    removed: &[&str],
) -> anyhow::Result<()> {
    sync_json_mcp_removing(config_file, "claude-code", servers, removed)
}

/// Syncs into any JSON config file that stores servers under a top-level
/// `"mcpServers"` object (Claude Code, Claude Desktop, Cursor, Trae, …).
pub fn sync_json_mcp_removing(
    config_file: &Path,
    tool_id: &str,
    servers: &[McpServer],
    removed: &[&str],
) -> anyhow::Result<()> {
    backup_before_edit(config_file)?;

    let mut root: Value = if config_file.exists() {
        let raw = std::fs::read_to_string(config_file)?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)?
        }
    } else {
        json!({})
    };
    if !root.is_object() {
        anyhow::bail!(
            "{} is not a JSON object; refusing to merge",
            config_file.display()
        );
    }

    let obj = root.as_object_mut().unwrap();
    let mcp = obj.entry("mcpServers").or_insert_with(|| json!({}));
    if !mcp.is_object() {
        *mcp = json!({});
    }
    let mcp = mcp.as_object_mut().unwrap();

    for name in removed {
        mcp.remove(*name);
    }
    for s in servers {
        mcp.remove(&s.name);
    }
    for s in servers
        .iter()
        .filter(|s| s.targets.get(tool_id).copied().unwrap_or(false))
    {
        // Antigravity (`agy`) supports stdio and Streamable HTTP (`http`),
        // and rejects `sse` entries in `mcp_config.json`.
        if tool_id == "antigravity" && s.transport == McpTransport::Sse {
            continue;
        }
        mcp.insert(s.name.clone(), json_entry(s));
    }

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(config_file, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

fn json_entry(s: &McpServer) -> Value {
    match s.transport {
        McpTransport::Stdio => {
            let mut entry = Map::new();
            entry.insert("command".into(), json!(s.command));
            if !s.args.is_empty() {
                entry.insert("args".into(), json!(s.args));
            }
            if !s.env.is_empty() {
                let env: Map<String, Value> = s
                    .env
                    .iter()
                    .map(|e| (e.key.clone(), json!(e.value)))
                    .collect();
                entry.insert("env".into(), Value::Object(env));
            }
            Value::Object(entry)
        }
        McpTransport::Http | McpTransport::Sse => {
            let mut entry = Map::new();
            let ty = if s.transport == McpTransport::Http {
                "http"
            } else {
                "sse"
            };
            entry.insert("type".into(), json!(ty));
            entry.insert("url".into(), json!(s.url));
            Value::Object(entry)
        }
    }
}

/// Syncs into Codex's `~/.codex/config.toml` (`[mcp_servers.*]` tables).
pub fn sync_codex_mcp(config_file: &Path, servers: &[McpServer]) -> anyhow::Result<()> {
    sync_codex_mcp_removing(config_file, servers, &[])
}

/// Syncs into Codex's `~/.codex/config.toml` (`[mcp_servers.*]` tables), also
/// stripping any server names in `removed` (used when a managed server was
/// deleted or renamed).
pub fn sync_codex_mcp_removing(
    config_file: &Path,
    servers: &[McpServer],
    removed: &[&str],
) -> anyhow::Result<()> {
    backup_before_edit(config_file)?;

    let raw = if config_file.exists() {
        std::fs::read_to_string(config_file)?
    } else {
        String::new()
    };
    let mut doc = raw.parse::<DocumentMut>()?;

    let table = doc
        .entry("mcp_servers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("mcp_servers is not a table"))?;

    for name in removed {
        table.remove(*name);
    }
    for s in servers {
        table.remove(&s.name);
    }
    for s in servers
        .iter()
        .filter(|s| s.targets.get("codex").copied().unwrap_or(false))
    {
        table.insert(&s.name, Item::Table(codex_entry(s)));
    }

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(config_file, doc.to_string())?;
    Ok(())
}

fn codex_entry(s: &McpServer) -> Table {
    let mut t = Table::new();
    match s.transport {
        McpTransport::Stdio => {
            t["command"] = value(s.command.clone());
            if !s.args.is_empty() {
                let mut arr = Array::new();
                for a in &s.args {
                    arr.push(a.as_str());
                }
                t["args"] = value(arr);
            }
            if !s.env.is_empty() {
                let mut env = toml_edit::InlineTable::new();
                for e in &s.env {
                    env.insert(&e.key, TomlValue::from(e.value.clone()));
                }
                t["env"] = value(env);
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            t["url"] = value(s.url.clone());
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_config::EnvVar;
    use crate::mcp::McpTargets;
    use std::fs;

    fn both_on() -> McpTargets {
        let mut m = McpTargets::new();
        m.insert("claude-code".into(), true);
        m.insert("codex".into(), true);
        m
    }

    fn stdio(name: &str, targets: McpTargets) -> McpServer {
        McpServer {
            id: name.into(),
            name: name.into(),
            transport: McpTransport::Stdio,
            command: "npx".into(),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            env: vec![EnvVar {
                key: "TOKEN".into(),
                value: "abc".into(),
            }],
            url: String::new(),
            targets,
            managed: true,
        }
    }

    #[test]
    fn claude_writes_enabled_and_preserves_user_servers() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-claude-mcp-{}.json",
            uuid::Uuid::new_v4()
        ));
        fs::write(
            &tmp,
            r#"{"mcpServers":{"user-own":{"command":"foo"}},"other":1}"#,
        )
        .unwrap();

        sync_claude_mcp(&tmp, &[stdio("context7", both_on())]).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["other"], 1);
        assert_eq!(root["mcpServers"]["user-own"]["command"], "foo");
        assert_eq!(root["mcpServers"]["context7"]["command"], "npx");
        assert_eq!(root["mcpServers"]["context7"]["env"]["TOKEN"], "abc");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn claude_skips_server_disabled_for_it() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-claude-mcp-off-{}.json",
            uuid::Uuid::new_v4()
        ));
        let _ = fs::remove_file(&tmp);
        let mut off = McpTargets::new();
        off.insert("claude-code".into(), false);
        off.insert("codex".into(), true);
        sync_claude_mcp(&tmp, &[stdio("context7", off)]).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert!(root["mcpServers"].get("context7").is_none());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn claude_removing_from_registry_removes_from_config() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-claude-mcp-rm-{}.json",
            uuid::Uuid::new_v4()
        ));
        let _ = fs::remove_file(&tmp);
        sync_claude_mcp(&tmp, &[stdio("context7", both_on())]).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["context7"]["command"], "npx");

        sync_claude_mcp_removing(&tmp, &[], &["context7"]).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert!(root["mcpServers"].get("context7").is_none());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn codex_removing_from_registry_removes_from_config() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-mcp-rm-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let _ = fs::remove_file(&tmp);
        sync_codex_mcp(&tmp, &[stdio("context7", both_on())]).unwrap();

        sync_codex_mcp_removing(&tmp, &[], &["context7"]).unwrap();
        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(doc["mcp_servers"].get("context7").is_none());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn codex_writes_enabled_and_preserves_unrelated() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-mcp-{}.toml",
            uuid::Uuid::new_v4()
        ));
        fs::write(
            &tmp,
            "keep = \"me\"\n[mcp_servers.user-own]\ncommand = \"foo\"\n",
        )
        .unwrap();

        sync_codex_mcp(&tmp, &[stdio("context7", both_on())]).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["keep"].as_str(), Some("me"));
        assert_eq!(
            doc["mcp_servers"]["user-own"]["command"].as_str(),
            Some("foo")
        );
        assert_eq!(
            doc["mcp_servers"]["context7"]["command"].as_str(),
            Some("npx")
        );
        assert_eq!(
            doc["mcp_servers"]["context7"]["env"]["TOKEN"].as_str(),
            Some("abc")
        );
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn codex_skips_server_disabled_for_it() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-mcp-off-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let _ = fs::remove_file(&tmp);
        let mut off = McpTargets::new();
        off.insert("claude-code".into(), true);
        off.insert("codex".into(), false);
        sync_codex_mcp(&tmp, &[stdio("context7", off)]).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(doc
            .get("mcp_servers")
            .map_or(true, |t| t.get("context7").is_none()));
        let _ = fs::remove_file(&tmp);
    }
}
