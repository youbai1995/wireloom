//! Google Antigravity (`~/.gemini/antigravity-cli/brain` &
//! `~/.gemini/antigravity/brain`) session history and token usage reader.
//!
//! Both Antigravity CLI (`agy`) and Antigravity Desktop store conversation
//! transcripts under `<brain>/<session-id>/.system_generated/logs/transcript_full.jsonl`.
//! Steps are indexed by `step_index`; rewritten steps keep the latest record.

use super::{
    add_day, local_date, truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats,
};
use crate::cli_manager::CliTool;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn gemini_root() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(".gemini"))
}

fn brain_dirs() -> Vec<PathBuf> {
    let Some(root) = gemini_root() else {
        return Vec::new();
    };
    [
        "antigravity-cli/brain",
        "antigravity/brain",
        "antigravity-ide/brain",
        "antigravity-acp/brain",
    ]
    .into_iter()
    .map(|rel| root.join(rel))
    .filter(|p| p.is_dir())
    .collect()
}

pub fn is_available() -> bool {
    !brain_dirs().is_empty()
        || crate::cli_manager::AntigravityTool.detect().is_some()
        || crate::desktop_apps::detect_antigravity_desktop().is_some()
}

fn is_valid_session_id(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn collect_transcript_files() -> Vec<(String, PathBuf)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for brain in brain_dirs() {
        let Ok(entries) = std::fs::read_dir(&brain) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let Ok(file_name) = entry.file_name().into_string() else {
                continue;
            };
            if !is_valid_session_id(&file_name) {
                continue;
            }
            let transcript = entry
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript_full.jsonl");
            if !transcript.is_file() {
                continue;
            }
            if seen.insert(file_name.clone()) {
                out.push((file_name, transcript));
            }
        }
    }
    out
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    Ok(collect_transcript_files()
        .into_iter()
        .filter_map(|(id, path)| parse_transcript_file(&id, &path).map(|d| d.summary))
        .collect())
}

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    for (id, path) in collect_transcript_files() {
        if id == session_id {
            if let Some(detail) = parse_transcript_file(&id, &path) {
                return Ok(detail);
            }
        }
    }
    anyhow::bail!("Antigravity 会话不存在: {session_id}")
}

pub fn accumulate_daily(map: &mut BTreeMap<String, TokenStats>) {
    for (id, path) in collect_transcript_files() {
        let Some(parsed) = parse_transcript_file(&id, &path) else {
            continue;
        };
        let t = &parsed.summary.tokens;
        if t.total == 0 {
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

fn strip_user_request_envelope(raw: &str) -> String {
    for (open, close) in [
        ("<USER_REQUEST>", "</USER_REQUEST>"),
        ("<user_request>", "</user_request>"),
    ] {
        if let Some(start) = raw.find(open) {
            let after_open = &raw[start + open.len()..];
            if let Some(end) = after_open.find(close) {
                return after_open[..end].trim().to_string();
            }
            return after_open.trim().to_string();
        }
    }
    raw.trim().to_string()
}

fn extract_content_string(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(text) = v.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                parts.push(s.to_string());
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn parse_file_uri_to_path(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("file:///") {
        // On Windows `file:///d:/foo` or `file:///C:/foo` has drive letter at index 0
        if rest.as_bytes().get(1) == Some(&b':') {
            return Some(rest.replace('/', "\\"));
        }
        return Some(format!("/{rest}"));
    }
    if !trimmed.is_empty() && !trimmed.contains("://") {
        return Some(trimmed.to_string());
    }
    None
}

fn parse_transcript_file(session_id: &str, path: &Path) -> Option<SessionDetail> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_transcript_str(session_id, path, &raw)
}

fn parse_transcript_str(session_id: &str, path: &Path, raw: &str) -> Option<SessionDetail> {
    let mut steps: BTreeMap<u64, Value> = BTreeMap::new();
    let mut fallback_idx = 1_000_000_000u64;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let idx = v.get("step_index").and_then(Value::as_u64).unwrap_or_else(|| {
            fallback_idx += 1;
            fallback_idx
        });
        steps.insert(idx, v);
    }

    if steps.is_empty() {
        return None;
    }

    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut tokens = TokenStats::default();
    let mut messages = Vec::new();

    for (_, v) in steps {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        let source = v.get("source").and_then(Value::as_str).unwrap_or("");
        let status = v.get("status").and_then(Value::as_str).unwrap_or("DONE");

        if let Some(ts) = v
            .get("created_at")
            .or_else(|| v.get("timestamp"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if created_at.is_none() {
                created_at = Some(ts.to_string());
            }
            updated_at = Some(ts.to_string());
        }

        if cwd.is_none() {
            if let Some(uris) = v.get("workspace_uris").and_then(Value::as_array) {
                for u in uris {
                    if let Some(s) = u.as_str().and_then(parse_file_uri_to_path) {
                        cwd = Some(s);
                        break;
                    }
                }
            } else if let Some(c) = v
                .get("cwd")
                .or_else(|| v.get("Cwd"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                cwd = Some(c.trim().to_string());
            }
        }

        if let Some(m) = v
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("unknown"))
        {
            model = Some(m.to_string());
        }

        let raw_content = extract_content_string(v.get("content"));
        if model.is_none() {
            if let Some(pos) = raw_content.find("Model Selection from ") {
                let after = &raw_content[pos + "Model Selection from ".len()..];
                if let Some((_, to_part)) = after.split_once(" to ") {
                    let candidate = to_part
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_end_matches('.');
                    if !candidate.is_empty() {
                        model = Some(candidate.to_string());
                    }
                }
            }
        }

        if status == "DONE" {
            let input = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let output = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cache_read = v
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_write = v
                .get("cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if input > 0 || output > 0 || cache_read > 0 || cache_write > 0 {
                tokens.input += input;
                tokens.output += output;
                tokens.cache_read += cache_read;
                tokens.cache_creation += cache_write;
                tokens.total += input + output + cache_read + cache_write;
            }
        }

        let ts = v
            .get("created_at")
            .or_else(|| v.get("timestamp"))
            .and_then(Value::as_str)
            .map(str::to_string);

        if ty == "USER_INPUT" {
            let cleaned = strip_user_request_envelope(&raw_content);
            if !cleaned.is_empty() {
                if first_user.is_none() {
                    first_user = Some(cleaned.clone());
                }
                messages.push(SessionMessage {
                    role: "user".to_string(),
                    text: cleaned,
                    timestamp: ts,
                });
            }
        } else if ty == "PLANNER_RESPONSE"
            || (source == "MODEL" && !matches!(ty, "GENERIC" | "CHECKPOINT" | "SYSTEM_MESSAGE"))
        {
            let cleaned = raw_content.trim().to_string();
            if !cleaned.is_empty() {
                messages.push(SessionMessage {
                    role: "assistant".to_string(),
                    text: cleaned,
                    timestamp: ts,
                });
            }
        }
    }

    if messages.is_empty() && tokens.total == 0 {
        return None;
    }

    let title = first_user
        .map(|s| truncate(&s, 80))
        .unwrap_or_else(|| session_id.to_string());

    Some(SessionDetail {
        summary: SessionSummary {
            agent_id: "antigravity".to_string(),
            session_id: session_id.to_string(),
            title,
            cwd,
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
    fn parses_agy_transcript_dedupes_step_index_and_strips_user_request() {
        let raw = concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-20T10:00:00Z","workspace_uris":["file:///D:/vscodeProjects/agent-hub"],"content":"<USER_REQUEST>\nSay fixture reply only\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","created_at":"2026-11-20T10:00:01Z","content":"partial"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-20T10:00:02Z","model":"gemini-4-argon","input_tokens":80,"cache_read_tokens":20,"output_tokens":12,"content":"fixture reply"}"#,
            "\n"
        );
        let detail =
            parse_transcript_str("sess-agy-1", Path::new("transcript_full.jsonl"), raw).unwrap();
        assert_eq!(detail.summary.session_id, "sess-agy-1");
        assert_eq!(detail.summary.title, "Say fixture reply only");
        assert_eq!(
            detail.summary.cwd.as_deref(),
            Some("D:\\vscodeProjects\\agent-hub")
        );
        assert_eq!(detail.summary.model.as_deref(), Some("gemini-4-argon"));
        assert_eq!(detail.summary.tokens.input, 80);
        assert_eq!(detail.summary.tokens.cache_read, 20);
        assert_eq!(detail.summary.tokens.output, 12);
        assert_eq!(detail.summary.tokens.total, 112);
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(detail.messages[0].text, "Say fixture reply only");
        assert_eq!(detail.messages[1].text, "fixture reply");
    }
}
