use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};

const OFFICIAL_NPM_REGISTRY: &str = "https://registry.npmjs.org";
const DOMESTIC_NPM_MIRROR: &str = "https://registry.npmmirror.com";

/// Primary npm registry URL, overridable via `AGENT_HUB_NPM_REGISTRY` /
/// `WIRELOOM_NPM_REGISTRY`.
pub(crate) fn registry_base() -> String {
    std::env::var("WIRELOOM_NPM_REGISTRY")
        .or_else(|_| std::env::var("AGENT_HUB_NPM_REGISTRY"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DOMESTIC_NPM_MIRROR.to_string())
}

/// Ordered list of npm registries to try: domestic mirror (`npmmirror.com`)
/// first for fast mainland-China downloads, followed by official
/// `registry.npmjs.org` as an automatic fallback (e.g. if `npmmirror.com`
/// hasn't synced a brand-new version yet).
pub(crate) fn candidate_registries() -> Vec<String> {
    if let Ok(custom) =
        std::env::var("WIRELOOM_NPM_REGISTRY").or_else(|_| std::env::var("AGENT_HUB_NPM_REGISTRY"))
    {
        let trimmed = custom.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            let mut v = vec![trimmed.clone()];
            if trimmed != OFFICIAL_NPM_REGISTRY {
                v.push(OFFICIAL_NPM_REGISTRY.to_string());
            }
            return v;
        }
    }
    vec![
        DOMESTIC_NPM_MIRROR.to_string(),
        OFFICIAL_NPM_REGISTRY.to_string(),
    ]
}

#[derive(Deserialize)]
struct RegistryPackage {
    #[serde(rename = "dist-tags")]
    dist_tags: DistTags,
}

#[derive(Deserialize)]
struct DistTags {
    latest: String,
}

#[derive(Deserialize)]
struct RegistryVersion {
    dist: RegistryDist,
}

#[derive(Deserialize)]
struct RegistryDist {
    tarball: String,
    #[serde(default)]
    integrity: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TarballMeta {
    pub url: String,
    pub integrity: Option<String>,
}

/// Fetches the `dist-tags.latest` version string for `package`, trying
/// `candidate_registries()` in order.
pub(crate) async fn latest_version(
    client: &reqwest::Client,
    package: &str,
) -> anyhow::Result<String> {
    let encoded = package.replace('/', "%2f");
    let mut last_err = None;
    for base in candidate_registries() {
        let url = format!("{base}/{encoded}");
        match client.get(&url).send().await {
            Ok(resp) => match resp.error_for_status() {
                Ok(ok_resp) => match ok_resp.json::<RegistryPackage>().await {
                    Ok(pkg) => return Ok(pkg.dist_tags.latest),
                    Err(e) => last_err = Some(anyhow::Error::from(e)),
                },
                Err(e) => last_err = Some(anyhow::Error::from(e)),
            },
            Err(e) => last_err = Some(anyhow::Error::from(e)),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to resolve latest npm version")))
}

/// Fetches the tarball URL and optional SRI integrity hash (`sha512-...`) for
/// `package` at `version`, trying `candidate_registries()` in order.
pub(crate) async fn tarball_meta(
    client: &reqwest::Client,
    package: &str,
    version: &str,
) -> anyhow::Result<TarballMeta> {
    let encoded = package.replace('/', "%2f");
    let mut last_err = None;
    for base in candidate_registries() {
        let url = format!("{base}/{encoded}/{version}");
        match client.get(&url).send().await {
            Ok(resp) => match resp.error_for_status() {
                Ok(ok_resp) => match ok_resp.json::<RegistryVersion>().await {
                    Ok(meta) => {
                        return Ok(TarballMeta {
                            url: meta.dist.tarball,
                            integrity: meta.dist.integrity,
                        });
                    }
                    Err(e) => last_err = Some(anyhow::Error::from(e)),
                },
                Err(e) => last_err = Some(anyhow::Error::from(e)),
            },
            Err(e) => last_err = Some(anyhow::Error::from(e)),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to fetch npm tarball metadata")))
}

/// Verifies `bytes` against an npm `dist.integrity` Subresource Integrity
/// string (e.g. `"sha512-<base64>"`). When the registry metadata includes a
/// `sha512-` digest, a mismatch aborts installation so truncated downloads or
/// tampered mirror responses never hit disk as executables.
pub(crate) fn verify_integrity(bytes: &[u8], expected: Option<&str>) -> anyhow::Result<()> {
    let Some(raw) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let Some(expected_b64) = raw
        .split_whitespace()
        .find_map(|token| token.strip_prefix("sha512-"))
    else {
        return Ok(());
    };
    let actual_b64 = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes));
    anyhow::ensure!(
        actual_b64 == expected_b64,
        "downloaded tarball failed SHA-512 integrity check (expected sha512-{expected_b64}, got sha512-{actual_b64})"
    );
    Ok(())
}

/// Atomically installs a newly extracted staging directory into
/// `<tool_root>/<version>`, keeping any previous installation intact until the
/// new directory is in place, then removes older version directories and
/// leftover staging directories.
pub(crate) fn commit_staged_version_dir(
    tool_root: &Path,
    version: &str,
    staging_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let final_dir = tool_root.join(version);
    let backup_dir = if final_dir.exists() {
        let bak = tool_root.join(format!(".old-{version}-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&final_dir, &bak)?;
        Some(bak)
    } else {
        None
    };

    if let Err(err) = std::fs::rename(staging_dir, &final_dir) {
        let _ = std::fs::remove_dir_all(staging_dir);
        if let Some(ref bak) = backup_dir {
            let _ = std::fs::rename(bak, &final_dir);
        }
        return Err(err.into());
    }

    if let Some(bak) = backup_dir {
        let _ = std::fs::remove_dir_all(bak);
    }

    cleanup_other_versions(tool_root, version);
    Ok(final_dir)
}

/// Best-effort cleanup of older version directories and stale `.partial-*` /
/// `.old-*` directories under `tool_root`, preserving `keep_version`.
pub(crate) fn cleanup_other_versions(tool_root: &Path, keep_version: &str) {
    let Ok(entries) = std::fs::read_dir(tool_root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        if name.to_str() == Some(keep_version) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_matching_sha512_integrity() {
        let payload = b"wireloom-integrity-check-payload";
        let b64 = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(payload));
        let sri = format!("sha512-{b64}");
        assert!(verify_integrity(payload, Some(&sri)).is_ok());
    }

    #[test]
    fn rejects_mismatched_sha512_integrity() {
        let payload = b"corrupted-payload";
        let wrong = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        assert!(verify_integrity(payload, Some(wrong)).is_err());
    }

    #[test]
    fn commit_staged_version_replaces_existing_and_cleans_old_versions() {
        let root = std::env::temp_dir().join(format!("agent-hub-stage-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("1.0.0")).unwrap();
        std::fs::write(root.join("1.0.0").join("bin.exe"), b"old").unwrap();

        let staging = root.join(".partial-1.1.0");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("bin.exe"), b"new").unwrap();

        let final_dir = commit_staged_version_dir(&root, "1.1.0", &staging).unwrap();
        assert_eq!(std::fs::read(final_dir.join("bin.exe")).unwrap(), b"new");
        assert!(!root.join("1.0.0").exists());
        assert!(!staging.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
