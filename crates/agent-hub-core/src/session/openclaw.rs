//! OpenClaw (`~/.openclaw/agents/<agentId>/sessions/<sessionId>.jsonl`)
//! session history and token usage reader.

use super::{add_day, local_date, truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn openclaw_root() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(".openclaw"))
}

fn agents_dir() -> Option<PathBuf> {
    let dir = openclaw_root()?.join("agents");
    dir.is_dir().then_some(dir)
}

pub fn is_available() -> bool {
    openclaw_root().is_some_and(|d| d.is_dir())
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    let Some(root) = agents_dir() else {
        return Ok(Vec::new());
    };
    Ok(collect_session_files(&root)
        .into_iter()
        .filter_map(|p| parse_jsonl(&p).map(|d| d.summary))
        .collect())
}

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    let root = agents_dir().ok_or_else(|| anyhow::anyhow!("OpenClaw 会话目录不存在"))?;
    let found = collect_session_files(&root).into_iter().find_map(|p| {
        let parsed = parse_jsonl(&p)?;
        (parsed.summary.session_id == session_id).then_some(parsed)
    });
    found.ok_or_else(|| anyhow::anyhow!("OpenClaw 会话不存在: {session_id}"))
}

pub fn accumulate_daily(map: &mut BTreeMap<String, TokenStats>) {
    let Some(root) = agents_dir() else {
        return;
    };
    for path in collect_session_files(&root) {
        let Some(parsed) = parse_jsonl(&path) else {
            continue;
        };
        let t = &parsed.summary.tokens;
        if t.total == 0 && t.input == 0 && t.output == 0 {
            continue;
        }
        let Some(ts) = parsed
            .summary
            .updated_at
            .as_deref()
            .or(parsed.summary.created_at.as_deref())
        else {
            continue;
        };
        let Some(day) = local_date(ts) else {
            continue;
        };
        add_day(
            map,
            &day,
            t.input,
            t.output,
            t.cache_read,
            t.cache_creation,
            t.total,
        );
    }
}

fn collect_session_files(agents_root: &Path) -> Vec<PathBuf> {
    let Ok(agents) = std::fs::read_dir(agents_root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for agent in agents.filter_map(|e| e.ok()) {
        let sessions = agent.path().join("sessions");
        if !sessions.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&sessions) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.contains(".deleted.") || path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            files.push(path);
        }
    }
    files
}

fn extract_message_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for block in arr {
            let ty = block.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if ty == "text" || ty.is_empty() {
                if let Some(text) = block.get("text").and_then(|x| x.as_str()) {
                    parts.push(text.to_string());
                }
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn accumulate_usage(dst: &mut TokenStats, usage: &Value) {
    let input = ["input", "input_tokens", "prompt_tokens"]
        .iter()
        .find_map(|k| usage.get(*k).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let output = ["output", "output_tokens", "completion_tokens"]
        .iter()
        .find_map(|k| usage.get(*k).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let cache_read = ["cacheRead", "cache_read_input_tokens"]
        .iter()
        .find_map(|k| usage.get(*k).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let cache_creation = ["cacheWrite", "cache_creation_input_tokens"]
        .iter()
        .find_map(|k| usage.get(*k).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let total = ["totalTokens", "total_tokens", "total"]
        .iter()
        .find_map(|k| usage.get(*k).and_then(|x| x.as_u64()))
        .unwrap_or(input + output + cache_read + cache_creation);

    dst.input += input;
    dst.output += output;
    dst.cache_read += cache_read;
    dst.cache_creation += cache_creation;
    dst.total += total;
}

fn parse_jsonl(path: &Path) -> Option<SessionDetail> {
    let raw = std::fs::read_to_string(path).ok()?;
    let fallback_id = path.file_stem()?.to_string_lossy().to_string();
    let mut session_id = fallback_id;
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut tokens = TokenStats::default();
    let mut messages = Vec::new();

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        if let Some(ref t) = ts {
            if created_at.is_none() {
                created_at = Some(t.clone());
            }
            updated_at = Some(t.clone());
        }

        if ty == "session" {
            if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                if !id.is_empty() {
                    session_id = id.to_string();
                }
            }
            if let Some(dir) = v.get("cwd").and_then(|x| x.as_str()) {
                if !dir.is_empty() {
                    cwd = Some(dir.to_string());
                }
            }
            continue;
        }

        if ty != "message" {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
            if !m.is_empty() {
                model = Some(m.to_string());
            }
        }
        if let Some(usage) = msg.get("usage") {
            accumulate_usage(&mut tokens, usage);
        }

        let role = match msg.get("role").and_then(|x| x.as_str()).unwrap_or("") {
            "user" => "user",
            "assistant" => "assistant",
            _ => continue,
        };
        let text = extract_message_text(msg.get("content")).trim().to_string();
        if text.is_empty() {
            continue;
        }
        if role == "user" && first_user.is_none() {
            first_user = Some(text.clone());
        }
        messages.push(SessionMessage {
            role: role.to_string(),
            text,
            timestamp: ts,
        });
    }

    if messages.is_empty() {
        return None;
    }

    let title = first_user
        .map(|s| truncate(&s, 80))
        .unwrap_or_else(|| session_id.clone());

    Some(SessionDetail {
        summary: SessionSummary {
            agent_id: "openclaw".to_string(),
            session_id,
            title,
            cwd,
            model,
            created_at,
            updated_at,
            message_count: messages.len(),
            tokens,
            file_path: path.to_string_lossy().to_string(),
        },
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openclaw_session_jsonl_and_ignores_deleted_files() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-openclaw-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let sessions = dir.join("main").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        let active_path = sessions.join("sess-1.jsonl");
        let deleted_path = sessions.join("sess-2.jsonl.deleted.20261120");
        let content = concat!(
            r#"{"type":"session","id":"sess-1","cwd":"D:/proj","timestamp":"2026-11-22T09:00:00Z"}"#, "\n",
            r#"{"type":"message","timestamp":"2026-11-22T09:00:05Z","message":{"role":"user","content":[{"type":"text","text":"Check OpenClaw logs"}]}}"#, "\n",
            r#"{"type":"message","timestamp":"2026-11-22T09:00:10Z","message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Done."}],"usage":{"input":120,"output":30,"cacheRead":20,"totalTokens":170}}}"#, "\n"
        );
        std::fs::write(&active_path, content).unwrap();
        std::fs::write(&deleted_path, content).unwrap();

        let found = collect_session_files(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], active_path);

        let detail = parse_jsonl(&active_path).unwrap();
        assert_eq!(detail.summary.session_id, "sess-1");
        assert_eq!(detail.summary.cwd.as_deref(), Some("D:/proj"));
        assert_eq!(detail.summary.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(detail.summary.tokens.input, 120);
        assert_eq!(detail.summary.tokens.output, 30);
        assert_eq!(detail.summary.tokens.cache_read, 20);
        assert_eq!(detail.summary.tokens.total, 170);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
