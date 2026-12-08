use futures_util::StreamExt;
use reqwest::header::CONTENT_RANGE;
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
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
/// `"youbai1995/wireloom-mirrors"`):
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
    use super::{github_release_candidate_urls, header_content_length, valid_content_range};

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
}
