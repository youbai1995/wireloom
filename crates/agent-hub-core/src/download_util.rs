use futures_util::StreamExt;
use reqwest::header::CONTENT_RANGE;
use reqwest::StatusCode;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

const MIN_SIZE_FOR_SPLIT: u64 = 8 * 1024 * 1024; // below this, splitting isn't worth the overhead
const CONNECTIONS: u64 = 4;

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
    use super::{header_content_length, valid_content_range};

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
}
