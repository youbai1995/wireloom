use super::npm;
use super::{CliTool, ConfigPaths, InstallProgress, InstalledInfo, ProgressSink};
use std::io::Read;
use std::path::PathBuf;

pub struct CodexTool;

const NPM_PACKAGE: &str = "@openai/codex";

/// The npm package `@openai/codex` is just a thin JS shim
/// (`bin/codex.js`) that re-execs a platform-specific optionalDependency
/// whose payload is a prebuilt native binary under
/// `vendor/<target-triple>/bin/codex(.exe)`. Because that payload needs no
/// Node.js to *run*, we skip Node/npm entirely and fetch it straight from
/// the registry over plain HTTP, then unpack it ourselves.
///
/// As of 0.147.x those platform payloads are *not* separate npm packages —
/// `@openai/codex-win32-x64` etc. don't exist on the registry anymore.
/// They're published as `npm:` aliases: the same package name
/// `@openai/codex`, but under a platform-suffixed version string like
/// `0.147.0-win32-x64` (see the `optionalDependencies` block of the root
/// package's `0.147.0` metadata). Querying `/@openai%2fcodex-win32-x64/0.147.0`
/// 404s; the real URL is `/@openai%2fcodex/0.147.0-win32-x64`.
fn platform_suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("win32-x64"),
        ("windows", "aarch64") => Some("win32-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}

fn target_triple() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        _ => None,
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "codex.exe"
    } else {
        "codex"
    }
}

fn managed_dir(version: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::tools_dir()?.join("codex").join(version))
}

fn managed_exe(version: &str) -> anyhow::Result<PathBuf> {
    Ok(managed_exe_in(&managed_dir(version)?))
}

fn already_installed_versions() -> Vec<(semver::Version, String, PathBuf)> {
    let Ok(root) = crate::tools_dir().map(|d| d.join("codex")) else {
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

/// Parses a `~/.agent-hub/tools/codex/<version>` entry into a semver + the
/// managed exe path, filtering out anything that isn't a valid version dir
/// or doesn't have the exe actually installed under it.
fn parse_version_dir(
    file_name: &std::ffi::OsStr,
    dir: &std::path::Path,
) -> Option<(semver::Version, String, PathBuf)> {
    let raw = file_name.to_str()?.to_string();
    let parsed = semver::Version::parse(&raw).ok()?;
    let exe = managed_exe_in(dir);
    exe.is_file().then_some((parsed, raw, exe))
}

fn latest_local_install() -> Option<(String, PathBuf)> {
    let mut versions = already_installed_versions();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    versions
        .into_iter()
        .last()
        .map(|(_, raw, path)| (raw, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn codex_package_paths_stay_under_destination() {
        let dest = std::env::temp_dir().join("agent-hub-codex-path-check");
        assert_eq!(
            safe_codex_path(&dest, "bin/codex").unwrap(),
            dest.join("bin/codex")
        );
        for path in ["../outside", "bin/../../outside", "/outside", "", "."] {
            assert!(safe_codex_path(&dest, path).is_err(), "accepted {path}");
        }
        if cfg!(windows) {
            assert!(safe_codex_path(&dest, "C:\\outside").is_err());
            assert!(safe_codex_path(&dest, "..\\outside").is_err());
        }
    }

    #[test]
    fn extracts_valid_codex_binary_from_tarball() {
        let triple = target_triple().unwrap();
        let dest =
            std::env::temp_dir().join(format!("agent-hub-codex-extract-{}", uuid::Uuid::new_v4()));
        let bytes = package_with_entry(
            &format!("package/vendor/{triple}/bin/{}", exe_name()),
            b"codex",
            tar::EntryType::Regular,
        );
        extract_codex_binaries(&bytes, triple, &dest).unwrap();
        assert_eq!(
            fs::read(dest.join("bin").join(exe_name())).unwrap(),
            b"codex"
        );
        fs::remove_dir_all(dest).unwrap();
    }

    #[test]
    fn rejects_traversal_in_codex_tarball_without_writing_outside() {
        let triple = target_triple().unwrap();
        let root =
            std::env::temp_dir().join(format!("agent-hub-codex-escape-{}", uuid::Uuid::new_v4()));
        let dest = root.join("managed");
        let malicious = format!("package/vendor/{triple}/../../../../escape.txt");
        let bytes = package_with_raw_entry(&malicious, b"escape");
        assert!(extract_codex_binaries(&bytes, triple, &dest).is_err());
        assert!(!root.join("escape.txt").exists());
        let _ = fs::remove_dir_all(root);
    }

    fn package_with_raw_entry(path: &str, body: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            let name = header.as_mut_bytes();
            name[..100].fill(0);
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            builder.append(&header, body).unwrap();
            builder.finish().unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn rejects_symlink_codex_entry() {
        let triple = target_triple().unwrap();
        let dest =
            std::env::temp_dir().join(format!("agent-hub-codex-link-{}", uuid::Uuid::new_v4()));
        let bytes = package_with_entry(
            &format!("package/vendor/{triple}/bin/{}", exe_name()),
            b"",
            tar::EntryType::Symlink,
        );
        assert!(extract_codex_binaries(&bytes, triple, &dest).is_err());
        assert!(!dest.join("bin").join(exe_name()).exists());
        let _ = fs::remove_dir_all(dest);
    }

    fn package_with_entry(path: &str, body: &[u8], kind: tar::EntryType) -> Vec<u8> {
        use std::io::Write;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_entry_type(kind);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, body).unwrap();
            builder.finish().unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parse_version_dir_rejects_non_semver_names() {
        let tmp = std::env::temp_dir().join("agent-hub-test-codex-non-semver");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("bin")).unwrap();
        fs::write(tmp.join("bin").join(exe_name()), b"").unwrap();

        let result = parse_version_dir(std::ffi::OsStr::new("latest"), &tmp);
        assert!(result.is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_version_dir_rejects_missing_exe() {
        let tmp = std::env::temp_dir().join("agent-hub-test-codex-missing-exe");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let result = parse_version_dir(std::ffi::OsStr::new("0.5.0"), &tmp);
        assert!(result.is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_version_dir_accepts_valid_semver_with_exe() {
        let tmp = std::env::temp_dir().join("agent-hub-test-codex-valid");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("bin")).unwrap();
        fs::write(tmp.join("bin").join(exe_name()), b"").unwrap();

        let (version, raw, exe) = parse_version_dir(std::ffi::OsStr::new("0.5.0"), &tmp).unwrap();
        assert_eq!(version, semver::Version::parse("0.5.0").unwrap());
        assert_eq!(raw, "0.5.0");
        assert_eq!(exe, tmp.join("bin").join(exe_name()));
        let _ = fs::remove_dir_all(&tmp);
    }
}

fn detect_uncached() -> Option<InstalledInfo> {
    if let Some((version, path)) = latest_local_install() {
        return Some(InstalledInfo {
            version,
            executable_path: path,
            externally_managed: false,
        });
    }
    // Fall back to whatever is already on PATH (e.g. a prior `npm
    // install -g @openai/codex`) — detect but never touch it.
    if let Ok(path) = which::which("codex") {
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

impl CodexTool {
    async fn install_inner(
        &self,
        progress: ProgressSink,
        force: bool,
    ) -> anyhow::Result<InstalledInfo> {
        let suffix = platform_suffix()
            .ok_or_else(|| anyhow::anyhow!("unsupported platform for Codex CLI"))?;
        let triple =
            target_triple().ok_or_else(|| anyhow::anyhow!("unsupported platform for Codex CLI"))?;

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

        let platform_version = format!("{version}-{suffix}");
        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: format!("Fetching {NPM_PACKAGE}@{platform_version} tarball metadata..."),
        });
        let meta = npm::tarball_meta(&client, NPM_PACKAGE, &platform_version).await?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: "Downloading Codex CLI binary...".to_string(),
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
        let tool_root = crate::tools_dir()?.join("codex");
        std::fs::create_dir_all(&tool_root)?;
        let staging_dir =
            tool_root.join(format!(".partial-{version}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging_dir)?;
        if let Err(err) = extract_codex_binaries(&bytes, triple, &staging_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let staged_exe = managed_exe_in(&staging_dir);
            let mut perms = std::fs::metadata(&staged_exe)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&staged_exe, perms)?;
        }

        npm::commit_staged_version_dir(&tool_root, &version, &staging_dir)?;

        let _ = progress.send(InstallProgress {
            tool_id: self.id(),
            message: format!("Codex CLI {version} installed."),
        });

        invalidate_detect_cache();
        self.detect()
            .ok_or_else(|| anyhow::anyhow!("install finished but codex executable not found"))
    }
}

#[async_trait::async_trait]
impl CliTool for CodexTool {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex CLI"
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
            config_file: home.join(".codex").join("config.toml"),
        }
    }

    async fn uninstall(&self) -> anyhow::Result<()> {
        match self.detect() {
            None => anyhow::bail!("Codex CLI is not installed"),
            Some(info) if info.externally_managed => anyhow::bail!(
                "this Codex CLI install was found on PATH (e.g. `npm install -g`); \
                 agent-hub does not manage it and will not delete it"
            ),
            Some(_) => {
                let root = crate::tools_dir()?.join("codex");
                if root.is_dir() {
                    std::fs::remove_dir_all(&root)?;
                }
                invalidate_detect_cache();
                Ok(())
            }
        }
    }
}

/// npm tarballs are plain gzip+tar with everything nested under a `package/`
/// prefix, e.g. `package/vendor/<triple>/bin/codex.exe`. We only pull out
/// the `vendor/<triple>/**` subtree for our target platform, skipping
/// anything else in the tarball.
fn extract_codex_binaries(
    tarball_bytes: &[u8],
    triple: &str,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    let gz = flate2::read::GzDecoder::new(tarball_bytes);
    let mut archive = tar::Archive::new(gz);
    let wanted_prefix = format!("package/vendor/{triple}/");

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        let Some(path_str) = path.to_str() else {
            continue;
        };
        if !path_str.starts_with(&wanted_prefix) {
            continue;
        }
        let relative = &path_str[wanted_prefix.len()..];
        if relative.is_empty() {
            continue;
        }
        let out_path = safe_codex_path(dest, relative)?;
        if !entry.header().entry_type().is_file() {
            anyhow::bail!("non-file entry in codex package: {path_str}");
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        std::fs::write(&out_path, buf)?;
    }

    if !managed_exe_in(dest).is_file() {
        anyhow::bail!("codex executable not found in downloaded tarball for target {triple}");
    }
    Ok(())
}

fn safe_codex_path(dest: &std::path::Path, relative: &str) -> anyhow::Result<PathBuf> {
    use std::path::Component;

    let mut out = dest.to_path_buf();
    let mut found_component = false;
    for component in std::path::Path::new(relative).components() {
        match component {
            Component::Normal(part) => {
                out.push(part);
                found_component = true;
            }
            _ => anyhow::bail!("invalid path in codex package: {relative}"),
        }
    }
    anyhow::ensure!(found_component, "empty path in codex package");
    Ok(out)
}

fn managed_exe_in(dest: &std::path::Path) -> PathBuf {
    dest.join("bin").join(exe_name())
}
