//! Installs a skill from a GitHub repository subdirectory.
//!
//! Downloads the branch tarball, extracts just the requested subdirectory
//! into a staging folder, then hands it to `adopt_into_ssot`. The tarball's
//! top-level folder name (`<repo>-<branch>`) is stripped generically rather
//! than assumed, so branches with slashes still work.

use super::{adopt_into_ssot, sanitize_directory, InstalledSkill, SkillTargets};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Upper bound on the downloaded tarball. Skill repos are Markdown; a normal
/// one is well under this. Guards against a hostile repo trying to fill the
/// disk before the extractor's own budget can kick in.
const MAX_TARBALL_BYTES: u64 = 128 * 1024 * 1024;
/// Cap on total extracted bytes — a compressed archive can expand far beyond
/// its download size (a "zip bomb"), so the unpack step needs its own limit.
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

fn validate_ref(owner: &str, repo: &str, branch: &str) -> anyhow::Result<()> {
    fn ok_segment(s: &str, allow_slash: bool) -> bool {
        !s.is_empty()
            && s.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '_' | '.')
                    || (allow_slash && c == '/')
            })
    }
    if !ok_segment(owner, false) || !ok_segment(repo, false) {
        anyhow::bail!("非法的 GitHub 仓库坐标: {owner}/{repo}");
    }
    if !ok_segment(branch, true) || branch.contains("..") {
        anyhow::bail!("非法的分支名: {branch}");
    }
    Ok(())
}

/// `owner`/`repo`/`branch` identify the repo; `subdir` is the path inside it
/// that holds the skill (its `SKILL.md`). An empty `subdir` treats the repo
/// root as the skill.
pub async fn install_from_github(
    owner: &str,
    repo: &str,
    branch: &str,
    subdir: &str,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    validate_ref(owner, repo, branch)?;

    let subdir = subdir.trim().trim_matches('/');
    let directory = if subdir.is_empty() {
        repo.to_string()
    } else {
        subdir.rsplit('/').next().unwrap_or(subdir).to_string()
    };
    let directory = sanitize_directory(&directory)?;

    let client = reqwest::Client::builder().user_agent("agent-hub").build()?;
    let url = format!("https://codeload.github.com/{owner}/{repo}/tar.gz/refs/heads/{branch}");
    let bytes = download_capped(&client, &url).await?;

    let staging =
        std::env::temp_dir().join(format!("agent-hub-skill-stage-{}", uuid::Uuid::new_v4()));
    let dest = staging.join(&directory);
    let extract_result = extract_subdir(&bytes, subdir, &dest);
    let result = extract_result.and_then(|_| {
        let source = format!("github:{owner}/{repo}@{branch}/{subdir}");
        adopt_into_ssot(&dest, &directory, source, targets)
    });
    let _ = std::fs::remove_dir_all(&staging);
    result
}

async fn download_capped(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    use futures_util::StreamExt;
    let resp = client.get(url).send().await?.error_for_status()?;
    if let Some(len) = resp.content_length() {
        if len > MAX_TARBALL_BYTES {
            anyhow::bail!("仓库压缩包过大: {len} 字节");
        }
    }
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if buf.len() as u64 + chunk.len() as u64 > MAX_TARBALL_BYTES {
            anyhow::bail!("仓库压缩包超过 {MAX_TARBALL_BYTES} 字节上限");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Extracts entries under `<top>/<subdir>/` (where `<top>` is the tarball's
/// single root folder) into `dest`, stripping both the top folder and the
/// subdir prefix so `dest` ends up being the skill folder itself.
fn extract_subdir(tarball: &[u8], subdir: &str, dest: &Path) -> anyhow::Result<()> {
    let gz = flate2::read::GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(gz);

    let mut total: u64 = 0;
    let mut wrote_any = false;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();

        // Strip the tarball's root folder (`<repo>-<branch>/`).
        let mut comps = path.components();
        comps.next();
        let rel: PathBuf = comps.as_path().to_path_buf();
        let Some(rel_str) = rel.to_str() else {
            continue;
        };
        if rel_str.is_empty() {
            continue;
        }

        // Keep only what's under the requested subdir, and re-root it.
        let inner: &str = if subdir.is_empty() {
            rel_str
        } else {
            let prefix = format!("{subdir}/");
            if rel_str == subdir {
                continue; // the subdir entry itself
            }
            match rel_str.strip_prefix(&prefix) {
                Some(s) => s,
                None => continue,
            }
        };
        if inner.is_empty() {
            continue;
        }

        let out_path = safe_join(dest, inner)?;
        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        total += data.len() as u64;
        if total > MAX_EXTRACTED_BYTES {
            anyhow::bail!("解压内容超过 {MAX_EXTRACTED_BYTES} 字节上限");
        }
        std::fs::write(&out_path, data)?;
        wrote_any = true;
    }

    if !wrote_any {
        anyhow::bail!("在仓库里没找到该子目录，或子目录为空");
    }
    Ok(())
}

/// Joins `rel` onto `base`, refusing any component that would escape `base`
/// (`..`, absolute paths). The tarball is third-party, so paths can't be
/// trusted.
fn safe_join(base: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    use std::path::Component;
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            _ => anyhow::bail!("压缩包内存在非法路径: {rel}"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_ref_rejects_injection() {
        assert!(validate_ref("owner", "repo", "main").is_ok());
        assert!(validate_ref("../x", "repo", "main").is_err());
        assert!(validate_ref("owner", "re po", "main").is_err());
        assert!(validate_ref("owner", "repo", "../../etc").is_err());
        assert!(validate_ref("owner", "repo", "feature/x").is_ok());
    }

    #[test]
    fn safe_join_blocks_escape() {
        let base = std::env::temp_dir().join("agent-hub-safejoin");
        assert!(safe_join(&base, "a/b.txt").is_ok());
        assert!(safe_join(&base, "../evil").is_err());
        assert!(safe_join(&base, "/etc/passwd").is_err());
    }

    #[test]
    fn extract_pulls_only_requested_subdir() {
        // Build a tiny tar.gz: top/skills/demo/SKILL.md + top/other/x.txt
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let mut add = |name: &str, body: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, body).unwrap();
            };
            add("repo-main/skills/demo/SKILL.md", b"---\nname: Demo\n---\n");
            add("repo-main/other/x.txt", b"nope");
            builder.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default());
            enc.write_all(&tar_buf).unwrap();
            enc.finish().unwrap();
        }

        let dest = std::env::temp_dir().join(format!("agent-hub-extract-{}", uuid::Uuid::new_v4()));
        extract_subdir(&gz, "skills/demo", &dest).unwrap();
        assert!(dest.join("SKILL.md").is_file());
        assert!(!dest.join("x.txt").exists());
        let _ = std::fs::remove_dir_all(&dest);
    }
}
