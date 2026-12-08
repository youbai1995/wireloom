//! Gemini CLI (`~/.gemini/tmp/<project-hash>/chats/session-*.{json,jsonl}`)
//! session history and token usage reader.
//!
//! Supports both the legacy single-JSON session format (`session-*.json`) and
//! the newer JSONL event format (`session-*.jsonl`).

use super::{add_day, local_date, truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn gemini_root() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(".gemini"))
}

fn tmp_dir() -> Option<PathBuf> {
    let dir = gemini_root()?.join("tmp");
    dir.is_dir().then_some(dir)
}

pub fn is_available() -> bool {
    use crate::cli_manager::CliTool;
    tmp_dir().is_some() || crate::cli_manager::GeminiCliTool.detect().is_some()
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    let Some(root) = tmp_dir() else {
        return Ok(Vec::new());
    };
    Ok(collect_session_files(&root)
        .into_iter()
        .filter_map(|p| parse_file(&p).map(|d| d.summary))
        .collect())
}

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    let root = tmp_dir().ok_or_else(|| anyhow::anyhow!("Gemini CLI 会话目录不存在"))?;
    let path = collect_session_files(&root)
        .into_iter()
        .find_map(|p| {
            let parsed = parse_file(&p)?;
            (parsed.summary.session_id == session_id).then_some((p, parsed))
        });
    match path {
        Some((_, detail)) => Ok(detail),
        None => anyhow::bail!("Gemini CLI 会话不存在: {session_id}"),
    }
}

pub fn accumulate_daily(map: &mut BTreeMap<String, TokenStats>) {
    let Some(root) = tmp_dir() else {
        return;
    };
    for path in collect_session_files(&root) {
        let Some(parsed) = parse_file(&path) else {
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
        add_day(map, &day, t.input, t.output, t.cache_read, 0, t.total);
    }
}

fn collect_session_files(tmp_root: &Path) -> Vec<PathBuf> {
    let Ok(projects) = std::fs::read_dir(tmp_root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for proj in projects.filter_map(|e| e.ok()) {
        let chats = proj.path().join("chats");
        if !chats.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&chats) else {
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
            let is_session = name.starts_with("session-")
                && matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("json") | Some("jsonl")
                );
            if is_session {
                files.push(path);
            }
        }
    }
    files
}

fn parse_file(path: &Path) -> Option<SessionDetail> {
    let raw = std::fs::read_to_string(path).ok()?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("jsonl") => parse_jsonl(path, &raw),
        Some("json") => parse_json(path, &raw),
        _ => None,
    }
}

fn extract_content_text(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                parts.push(s.to_string());
            } else if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                parts.push(text.to_string());
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn accumulate_gemini_tokens(dst: &mut TokenStats, tokens: &Value) {
    let input = tokens.get("input").and_then(|x| x.as_u64()).unwrap_or(0);
    let out_base = tokens.get("output").and_then(|x| x.as_u64()).unwrap_or(0);
    let thoughts = tokens.get("thoughts").and_then(|x| x.as_u64()).unwrap_or(0);
    let tool = tokens.get("tool").and_then(|x| x.as_u64()).unwrap_or(0);
    let cached = tokens.get("cached").and_then(|x| x.as_u64()).unwrap_or(0);
    let output = out_base + thoughts + tool;
    let total = tokens
        .get("total")
        .and_then(|x| x.as_u64())
        .unwrap_or(input + output);

    dst.input += input;
    dst.output += output;
    dst.cache_read += cached;
    dst.total += total;
}

fn parse_json(path: &Path, raw: &str) -> Option<SessionDetail> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let fallback_id = path.file_stem()?.to_string_lossy().to_string();
    let session_id = root
        .get("sessionId")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&fallback_id)
        .to_string();
    let created_at = root
        .get("startTime")
        .and_then(|x| x.as_str())
        .map(str::to_string);
    let updated_at = root
        .get("lastUpdated")
        .and_then(|x| x.as_str())
        .map(str::to_string)
        .or_else(|| created_at.clone());
    let summary_title = root
        .get("summary")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut messages = Vec::new();
    let mut tokens = TokenStats::default();
    let mut model = None;
    let mut first_user = None;

    if let Some(arr) = root.get("messages").and_then(|x| x.as_array()) {
        for msg in arr {
            let ty = msg.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let ts = msg
                .get("timestamp")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                if !m.is_empty() {
                    model = Some(m.to_string());
                }
            }
            if let Some(t) = msg.get("tokens") {
                accumulate_gemini_tokens(&mut tokens, t);
            }
            let role = match ty {
                "user" => "user",
                "gemini" | "model" | "assistant" => "assistant",
                _ => continue,
            };
            let text = extract_content_text(msg.get("content")).trim().to_string();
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
    }

    if messages.is_empty() {
        return None;
    }

    let title = summary_title
        .or(first_user)
        .map(|s| truncate(&s, 80))
        .unwrap_or_else(|| session_id.clone());

    Some(SessionDetail {
        summary: SessionSummary {
            agent_id: "gemini-cli".to_string(),
            session_id,
            title,
            cwd: None,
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

fn parse_jsonl(path: &Path, raw: &str) -> Option<SessionDetail> {
    let fallback_id = path.file_stem()?.to_string_lossy().to_string();
    let mut session_id = fallback_id;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut summary_title: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut model: Option<String> = None;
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
        if let Some(sid) = v.get("sessionId").and_then(|x| x.as_str()) {
            if !sid.is_empty() {
                session_id = sid.to_string();
            }
        }
        if let Some(st) = v.get("startTime").and_then(|x| x.as_str()) {
            if created_at.is_none() {
                created_at = Some(st.to_string());
            }
        }
        if let Some(lu) = v.get("lastUpdated").and_then(|x| x.as_str()) {
            updated_at = Some(lu.to_string());
        }
        if let Some(sum) = v.get("summary").and_then(|x| x.as_str()) {
            if !sum.trim().is_empty() {
                summary_title = Some(sum.trim().to_string());
            }
        }
        if let Some(ts) = v.get("timestamp").and_then(|x| x.as_str()) {
            if created_at.is_none() {
                created_at = Some(ts.to_string());
            }
            updated_at = Some(ts.to_string());
        }
        if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
            if !m.is_empty() {
                model = Some(m.to_string());
            }
        }
        if let Some(t) = v.get("tokens") {
            accumulate_gemini_tokens(&mut tokens, t);
        }

        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let role = match ty {
            "user" => "user",
            "gemini" | "model" | "assistant" => "assistant",
            _ => continue,
        };
        let text = extract_content_text(v.get("content")).trim().to_string();
        if text.is_empty() {
            continue;
        }
        if role == "user" && first_user.is_none() {
            first_user = Some(text.clone());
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

    if messages.is_empty() {
        return None;
    }

    let title = summary_title
        .or(first_user)
        .map(|s| truncate(&s, 80))
        .unwrap_or_else(|| session_id.clone());

    Some(SessionDetail {
        summary: SessionSummary {
            agent_id: "gemini-cli".to_string(),
            session_id,
            title,
            cwd: None,
            model,
            created_at: created_at.clone(),
            updated_at: updated_at.or(created_at),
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
    fn parses_legacy_gemini_json_session_and_tokens() {
        let raw = r#"{
            "sessionId": "gem-123",
            "startTime": "2026-11-20T10:00:00Z",
            "lastUpdated": "2026-11-20T10:05:00Z",
            "messages": [
                {"type": "user", "content": "Explain Cargo workspaces", "timestamp": "2026-11-20T10:00:01Z"},
                {"type": "gemini", "model": "gemini-2.5-pro", "content": "A workspace shares one Cargo.lock.", "timestamp": "2026-11-20T10:00:05Z", "tokens": {"input": 1000, "output": 200, "cached": 300, "thoughts": 50, "tool": 10, "total": 1260}}
            ]
        }"#;
        let detail = parse_json(Path::new("session-2026-11-20-gem.json"), raw).unwrap();
        assert_eq!(detail.summary.session_id, "gem-123");
        assert_eq!(detail.summary.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(detail.summary.tokens.input, 1000);
        assert_eq!(detail.summary.tokens.output, 260);
        assert_eq!(detail.summary.tokens.cache_read, 300);
        assert_eq!(detail.summary.tokens.total, 1260);
        assert_eq!(detail.messages.len(), 2);
    }

    #[test]
    fn parses_modern_gemini_jsonl_session() {
        let raw = concat!(
            r#"{"type":"session_metadata","sessionId":"gem-jsonl-1","startTime":"2026-11-21T08:00:00Z"}"#, "\n",
            r#"{"type":"user","content":[{"text":"Hello Gemini"}],"timestamp":"2026-11-21T08:00:01Z"}"#, "\n",
            r#"{"type":"gemini","model":"gemini-3-flash","content":"Hi there!","timestamp":"2026-11-21T08:00:03Z"}"#, "\n",
            r#"{"type":"message_update","tokens":{"input":500,"output":40,"cached":100,"thoughts":10,"tool":0,"total":550},"lastUpdated":"2026-11-21T08:00:04Z"}"#, "\n"
        );
        let detail = parse_jsonl(Path::new("session-2026-11-21-abc.jsonl"), raw).unwrap();
        assert_eq!(detail.summary.session_id, "gem-jsonl-1");
        assert_eq!(detail.summary.title, "Hello Gemini");
        assert_eq!(detail.summary.tokens.input, 500);
        assert_eq!(detail.summary.tokens.output, 50);
        assert_eq!(detail.summary.tokens.total, 550);
        assert_eq!(detail.messages.len(), 2);
    }
}
