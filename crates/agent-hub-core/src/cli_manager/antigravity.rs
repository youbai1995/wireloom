use super::npm;
use super::{CliTool, ConfigPaths, InstallProgress, InstalledInfo, ProgressSink};
use sha2::{Digest, Sha512};
use std::io::Read;
use std::path::{Path, PathBuf};

pub struct AntigravityTool;

const MANIFEST_BASE_URL: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

#[derive(Debug, serde::Deserialize)]
struct AgyManifest {
    version: String,
    url: String,
    sha512: String,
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

fn unpack_agy_payload(bytes: &[u8], url: &str, dest_exe: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dest_exe.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lower_url = url.to_ascii_lowercase();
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

impl AntigravityTool {
    async fn install_inner(
        &self,
        progress: ProgressSink,
        force: bool,
    ) -> anyhow::Result<InstalledInfo> {
        let platform = platform_manifest_name()
            .ok_or_else(|| anyhow::anyhow!("当前平台暂不支持 Antigravity CLI 安装"))?;

        let client = reqwest::Client::builder()
            .user_agent("agent-hub-cli-installer")
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "正在查询 Antigravity CLI 最新版本清单...".to_string(),
        });

        let manifest_url = format!("{MANIFEST_BASE_URL}/{platform}.json");
        let manifest: AgyManifest = client
            .get(&manifest_url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let version = manifest.version.trim().to_string();
        anyhow::ensure!(!version.is_empty(), "Antigravity CLI 版本号为空");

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

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: format!("正在下载 Antigravity CLI {version}..."),
        });

        let bytes = client
            .get(&manifest.url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;

        verify_sha512_hex(&bytes, &manifest.sha512)?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "正在解包并写入托管目录...".to_string(),
        });

        let tool_root = crate::tools_dir()?.join("antigravity");
        std::fs::create_dir_all(&tool_root)?;
        let staging_dir = tool_root.join(format!(".partial-{version}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging_dir)?;
        let staged_exe = managed_exe_in(&staging_dir);
        if let Err(err) = unpack_agy_payload(&bytes, &manifest.url, &staged_exe) {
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
    fn verifies_sha512_hex_digest() {
        let data = b"antigravity-test-binary";
        let mut hasher = Sha512::new();
        hasher.update(data);
        let digest = hasher.finalize();
        let mut hex = String::new();
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        assert!(verify_sha512_hex(data, &hex).is_ok());
        assert!(verify_sha512_hex(data, &hex.to_ascii_uppercase()).is_ok());
        assert!(verify_sha512_hex(data, "0000").is_err());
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
            "https://storage.googleapis.com/antigravity-public/cli_mac_arm64.tar.gz",
            &dest,
        )
        .unwrap();
        assert!(dest.is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
