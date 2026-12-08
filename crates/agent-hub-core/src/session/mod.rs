//! Reads local conversation history that CLI / desktop agents leave on disk
//! (Claude Code's `~/.claude/projects/**/*.jsonl`, Codex's
//! `~/.codex/sessions/**/*.jsonl`, DeepSeek Harness's `~/.dsh/sessions`,
//! Gemini CLI's `~/.gemini/tmp/*/chats/session-*.{json,jsonl}`, and
//! OpenClaw's `~/.openclaw/agents/*/sessions/*.jsonl`), turning each session
//! file into a compact summary for the "会话历史" list, an expandable detail
//! view, and the CLI args needed to resume that exact session in a fresh
//! terminal when supported.

mod antigravity;
mod claude;
mod codex;
mod dsh;
mod gemini;
mod openclaw;

use crate::cli_manager::CliTool;
use serde::Serialize;

/// Metadata for a session-capable agent surfaced in "会话历史" and "数据看板".
#[derive(Debug, Clone, Serialize)]
pub struct SessionAgentInfo {
    pub id: String,
    pub display_name: String,
    pub installed: bool,
    pub can_resume_in_terminal: bool,
}

/// Lists all session-capable agents detected on this machine.
pub fn list_session_agents() -> Vec<SessionAgentInfo> {
    let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    let has_dir = |name: &str| home.as_ref().is_some_and(|h| h.join(name).is_dir());

    let claude_cli = crate::cli_manager::ClaudeCodeTool.detect().is_some();
    let claude_installed = claude_cli || has_dir(".claude");

    let codex_cli = crate::cli_manager::CodexTool.detect().is_some();
    let codex_desktop = crate::desktop_apps::detect_codex_desktop().is_some();
    let codex_installed = codex_cli || codex_desktop || has_dir(".codex");
    let codex_label = if codex_cli && codex_desktop {
        "Codex (CLI / 桌面版)"
    } else if codex_desktop && !codex_cli {
        "Codex 桌面版"
    } else {
        "Codex"
    };

    let agy_cli = crate::cli_manager::AntigravityTool.detect().is_some();
    let agy_desktop = crate::desktop_apps::detect_antigravity_desktop().is_some();
    let agy_installed = antigravity::is_available();
    let agy_label = if agy_cli && agy_desktop {
        "Antigravity (CLI / 桌面版)"
    } else if agy_desktop && !agy_cli {
        "Antigravity 桌面版"
    } else {
        "Antigravity"
    };

    let dsh_installed = dsh::is_available();
    let gemini_installed = gemini::is_available();
    let openclaw_installed = openclaw::is_available();

    let mut out = vec![
        SessionAgentInfo {
            id: "claude-code".to_string(),
            display_name: "Claude Code".to_string(),
            installed: claude_installed,
            can_resume_in_terminal: claude_cli,
        },
        SessionAgentInfo {
            id: "codex".to_string(),
            display_name: codex_label.to_string(),
            installed: codex_installed,
            can_resume_in_terminal: codex_cli,
        },
        SessionAgentInfo {
            id: "antigravity".to_string(),
            display_name: agy_label.to_string(),
            installed: agy_installed,
            can_resume_in_terminal: agy_cli,
        },
        SessionAgentInfo {
            id: "deepseek-harness".to_string(),
            display_name: "DeepSeek Harness".to_string(),
            installed: dsh_installed,
            can_resume_in_terminal: false,
        },
        SessionAgentInfo {
            id: "gemini-cli".to_string(),
            display_name: "Gemini CLI".to_string(),
            installed: gemini_installed,
            can_resume_in_terminal: false,
        },
        SessionAgentInfo {
            id: "openclaw".to_string(),
            display_name: "OpenClaw".to_string(),
            installed: openclaw_installed,
            can_resume_in_terminal: false,
        },
    ];

    if out.iter().any(|a| a.installed) {
        out.retain(|a| a.installed);
    } else {
        out.truncate(2);
    }
    out
}

/// Aggregate token usage across a whole session. All counts are best-effort:
/// a field a given agent doesn't record simply stays `0`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TokenStats {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub total: u64,
}

/// One row in the session-history list.
#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub agent_id: String,
    pub session_id: String,
    /// First real user prompt, truncated — used as the list title.
    pub title: String,
    /// Working directory the session ran in (its "project").
    pub cwd: Option<String>,
    pub model: Option<String>,
    /// ISO-8601 timestamps; sort lexicographically (ISO sorts chronologically).
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub message_count: usize,
    pub tokens: TokenStats,
    pub file_path: String,
}

/// One rendered turn in the detail view.
#[derive(Debug, Clone, Serialize)]
pub struct SessionMessage {
    pub role: String,
    pub text: String,
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub messages: Vec<SessionMessage>,
}

/// One day's aggregated token usage, for the statistics dashboard.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DailyUsage {
    /// `YYYY-MM-DD` in the machine's local timezone.
    pub date: String,
    pub tokens: TokenStats,
}

/// Per-day token usage for the given agent (`"claude-code"` | `"codex"` |
/// `"deepseek-harness"` | `"gemini-cli"` | `"openclaw"` | `"all"`), oldest day
/// first.
pub fn daily_usage(agent_id: &str) -> anyhow::Result<Vec<DailyUsage>> {
    let mut map: std::collections::BTreeMap<String, TokenStats> = std::collections::BTreeMap::new();
    match agent_id {
        "claude-code" => claude::accumulate_daily(&mut map),
        "codex" => codex::accumulate_daily(&mut map),
        "antigravity" => antigravity::accumulate_daily(&mut map),
        "deepseek-harness" => dsh::accumulate_daily(&mut map),
        "gemini-cli" => gemini::accumulate_daily(&mut map),
        "openclaw" => openclaw::accumulate_daily(&mut map),
        "all" => {
            claude::accumulate_daily(&mut map);
            codex::accumulate_daily(&mut map);
            antigravity::accumulate_daily(&mut map);
            dsh::accumulate_daily(&mut map);
            gemini::accumulate_daily(&mut map);
            openclaw::accumulate_daily(&mut map);
        }
        other => anyhow::bail!("unsupported agent: {other}"),
    }
    Ok(map
        .into_iter()
        .map(|(date, tokens)| DailyUsage { date, tokens })
        .collect())
}

/// Adds one turn's token counts into a given day's bucket, keeping `total` in
/// sync. Shared by all agents' `accumulate_daily`.
pub(crate) fn add_day(
    map: &mut std::collections::BTreeMap<String, TokenStats>,
    date: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
    total: u64,
) {
    let entry = map.entry(date.to_string()).or_default();
    entry.input += input;
    entry.output += output;
    entry.cache_read += cache_read;
    entry.cache_creation += cache_creation;
    entry.total += total;
}

/// Converts an agent's RFC-3339 UTC timestamp (e.g.
/// `"2026-08-11T11:06:17.235Z"`) into the local-time calendar date
/// (`YYYY-MM-DD`), so the dashboard buckets usage by the user's own day
/// boundaries rather than UTC's.
pub(crate) fn local_date(ts: &str) -> Option<String> {
    use chrono::{DateTime, Local};
    let parsed = DateTime::parse_from_rfc3339(ts).ok()?;
    Some(parsed.with_timezone(&Local).format("%Y-%m-%d").to_string())
}

/// Lists every session for the given agent, newest first.
pub fn list_sessions(agent_id: &str) -> anyhow::Result<Vec<SessionSummary>> {
    let mut list = match agent_id {
        "claude-code" => claude::list()?,
        "codex" => codex::list()?,
        "antigravity" => antigravity::list()?,
        "deepseek-harness" => dsh::list()?,
        "gemini-cli" => gemini::list()?,
        "openclaw" => openclaw::list()?,
        other => anyhow::bail!("unsupported agent: {other}"),
    };
    list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

    let mut seen = std::collections::HashSet::new();
    list.retain(|s| seen.insert(s.session_id.clone()));

    Ok(list)
}

/// Parses a single session's full message history for the detail view.
pub fn get_session_detail(agent_id: &str, session_id: &str) -> anyhow::Result<SessionDetail> {
    match agent_id {
        "claude-code" => claude::detail(session_id),
        "codex" => codex::detail(session_id),
        "antigravity" => antigravity::detail(session_id),
        "deepseek-harness" => dsh::detail(session_id),
        "gemini-cli" => gemini::detail(session_id),
        "openclaw" => openclaw::detail(session_id),
        other => anyhow::bail!("unsupported agent: {other}"),
    }
}

/// The extra CLI args that make the agent resume this exact session when
/// launched in a terminal (see `terminal::launch_terminal`).
pub fn resume_args(agent_id: &str, session_id: &str) -> anyhow::Result<Vec<String>> {
    match agent_id {
        "claude-code" => Ok(vec!["--resume".to_string(), session_id.to_string()]),
        "codex" => Ok(vec!["resume".to_string(), session_id.to_string()]),
        "antigravity" => Ok(vec![format!("--conversation={session_id}")]),
        other => anyhow::bail!("该工具暂不支持在外部终端直接恢复会话: {other}"),
    }
}

/// Shared helper: cap a title/preview string at `max` chars (by char, not
/// byte, so we never split a multibyte UTF-8 sequence) and collapse newlines.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max).collect();
        format!("{cut}…")
    }
}
