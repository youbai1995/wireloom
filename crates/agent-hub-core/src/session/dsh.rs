//! DeepSeek Harness (`~/.dsh`) session history reader.
//!
//! DeepSeek Harness stores session projections in
//! `~/.dsh/storages/session_projcache/sessions/<session-id>.json` and raw
//! append-only event logs in `~/.dsh/sessions/<project>/<session-id>/session.v*.jsonl(.zstd)`.
//! For `.jsonl.zstd` logs, we decompress via Node's built-in `zlib.createZstdDecompress()`
//! when Node is available, and fall back to the JSON projection cache for metadata
//! and token totals.

use super::{truncate, SessionDetail, SessionMessage, SessionSummary, TokenStats};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn dsh_home() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("DSH_HOME") {
        let p = PathBuf::from(custom);
        if p.is_dir() {
            return Some(p);
        }
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    let dir = home.join(".dsh");
    dir.is_dir().then_some(dir)
}

pub fn is_available() -> bool {
    dsh_home().is_some()
        || crate::desktop_apps::detect_deepseek_desktop().is_some()
        || which::which("dsh").is_ok()
}

fn projcache_sessions_dir() -> Option<PathBuf> {
    Some(
        dsh_home()?
            .join("storages")
            .join("session_projcache")
            .join("sessions"),
    )
}

fn sessions_root_dir() -> Option<PathBuf> {
    Some(dsh_home()?.join("sessions"))
}

fn default_model_from_settings() -> Option<String> {
    let settings = dsh_home()?.join("settings.yaml");
    let raw = std::fs::read_to_string(settings).ok()?;
    let mut in_default = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.is_empty() {
            in_default = trimmed.starts_with("agent-default-model:");
            continue;
        }
        if in_default {
            if let Some(rest) = trimmed.strip_prefix("model:") {
                let m = rest.trim().trim_matches('"').trim_matches('\'');
                if !m.is_empty() {
                    return Some(m.to_string());
                }
            }
        }
    }
    None
}

fn ms_to_rfc3339(ms: i64) -> Option<String> {
    use chrono::{TimeZone, Utc};
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.to_rfc3339())
}

fn find_raw_log_in_session_dir(session_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(session_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("session") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd"))
        })
        .collect();
    candidates.sort();
    candidates.pop()
}

fn collect_raw_session_logs(
    root: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) {
    let Ok(projects) = std::fs::read_dir(root) else {
        return;
    };
    for proj in projects.filter_map(|e| e.ok()) {
        let proj_path = proj.path();
        if !proj_path.is_dir() {
            continue;
        }
        let Ok(sessions) = std::fs::read_dir(&proj_path) else {
            continue;
        };
        for sess in sessions.filter_map(|e| e.ok()) {
            let sess_path = sess.path();
            if !sess_path.is_dir() {
                continue;
            }
            let Some(id) = sess_path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                continue;
            };
            if let Some(log) = find_raw_log_in_session_dir(&sess_path) {
                out.insert(id, log);
            }
        }
    }
}

pub fn list() -> anyhow::Result<Vec<SessionSummary>> {
    let mut raw_logs = BTreeMap::new();
    if let Some(root) = sessions_root_dir() {
        collect_raw_session_logs(&root, &mut raw_logs);
    }

    let fallback_model = default_model_from_settings();
    let mut summaries = BTreeMap::new();

    if let Some(cache_dir) = projcache_sessions_dir() {
        if let Ok(entries) = std::fs::read_dir(&cache_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Some(mut summary) = parse_projcache_summary(&path, fallback_model.as_deref()) {
                    if let Some(raw_log) = raw_logs.get(&summary.session_id) {
                        summary.file_path = raw_log.display().to_string();
                    }
                    summaries.insert(summary.session_id.clone(), summary);
                }
            }
        }
    }

    for (session_id, log_path) in raw_logs {
        if summaries.contains_key(&session_id) {
            continue;
        }
        if let Some(summary) = parse_raw_log_summary(&session_id, &log_path, fallback_model.as_deref()) {
            summaries.insert(session_id, summary);
        }
    }

    Ok(summaries.into_values().collect())
}

fn parse_projcache_summary(path: &Path, fallback_model: Option<&str>) -> Option<SessionSummary> {
    let session_id = path.file_stem()?.to_str()?.to_string();
    let content = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&content).ok()?;
    let record = v.get("record")?;
    let identity = record.get("identity");
    let rows = record.get("rows");

    let created_ms = identity
        .and_then(|i| i.get("createdAt"))
        .and_then(|x| x.as_i64());
    let created_at = created_ms.and_then(ms_to_rfc3339);

    let last_msg_ms = rows
        .and_then(|r| r.pointer("/timeContext/val/lastMessageTime"))
        .and_then(|x| x.as_i64())
        .or_else(|| {
            rows.and_then(|r| r.pointer("/sessionListMetadata/val/lastPromptAt"))
                .and_then(|x| x.as_i64())
        })
        .or(created_ms);
    let updated_at = last_msg_ms.and_then(ms_to_rfc3339).or_else(|| {
        std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
    });

    let cwd = rows
        .and_then(|r| r.pointer("/workingDirectory/val"))
        .and_then(|x| x.as_str())
        .or_else(|| identity.and_then(|i| i.get("cwd")).and_then(|x| x.as_str()))
        .map(str::to_string);

    let title_str = rows
        .and_then(|r| r.pointer("/title/val"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            rows.and_then(|r| r.pointer("/titleInput/val/first"))
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
        });
    let title = title_str
        .map(|s| truncate(s, 80))
        .unwrap_or_else(|| "(空白会话)".to_string());

    let model = rows
        .and_then(|r| r.pointer("/modelSelection/val/lastUsed/model"))
        .and_then(|x| x.as_str())
        .or_else(|| {
            rows.and_then(|r| r.pointer("/modelSelection/val/lastUsed"))
                .and_then(|x| x.as_str())
        })
        .or(fallback_model)
        .map(str::to_string);

    let totals = rows.and_then(|r| r.pointer("/tokenUsage/val/totals"));
    let input = totals
        .and_then(|t| t.get("uncachedInputTokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let output = totals
        .and_then(|t| t.get("outputTokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let cache_read = totals
        .and_then(|t| t.get("cacheReadTokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let cache_creation = totals
        .and_then(|t| t.get("cacheWriteTokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let total = input + output + cache_read + cache_creation;

    let turns = rows
        .and_then(|r| r.pointer("/sessionStats/val/turns"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0) as usize;
    let prompt_count = rows
        .and_then(|r| r.pointer("/titleInput/val/count"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0) as usize;
    let message_count = turns.max(prompt_count);

    Some(SessionSummary {
        agent_id: "deepseek-harness".to_string(),
        session_id,
        title,
        cwd,
        model,
        created_at,
        updated_at,
        message_count,
        tokens: TokenStats {
            input,
            output,
            cache_read,
            cache_creation,
            total,
        },
        file_path: path.display().to_string(),
    })
}

fn read_log_lines(log_path: &Path) -> Option<String> {
    let name = log_path.file_name()?.to_str()?;
    if name.ends_with(".jsonl") {
        return std::fs::read_to_string(log_path).ok();
    }
    if name.ends_with(".jsonl.zstd") {
        let script = r#"
const fs = require('fs');
const zlib = require('zlib');
const buf = fs.readFileSync(process.argv[1]);
const offsets = [];
for (let i = 0; i <= buf.length - 4; i++) {
  if (buf[i] === 0x28 && buf[i+1] === 0xb5 && buf[i+2] === 0x2f && buf[i+3] === 0xfd) offsets.push(i);
}
for (let k = 0; k < offsets.length; k++) {
  const slice = buf.subarray(offsets[k], offsets[k+1] || buf.length);
  try { process.stdout.write(zlib.zstdDecompressSync(slice)); } catch (_) {}
}
"#;
        let mut cmd = std::process::Command::new("node");
        cmd.arg("-e").arg(script).arg(log_path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let output = cmd.output().ok()?;
        if output.status.success() {
            return String::from_utf8(output.stdout).ok();
        }
    }
    None
}

fn parse_raw_log_summary(
    session_id: &str,
    log_path: &Path,
    fallback_model: Option<&str>,
) -> Option<SessionSummary> {
    let raw = read_log_lines(log_path)?;
    let mut created_at = None;
    let mut updated_at = None;
    let mut cwd = None;
    let mut title = None;
    let mut message_count = 0usize;

    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if ty == "session" {
            created_at = v
                .get("createdAt")
                .and_then(|x| x.as_i64())
                .and_then(ms_to_rfc3339);
            updated_at = created_at.clone();
            cwd = v.get("cwd").and_then(|x| x.as_str()).map(str::to_string);
            continue;
        }
        if let Some(t) = v.get("time").and_then(|x| x.as_i64()).and_then(ms_to_rfc3339) {
            updated_at = Some(t);
        }
        if ty == "user/message" {
            message_count += 1;
            if title.is_none() {
                if let Some(text) = extract_dsh_message_text(v.get("data")) {
                    let t = text.trim();
                    if !t.is_empty() {
                        title = Some(truncate(t, 80));
                    }
                }
            }
        } else if ty == "assistant/message" {
            message_count += 1;
        }
    }

    Some(SessionSummary {
        agent_id: "deepseek-harness".to_string(),
        session_id: session_id.to_string(),
        title: title.unwrap_or_else(|| "(空白会话)".to_string()),
        cwd,
        model: fallback_model.map(str::to_string),
        created_at,
        updated_at,
        message_count,
        tokens: TokenStats::default(),
        file_path: log_path.display().to_string(),
    })
}

fn extract_dsh_message_text(msg: Option<&Value>) -> Option<String> {
    let msg = msg?;
    let content = msg
        .get("content")
        .or_else(|| msg.pointer("/message/content"))?;
    match content {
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

pub fn detail(session_id: &str) -> anyhow::Result<SessionDetail> {
    let summaries = list()?;
    let summary = summaries
        .into_iter()
        .find(|s| s.session_id == session_id)
        .ok_or_else(|| anyhow::anyhow!("DeepSeek Harness 会话不存在: {session_id}"))?;

    let mut raw_logs = BTreeMap::new();
    if let Some(root) = sessions_root_dir() {
        collect_raw_session_logs(&root, &mut raw_logs);
    }

    let mut messages = Vec::new();
    if let Some(log_path) = raw_logs.get(session_id) {
        if let Some(raw) = read_log_lines(log_path) {
            for line in raw.lines() {
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                let ts = v
                    .get("time")
                    .and_then(|x| x.as_i64())
                    .and_then(ms_to_rfc3339);
                match ty {
                    "user/message" => {
                        if let Some(text) = extract_dsh_message_text(v.get("data")) {
                            let text = text.trim().to_string();
                            if !text.is_empty() {
                                messages.push(SessionMessage {
                                    role: "user".to_string(),
                                    text,
                                    timestamp: ts,
                                });
                            }
                        }
                    }
                    "assistant/message" => {
                        if let Some(text) = extract_dsh_message_text(v.get("data")) {
                            let text = text.trim().to_string();
                            if !text.is_empty() {
                                messages.push(SessionMessage {
                                    role: "assistant".to_string(),
                                    text,
                                    timestamp: ts,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(SessionDetail { summary, messages })
}

pub fn accumulate_daily(map: &mut BTreeMap<String, TokenStats>) {
    let Ok(sessions) = list() else {
        return;
    };
    for s in sessions {
        if s.tokens.total == 0 {
            continue;
        }
        let Some(ts) = s.updated_at.as_deref().or(s.created_at.as_deref()) else {
            continue;
        };
        let Some(date) = super::local_date(ts) else {
            continue;
        };
        super::add_day(
            map,
            &date,
            s.tokens.input,
            s.tokens.output,
            s.tokens.cache_read,
            s.tokens.cache_creation,
            s.tokens.total,
        );
    }
}
