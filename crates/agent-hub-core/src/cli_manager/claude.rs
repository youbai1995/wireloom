use super::npm;
use super::{CliTool, ConfigPaths, InstallProgress, InstalledInfo, ProgressSink};
use std::io::Read;
use std::path::PathBuf;

pub struct ClaudeCodeTool;

const NPM_PACKAGE: &str = "@anthropic-ai/claude-code";

/// `@anthropic-ai/claude-code` is a thin wrapper whose `postinstall` script
/// just copies a prebuilt native binary out of a platform-specific
/// optionalDependency (e.g. `@anthropic-ai/claude-code-win32-x64`, published
/// as its own real package, same version as the wrapper) into
/// `bin/claude.exe`. Unlike Codex's platform packages, these are *not* npm
/// `alias` version tricks — they're ordinary packages we can query and
/// download directly, with the binary sitting at the package root. So we
/// skip Node/npm/the official `claude.ai/install.ps1`|`.sh` script (which
/// needs a live connection to `claude.ai` — blocked outright on some
/// networks, e.g. mainland China) and fetch the platform tarball straight
/// from the npm registry instead, same as the Codex CLI installer does.
fn platform_package_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("@anthropic-ai/claude-code-win32-x64"),
        ("windows", "aarch64") => Some("@anthropic-ai/claude-code-win32-arm64"),
        ("macos", "x86_64") => Some("@anthropic-ai/claude-code-darwin-x64"),
        ("macos", "aarch64") => Some("@anthropic-ai/claude-code-darwin-arm64"),
        ("linux", "x86_64") => Some("@anthropic-ai/claude-code-linux-x64"),
        ("linux", "aarch64") => Some("@anthropic-ai/claude-code-linux-arm64"),
        _ => None,
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    }
}

fn managed_dir(version: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::tools_dir()?.join("claude-code").join(version))
}

fn managed_exe(version: &str) -> anyhow::Result<PathBuf> {
    Ok(managed_exe_in(&managed_dir(version)?))
}

fn managed_exe_in(dir: &std::path::Path) -> PathBuf {
    dir.join(exe_name())
}

fn already_installed_versions() -> Vec<(semver::Version, String, PathBuf)> {
    let Ok(root) = crate::tools_dir().map(|d| d.join("claude-code")) else {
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

/// Parses a `~/.agent-hub/tools/claude-code/<version>` entry into a semver +
/// the managed exe path, filtering out anything that isn't a valid version
/// dir or doesn't have the exe actually installed under it.
fn parse_version_dir(
    file_name: &std::ffi::OsStr,
    dir: &std::path::Path,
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

/// Directory the *official* `claude.ai/install.ps1`|`.sh` script manages
/// (`~/.local/share/claude/versions/<version>`) — kept as a fallback so
/// installs done that way (or before agent-hub switched to npm downloads)
/// still show up as "installed", just externally-managed.
fn official_installer_versions_dir() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(
        home.join(".local")
            .join("share")
            .join("claude")
            .join("versions"),
    )
}

fn latest_official_installer_version() -> Option<(String, PathBuf)> {
    let dir = official_installer_versions_dir()?;
    let entries = std::fs::read_dir(&dir).ok()?;
    let candidates = entries.filter_map(|e| e.ok()).filter_map(|e| {
        let path = e.path();
        path.is_file().then_some(path)
    });
    pick_latest_version(candidates)
}

/// Picks the highest semver-parseable version among candidate file paths,
/// keyed by the *whole* file name (version dirs like `2.1.226` have no
/// extension, so `file_stem` would truncate them at the last `.` and fail
/// to parse — always use `file_name` here, not `file_stem`).
fn pick_latest_version(candidates: impl Iterator<Item = PathBuf>) -> Option<(String, PathBuf)> {
    let mut versions: Vec<(semver::Version, PathBuf, String)> = candidates
        .filter_map(|path| {
            let raw = path.file_name()?.to_str()?.to_string();
            let parsed = semver::Version::parse(&raw).ok()?;
            Some((parsed, path, raw))
        })
        .collect();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    let (_, path, raw) = versions.into_iter().last()?;
    Some((raw, path))
}

/// npm tarballs are plain gzip+tar with everything nested under a
/// `package/` prefix. The platform packages ship the binary right at their
/// root (e.g. `package/claude.exe`), no vendor subdirectory to hunt for.
fn extract_claude_binary(tarball_bytes: &[u8], dest_exe: &std::path::Path) -> anyhow::Result<()> {
    let gz = flate2::read::GzDecoder::new(tarball_bytes);
    let mut archive = tar::Archive::new(gz);
    let wanted = format!("package/{}", exe_name());

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        if path.to_str() != Some(wanted.as_str()) {
            continue;
        }
        if let Some(parent) = dest_exe.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        std::fs::write(dest_exe, buf)?;
        return Ok(());
    }

    anyhow::bail!("claude executable not found in downloaded tarball")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_highest_semver_version() {
        let candidates = vec![
            PathBuf::from("/versions/2.1.226"),
            PathBuf::from("/versions/2.1.228"),
            PathBuf::from("/versions/2.1.227"),
        ];
        let (raw, path) = pick_latest_version(candidates.into_iter()).unwrap();
        assert_eq!(raw, "2.1.228");
        assert_eq!(path, PathBuf::from("/versions/2.1.228"));
    }

    #[test]
    fn ignores_non_semver_entries() {
        let candidates = vec![
            PathBuf::from("/versions/latest"),
            PathBuf::from("/versions/2.1.226"),
            PathBuf::from("/versions/.DS_Store"),
        ];
        let (raw, _) = pick_latest_version(candidates.into_iter()).unwrap();
        assert_eq!(raw, "2.1.226");
    }

    #[test]
    fn none_when_no_valid_versions() {
        let candidates = vec![PathBuf::from("/versions/latest")];
        assert!(pick_latest_version(candidates.into_iter()).is_none());
    }

    /// Regression test for the bug where `file_stem()` truncated version
    /// directory names like `2.1.226` at the last `.`, turning them into
    /// unparseable `2.1` and silently dropping every real install.
    #[test]
    fn does_not_truncate_patch_version_like_file_stem_would() {
        let candidates = vec![PathBuf::from("/versions/2.1.226")];
        let (raw, _) = pick_latest_version(candidates.into_iter()).unwrap();
        assert_eq!(raw, "2.1.226");
    }

    #[test]
    fn parse_version_dir_rejects_non_semver_names() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-non-semver");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(exe_name()), b"").unwrap();

        let result = parse_version_dir(std::ffi::OsStr::new("latest"), &tmp);
        assert!(result.is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_version_dir_accepts_valid_semver_with_exe() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-valid");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(exe_name()), b"").unwrap();

        let (version, raw, exe) = parse_version_dir(std::ffi::OsStr::new("2.1.226"), &tmp).unwrap();
        assert_eq!(version, semver::Version::parse("2.1.226").unwrap());
        assert_eq!(raw, "2.1.226");
        assert_eq!(exe, tmp.join(exe_name()));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

fn detect_uncached() -> Option<InstalledInfo> {
    // Prefer our own npm-downloaded install.
    if let Some((version, path)) = latest_self_managed_install() {
        return Some(InstalledInfo {
            version,
            executable_path: path,
            externally_managed: false,
        });
    }
    // Then the official installer's versioned directory, if the user
    // (or an older agent-hub build) ran that instead.
    if let Some((version, path)) = latest_official_installer_version() {
        return Some(InstalledInfo {
            version,
            executable_path: path,
            externally_managed: true,
        });
    }
    // Finally, whatever else is on PATH (e.g. a system package).
    if let Ok(path) = which::which("claude") {
        return Some(InstalledInfo {
            version: "unknown".to_string(),
            executable_path: path,
            externally_managed: true,
        });
    }
    None
}

fn detect_cache() -> &'static std::sync::Mutex<Option<(std::time::Instant, Option<InstalledInfo>)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, Option<InstalledInfo>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn invalidate_detect_cache() {
    let mut guard = detect_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

impl ClaudeCodeTool {
    async fn install_inner(
        &self,
        progress: ProgressSink,
        force: bool,
    ) -> anyhow::Result<InstalledInfo> {
        let platform_pkg = platform_package_name()
            .ok_or_else(|| anyhow::anyhow!("unsupported platform for Claude Code"))?;

        let client = reqwest::Client::builder()
            .user_agent("agent-hub-cli-installer")
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: format!("Resolving latest {NPM_PACKAGE} version from npm registry..."),
        });
        let version = npm::latest_version(&client, NPM_PACKAGE).await?;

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
            message: format!("Fetching {platform_pkg}@{version} tarball metadata..."),
        });
        let meta = npm::tarball_meta(&client, platform_pkg, &version).await?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "Downloading Claude Code binary...".to_string(),
        });
        let bytes = crate::download_util::download_bytes(
            &client,
            &meta.url,
            crate::download_util::progress_reporter(self.id(), progress.clone()),
        )
        .await?;

        npm::verify_integrity(&bytes, meta.integrity.as_deref())?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "Unpacking...".to_string(),
        });
        let tool_root = crate::tools_dir()?.join("claude-code");
        std::fs::create_dir_all(&tool_root)?;
        let staging_dir =
            tool_root.join(format!(".partial-{version}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging_dir)?;
        let staged_exe = managed_exe_in(&staging_dir);
        if let Err(err) = extract_claude_binary(&bytes, &staged_exe) {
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
            message: format!("Claude Code {version} installed."),
        });

        invalidate_detect_cache();
        self.detect()
            .ok_or_else(|| anyhow::anyhow!("install finished but claude executable not found"))
    }
}

#[async_trait::async_trait]
impl CliTool for ClaudeCodeTool {
    fn id(&self) -> &'static str {
        "claude-code"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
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
            config_file: home.join(".claude").join("settings.json"),
        }
    }

    async fn uninstall(&self) -> anyhow::Result<()> {
        match self.detect() {
            None => anyhow::bail!("Claude Code is not installed"),
            Some(info) if info.externally_managed => anyhow::bail!(
                "this Claude Code install is managed by its own official installer (or was \
                 found on PATH); agent-hub does not manage it and will not delete it. Run the \
                 official uninstaller, or use 重新安装 to update/repair it in place."
            ),
            Some(_) => {
                let root = crate::tools_dir()?.join("claude-code");
                if root.is_dir() {
                    std::fs::remove_dir_all(&root)?;
                }
                invalidate_detect_cache();
                Ok(())
            }
        }
    }
}
