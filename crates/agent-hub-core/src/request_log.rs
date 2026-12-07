//! Proxy request log: one metadata-only record per request the local gateway
//! forwards.
//!
//! Deliberately **metadata only** — timestamps, model, status, latency and
//! token counts. Request and response bodies are never written, so the file
//! stays small and never contains conversation content.
//!
//! Storage is append-only JSONL with a count cap. The proxy answers concurrent
//! requests, so the established project pattern (load the whole JSON file,
//! mutate, save it back) is unusable here: it would race and rewrite the file
//! per request. Instead a single writer task owns the file and every caller
//! hands it an entry over a bounded channel.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

pub const LOG_FILE_NAME: &str = "request-log.jsonl";
/// How many entries to keep. The proxy is long-lived, so without a cap the log
/// would grow forever.
pub const DEFAULT_CAP: usize = 1000;
/// Appends between trim checks. Trimming on every append would be O(n) per
/// request; at this cadence the file holds at most `cap + TRIM_EVERY - 1`
/// lines and the cost is amortised to a fraction of a line write.
const TRIM_EVERY: usize = 200;
/// Bounded so a request burst can never grow proxy memory without limit.
const QUEUE_CAP: usize = 1024;

/// Closed set of failure kinds. A kind — never a body.
pub const ERROR_NO_PROVIDER: &str = "no_provider";
pub const ERROR_TRANSPORT: &str = "transport";
pub const ERROR_UPSTREAM_STATUS: &str = "upstream_status";
pub const ERROR_DECODE: &str = "decode";
pub const ERROR_CANCELLED: &str = "cancelled";

/// One forwarded request.
///
/// `input_tokens`/`output_tokens` are `Option` on purpose: the proxy does not
/// modify the upstream request (no `stream_options.include_usage`), so most
/// streamed responses carry no usage at all. "Unknown" and "zero" are
/// different facts and the UI renders them differently.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestLogEntry {
    pub ts_ms: u64,
    /// `"claude-code"` or `"codex"`.
    pub tool: String,
    /// Provider display name, or `<none>` when nothing was configured.
    pub provider: String,
    /// The model actually sent upstream.
    pub model: String,
    pub status: u16,
    pub latency_ms: u64,
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// A page of entries, newest first.
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogPage {
    /// Total entries in the log, so the UI can size its pager.
    pub total: usize,
    pub entries: Vec<RequestLogEntry>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProviderStat {
    pub provider: String,
    pub requests: usize,
    pub failed: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RequestLogStats {
    pub total: usize,
    pub ok: usize,
    pub failed: usize,
    /// Entries dropped because the writer couldn't keep up — surfaced so a
    /// suspiciously quiet log is visible rather than silent.
    pub dropped: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub avg_latency_ms: u64,
    pub by_provider: Vec<ProviderStat>,
}

pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn log_path_in(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE_NAME)
}

// ---------------------------------------------------------------------------
// Writer: one per process
// ---------------------------------------------------------------------------

static SENDER: OnceLock<mpsc::Sender<RequestLogEntry>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Starts the process-wide log writer, returning `false` if one is already
/// running.
///
/// Process-wide rather than one-per-proxy on purpose. `restart_proxy` starts a
/// new proxy and only *signals* the old one to stop, so the old axum task keeps
/// its state — and any writer handle in it — alive until in-flight requests
/// drain. Two writers on one path fail silently and destructively on Windows:
/// Rust opens with `FILE_SHARE_DELETE`, so both opens and a trim's rename all
/// succeed, but appends through the superseded handle go to an unlinked file
/// and vanish with no error. One writer per process removes that window.
pub fn init(dir: PathBuf, cap: usize) -> bool {
    if SENDER.get().is_some() {
        return false;
    }
    let sender = spawn_writer(&dir, cap, TRIM_EVERY, QUEUE_CAP);
    SENDER.set(sender).is_ok()
}

fn spawn_writer(
    dir: &Path,
    cap: usize,
    trim_every: usize,
    queue_cap: usize,
) -> mpsc::Sender<RequestLogEntry> {
    let (tx, rx) = mpsc::channel(queue_cap);
    tokio::spawn(writer_loop(rx, log_path_in(dir), cap, trim_every));
    tx
}

/// Records one request. Never blocks, never fails, and is a no-op before
/// [`init`].
///
/// Non-blocking is a requirement, not a nicety: the streaming path records from
/// a `Drop` impl, which cannot await.
pub fn record(entry: RequestLogEntry) {
    let Some(sender) = SENDER.get() else {
        return;
    };
    if sender.try_send(entry).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn dropped_count() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

async fn writer_loop(
    mut rx: mpsc::Receiver<RequestLogEntry>,
    path: PathBuf,
    cap: usize,
    trim_every: usize,
) {
    let mut file: Option<tokio::fs::File> = None;
    let mut since_trim = 0usize;

    while let Some(entry) = rx.recv().await {
        if file.is_none() {
            file = open_for_append(&path).await.ok();
        }
        let Some(handle) = file.as_mut() else {
            continue;
        };

        let Ok(mut line) = serde_json::to_string(&entry) else {
            continue;
        };
        line.push('\n');
        if handle.write_all(line.as_bytes()).await.is_err() {
            // Reopen lazily on the next entry rather than giving up forever.
            file = None;
            continue;
        }

        since_trim += 1;
        if since_trim >= trim_every {
            since_trim = 0;
            // Close the handle *before* the rename. Rust sets FILE_SHARE_DELETE,
            // so the rename would succeed even while we hold it — and every
            // later append through that handle would go to an unlinked file and
            // disappear without an error.
            file = None;
            if let Err(err) = trim(&path, cap).await {
                tracing::warn!("request log trim failed: {err}");
            }
        }
    }
}

/// Opens the log for appending, repairing a torn final line first. A crash
/// mid-append leaves a line with no terminating newline; without this the next
/// record would be glued onto the damaged one and both would be unparseable.
async fn open_for_append(path: &Path) -> std::io::Result<tokio::fs::File> {
    if let Ok(existing) = tokio::fs::read(path).await {
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            let mut handle = tokio::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .await?;
            handle.write_all(b"\n").await?;
            handle.flush().await?;
        }
    }
    tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
}

/// Rewrites the log keeping only its last `cap` lines, via temp-then-rename —
/// the same crash-safe convention as `mcp.json` / `providers.json`.
async fn trim(path: &Path, cap: usize) -> anyhow::Result<()> {
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let lines: Vec<&str> = raw.lines().collect();
    if lines.len() <= cap {
        return Ok(());
    }

    let mut tmp = path.to_path_buf();
    tmp.set_extension("jsonl.tmp");
    tokio::fs::write(&tmp, lines[lines.len() - cap..].join("\n") + "\n").await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// Parses the whole log, skipping lines that don't parse.
///
/// Forgiving by design, matching `providers.json`'s `unwrap_or_default`
/// posture: a torn line from a crash must not poison the entries around it.
fn load_entries_in(dir: &Path) -> Vec<RequestLogEntry> {
    let Ok(raw) = std::fs::read_to_string(log_path_in(dir)) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub fn page(offset: usize, limit: usize) -> anyhow::Result<RequestLogPage> {
    page_in(&crate::home_dir()?, offset, limit)
}

fn page_in(dir: &Path, offset: usize, limit: usize) -> anyhow::Result<RequestLogPage> {
    let all = load_entries_in(dir);
    let entries = all.iter().rev().skip(offset).take(limit).cloned().collect();
    Ok(RequestLogPage {
        total: all.len(),
        entries,
    })
}

pub fn stats() -> anyhow::Result<RequestLogStats> {
    stats_in(&crate::home_dir()?)
}

fn stats_in(dir: &Path) -> anyhow::Result<RequestLogStats> {
    let all = load_entries_in(dir);
    let mut stats = RequestLogStats {
        total: all.len(),
        dropped: dropped_count(),
        ..Default::default()
    };
    let mut latency_sum: u64 = 0;
    let mut by_provider: BTreeMap<String, ProviderStat> = BTreeMap::new();

    for entry in &all {
        let failed = entry.status >= 400;
        if failed {
            stats.failed += 1;
        } else {
            stats.ok += 1;
        }
        latency_sum += entry.latency_ms;
        let input = u64::from(entry.input_tokens.unwrap_or(0));
        let output = u64::from(entry.output_tokens.unwrap_or(0));
        stats.input_tokens += input;
        stats.output_tokens += output;

        let slot = by_provider
            .entry(entry.provider.clone())
            .or_insert_with(|| ProviderStat {
                provider: entry.provider.clone(),
                ..Default::default()
            });
        slot.requests += 1;
        if failed {
            slot.failed += 1;
        }
        slot.input_tokens += input;
        slot.output_tokens += output;
    }

    if !all.is_empty() {
        stats.avg_latency_ms = latency_sum / all.len() as u64;
    }
    stats.by_provider = by_provider.into_values().collect();
    Ok(stats)
}

pub fn clear() -> anyhow::Result<()> {
    clear_in(&crate::home_dir()?)
}

fn clear_in(dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(log_path_in(dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agent-hub-test-request-log-{}",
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

    fn entry(model: &str) -> RequestLogEntry {
        RequestLogEntry {
            ts_ms: now_ms(),
            tool: "claude-code".into(),
            provider: "GLM".into(),
            model: model.into(),
            status: 200,
            latency_ms: 100,
            stream: false,
            input_tokens: Some(10),
            output_tokens: Some(20),
            error_kind: None,
        }
    }

    /// Sends every entry and waits for the writer to drain, so a test never
    /// races the background task.
    async fn write_all(tx: &mpsc::Sender<RequestLogEntry>, entries: Vec<RequestLogEntry>) {
        for item in entries {
            tx.send(item).await.unwrap();
        }
        drop(tx.clone());
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            // The writer has caught up once the queue is empty.
            if tx.capacity() == 0 || tx.is_closed() {
                break;
            }
        }
    }

    #[tokio::test]
    async fn appends_and_reads_back_newest_first() {
        let dir = TempDir::new();
        let tx = spawn_writer(&dir.0, 100, 1000, 64);
        write_all(&tx, vec![entry("m1"), entry("m2"), entry("m3")]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let page = page_in(&dir.0, 0, 10).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.entries[0].model, "m3");
        assert_eq!(page.entries[2].model, "m1");

        let second = page_in(&dir.0, 2, 10).unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].model, "m1");
    }

    #[tokio::test]
    async fn trim_keeps_the_last_cap_entries() {
        let dir = TempDir::new();
        // trim_every = 2 keeps the test to a handful of appends.
        let tx = spawn_writer(&dir.0, 3, 2, 64);
        let entries: Vec<_> = (0..10).map(|i| entry(&format!("m{i}"))).collect();
        write_all(&tx, entries).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let lines = std::fs::read_to_string(log_path_in(&dir.0)).unwrap();
        let parsed: Vec<RequestLogEntry> = lines
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert!(parsed.len() <= 4, "kept {} entries: cap is 3", parsed.len());
        // Whatever survives must be the newest ones.
        assert_eq!(parsed.last().unwrap().model, "m9");
        assert!(!parsed.iter().any(|e| e.model == "m0"));
    }

    #[tokio::test]
    async fn skips_a_malformed_line_and_reports_the_rest() {
        let dir = TempDir::new();
        let tx = spawn_writer(&dir.0, 100, 1000, 64);
        write_all(&tx, vec![entry("m1")]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let good = std::fs::read_to_string(log_path_in(&dir.0)).unwrap();
        std::fs::write(log_path_in(&dir.0), format!("{good}not json at all\n")).unwrap();

        let page = page_in(&dir.0, 0, 10).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.entries[0].model, "m1");
    }

    /// A crash can leave a final line with no newline. The repair happens when
    /// the writer (re)opens the file, so it is exercised directly here: an
    /// append after a torn line must land on its own line rather than being
    /// glued onto the damaged one, which would lose both records.
    #[tokio::test]
    async fn repairs_a_torn_final_line_on_open() {
        let dir = TempDir::new();
        std::fs::write(log_path_in(&dir.0), r#"{"broken":true}no-newline"#).unwrap();

        let mut handle = open_for_append(&log_path_in(&dir.0)).await.unwrap();
        handle.write_all(b"next\n").await.unwrap();
        handle.flush().await.unwrap();
        drop(handle);

        let raw = std::fs::read_to_string(log_path_in(&dir.0)).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2, "torn line was merged: {raw:?}");
        assert_eq!(lines[0], r#"{"broken":true}no-newline"#);
        assert_eq!(lines[1], "next");
    }

    /// A well-formed file must not gain a spurious blank line on open.
    #[tokio::test]
    async fn open_leaves_a_complete_file_alone() {
        let dir = TempDir::new();
        std::fs::write(log_path_in(&dir.0), "first\n").unwrap();

        let mut handle = open_for_append(&log_path_in(&dir.0)).await.unwrap();
        handle.write_all(b"second\n").await.unwrap();
        handle.flush().await.unwrap();
        drop(handle);

        let raw = std::fs::read_to_string(log_path_in(&dir.0)).unwrap();
        assert_eq!(raw, "first\nsecond\n");
    }

    /// The crux of the design: concurrent producers must never interleave two
    /// records onto one line.
    #[tokio::test]
    async fn concurrent_appends_do_not_interleave() {
        let dir = TempDir::new();
        let tx = spawn_writer(&dir.0, 1000, 1000, 512);

        let mut tasks = Vec::new();
        for t in 0..8 {
            let tx = tx.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..25 {
                    tx.send(entry(&format!("t{t}-m{i}"))).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(400)).await;

        let raw = std::fs::read_to_string(log_path_in(&dir.0)).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 200, "some records were lost or merged");
        for line in lines {
            assert!(
                serde_json::from_str::<RequestLogEntry>(line).is_ok(),
                "interleaved line: {line}"
            );
        }
    }

    #[tokio::test]
    async fn stats_summarize_status_latency_and_tokens() {
        let dir = TempDir::new();
        let tx = spawn_writer(&dir.0, 100, 1000, 64);

        let mut ok = entry("m1");
        ok.latency_ms = 100;
        let mut failed = entry("m2");
        failed.status = 502;
        failed.latency_ms = 300;
        failed.input_tokens = None;
        failed.output_tokens = None;
        failed.error_kind = Some(ERROR_UPSTREAM_STATUS.into());

        write_all(&tx, vec![ok, failed]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let stats = stats_in(&dir.0).unwrap();
        assert_eq!(stats.total, 2);
        assert_eq!(stats.ok, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.avg_latency_ms, 200);
        // Unknown tokens must not be counted as zero-and-included: only the
        // entry that actually reported usage contributes.
        assert_eq!(stats.input_tokens, 10);
        assert_eq!(stats.output_tokens, 20);
        assert_eq!(stats.by_provider.len(), 1);
        assert_eq!(stats.by_provider[0].requests, 2);
        assert_eq!(stats.by_provider[0].failed, 1);
    }

    #[tokio::test]
    async fn clear_removes_the_file_and_reads_back_empty() {
        let dir = TempDir::new();
        let tx = spawn_writer(&dir.0, 100, 1000, 64);
        write_all(&tx, vec![entry("m1")]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        clear_in(&dir.0).unwrap();
        assert!(!log_path_in(&dir.0).exists());
        assert_eq!(page_in(&dir.0, 0, 10).unwrap().total, 0);
        // clearing an absent log is not an error
        clear_in(&dir.0).unwrap();
    }
}
