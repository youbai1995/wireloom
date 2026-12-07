use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};

const TOOL_ID: &str = "deepseek-desktop";
const WINDOWS_URL: &str = "https://download.deepseek.com/desktop/dsh-latest-windows-x64.exe";
const MACOS_URL: &str = "https://download.deepseek.com/desktop/dsh-latest-macos-arm64.dmg";

fn progress(sink: &ProgressSink, message: impl Into<String>) {
    let _ = sink.send(InstallProgress {
        tool_id: TOOL_ID,
        message: message.into(),
    });
}

pub fn unsupported_reason() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        None
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        None
    } else if cfg!(target_os = "macos") {
        Some("DeepSeek 官方桌面版仅支持 Apple silicon（macOS 13+）")
    } else if cfg!(target_os = "windows") {
        Some("DeepSeek 官方桌面版仅支持 Windows x64")
    } else {
        Some("DeepSeek 官方尚未提供 Linux 桌面安装包")
    }
}

fn installer_url() -> anyhow::Result<&'static str> {
    if let Some(reason) = unsupported_reason() {
        anyhow::bail!("{reason}");
    }
    if cfg!(target_os = "windows") {
        Ok(WINDOWS_URL)
    } else {
        Ok(MACOS_URL)
    }
}

/// Download to a fresh file so a failed request never leaves a runnable partial installer.
async fn download_installer(sink: &ProgressSink, filename: &str) -> anyhow::Result<PathBuf> {
    let url = installer_url()?;
    let dir = crate::tools_dir()?.join(TOOL_ID);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), filename));
    let temp = dest.with_extension("partial");
    let client = reqwest::Client::builder()
        .user_agent("agent-hub-desktop-installer")
        .build()?;
    // Some CDN/proxy paths omit Content-Length from HEAD while serving the
    // installer normally. A one-byte range GET may still report the full size.
    let expected = match client.head(url).send().await {
        Ok(response) if response.status().is_success() => {
            crate::download_util::header_content_length(response.headers()).filter(|size| *size > 0)
        }
        _ => None,
    };
    let expected = match expected {
        Some(size) => Some(size),
        None => {
            let response = client
                .get(url)
                .header(reqwest::header::RANGE, "bytes=0-0")
                .send()
                .await?;
            if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|range| range.rsplit_once('/'))
                    .and_then(|(_, size)| size.parse::<u64>().ok())
                    .filter(|size| *size > 0)
            } else {
                None
            }
        }
    };
    progress(sink, "从 DeepSeek 官网下载安装包...");
    let progress_sink = sink.clone();
    let last_percent = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
    let result =
        crate::download_util::download_parallel(&client, url, &temp, move |downloaded, total| {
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
        anyhow::ensure!(actual > 0, "安装包为空");
        if let Some(expected) = expected {
            anyhow::ensure!(
                actual == expected,
                "安装包大小不符：预期 {expected} 字节，实际 {actual} 字节"
            );
        }
        Ok(())
    });
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    // A unique destination avoids replacing an installer that may still be running.
    if let Err(error) = std::fs::rename(&temp, &dest) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(dest)
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn registry_entries() -> Option<Vec<serde_json::Value>> {
        let script = r#"@('HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') | ForEach-Object { Get-ItemProperty -Path $_ -ErrorAction SilentlyContinue } | Where-Object { $_.DisplayName -like '*DeepSeek*Harness*' } | Select-Object DisplayName,DisplayVersion,InstallLocation,DisplayIcon | ConvertTo-Json -Compress"#;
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

    fn parse_entry(entry: &serde_json::Value) -> Option<DesktopAppInfo> {
        let name = entry.get("DisplayName")?.as_str()?;
        if !name.to_ascii_lowercase().contains("deepseek")
            || !name.to_ascii_lowercase().contains("harness")
        {
            return None;
        }
        let location = PathBuf::from(entry.get("InstallLocation")?.as_str()?);
        let icon = entry.get("DisplayIcon")?.as_str()?.trim().trim_matches('"');
        let icon = icon
            .rsplit_once(',')
            .filter(|(_, index)| index.parse::<u32>().is_ok())
            .map(|(path, _)| path)
            .unwrap_or(icon)
            .trim_matches('"');
        let exe = PathBuf::from(icon);
        if !location.is_absolute() || !exe.is_file() || !exe.starts_with(&location) {
            return None;
        }
        Some(DesktopAppInfo {
            version: entry
                .get("DisplayVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            install_location: location,
            executable_path: exe,
        })
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        registry_entries()?.iter().find_map(parse_entry)
    }

    fn verify_signature(path: &Path) -> anyhow::Result<()> {
        // Quote for PowerShell's single-quoted string syntax; path is generated by us.
        let quoted = path.to_string_lossy().replace('\'', "''");
        let script = format!("$sig = Get-AuthenticodeSignature -LiteralPath '{quoted}'; [pscustomobject]@{{Status = [string]$sig.Status; Subject = [string]$sig.SignerCertificate.Subject}} | ConvertTo-Json -Compress");
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        anyhow::ensure!(output.status.success(), "无法检查安装包签名，已拒绝运行");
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
        installer_url()?;
        let installer = download_installer(&sink, "dsh-latest-windows-x64.exe").await?;
        progress(&sink, "校验 Windows 安装包签名...");
        verify_signature(&installer)?;
        // Do not wait for completion: the vendor's interactive installer owns the rest of the flow.
        std::process::Command::new(&installer).spawn()?;
        progress(&sink, "已打开官方安装器，请按提示完成安装后刷新状态。");
        Ok("已打开官方安装器，请按提示完成安装后刷新状态。".to_string())
    }

    pub fn launch() -> anyhow::Result<()> {
        installer_url()?;
        let app = detect()
            .ok_or_else(|| anyhow::anyhow!("未检测到 DeepSeek Harness 桌面版，请先完成官方安装"))?;
        std::process::Command::new(app.executable_path).spawn()?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn rejects_unrelated_registry_entry() {
            let entry = serde_json::json!({"DisplayName":"DeepSeek Chat", "InstallLocation":"C:\\invalid", "DisplayIcon":"C:\\invalid\\app.exe"});
            assert!(parse_entry(&entry).is_none());
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;

    fn parse_bundle_info(json: &serde_json::Value) -> Option<(String, String)> {
        let id = json.get("CFBundleIdentifier")?.as_str()?;
        let name = json
            .get("CFBundleName")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let display = json
            .get("CFBundleDisplayName")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if !id.to_ascii_lowercase().starts_with("com.deepseek.")
            || !(name.to_ascii_lowercase().contains("harness")
                || display.to_ascii_lowercase().contains("harness"))
        {
            return None;
        }
        let executable = json.get("CFBundleExecutable")?.as_str()?;
        if executable.is_empty() || Path::new(executable).components().count() != 1 {
            return None;
        }
        Some((
            executable.to_string(),
            json.get("CFBundleShortVersionString")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
                .to_string(),
        ))
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        for parent in [
            Some(PathBuf::from("/Applications")),
            directories::BaseDirs::new().map(|dirs| dirs.home_dir().join("Applications")),
        ]
        .into_iter()
        .flatten()
        {
            let Ok(entries) = std::fs::read_dir(parent) else {
                continue;
            };
            for entry in entries.flatten() {
                let app = entry.path();
                if app.extension().is_none_or(|ext| ext != "app") {
                    continue;
                }
                let plist = app.join("Contents/Info.plist");
                let Ok(output) = std::process::Command::new("plutil")
                    .args(["-convert", "json", "-o", "-"])
                    .arg(plist)
                    .output()
                else {
                    continue;
                };
                if !output.status.success() {
                    continue;
                }
                let Ok(json) = serde_json::from_slice(&output.stdout) else {
                    continue;
                };
                let Some((executable, version)) = parse_bundle_info(&json) else {
                    continue;
                };
                let executable_path = app.join("Contents/MacOS").join(executable);
                if executable_path.is_file() {
                    return Some(DesktopAppInfo {
                        version,
                        install_location: app,
                        executable_path,
                    });
                }
            }
        }
        None
    }

    pub async fn install(sink: ProgressSink) -> anyhow::Result<String> {
        installer_url()?;
        let installer = download_installer(&sink, "dsh-latest-macos-arm64.dmg").await?;
        let status = std::process::Command::new("open")
            .arg(&installer)
            .status()?;
        anyhow::ensure!(status.success(), "无法打开 DeepSeek 官方磁盘映像");
        progress(&sink, "已打开官方磁盘映像，请按提示完成安装后刷新状态。");
        Ok("已打开官方磁盘映像，请按提示完成安装后刷新状态。".to_string())
    }

    pub fn launch() -> anyhow::Result<()> {
        installer_url()?;
        let app = detect()
            .ok_or_else(|| anyhow::anyhow!("未检测到 DeepSeek Harness 桌面版，请先完成官方安装"))?;
        std::process::Command::new("open")
            .arg(app.install_location)
            .spawn()?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn matches_only_harness_bundle() {
            assert!(parse_bundle_info(&serde_json::json!({"CFBundleIdentifier":"com.deepseek.harness", "CFBundleName":"DeepSeek Harness", "CFBundleExecutable":"Harness"})).is_some());
            assert!(parse_bundle_info(&serde_json::json!({"CFBundleIdentifier":"com.deepseek.chat", "CFBundleName":"DeepSeek Chat", "CFBundleExecutable":"Chat"})).is_none());
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod unsupported_impl {
    use super::*;
    pub fn detect() -> Option<DesktopAppInfo> {
        None
    }
    pub async fn install(_sink: ProgressSink) -> anyhow::Result<String> {
        anyhow::bail!("{}", unsupported_reason().unwrap())
    }
    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("{}", unsupported_reason().unwrap())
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
    fn official_source_is_platform_gated() {
        match installer_url() {
            Ok(url) => {
                assert!(url.starts_with("https://download.deepseek.com/desktop/dsh-latest-"))
            }
            Err(_) => assert!(unsupported_reason().is_some()),
        }
    }
}
