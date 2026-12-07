//! Codex writes each session as a "rollout" JSONL file under
//! `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`. The first line is
//! a `session_meta` record (session id, cwd, model provider, created-at); the
//! rest are `response_item` (messages) and `event_msg` (task/token events).
//! Cumulative token totals live in the *last* `token_count` event.
//! `codex resume <uuid>` reopens the session.

use super::{truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn sessions_dir() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(".codex").join("sessions"))
}

/// Recursively collects every `*.jsonl` rollout file under the sessions root.
fn collect_rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            collect_rollouts(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    let Some(root) = sessions_dir() else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    collect_rollouts(&root, &mut files);

    let mut out = Vec::new();
    for path in files {
        if let Some(summary) = parse_summary(&path) {
            out.push(summary);
        }
    }
    Ok(out)
}

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    let path = find_session_file(session_id)
        .ok_or_else(|| anyhow::anyhow!("Codex 会话不存在: {session_id}"))?;
    let summary =
        parse_summary(&path).ok_or_else(|| anyhow::anyhow!("解析 Codex 会话失败: {session_id}"))?;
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
        if v.get("type").and_then(|x| x.as_str()) != Some("response_item") {
            continue;
        }
        let payload = v.get("payload");
        if payload.and_then(|p| p.get("type")).and_then(|x| x.as_str()) != Some("message") {
            continue;
        }
        let role = payload
            .and_then(|p| p.get("role"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(text) = extract_text(payload.and_then(|p| p.get("content"))) else {
            continue;
        };
        let text = text.trim().to_string();
        // Skip the synthetic environment/permission preambles Codex injects.
        if text.is_empty() || text.starts_with('<') {
            continue;
        }
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        messages.push(SessionMessage {
            role: role.to_string(),
            text,
            timestamp: ts,
        });
    }

    Ok(SessionDetail { summary, messages })
}

fn find_session_file(session_id: &str) -> Option<PathBuf> {
    let root = sessions_dir()?;
    let mut files = Vec::new();
    collect_rollouts(&root, &mut files);
    files.into_iter().find(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .map(|stem| stem.ends_with(session_id))
            .unwrap_or(false)
    })
}

fn parse_summary(path: &Path) -> Option<SessionSummary> {
    let content = std::fs::read_to_string(path).ok()?;

    let mut session_id: Option<String> = None;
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

        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            "session_meta" => {
                let payload = v.get("payload");
                session_id = payload
                    .and_then(|p| p.get("session_id"))
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                cwd = payload
                    .and_then(|p| p.get("cwd"))
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                model = payload
                    .and_then(|p| p.get("model").or_else(|| p.get("model_provider")))
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
            }
            "response_item" => {
                let payload = v.get("payload");
                if payload.and_then(|p| p.get("type")).and_then(|x| x.as_str()) != Some("message") {
                    continue;
                }
                let role = payload
                    .and_then(|p| p.get("role"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if role != "user" && role != "assistant" {
                    continue;
                }
                message_count += 1;
                if role == "user" && title.is_none() {
                    if let Some(t) = extract_text(payload.and_then(|p| p.get("content"))) {
                        let t = t.trim();
                        if !t.is_empty() && !t.starts_with('<') {
                            title = Some(truncate(t, 80));
                        }
                    }
                }
            }
            "event_msg" => {
                let payload = v.get("payload");
                if payload.and_then(|p| p.get("type")).and_then(|x| x.as_str())
                    == Some("token_count")
                {
                    // Cumulative totals — the last one seen wins.
                    if let Some(usage) = payload.and_then(|p| p.pointer("/info/total_token_usage"))
                    {
                        tokens.input = field(usage, "input_tokens");
                        tokens.output = field(usage, "output_tokens");
                        tokens.cache_read = field(usage, "cached_input_tokens");
                        tokens.total = field(usage, "total_tokens");
                    }
                }
            }
            _ => {}
        }
    }

    if tokens.total == 0 {
        tokens.total = tokens.input + tokens.output;
    }

    // Fall back to the uuid embedded in the filename if no session_meta.
    let session_id = session_id.or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| stem.rsplit_once('-').map(|(_, uuid)| uuid.to_string()))
    })?;

    Some(SessionSummary {
        agent_id: "codex".to_string(),
        session_id,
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

/// Codex records a *cumulative* `total_token_usage` in each `token_count`
/// event, so per-day usage is the delta between consecutive events, bucketed
/// by the (UTC) date of the later event. Processed per rollout file.
pub fn accumulate_daily(map: &mut std::collections::BTreeMap<String, super::TokenStats>) {
    let Some(root) = sessions_dir() else {
        return;
    };
    let mut files = Vec::new();
    collect_rollouts(&root, &mut files);
    for path in files {
        accumulate_file(&path, map);
    }
}

fn accumulate_file(path: &Path, map: &mut std::collections::BTreeMap<String, super::TokenStats>) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    // Previous cumulative totals within this file: (input, output, cache_read, total).
    let mut prev = (0u64, 0u64, 0u64, 0u64);
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|x| x.as_str()) != Some("event_msg") {
            continue;
        }
        let payload = v.get("payload");
        if payload.and_then(|p| p.get("type")).and_then(|x| x.as_str()) != Some("token_count") {
            continue;
        }
        let Some(usage) = payload.and_then(|p| p.pointer("/info/total_token_usage")) else {
            continue;
        };
        let Some(date) = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(super::local_date)
        else {
            continue;
        };
        let cur = (
            field(usage, "input_tokens"),
            field(usage, "output_tokens"),
            field(usage, "cached_input_tokens"),
            field(usage, "total_tokens"),
        );
        // saturating_sub guards against any non-monotonic reset within a file.
        let input = cur.0.saturating_sub(prev.0);
        let output = cur.1.saturating_sub(prev.1);
        let cache_read = cur.2.saturating_sub(prev.2);
        let total = cur.3.saturating_sub(prev.3);
        super::add_day(map, &date, input, output, cache_read, 0, total);
        prev = cur;
    }
}

/// Codex message content is an array of blocks like `input_text`/`output_text`;
/// pull out their `text`.
fn extract_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut buf = String::new();
            for block in blocks {
                if let Some(t) = block.get("text").and_then(|x| x.as_str()) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(t);
                }
            }
            (!buf.is_empty()).then_some(buf)
        }
        _ => None,
    }
}
