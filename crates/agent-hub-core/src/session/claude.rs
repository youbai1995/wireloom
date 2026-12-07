//! Claude Code stores each session as a JSONL file under
//! `~/.claude/projects/<encoded-cwd>/<session-uuid>.jsonl`. Every line is one
//! event: `type` is `user`/`assistant`/`summary`/`mode`/… The session id is
//! the file stem, which is exactly what `claude --resume <id>` wants.

use super::{truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn projects_dir() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(".claude").join("projects"))
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    let Some(root) = projects_dir() else {
        return Ok(Vec::new());
    };
    let Ok(project_dirs) = std::fs::read_dir(&root) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for project in project_dirs.filter_map(|e| e.ok()) {
        let dir = project.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.filter_map(|e| e.ok()) {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(summary) = parse_summary(&path) {
                out.push(summary);
            }
        }
    }
    Ok(out)
}

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    let path = find_session_file(session_id)
        .ok_or_else(|| anyhow::anyhow!("Claude 会话不存在: {session_id}"))?;
    let summary = parse_summary(&path)
        .ok_or_else(|| anyhow::anyhow!("解析 Claude 会话失败: {session_id}"))?;
    let content = std::fs::read_to_string(&path)?;

    let mut messages = Vec::new();
    for line in content.lines() {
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
        let text = match ty {
            "user" => extract_text(v.pointer("/message/content")),
            "assistant" => extract_text(v.pointer("/message/content")),
            _ => None,
        };
        if let Some(text) = text {
            let text = text.trim().to_string();
            if !text.is_empty() {
                messages.push(SessionMessage {
                    role: ty.to_string(),
                    text,
                    timestamp: ts,
                });
            }
        }
    }

    Ok(SessionDetail { summary, messages })
}

fn find_session_file(session_id: &str) -> Option<PathBuf> {
    let root = projects_dir()?;
    let wanted = format!("{session_id}.jsonl");
    let project_dirs = std::fs::read_dir(&root).ok()?;
    for project in project_dirs.filter_map(|e| e.ok()) {
        let candidate = project.path().join(&wanted);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn parse_summary(path: &Path) -> Option<SessionSummary> {
    let content = std::fs::read_to_string(path).ok()?;

    let mut title: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut created: Option<String> = None;
    let mut updated: Option<String> = None;
    let mut tokens = TokenStats::default();
    let mut message_count = 0usize;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if let Some(ts) = v.get("timestamp").and_then(|x| x.as_str()) {
            if created.is_none() {
                created = Some(ts.to_string());
            }
            updated = Some(ts.to_string());
        }
        if cwd.is_none() {
            if let Some(c) = v.get("cwd").and_then(|x| x.as_str()) {
                cwd = Some(c.to_string());
            }
        }

        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            "user" => {
                message_count += 1;
                if title.is_none() {
                    if let Some(t) = extract_text(v.pointer("/message/content")) {
                        let t = t.trim();
                        // Skip synthetic/tool-result prompts (they start with a
                        // tag like `<command-name>` or are pure tool output).
                        if !t.is_empty() && !t.starts_with('<') {
                            title = Some(truncate(t, 80));
                        }
                    }
                }
            }
            "assistant" => {
                message_count += 1;
                if let Some(m) = v.pointer("/message/model").and_then(|x| x.as_str()) {
                    model = Some(m.to_string());
                }
                if let Some(u) = v.pointer("/message/usage") {
                    tokens.input += field(u, "input_tokens");
                    tokens.output += field(u, "output_tokens");
                    tokens.cache_read += field(u, "cache_read_input_tokens");
                    tokens.cache_creation += field(u, "cache_creation_input_tokens");
                }
            }
            _ => {}
        }
    }

    tokens.total = tokens.input + tokens.output + tokens.cache_read + tokens.cache_creation;

    Some(SessionSummary {
        agent_id: "claude-code".to_string(),
        session_id: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string(),
        title: title.unwrap_or_else(|| "(无标题会话)".to_string()),
        cwd,
        model,
        created_at: created,
        updated_at: updated,
        message_count,
        tokens,
        file_path: path.display().to_string(),
    })
}

fn field(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(0)
}

/// Buckets every assistant turn's per-message `usage` by the UTC date of its
/// timestamp, across all sessions.
pub fn accumulate_daily(map: &mut std::collections::BTreeMap<String, super::TokenStats>) {
    let Some(root) = projects_dir() else {
        return;
    };
    let Ok(project_dirs) = std::fs::read_dir(&root) else {
        return;
    };
    for project in project_dirs.filter_map(|e| e.ok()) {
        let dir = project.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.filter_map(|e| e.ok()) {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            accumulate_file(&path, map);
        }
    }
}

fn accumulate_file(path: &Path, map: &mut std::collections::BTreeMap<String, super::TokenStats>) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|x| x.as_str()) != Some("assistant") {
            continue;
        }
        let Some(date) = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(super::local_date)
        else {
            continue;
        };
        let Some(u) = v.pointer("/message/usage") else {
            continue;
        };
        let input = field(u, "input_tokens");
        let output = field(u, "output_tokens");
        let cache_read = field(u, "cache_read_input_tokens");
        let cache_creation = field(u, "cache_creation_input_tokens");
        let total = input + output + cache_read + cache_creation;
        super::add_day(map, &date, input, output, cache_read, cache_creation, total);
    }
}

/// `message.content` is either a plain string or an array of content blocks
/// (`text`/`thinking`/`tool_use`/`tool_result`); we keep only the human-
/// readable `text` blocks.
fn extract_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut buf = String::new();
            for block in blocks {
                if block.get("type").and_then(|x| x.as_str()) == Some("text") {
                    if let Some(t) = block.get("text").and_then(|x| x.as_str()) {
                        if !buf.is_empty() {
                            buf.push('\n');
                        }
                        buf.push_str(t);
                    }
                }
            }
            (!buf.is_empty()).then_some(buf)
        }
        _ => None,
    }
}
