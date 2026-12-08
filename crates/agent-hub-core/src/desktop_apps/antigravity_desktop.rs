use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};

const TOOL_ID: &str = "antigravity-desktop";
const DOWNLOAD_PAGE_URL: &str = "https://antigravity.google/download";
const FALLBACK_BUILD: &str = "2.39.0-6460267027103744";
const GCS_HUB_PREFIX: &str = "https://storage.googleapis.com/antigravity-public/antigravity-hub/";

fn progress(sink: &ProgressSink, message: impl Into<String>) {
    let _ = sink.send(InstallProgress {
        tool_id: TOOL_ID,
        message: message.into(),
    });
}

pub fn unsupported_reason() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64" | "aarch64") | ("macos", "x86_64" | "aarch64") => None,
        ("windows", _) => Some("Google Antigravity 桌面版仅支持 Windows x64 / ARM64"),
        ("macos", _) => Some("Google Antigravity 桌面版仅支持 macOS Intel / Apple Silicon"),
        _ => Some("当前平台暂不支持通过此卡片自动下载安装 Google Antigravity 桌面版"),
    }
}

fn platform_artifact() -> anyhow::Result<(&'static str, &'static str)> {
    if let Some(reason) = unsupported_reason() {
        anyhow::bail!("{reason}");
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok(("windows-x64", "Antigravity-x64.exe")),
        ("windows", "aarch64") => Ok(("windows-arm", "Antigravity-arm64.exe")),
        ("macos", "aarch64") => Ok(("darwin-arm", "Antigravity.dmg")),
        ("macos", "x86_64") => Ok(("darwin-x64", "Antigravity.dmg")),
        _ => anyhow::bail!("不支持的平台架构"),
    }
}

fn fallback_installer_url(platform_slug: &str, filename: &str) -> String {
    format!("{GCS_HUB_PREFIX}{FALLBACK_BUILD}/{platform_slug}/{filename}")
}

fn extract_hub_url_from_html(html: &str, platform_slug: &str, filename: &str) -> Option<String> {
    let suffix = format!("/{platform_slug}/{filename}");
    let mut search_from = 0;
    while let Some(rel_idx) = html[search_from..].find(GCS_HUB_PREFIX) {
        let start = search_from + rel_idx;
        let rest = &html[start..];
        let end = rest
            .find(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ' ' | '\n' | '\r' | '\t'))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        if candidate.ends_with(&suffix) {
            return Some(candidate.to_string());
        }
        search_from = start + GCS_HUB_PREFIX.len();
    }
    None
}

async fn resolve_installer_url(
    client: &reqwest::Client,
    platform_slug: &str,
    filename: &str,
) -> String {
    if let Ok(resp) = client
        .get(DOWNLOAD_PAGE_URL)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(html) = resp.text().await {
                if let Some(url) = extract_hub_url_from_html(&html, platform_slug, filename) {
                    return url;
                }
            }
        }
    }
    fallback_installer_url(platform_slug, filename)
}

async fn download_installer(sink: &ProgressSink) -> anyhow::Result<PathBuf> {
    let (platform_slug, filename) = platform_artifact()?;
    let dir = crate::tools_dir()?.join(TOOL_ID);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{}-{filename}", uuid::Uuid::new_v4()));
    let temp = dest.with_extension("partial");
    let client = reqwest::Client::builder()
        .user_agent("agent-hub-desktop-installer")
        .build()?;

    progress(sink, "正在解析 Google Antigravity 桌面版最新下载地址...");
    let url = resolve_installer_url(&client, platform_slug, filename).await;

    progress(sink, "从 Google 官方源下载 Antigravity 桌面版安装包...");
    let progress_sink = sink.clone();
    let last_percent = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
    let result =
        crate::download_util::download_parallel(&client, &url, &temp, move |downloaded, total| {
            let Some(total) = total.filter(|total| *total > 0) else {
                return;
            };
            let percent = ((downloaded * 100) / total) as i64;
            if last_percent.swap(percent, std::sync::atomic::Ordering::Relaxed) != percent {
                progress(
                    &progress_sink,
                    format!(
                        "下载中 {percent}% ({}MB / {}MB)",
                        downloaded / 1048576,
                        total / 1048576
                    ),
                );
            }
        })
        .await;

    let result = result.and_then(|()| {
        let actual = std::fs::metadata(&temp)?.len();
        anyhow::ensure!(actual > 1024, "下载的安装包文件过小或不完整");
        Ok(())
    });
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, &dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(dest)
}

pub(crate) fn is_agy_desktop_display_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("antigravity")
        || trimmed.eq_ignore_ascii_case("google antigravity")
    {
        return true;
    }
    let rest = trimmed
        .strip_prefix("Antigravity ")
        .or_else(|| trimmed.strip_prefix("antigravity "))
        .or_else(|| trimmed.strip_prefix("Google Antigravity "))
        .or_else(|| trimmed.strip_prefix("google antigravity "));
    let Some(rest) = rest.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if rest.eq_ignore_ascii_case("desktop") {
        return true;
    }
    let ver_candidate = rest.trim_start_matches(['v', 'V']);
    ver_candidate
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn registry_entries() -> Option<Vec<serde_json::Value>> {
        let script = r#"@('HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') | ForEach-Object { Get-ItemProperty -Path $_ -ErrorAction SilentlyContinue } | Where-Object { $_.DisplayName -like '*Antigravity*' } | Select-Object DisplayName,DisplayVersion,InstallLocation,DisplayIcon,UninstallString | ConvertTo-Json -Compress"#;
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        Some(match json {
            serde_json::Value::Array(entries) => entries,
            serde_json::Value::Null => vec![],
            entry => vec![entry],
        })
    }

    fn is_valid_windows_desktop_exe(exe: &Path) -> bool {
        if !exe.is_file() {
            return false;
        }
        if let Some(parent) = exe.parent() {
            if parent.join("resources").join("app").join("product.json").exists() {
                return false;
            }
        }
        true
    }

    fn strip_icon_index(raw: &str) -> &str {
        let trimmed = raw.trim().trim_matches('"');
        trimmed
            .rsplit_once(',')
            .filter(|(_, idx)| idx.trim().parse::<i32>().is_ok())
            .map(|(path, _)| path.trim().trim_matches('"'))
            .unwrap_or(trimmed)
    }

    fn parse_entry(entry: &serde_json::Value) -> Option<DesktopAppInfo> {
        let name = entry.get("DisplayName")?.as_str()?;
        if !is_agy_desktop_display_name(name) {
            return None;
        }
        let version = entry
            .get("DisplayVersion")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("已安装")
            .to_string();

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(icon) = entry.get("DisplayIcon").and_then(|v| v.as_str()) {
            let p = strip_icon_index(icon);
            if !p.is_empty() && p.to_ascii_lowercase().ends_with(".exe") {
                candidates.push(PathBuf::from(p));
            }
        }
        if let Some(loc) = entry.get("InstallLocation").and_then(|v| v.as_str()) {
            let loc = loc.trim().trim_matches('"');
            if !loc.is_empty() {
                candidates.push(PathBuf::from(loc).join("Antigravity.exe"));
            }
        }
        if let Some(uninst) = entry.get("UninstallString").and_then(|v| v.as_str()) {
            let cleaned = uninst.trim().trim_matches('"');
            let exe_part = cleaned.split(".exe").next().unwrap_or(cleaned);
            let full = PathBuf::from(format!("{exe_part}.exe"));
            if let Some(parent) = full.parent() {
                candidates.push(parent.join("Antigravity.exe"));
            }
        }

        for exe in candidates {
            if is_valid_windows_desktop_exe(&exe) {
                let install_location = exe
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| exe.clone());
                return Some(DesktopAppInfo {
                    version,
                    install_location,
                    executable_path: exe,
                });
            }
        }
        None
    }

    fn standard_exe_candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for env_key in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
                out.push(base.join("Programs").join("antigravity").join("Antigravity.exe"));
                out.push(base.join("Programs").join("Antigravity").join("Antigravity.exe"));
                out.push(base.join("antigravity").join("Antigravity.exe"));
                out.push(base.join("Antigravity").join("Antigravity.exe"));
            }
        }
        out
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        if let Some(entries) = registry_entries() {
            if let Some(found) = entries.iter().find_map(parse_entry) {
                return Some(found);
            }
        }
        for exe in standard_exe_candidates() {
            if is_valid_windows_desktop_exe(&exe) {
                let install_location = exe
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| exe.clone());
                return Some(DesktopAppInfo {
                    version: "已安装".to_string(),
                    install_location,
                    executable_path: exe,
                });
            }
        }
        None
    }

    fn verify_signature(path: &Path) -> anyhow::Result<()> {
        let quoted = path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$sig = Get-AuthenticodeSignature -LiteralPath '{quoted}'; [pscustomobject]@{{Status = [string]$sig.Status; Subject = [string]$sig.SignerCertificate.Subject}} | ConvertTo-Json -Compress"
        );
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        anyhow::ensure!(output.status.success(), "无法检查安装包数字签名，已拒绝运行");
        let signature: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let status = signature.get("Status").and_then(|value| value.as_str());
        let subject = signature
            .get("Subject")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        anyhow::ensure!(
            status == Some("Valid"),
            "安装包签名验证失败，已拒绝运行（状态：{}；签名主体：{subject}）",
            status.unwrap_or("unknown")
        );
        Ok(())
    }

    pub async fn install(sink: ProgressSink) -> anyhow::Result<String> {
        let installer = download_installer(&sink).await?;
        progress(&sink, "校验 Windows 安装包签名...");
        verify_signature(&installer)?;
        std::process::Command::new(&installer).spawn()?;
        progress(&sink, "已打开官方安装器，请按提示完成安装后刷新状态。");
        Ok("已打开官方安装器，请按提示完成安装后刷新状态。".to_string())
    }

    pub fn launch() -> anyhow::Result<()> {
        let app = detect().ok_or_else(|| {
            anyhow::anyhow!("未检测到 Google Antigravity 桌面版，请先完成安装")
        })?;
        std::process::Command::new(app.executable_path).spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        let mut candidates = vec![PathBuf::from("/Applications/Antigravity.app")];
        if let Some(base) = directories::BaseDirs::new() {
            candidates.push(base.home_dir().join("Applications/Antigravity.app"));
        }
        for app in candidates {
            let plist = app.join("Contents/Info.plist");
            if !app.is_dir() || !plist.is_file() {
                continue;
            }
            if app
                .join("Contents/Resources/app/product.json")
                .exists()
            {
                continue;
            }
            let version = std::process::Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleShortVersionString"])
                .arg(&plist)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "已安装".to_string());
            return Some(DesktopAppInfo {
                version,
                install_location: app.clone(),
                executable_path: app,
            });
        }
        None
    }

    pub async fn install(sink: ProgressSink) -> anyhow::Result<String> {
        let installer = download_installer(&sink).await?;
        let status = std::process::Command::new("open").arg(&installer).status()?;
        anyhow::ensure!(status.success(), "无法打开 Antigravity 官方磁盘映像");
        progress(
            &sink,
            "已打开官方磁盘映像，请将 Antigravity.app 拖入 Applications 完成安装后刷新状态。",
        );
        Ok("已打开官方磁盘映像，请将 Antigravity.app 拖入 Applications 完成安装后刷新状态。".to_string())
    }

    pub fn launch() -> anyhow::Result<()> {
        let app = detect().ok_or_else(|| {
            anyhow::anyhow!("未检测到 Google Antigravity 桌面版，请先完成安装")
        })?;
        std::process::Command::new("open")
            .arg(app.install_location)
            .spawn()?;
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod unsupported_impl {
    use super::*;
    pub fn detect() -> Option<DesktopAppInfo> {
        None
    }
    pub async fn install(_sink: ProgressSink) -> anyhow::Result<String> {
        anyhow::bail!("{}", unsupported_reason().unwrap_or("当前平台不支持"))
    }
    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("{}", unsupported_reason().unwrap_or("当前平台不支持"))
    }
}

#[cfg(target_os = "macos")]
pub use macos_impl::{detect, install, launch};
#[cfg(not(any(windows, target_os = "macos")))]
pub use unsupported_impl::{detect, install, launch};
#[cfg(windows)]
pub use windows_impl::{detect, install, launch};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_antigravity_desktop_display_names() {
        assert!(is_agy_desktop_display_name("Antigravity"));
        assert!(is_agy_desktop_display_name("Google Antigravity"));
        assert!(is_agy_desktop_display_name("Antigravity Desktop"));
        assert!(is_agy_desktop_display_name("Antigravity 2.39.0"));
        assert!(is_agy_desktop_display_name("Antigravity v2.39.0"));
        assert!(!is_agy_desktop_display_name("Antigravity CLI"));
        assert!(!is_agy_desktop_display_name("Antigravity IDE"));
    }

    #[test]
    fn extracts_hub_url_from_download_page_html() {
        let html = r#"<a href="https://storage.googleapis.com/antigravity-public/antigravity-hub/2.40.1-99999/windows-x64/Antigravity-x64.exe">Download</a>"#;
        assert_eq!(
            extract_hub_url_from_html(html, "windows-x64", "Antigravity-x64.exe").as_deref(),
            Some("https://storage.googleapis.com/antigravity-public/antigravity-hub/2.40.1-99999/windows-x64/Antigravity-x64.exe")
        );
    }
}
