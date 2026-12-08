use super::npm;
use super::{CliTool, ConfigPaths, InstallProgress, InstalledInfo, ProgressSink};
use sha2::{Digest, Sha256, Sha512};
use std::io::Read;
use std::path::{Path, PathBuf};

pub struct AntigravityTool;

const MANIFEST_BASE_URL: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const GITHUB_RELEASE_LATEST_URL: &str =
    "https://api.github.com/repos/google-antigravity/antigravity-cli/releases/latest";

#[derive(Debug, serde::Deserialize)]
struct AgyManifest {
    version: String,
    url: String,
    sha512: String,
}

#[derive(Debug, Clone)]
enum IntegrityCheck {
    Sha512Hex(String),
    Sha256Hex(String),
}

#[derive(Debug, Clone)]
struct ResolvedCliArtifact {
    version: String,
    url: String,
    integrity: IntegrityCheck,
    source_label: &'static str,
}

fn platform_manifest_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("windows_amd64"),
        ("windows", "aarch64") => Some("windows_arm64"),
        ("macos", "x86_64") => Some("darwin_amd64"),
        ("macos", "aarch64") => Some("darwin_arm64"),
        ("linux", "x86_64") => Some("linux_amd64"),
        ("linux", "aarch64") => Some("linux_arm64"),
        _ => None,
    }
}

fn github_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("agy_cli_windows_x64.zip"),
        ("windows", "aarch64") => Some("agy_cli_windows_arm64.zip"),
        ("macos", "x86_64") => Some("agy_cli_mac_x64.tar.gz"),
        ("macos", "aarch64") => Some("agy_cli_mac_arm64.tar.gz"),
        ("linux", "x86_64") => Some("agy_cli_linux_x64.tar.gz"),
        ("linux", "aarch64") => Some("agy_cli_linux_arm64.tar.gz"),
        _ => None,
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "agy.exe"
    } else {
        "agy"
    }
}

fn managed_dir(version: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::tools_dir()?.join("antigravity").join(version))
}

fn managed_exe(version: &str) -> anyhow::Result<PathBuf> {
    Ok(managed_exe_in(&managed_dir(version)?))
}

fn managed_exe_in(dir: &Path) -> PathBuf {
    dir.join(exe_name())
}

fn already_installed_versions() -> Vec<(semver::Version, String, PathBuf)> {
    let Ok(root) = crate::tools_dir().map(|d| d.join("antigravity")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| parse_version_dir(&e.file_name(), &e.path()))
        .collect()
}

fn parse_version_dir(
    file_name: &std::ffi::OsStr,
    dir: &Path,
) -> Option<(semver::Version, String, PathBuf)> {
    let raw = file_name.to_str()?.to_string();
    let parsed = semver::Version::parse(&raw).ok()?;
    let exe = managed_exe_in(dir);
    exe.is_file().then_some((parsed, raw, exe))
}

fn latest_self_managed_install() -> Option<(String, PathBuf)> {
    let mut versions = already_installed_versions();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    versions
        .into_iter()
        .last()
        .map(|(_, raw, path)| (raw, path))
}

fn official_candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            out.push(local_app_data.join("agy").join("bin").join("agy.exe"));
        }
        if let Some(base) = directories::BaseDirs::new() {
            out.push(base.home_dir().join(".gemini").join("bin").join("agy.exe"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(base) = directories::BaseDirs::new() {
            let home = base.home_dir();
            out.push(home.join(".local").join("bin").join("agy"));
            out.push(home.join(".gemini").join("bin").join("agy"));
        }
        out.push(PathBuf::from("/opt/homebrew/bin/agy"));
        out.push(PathBuf::from("/usr/local/bin/agy"));
    }
    out
}

fn parse_agy_version_output(raw: &str) -> Option<String> {
    let first = raw.lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    for token in first.split(|c: char| c.is_whitespace() || c == '·') {
        let cleaned = token.trim().trim_start_matches(['v', 'V']);
        if semver::Version::parse(cleaned).is_ok() {
            return Some(cleaned.to_string());
        }
    }
    Some(first.to_string())
}

fn probe_external_version(exe: &Path) -> String {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if let Ok(output) = cmd.output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(ver) = parse_agy_version_output(&text) {
                return ver;
            }
        }
    }
    "unknown".to_string()
}

fn detect_uncached() -> Option<InstalledInfo> {
    if let Some((version, path)) = latest_self_managed_install() {
        return Some(InstalledInfo {
            version,
            executable_path: path,
            externally_managed: false,
        });
    }
    for candidate in official_candidate_paths() {
        if candidate.is_file() {
            let version = probe_external_version(&candidate);
            return Some(InstalledInfo {
                version,
                executable_path: candidate,
                externally_managed: true,
            });
        }
    }
    if let Ok(path) = which::which("agy") {
        let version = probe_external_version(&path);
        return Some(InstalledInfo {
            version,
            executable_path: path,
            externally_managed: true,
        });
    }
    None
}

fn detect_cache() -> &'static std::sync::Mutex<Option<(std::time::Instant, Option<InstalledInfo>)>>
{
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, Option<InstalledInfo>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn invalidate_detect_cache() {
    let mut guard = detect_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn verify_sha512_hex(bytes: &[u8], expected_hex: &str) -> anyhow::Result<()> {
    let expected = expected_hex.trim();
    if expected.is_empty() {
        anyhow::bail!("manifest missing sha512 checksum");
    }
    let mut hasher = Sha512::new();
    hasher.update(bytes);
    let actual_bytes = hasher.finalize();
    let mut actual_hex = String::with_capacity(128);
    for b in actual_bytes {
        use std::fmt::Write;
        let _ = write!(&mut actual_hex, "{b:02x}");
    }
    if !actual_hex.eq_ignore_ascii_case(expected) {
        anyhow::bail!("Antigravity CLI SHA-512 校验失败：预期 {expected}，实际 {actual_hex}");
    }
    Ok(())
}

fn verify_sha256_hex(bytes: &[u8], expected_hex: &str) -> anyhow::Result<()> {
    let expected = expected_hex
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(expected_hex.trim());
    if expected.is_empty() {
        anyhow::bail!("release asset missing sha256 digest");
    }
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual_bytes = hasher.finalize();
    let mut actual_hex = String::with_capacity(64);
    for b in actual_bytes {
        use std::fmt::Write;
        let _ = write!(&mut actual_hex, "{b:02x}");
    }
    if !actual_hex.eq_ignore_ascii_case(expected) {
        anyhow::bail!("Antigravity CLI SHA-256 校验失败：预期 {expected}，实际 {actual_hex}");
    }
    Ok(())
}

fn verify_integrity(bytes: &[u8], check: &IntegrityCheck) -> anyhow::Result<()> {
    match check {
        IntegrityCheck::Sha512Hex(hex) => verify_sha512_hex(bytes, hex),
        IntegrityCheck::Sha256Hex(hex) => verify_sha256_hex(bytes, hex),
    }
}

/// Extracts `agy.exe` / `antigravity.exe` from a standard ZIP archive using
/// the End-of-Central-Directory (EOCD) table and `flate2::read::DeflateDecoder`.
fn extract_exe_from_zip(zip_bytes: &[u8], dest_exe: &Path) -> anyhow::Result<()> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CEN_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LOC_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    if zip_bytes.len() < 22 {
        anyhow::bail!("ZIP 归档过小或损坏");
    }
    let search_start = zip_bytes.len().saturating_sub(65_557);
    let eocd_pos = zip_bytes[search_start..]
        .windows(4)
        .rposition(|w| w == EOCD_SIG)
        .map(|p| search_start + p)
        .ok_or_else(|| anyhow::anyhow!("未找到 ZIP 中央目录结尾 (EOCD)"))?;

    let total_entries =
        u16::from_le_bytes([zip_bytes[eocd_pos + 10], zip_bytes[eocd_pos + 11]]) as usize;
    let cd_offset = u32::from_le_bytes([
        zip_bytes[eocd_pos + 16],
        zip_bytes[eocd_pos + 17],
        zip_bytes[eocd_pos + 18],
        zip_bytes[eocd_pos + 19],
    ]) as usize;

    let mut pos = cd_offset;
    for _ in 0..total_entries {
        if pos + 46 > zip_bytes.len() || zip_bytes[pos..pos + 4] != CEN_SIG {
            break;
        }
        let method = u16::from_le_bytes([zip_bytes[pos + 10], zip_bytes[pos + 11]]);
        let comp_size = u32::from_le_bytes([
            zip_bytes[pos + 20],
            zip_bytes[pos + 21],
            zip_bytes[pos + 22],
            zip_bytes[pos + 23],
        ]) as usize;
        let name_len = u16::from_le_bytes([zip_bytes[pos + 28], zip_bytes[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([zip_bytes[pos + 30], zip_bytes[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([zip_bytes[pos + 32], zip_bytes[pos + 33]]) as usize;
        let local_offset = u32::from_le_bytes([
            zip_bytes[pos + 42],
            zip_bytes[pos + 43],
            zip_bytes[pos + 44],
            zip_bytes[pos + 45],
        ]) as usize;

        if pos + 46 + name_len > zip_bytes.len() {
            break;
        }
        let raw_name = std::str::from_utf8(&zip_bytes[pos + 46..pos + 46 + name_len]).unwrap_or("");
        let basename = raw_name.rsplit(['/', '\\']).next().unwrap_or(raw_name);
        pos += 46 + name_len + extra_len + comment_len;

        if !matches!(
            basename,
            "agy.exe" | "antigravity.exe" | "agy" | "antigravity"
        ) {
            continue;
        }

        if local_offset + 30 > zip_bytes.len()
            || zip_bytes[local_offset..local_offset + 4] != LOC_SIG
        {
            anyhow::bail!("ZIP 本地文件头损坏");
        }
        let loc_name_len = u16::from_le_bytes([
            zip_bytes[local_offset + 26],
            zip_bytes[local_offset + 27],
        ]) as usize;
        let loc_extra_len = u16::from_le_bytes([
            zip_bytes[local_offset + 28],
            zip_bytes[local_offset + 29],
        ]) as usize;
        let data_start = local_offset + 30 + loc_name_len + loc_extra_len;
        let data_end = data_start.saturating_add(comp_size);
        if data_end > zip_bytes.len() {
            anyhow::bail!("ZIP 数据区越界");
        }
        let compressed = &zip_bytes[data_start..data_end];
        let mut out = Vec::new();
        match method {
            0 => out.extend_from_slice(compressed),
            8 => {
                let mut decoder = flate2::read::DeflateDecoder::new(compressed);
                decoder.read_to_end(&mut out)?;
            }
            other => anyhow::bail!("不支持的 ZIP 压缩算法: {other}"),
        }
        std::fs::write(dest_exe, out)?;
        return Ok(());
    }

    anyhow::bail!("在下载的 ZIP 归档包中未找到 Antigravity CLI 可执行文件")
}

fn unpack_agy_payload(bytes: &[u8], url: &str, dest_exe: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dest_exe.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lower_url = url.to_ascii_lowercase();
    if lower_url.ends_with(".zip") {
        return extract_exe_from_zip(bytes, dest_exe);
    }
    if lower_url.ends_with(".tar.gz") || lower_url.ends_with(".tgz") {
        let gz = flate2::read::GzDecoder::new(bytes);
        let mut archive = tar::Archive::new(gz);
        for entry in archive.entries()? {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path()?.to_path_buf();
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(
                file_name,
                "antigravity" | "agy" | "antigravity.exe" | "agy.exe"
            ) {
                let mut buf = Vec::new();
                entry.read_to_end(&mut buf)?;
                std::fs::write(dest_exe, buf)?;
                return Ok(());
            }
        }
        anyhow::bail!("在下载的归档包中未找到 Antigravity CLI 可执行文件");
    }

    if cfg!(windows) && (bytes.len() < 2 || &bytes[..2] != b"MZ") {
        anyhow::bail!("下载的 Windows 可执行文件格式无效");
    }
    std::fs::write(dest_exe, bytes)?;
    Ok(())
}

async fn resolve_via_github(client: &reqwest::Client) -> anyhow::Result<ResolvedCliArtifact> {
    let asset_name = github_asset_name()
        .ok_or_else(|| anyhow::anyhow!("当前平台暂不支持 Antigravity CLI 安装"))?;
    let json: serde_json::Value = client
        .get(GITHUB_RELEASE_LATEST_URL)
        .header("User-Agent", "wireloom-cli-installer")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let version = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches(['v', 'V']).to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub Release 缺少版本号"))?;

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("GitHub Release 缺少 assets 列表"))?;

    let asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(asset_name))
        .ok_or_else(|| anyhow::anyhow!("GitHub Release 中未找到 {asset_name}"))?;

    let url = asset
        .get("browser_download_url")
        .and_then(|u| u.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub Release asset 缺少下载链接"))?
        .to_string();

    let digest = asset
        .get("digest")
        .and_then(|d| d.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub Release asset 缺少 sha256 digest"))?
        .to_string();

    Ok(ResolvedCliArtifact {
        version,
        url,
        integrity: IntegrityCheck::Sha256Hex(digest),
        source_label: "GitHub 官方仓库 (google-antigravity/antigravity-cli)",
    })
}

async fn resolve_via_google_manifest(
    client: &reqwest::Client,
) -> anyhow::Result<ResolvedCliArtifact> {
    let platform = platform_manifest_name()
        .ok_or_else(|| anyhow::anyhow!("当前平台暂不支持 Antigravity CLI 安装"))?;
    let manifest_url = format!("{MANIFEST_BASE_URL}/{platform}.json");
    let manifest: AgyManifest = client
        .get(&manifest_url)
        .header("User-Agent", "wireloom-cli-installer")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let version = manifest.version.trim().to_string();
    anyhow::ensure!(!version.is_empty(), "Antigravity CLI 版本号为空");
    Ok(ResolvedCliArtifact {
        version,
        url: manifest.url,
        integrity: IntegrityCheck::Sha512Hex(manifest.sha512),
        source_label: "Google 官方源",
    })
}

fn candidate_http_clients() -> Vec<(String, reqwest::Client)> {
    let mut out = Vec::new();
    if let Ok(direct) = reqwest::Client::builder()
        .user_agent("wireloom-cli-installer")
        .connect_timeout(std::time::Duration::from_secs(12))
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
                    Some(std::time::Duration::from_secs(180)),
                ) {
                    out.push((format!("代理 ({proxy_url})"), proxied));
                }
            }
        }
    }
    out
}

impl AntigravityTool {
    async fn install_inner(
        &self,
        progress: ProgressSink,
        force: bool,
    ) -> anyhow::Result<InstalledInfo> {
        platform_manifest_name()
            .ok_or_else(|| anyhow::anyhow!("当前平台暂不支持 Antigravity CLI 安装"))?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "正在解析 Antigravity CLI 最新版本（优先 GitHub 官方 Release）...".to_string(),
        });

        let clients = crate::download_util::candidate_http_clients(180);
        let mirror_repo = crate::download_util::mirror_repo();
        let asset_names = github_asset_name()
            .map(|n| vec![n])
            .unwrap_or_default();
        let mut resolved: Option<(reqwest::Client, ResolvedCliArtifact)> = None;
        let mut resolve_errors = Vec::new();

        'outer: for (net_label, client) in &clients {
            if !asset_names.is_empty() {
                if let Ok(m) = crate::download_util::resolve_github_mirror_asset(
                    client,
                    &mirror_repo,
                    &asset_names,
                )
                .await
                {
                    if let Some(sha256) = m.sha256 {
                        resolved = Some((
                            client.clone(),
                            ResolvedCliArtifact {
                                version: m.version,
                                url: m.url,
                                integrity: IntegrityCheck::Sha256Hex(sha256),
                                source_label: "WireLoom 统一镜像源",
                            },
                        ));
                        break 'outer;
                    }
                }
            }
            match resolve_via_github(client).await {
                Ok(art) => {
                    resolved = Some((client.clone(), art));
                    break 'outer;
                }
                Err(e) => resolve_errors.push(format!("GitHub({net_label}): {e}")),
            }
            match resolve_via_google_manifest(client).await {
                Ok(art) => {
                    resolved = Some((client.clone(), art));
                    break 'outer;
                }
                Err(e) => resolve_errors.push(format!("Google({net_label}): {e}")),
            }
        }

        let (client, artifact) = resolved.ok_or_else(|| {
            anyhow::anyhow!(
                "无法获取 Antigravity CLI 版本信息（{}）",
                resolve_errors.join("；")
            )
        })?;

        let version = artifact.version.clone();
        if !force {
            if let Ok(exe) = managed_exe(&version) {
                if exe.is_file() {
                    return Ok(InstalledInfo {
                        version,
                        executable_path: exe,
                        externally_managed: false,
                    });
                }
            }
        }

        let tool_root = crate::tools_dir()?.join("antigravity");
        std::fs::create_dir_all(&tool_root)?;
        let staging_dir = tool_root.join(format!(".partial-{version}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging_dir)?;
        let temp_archive = staging_dir.join("payload.bin");

        let candidate_urls = crate::download_util::github_release_candidate_urls(&artifact.url);
        let mut dl_errors = Vec::new();
        let mut downloaded_bytes: Option<Vec<u8>> = None;

        for (url_label, candidate_url) in &candidate_urls {
            let _ = progress.send(InstallProgress {
                tool_id: self.id(),
                message: format!(
                    "正在从 {} ({}) 下载 Antigravity CLI {version}...",
                    artifact.source_label, url_label
                ),
            });
            let progress_sink = progress.clone();
            let last_percent = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
            let dl_res = crate::download_util::download_parallel(
                &client,
                candidate_url,
                &temp_archive,
                move |done, total| {
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let pct = ((done * 100) / total) as i64;
                        if last_percent.swap(pct, std::sync::atomic::Ordering::Relaxed) != pct {
                            let _ = progress_sink.send(InstallProgress {
                                tool_id: "antigravity",
                                message: format!(
                                    "下载中 {pct}% ({}MB / {}MB)",
                                    done / 1048576,
                                    total / 1048576
                                ),
                            });
                        }
                    }
                },
            )
            .await;

            match dl_res {
                Ok(()) => match std::fs::read(&temp_archive) {
                    Ok(bytes) => {
                        let _ = std::fs::remove_file(&temp_archive);
                        match verify_integrity(&bytes, &artifact.integrity) {
                            Ok(()) => {
                                downloaded_bytes = Some(bytes);
                                break;
                            }
                            Err(e) => dl_errors.push(format!("{url_label} 校验未通过: {e}")),
                        }
                    }
                    Err(e) => dl_errors.push(format!("{url_label} 读取失败: {e}")),
                },
                Err(e) => {
                    let _ = std::fs::remove_file(&temp_archive);
                    dl_errors.push(format!("{url_label}: {e}"));
                }
            }
        }

        let Some(bytes) = downloaded_bytes else {
            let _ = std::fs::remove_dir_all(&staging_dir);
            anyhow::bail!("下载 Antigravity CLI 失败（{}）", dl_errors.join("；"));
        };

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "正在解包并写入托管目录...".to_string(),
        });

        let staged_exe = managed_exe_in(&staging_dir);
        if let Err(err) = unpack_agy_payload(&bytes, &artifact.url, &staged_exe) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&staged_exe)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&staged_exe, perms)?;
        }

        npm::commit_staged_version_dir(&tool_root, &version, &staging_dir)?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: format!("Antigravity CLI {version} 安装完成。"),
        });

        invalidate_detect_cache();
        self.detect().ok_or_else(|| {
            anyhow::anyhow!("install finished but Antigravity CLI executable was not found")
        })
    }
}

#[async_trait::async_trait]
impl CliTool for AntigravityTool {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity CLI"
    }

    fn supports_gateway(&self) -> bool {
        true
    }

    fn detect(&self) -> Option<InstalledInfo> {
        let mut guard = detect_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref cached)) = *guard {
            if at.elapsed() < std::time::Duration::from_secs(15) {
                return cached.clone();
            }
        }
        let result = detect_uncached();
        *guard = Some((std::time::Instant::now(), result.clone()));
        result
    }

    async fn install(&self, progress: ProgressSink) -> anyhow::Result<InstalledInfo> {
        self.install_inner(progress, false).await
    }

    async fn reinstall(&self, progress: ProgressSink) -> anyhow::Result<InstalledInfo> {
        self.install_inner(progress, true).await
    }

    fn config_paths(&self) -> ConfigPaths {
        let home = directories::BaseDirs::new()
            .map(|b| b.home_dir().to_path_buf())
            .unwrap_or_default();
        ConfigPaths {
            config_file: home.join(".gemini").join("config").join("config.json"),
        }
    }

    async fn uninstall(&self) -> anyhow::Result<()> {
        match self.detect() {
            None => anyhow::bail!("Antigravity CLI 尚未安装"),
            Some(info) if info.externally_managed => anyhow::bail!(
                "当前 Antigravity CLI 为官方安装器或外部路径安装，WireLoom 不会删除非托管文件。如需切换为托管版本，请点击「改用托管版本」或「重新安装 / 更新」。"
            ),
            Some(_) => {
                let root = crate::tools_dir()?.join("antigravity");
                if root.is_dir() {
                    std::fs::remove_dir_all(&root)?;
                }
                invalidate_detect_cache();
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_version_strings() {
        assert_eq!(
            parse_agy_version_output("agy · v1.5.25\n").as_deref(),
            Some("1.5.25")
        );
        assert_eq!(
            parse_agy_version_output("agy version 1.6.0-beta.1").as_deref(),
            Some("1.6.0-beta.1")
        );
        assert_eq!(parse_agy_version_output("1.5.20").as_deref(), Some("1.5.20"));
        assert!(parse_agy_version_output("   ").is_none());
    }

    #[test]
    fn verifies_sha512_and_sha256_digests() {
        let data = b"antigravity-test-binary";
        let mut h512 = Sha512::new();
        h512.update(data);
        let mut hex512 = String::new();
        for b in h512.finalize() {
            use std::fmt::Write;
            let _ = write!(&mut hex512, "{b:02x}");
        }
        assert!(verify_sha512_hex(data, &hex512).is_ok());

        let mut h256 = Sha256::new();
        h256.update(data);
        let mut hex256 = String::new();
        for b in h256.finalize() {
            use std::fmt::Write;
            let _ = write!(&mut hex256, "{b:02x}");
        }
        assert!(verify_sha256_hex(data, &format!("sha256:{hex256}")).is_ok());
        assert!(verify_sha256_hex(data, "sha256:0000").is_err());
    }

    #[test]
    fn extracts_binary_from_tar_gz() {
        let mut tar_buf = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_buf, flate2::Compression::default());
            let mut builder = tar::Builder::new(gz);
            let payload = b"#!/bin/sh\necho agy\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "antigravity", &payload[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-agy-unpack-{}",
            uuid::Uuid::new_v4()
        ));
        let dest = tmp.join(exe_name());
        unpack_agy_payload(
            &tar_buf,
            "https://github.com/google-antigravity/antigravity-cli/releases/download/1.5.26/agy_cli_mac_arm64.tar.gz",
            &dest,
        )
        .unwrap();
        assert!(dest.is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extracts_binary_from_stored_zip() {
        let payload = b"MZ-fake-agy-pe-binary";
        let name = b"agy.exe";
        let mut zip = Vec::new();
        // Local file header
        zip.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method 0 = Store
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc32
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(name);
        zip.extend_from_slice(payload);

        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // method 0
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // local_offset = 0
        zip.extend_from_slice(name);
        let cd_size = (zip.len() as u32) - cd_offset;

        // EOCD
        zip.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!(
            "agent-hub-test-agy-zip-{}",
            uuid::Uuid::new_v4()
        ));
        let dest = tmp.join(exe_name());
        unpack_agy_payload(
            &zip,
            "https://github.com/google-antigravity/antigravity-cli/releases/download/1.5.26/agy_cli_windows_x64.zip",
            &dest,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
