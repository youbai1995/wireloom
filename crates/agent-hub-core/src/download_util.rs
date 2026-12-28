use futures_util::StreamExt;
use reqwest::header::CONTENT_RANGE;
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

const MIN_SIZE_FOR_SPLIT: u64 = 8 * 1024 * 1024; // below this, splitting isn't worth the overhead
const CONNECTIONS: u64 = 4;

/// Default unified GitHub mirror repository maintained for WireLoom and
/// standalone community downloads.
/// Overridable via the `WIRELOOM_MIRROR_REPO` environment variable.
pub const DEFAULT_WIRELOOM_MIRROR_REPO: &str = "youbai1995/ai-agent-mirrors";

/// Domestic GitHub Release acceleration prefixes tried before raw `github.com`
/// so large (90–250 MB) release assets don't stall or reset on mainland China
/// networks. Every caller that uses these still verifies cryptographic
/// signatures (Authenticode / codesign) or SHA-256/SHA-512 digests before
/// executing or installing the downloaded payload.
const GHPROXY_PREFIXES: &[(&str, &str)] = &[
    ("GitHub 国内加速 (ghfast.top)", "https://ghfast.top/"),
    ("GitHub 国内加速 (gh-proxy.com)", "https://gh-proxy.com/"),
];

pub fn mirror_repo() -> String {
    std::env::var("WIRELOOM_MIRROR_REPO")
        .or_else(|_| std::env::var("WIRELOOM_ANTIGRAVITY_MIRROR_REPO"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_WIRELOOM_MIRROR_REPO.to_string())
}

/// Expands a `https://github.com/.../releases/download/...` URL into an ordered
/// list of `(label, url)` candidates: user custom prefix (if set), domestic
/// GHProxy acceleration nodes, and finally raw GitHub. Non-GitHub URLs are
/// returned as-is.
pub fn github_release_candidate_urls(raw_url: &str) -> Vec<(String, String)> {
    let trimmed = raw_url.trim();
    if !trimmed.starts_with("https://github.com/") {
        return vec![("直连源".to_string(), trimmed.to_string())];
    }
    let mut out = Vec::new();
    if let Ok(custom_prefix) = std::env::var("WIRELOOM_GITHUB_MIRROR_PREFIX") {
        let p = custom_prefix.trim().trim_end_matches('/');
        if p.starts_with("https://") {
            out.push((
                format!("自定义加速 ({p})"),
                format!("{p}/{trimmed}"),
            ));
        }
    }
    for (label, prefix) in GHPROXY_PREFIXES {
        out.push(((*label).to_string(), format!("{prefix}{trimmed}")));
    }
    out.push(("GitHub 官方源".to_string(), trimmed.to_string()));
    out
}

/// Builds HTTP clients for installer downloads: a direct client first, followed
/// by clients routed through any unique `proxy_url` configured on saved
/// providers in `~/.agent-hub/providers.json`.
pub fn candidate_http_clients(timeout_secs: u64) -> Vec<(String, reqwest::Client)> {
    let mut out = Vec::new();
    if let Ok(direct) = reqwest::Client::builder()
        .user_agent("wireloom-installer")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
    {
        out.push(("直连".to_string(), direct));
    }
    if let Ok(providers) = crate::proxy::list_providers() {
        let mut seen = std::collections::HashSet::new();
        for p in providers {
            let proxy_url = p.proxy_url.trim();
            if !proxy_url.is_empty() && seen.insert(proxy_url.to_string()) {
                if let Ok(proxied) = crate::proxy::build_http_client(
                    Some(proxy_url),
                    Some(std::time::Duration::from_secs(timeout_secs)),
                ) {
                    out.push((format!("代理 ({proxy_url})"), proxied));
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct MirrorAssetInfo {
    pub version: String,
    pub url: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MirrorManifestFile {
    #[serde(default)]
    assets: BTreeMap<String, MirrorManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct MirrorManifestEntry {
    pub version: String,
    pub url: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Resolves an asset from a GitHub Release repository (`repo`, e.g.
/// `"youbai1995/ai-agent-mirrors"`):
/// 1. First checks `manifest.json` via jsDelivr CDN (`fastly.jsdelivr.net`) so
///    mainland China clients get instant metadata without hitting GitHub API
///    rate limits;
/// 2. Falls back to `https://api.github.com/repos/{repo}/releases/latest`.
pub async fn resolve_github_mirror_asset(
    client: &reqwest::Client,
    repo: &str,
    asset_names: &[&str],
) -> anyhow::Result<MirrorAssetInfo> {
    // 1. Try CDN / raw `manifest.json` endpoints first (bypasses GitHub API
    //    60 req/hr unauthenticated rate limit on shared IPs)
    let manifest_urls = [
        format!("https://fastly.jsdelivr.net/gh/{repo}@main/manifest.json"),
        format!("https://ghfast.top/https://raw.githubusercontent.com/{repo}/main/manifest.json"),
        format!("https://gh-proxy.com/https://raw.githubusercontent.com/{repo}/main/manifest.json"),
        format!("https://raw.githubusercontent.com/{repo}/main/manifest.json"),
    ];
    for manifest_url in &manifest_urls {
        if let Ok(resp) = client
            .get(manifest_url)
            .timeout(std::time::Duration::from_secs(6))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(manifest) = resp.json::<MirrorManifestFile>().await {
                    for wanted in asset_names {
                        if let Some(entry) = manifest.assets.get(*wanted) {
                            if !entry.url.trim().is_empty() {
                                return Ok(MirrorAssetInfo {
                                    version: entry.version.trim().to_string(),
                                    url: entry.url.trim().to_string(),
                                    sha256: entry.sha256.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Fall back to GitHub Releases API (`releases/latest`)
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let json: serde_json::Value = client
        .get(&api_url)
        .header("User-Agent", "wireloom-installer")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let tag_version = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches(['v', 'V']).to_string())
        .unwrap_or_else(|| "latest".to_string());

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("Release 缺少 assets 列表"))?;

    for wanted in asset_names {
        if let Some(asset) = assets.iter().find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
        }) {
            let url = asset
                .get("browser_download_url")
                .and_then(|u| u.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Release asset 缺少下载链接"))?
                .to_string();
            let sha256 = asset
                .get("digest")
                .and_then(|d| d.as_str())
                .map(|s| s.trim().strip_prefix("sha256:").unwrap_or(s.trim()).to_string())
                .filter(|s| !s.is_empty());
            return Ok(MirrorAssetInfo {
                version: tag_version,
                url,
                sha256,
            });
        }
    }

    anyhow::bail!("仓库 {repo} 中未找到匹配的安装包 ({})", asset_names.join(" / "))
}

/// Streams `path` from disk and verifies its SHA-256 digest against
/// `expected_hex` (case-insensitive, optional `"sha256:"` prefix).
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let expected = expected_hex
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(expected_hex.trim());
    anyhow::ensure!(!expected.is_empty(), "SHA-256 校验值为空");

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut actual_hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut actual_hex, "{b:02x}");
    }
    anyhow::ensure!(
        actual_hex.eq_ignore_ascii_case(expected),
        "安装包 SHA-256 校验失败：预期 {expected}，实际 {actual_hex}"
    );
    Ok(())
}

/// Formats a byte count into a compact human-readable size (`MB`, `KB`, or `B`).
pub fn format_download_size(bytes: u64) -> String {
    const MB: f64 = 1_048_576.0;
    const KB: f64 = 1024.0;
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a transfer rate in bytes/second (`MB/s`, `KB/s`, or `B/s`).
pub fn format_download_speed(bytes_per_sec: f64) -> String {
    const MB: f64 = 1_048_576.0;
    const KB: f64 = 1024.0;
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    if bytes_per_sec >= 10.0 * MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= MB {
        format!("{:.2} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.0} KB/s", bytes_per_sec / KB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Formats a unified Chinese download progress line with size and transfer speed.
pub fn format_download_progress(downloaded: u64, total: Option<u64>, bytes_per_sec: f64) -> String {
    let speed = format_download_speed(bytes_per_sec);
    if let Some(total) = total.filter(|t| *t > 0) {
        let pct = downloaded.saturating_mul(100).min(total.saturating_mul(100)) / total;
        format!(
            "下载中 {pct}% ({} / {}) · {speed}",
            format_download_size(downloaded),
            format_download_size(total)
        )
    } else {
        format!("下载中 {} · {speed}", format_download_size(downloaded))
    }
}

struct ProgressState {
    started_at: Instant,
    last_sample_at: Instant,
    last_sample_bytes: u64,
    max_downloaded: u64,
    smoothed_bps: f64,
    last_emit_at: Option<Instant>,
    emitted_complete: bool,
}

/// Creates a thread-safe progress callback for `download_parallel` / `download_bytes`
/// that computes a smoothed download speed (EMA) and emits throttled
/// `InstallProgress` messages (including percentage, downloaded/total size, and speed).
pub fn progress_reporter(
    tool_id: &'static str,
    sink: crate::cli_manager::ProgressSink,
) -> impl Fn(u64, Option<u64>) + Send + Sync + 'static {
    let now = Instant::now();
    let state = Arc::new(Mutex::new(ProgressState {
        started_at: now,
        last_sample_at: now,
        last_sample_bytes: 0,
        max_downloaded: 0,
        smoothed_bps: 0.0,
        last_emit_at: None,
        emitted_complete: false,
    }));

    move |downloaded, total| {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if downloaded > st.max_downloaded {
            st.max_downloaded = downloaded;
        }
        let current = st.max_downloaded;
        let now = Instant::now();

        let sample_dt = now.duration_since(st.last_sample_at).as_secs_f64();
        if sample_dt >= 0.25 {
            let delta = current.saturating_sub(st.last_sample_bytes) as f64;
            let inst_bps = delta / sample_dt;
            st.smoothed_bps = if st.smoothed_bps <= 0.0 {
                inst_bps
            } else {
                st.smoothed_bps * 0.65 + inst_bps * 0.35
            };
            st.last_sample_at = now;
            st.last_sample_bytes = current;
        }

        let is_complete = total.is_some_and(|t| t > 0 && current >= t);
        let should_emit = if is_complete {
            !st.emitted_complete
        } else {
            match st.last_emit_at {
                None => now.duration_since(st.started_at) >= Duration::from_millis(200),
                Some(prev) => now.duration_since(prev) >= Duration::from_millis(400),
            }
        };
        if !should_emit {
            return;
        }

        let bps = if st.smoothed_bps > 0.0 {
            st.smoothed_bps
        } else {
            let elapsed = now.duration_since(st.started_at).as_secs_f64().max(0.05);
            current as f64 / elapsed
        };

        st.last_emit_at = Some(now);
        if is_complete {
            st.emitted_complete = true;
        }
        let message = format_download_progress(current, total, bps);
        drop(st);

        let _ = sink.send(crate::cli_manager::InstallProgress { tool_id, message });
    }
}

/// Streams `url` into memory while invoking `on_progress(downloaded_bytes, total_bytes)`.
pub async fn download_bytes(
    client: &reqwest::Client,
    url: &str,
    on_progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static,
) -> anyhow::Result<Vec<u8>> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let total = header_content_length(resp.headers());
    let mut stream = resp.bytes_stream();
    let mut buf = match total.and_then(|t| usize::try_from(t).ok()) {
        Some(cap) if cap <= 128 * 1024 * 1024 => Vec::with_capacity(cap),
        _ => Vec::new(),
    };
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        buf.extend_from_slice(&chunk);
        on_progress(buf.len() as u64, total);
    }
    if let Some(expected) = total {
        anyhow::ensure!(
            buf.len() as u64 == expected,
            "download incomplete: expected {expected} bytes, got {}",
            buf.len()
        );
    }
    Ok(buf)
}

/// Downloads `url` to `dest`, calling `on_progress(downloaded_bytes, total_bytes)`
/// as data arrives.
///
/// Uses several concurrent HTTP range requests when the server advertises
/// `Accept-Ranges: bytes` with a known `Content-Length` (true of GitHub's
/// release-asset CDN and most Azure Blob-backed downloads). A single
/// TCP/TLS stream is often the actual bottleneck for large files on
/// throttled/flaky links — several parallel connections frequently add up
/// to several times the throughput of one, the same reason multi-connection
/// downloaders (aria2c and friends) exist. Falls back to a plain streamed
/// GET when range requests aren't supported or the file is small.
pub async fn download_parallel(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    on_progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let on_progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync> = Arc::new(on_progress);

    let head = client.head(url).send().await;
    let (total_len, supports_ranges) = match head {
        Ok(resp) if resp.status().is_success() => {
            let len = header_content_length(resp.headers());
            let accepts_ranges = resp
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.contains("bytes"))
                .unwrap_or(false);
            (len, accepts_ranges)
        }
        _ => (None, false),
    };

    if let Some(total) = total_len {
        if supports_ranges && total >= MIN_SIZE_FOR_SPLIT {
            return download_ranged(client, url, dest, total, on_progress).await;
        }
    }
    download_single(client, url, dest, total_len, on_progress).await
}

async fn download_single(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    total_len: Option<u64>,
    on_progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
) -> anyhow::Result<()> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let total = header_content_length(resp.headers()).or(total_len);
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(dest).await?;
    let mut downloaded: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        on_progress(downloaded, total);
    }
    file.flush().await?;
    if let Some(expected) = total {
        anyhow::ensure!(
            downloaded == expected,
            "download incomplete: expected {expected} bytes, got {downloaded}"
        );
    }
    Ok(())
}

pub(crate) fn header_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

fn valid_content_range(value: &str, start: u64, end: u64, total: u64) -> bool {
    value.trim() == format!("bytes {start}-{end}/{total}")
}

async fn download_ranged(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    total: u64,
    on_progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
) -> anyhow::Result<()> {
    // Pre-allocate the destination file at full size so each task can seek
    // to and write only its own byte range, independently of the others.
    {
        let file = tokio::fs::File::create(dest).await?;
        file.set_len(total).await?;
    }

    let chunk_size = total.div_ceil(CONNECTIONS);
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();

    for i in 0..CONNECTIONS {
        let start = i * chunk_size;
        if start >= total {
            break;
        }
        let end = ((i + 1) * chunk_size - 1).min(total - 1);
        let client = client.clone();
        let url = url.to_string();
        let dest = dest.to_path_buf();
        let downloaded = downloaded.clone();
        let on_progress = on_progress.clone();

        tasks.push(tokio::spawn(async move {
            let resp = client
                .get(&url)
                .header("Range", format!("bytes={start}-{end}"))
                .send()
                .await?
                .error_for_status()?;
            anyhow::ensure!(
                resp.status() == StatusCode::PARTIAL_CONTENT,
                "range request was not honored"
            );
            let range = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow::anyhow!("range response missing Content-Range"))?;
            anyhow::ensure!(
                valid_content_range(range, start, end, total),
                "unexpected Content-Range: {range}"
            );
            let mut stream = resp.bytes_stream();
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&dest)
                .await?;
            file.seek(std::io::SeekFrom::Start(start)).await?;
            let mut received = 0;
            let expected = end - start + 1;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                received += chunk.len() as u64;
                anyhow::ensure!(
                    received <= expected,
                    "range response exceeded requested length"
                );
                file.write_all(&chunk).await?;
                let now = downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed)
                    + chunk.len() as u64;
                on_progress(now, Some(total));
            }
            anyhow::ensure!(
                received == expected,
                "range response incomplete: expected {expected} bytes, got {received}"
            );
            file.flush().await?;
            anyhow::Ok(())
        }));
    }

    // Wait for every writer before returning an error; callers may remove the
    // incomplete destination immediately after we return.
    let mut failure = None;
    for task in tasks {
        match task.await {
            Ok(Err(error)) => {
                failure.get_or_insert(error);
            }
            Err(error) => {
                failure.get_or_insert(error.into());
            }
            Ok(Ok(())) => {}
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        format_download_progress, format_download_size, format_download_speed,
        github_release_candidate_urls, header_content_length, valid_content_range,
    };

    #[test]
    fn formats_download_size_and_speed() {
        assert_eq!(format_download_size(512), "512 B");
        assert_eq!(format_download_size(256 * 1024), "256 KB");
        assert_eq!(format_download_size(12 * 1024 * 1024 + 512 * 1024), "12.5 MB");

        assert_eq!(format_download_speed(0.0), "0 B/s");
        assert_eq!(format_download_speed(640.0 * 1024.0), "640 KB/s");
        assert_eq!(format_download_speed(3.45 * 1_048_576.0), "3.45 MB/s");
        assert_eq!(format_download_speed(24.8 * 1_048_576.0), "24.8 MB/s");

        assert_eq!(
            format_download_progress(
                50 * 1_048_576,
                Some(200 * 1_048_576),
                12.5 * 1_048_576.0
            ),
            "下载中 25% (50.0 MB / 200.0 MB) · 12.5 MB/s"
        );
        assert_eq!(
            format_download_progress(10 * 1_048_576, None, 512.0 * 1024.0),
            "下载中 10.0 MB · 512 KB/s"
        );
    }

    #[test]
    fn progress_reporter_emits_speed_and_completion() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let report = super::progress_reporter("antigravity-desktop", tx);
        let total = 20 * 1_048_576;
        report(5 * 1_048_576, Some(total));
        std::thread::sleep(std::time::Duration::from_millis(260));
        report(12 * 1_048_576, Some(total));
        report(total, Some(total));

        let mut msgs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            assert_eq!(ev.tool_id, "antigravity-desktop");
            msgs.push(ev.message);
        }
        assert!(msgs.len() >= 2, "expected mid + complete progress messages, got {msgs:?}");
        assert!(
            msgs.iter().any(|m| m.contains("MB/s") || m.contains("KB/s")),
            "expected transfer speed in progress messages: {msgs:?}"
        );
        assert!(
            msgs.last().is_some_and(|m| m.starts_with("下载中 100%")),
            "expected final 100% completion message, got {msgs:?}"
        );
    }

    #[test]
    fn reads_content_length_from_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            "289313640".parse().unwrap(),
        );
        assert_eq!(header_content_length(&headers), Some(289313640));
        headers.insert(reqwest::header::CONTENT_LENGTH, "invalid".parse().unwrap());
        assert_eq!(header_content_length(&headers), None);
    }

    #[test]
    fn requires_exact_partial_range() {
        assert!(valid_content_range("bytes 0-99/400", 0, 99, 400));
        assert!(!valid_content_range("bytes 0-400/400", 0, 99, 400));
        assert!(!valid_content_range("bytes 0-99/*", 0, 99, 400));
        assert!(!valid_content_range("bytes 1-100/400", 0, 99, 400));
    }

    #[test]
    fn expands_github_release_url_with_ghproxy_candidates() {
        let raw = "https://github.com/youbai1995/ai-agent-mirrors/releases/download/v1.0.0/Antigravity-x64.exe";
        let candidates = github_release_candidate_urls(raw);
        assert!(candidates.len() >= 3);
        assert!(candidates
            .iter()
            .any(|(_, u)| u.starts_with("https://ghfast.top/https://github.com/")));
        assert_eq!(candidates.last().unwrap().1, raw);
    }

    #[test]
    fn verifies_file_sha256_streaming() {
        let path = std::env::temp_dir()
            .join(format!("agent-hub-sha256-test-{}.bin", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"wireloom-mirror-payload").unwrap();
        // echo -n "wireloom-mirror-payload" | sha256sum
        use sha2::{Digest, Sha256};
        let mut expected = String::new();
        for b in Sha256::digest(b"wireloom-mirror-payload") {
            use std::fmt::Write;
            let _ = write!(&mut expected, "{b:02x}");
        }
        assert!(super::verify_file_sha256(&path, &expected).is_ok());
        assert!(super::verify_file_sha256(&path, &format!("sha256:{}", expected.to_uppercase())).is_ok());
        assert!(super::verify_file_sha256(&path, "0000").is_err());
        let _ = std::fs::remove_file(&path);
    }
}
