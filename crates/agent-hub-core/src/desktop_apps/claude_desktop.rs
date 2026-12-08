use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

const TOOL_ID: &str = "claude-desktop";
const WINDOWS_URL: &str = "https://claude.ai/api/desktop/win32/x64/msix/latest/redirect";
const MACOS_URL: &str = "https://claude.ai/api/desktop/darwin/universal/dmg/latest/redirect";

fn progress(sink: &ProgressSink, message: impl Into<String>) {
    let _ = sink.send(InstallProgress {
        tool_id: TOOL_ID,
        message: message.into(),
    });
}

pub fn unsupported_reason() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") | ("macos", "x86_64" | "aarch64") => None,
        ("windows", _) => Some("本期仅支持 Windows x64 的 Claude Desktop 下载与安装"),
        ("macos", _) => Some("本期仅支持 macOS Intel / Apple silicon 的 Claude Desktop 下载与安装"),
        _ => Some("本期尚不支持此平台的 Claude Desktop 下载与安装"),
    }
}

fn installer_spec() -> anyhow::Result<(&'static str, &'static str)> {
    if let Some(reason) = unsupported_reason() {
        anyhow::bail!("{reason}");
    }
    if cfg!(windows) {
        Ok((WINDOWS_URL, "msix"))
    } else {
        Ok((MACOS_URL, "dmg"))
    }
}

fn validate_mirror(url: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url)?;
    anyhow::ensure!(parsed.scheme() == "https", "备用下载地址必须使用 HTTPS");
    anyhow::ensure!(parsed.host_str().is_some(), "备用下载地址缺少主机名");
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "备用下载地址不得包含账号或密码"
    );
    anyhow::ensure!(parsed.fragment().is_none(), "备用下载地址不得包含片段");
    Ok(())
}

fn validate_local_file(path: &Path, extension: &str) -> anyhow::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    anyhow::ensure!(canonical.is_file(), "所选路径不是安装包文件");
    anyhow::ensure!(
        canonical
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension)),
        "请选择 .{extension} 安装包"
    );
    validate_installer_content(&canonical, extension)?;
    Ok(canonical)
}

fn validate_installer_content(path: &Path, extension: &str) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    anyhow::ensure!(len >= 512, "安装包太小或不完整");
    let mut signature = [0u8; 4];
    match extension {
        "msix" => {
            file.read_exact(&mut signature)?;
            anyhow::ensure!(signature == *b"PK\x03\x04", "下载内容不是 MSIX 安装包");
        }
        "dmg" => {
            file.seek(SeekFrom::End(-512))?;
            file.read_exact(&mut signature)?;
            anyhow::ensure!(signature == *b"koly", "下载内容不是 DMG 磁盘映像");
        }
        _ => anyhow::bail!("不支持的安装包格式"),
    }
    Ok(())
}

async fn download_installer(sink: &ProgressSink, mirror: Option<&str>) -> anyhow::Result<PathBuf> {
    let (official, extension) = installer_spec()?;
    if let Some(url) = mirror {
        validate_mirror(url)?;
    }
    let dir = crate::tools_dir()?.join(TOOL_ID);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), extension));
    let partial = dest.with_extension("partial");
    let clients = crate::download_util::candidate_http_clients(900);
    let mirror_repo = crate::download_util::mirror_repo();
    let mirror_assets: &[&str] = if cfg!(windows) {
        &["Claude-Desktop-win32-x64.msix", "Claude.msix"]
    } else {
        &["Claude-Desktop-darwin-universal.dmg", "Claude.dmg"]
    };

    let mut candidate_sources: Vec<(String, String)> = Vec::new();
    if let Some(url) = mirror {
        candidate_sources.push(("备用地址".to_string(), url.to_string()));
    }
    for (_, client) in &clients {
        if let Ok(asset) =
            crate::download_util::resolve_github_mirror_asset(client, &mirror_repo, mirror_assets)
                .await
        {
            for (lbl, u) in crate::download_util::github_release_candidate_urls(&asset.url) {
                candidate_sources.push((format!("镜像源 ({lbl})"), u));
            }
            break;
        }
    }
    candidate_sources.push(("官网".to_string(), official.to_string()));

    let mut errors = Vec::new();
    for (label, url) in &candidate_sources {
        for (net_label, client) in &clients {
            progress(
                sink,
                format!("从 {label} ({net_label}) 下载 Claude Desktop 安装包..."),
            );
            let progress_sink = sink.clone();
            let last_percent = Arc::new(AtomicI64::new(-1));
            let result = crate::download_util::download_parallel(
                client,
                url,
                &partial,
                move |done, total| {
                    if let Some(total) = total.filter(|total| *total > 0) {
                        let percent = (done.saturating_mul(100) / total) as i64;
                        if last_percent.swap(percent, Ordering::Relaxed) != percent {
                            progress(
                                &progress_sink,
                                format!(
                                    "下载中 {percent}% ({}MB / {}MB)",
                                    done / 1048576,
                                    total / 1048576
                                ),
                            );
                        }
                    }
                },
            )
            .await
            .and_then(|()| {
                validate_installer_content(&partial, extension)?;
                std::fs::rename(&partial, &dest)?;
                Ok(())
            });
            match result {
                Ok(()) => return Ok(dest),
                Err(error) => {
                    let _ = std::fs::remove_file(&partial);
                    errors.push(format!("{label}({net_label})：{error}"));
                }
            }
        }
    }
    anyhow::bail!(
        "下载失败（{}）。可填入可信的备用 HTTPS 地址重试，或导入本地安装包。",
        errors.join("；")
    )
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn powershell(script: &str) -> anyhow::Result<std::process::Output> {
        Ok(std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?)
    }

    fn package() -> Option<(DesktopAppInfo, String)> {
        let output = powershell("Get-AppxPackage -Name '*Claude*' | Select-Object Name,Publisher,Version,InstallLocation,PackageFamilyName | ConvertTo-Json -Compress").ok()?;
        if !output.status.success() {
            return None;
        }
        let values: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let entries = match &values {
            serde_json::Value::Array(a) => a.clone(),
            serde_json::Value::Null => vec![],
            v => vec![v.clone()],
        };
        entries.iter().find_map(|entry| {
            let name = entry.get("Name")?.as_str()?;
            let publisher = entry.get("Publisher")?.as_str()?;
            if !name.to_ascii_lowercase().contains("claude")
                || !publisher.to_ascii_lowercase().contains("anthropic")
            {
                return None;
            }
            let location = PathBuf::from(entry.get("InstallLocation")?.as_str()?);
            let family = entry.get("PackageFamilyName")?.as_str()?.to_string();
            if !location.join("app/claude.exe").is_file() || family.is_empty() {
                return None;
            }
            Some((
                DesktopAppInfo {
                    version: entry.get("Version")?.as_str()?.to_string(),
                    install_location: location.clone(),
                    executable_path: location.join("app/claude.exe"),
                },
                family,
            ))
        })
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        package().map(|(info, _)| info)
    }

    fn verify_signature(path: &Path) -> anyhow::Result<()> {
        let escaped = path.to_string_lossy().replace('\'', "''");
        let script = format!("$s=Get-AuthenticodeSignature -LiteralPath '{escaped}'; [pscustomobject]@{{ Status=[string]$s.Status; Subject=[string]$s.SignerCertificate.Subject }} | ConvertTo-Json -Compress");
        let output = powershell(&script)?;
        anyhow::ensure!(output.status.success(), "无法检查安装包签名");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let subject = value["Subject"].as_str().unwrap_or("");
        anyhow::ensure!(
            value["Status"] == "Valid" && subject.to_ascii_lowercase().contains("anthropic"),
            "安装包签名无效或发布者不是 Anthropic（{subject}）"
        );
        let script = format!("Add-Type -AssemblyName System.IO.Compression; $z=[System.IO.Compression.ZipFile]::OpenRead('{escaped}'); try {{ $e=$z.GetEntry('AppxManifest.xml'); if (-not $e) {{ throw 'missing AppxManifest.xml' }}; $r=New-Object System.IO.StreamReader($e.Open()); try {{ $m=[xml]$r.ReadToEnd() }} finally {{ $r.Dispose() }}; [pscustomobject]@{{ Name=[string]$m.Package.Identity.Name; Publisher=[string]$m.Package.Identity.Publisher }} | ConvertTo-Json -Compress }} finally {{ $z.Dispose() }}");
        let output = powershell(&script)?;
        anyhow::ensure!(output.status.success(), "无法读取安装包身份信息");
        let identity: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let name = identity["Name"].as_str().unwrap_or("");
        let publisher = identity["Publisher"].as_str().unwrap_or("");
        anyhow::ensure!(
            name.to_ascii_lowercase().contains("claude") && publisher == subject,
            "安装包身份与 Anthropic 签名不匹配（{name}；{publisher}）"
        );
        Ok(())
    }

    pub async fn install_file(path: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        let file = validate_local_file(path, "msix")?;
        progress(sink, "校验 Claude Desktop 安装包签名...");
        verify_signature(&file)?;
        let escaped = file.to_string_lossy().replace('\'', "''");
        let script = format!("Add-AppxPackage -Path '{escaped}' -ErrorAction Stop");
        let output = tokio::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await?;
        anyhow::ensure!(
            output.status.success(),
            "安装失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        anyhow::ensure!(
            detect().is_some(),
            "安装命令已完成，但尚未检测到 Claude Desktop"
        );
        progress(sink, "Claude Desktop 安装完成");
        Ok("Claude Desktop 安装完成".to_string())
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.OpenFileDialog; $d.Filter='Claude Desktop MSIX (*.msix)|*.msix'; if ($d.ShowDialog() -eq 'OK') { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; [Console]::Write($d.FileName) }";
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        anyhow::ensure!(output.status.success(), "无法打开文件选择器");
        let path = String::from_utf8(output.stdout)?;
        Ok((!path.is_empty()).then(|| PathBuf::from(path)))
    }

    pub fn launch() -> anyhow::Result<()> {
        let (info, family) = package().ok_or_else(|| anyhow::anyhow!("未检测到 Claude Desktop"))?;
        let manifest = info.install_location.join("AppxManifest.xml");
        let escaped = manifest.to_string_lossy().replace('\'', "''");
        let script = format!("([xml](Get-Content -LiteralPath '{escaped}' -Raw)).Package.Applications.Application | Select-Object -First 1 -ExpandProperty Id");
        let output = powershell(&script)?;
        anyhow::ensure!(output.status.success(), "无法读取 Claude Desktop 启动标识");
        let app_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        anyhow::ensure!(
            !app_id.is_empty()
                && app_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_'),
            "Claude Desktop 启动标识无效"
        );
        std::process::Command::new("explorer.exe")
            .arg(format!("shell:AppsFolder\\{family}!{app_id}"))
            .spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn bundle_id(app: &Path) -> Option<String> {
        let output = std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleIdentifier"])
            .arg(app.join("Contents/Info.plist"))
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
        for path in [
            PathBuf::from("/Applications/Claude.app"),
            home.join("Applications/Claude.app"),
        ] {
            if bundle_id(&path).as_deref() != Some("com.anthropic.claudefordesktop") {
                continue;
            }
            let version = std::process::Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleShortVersionString"])
                .arg(path.join("Contents/Info.plist"))
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|| "unknown".into());
            return Some(DesktopAppInfo {
                version,
                install_location: path.clone(),
                executable_path: path,
            });
        }
        None
    }

    pub async fn install_file(path: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        let file = validate_local_file(path, "dmg")?;
        let mount = crate::tools_dir()?
            .join(TOOL_ID)
            .join(format!("mount-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&mount)?;
        let output = tokio::process::Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
            .arg(&mount)
            .arg(&file)
            .output()
            .await?;
        if !output.status.success() {
            let _ = std::fs::remove_dir_all(&mount);
            anyhow::bail!(
                "无法挂载磁盘映像：{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let app = mount.join("Claude.app");
        let verify = (|| -> anyhow::Result<()> {
            anyhow::ensure!(
                bundle_id(&app).as_deref() == Some("com.anthropic.claudefordesktop"),
                "磁盘映像内找不到 Claude Desktop 应用"
            );
            let output = std::process::Command::new("codesign")
                .args(["--verify", "--deep", "--strict", "--verbose=2"])
                .arg(&app)
                .output()?;
            anyhow::ensure!(output.status.success(), "应用代码签名校验失败");
            let output = std::process::Command::new("codesign")
                .args(["-dv", "--verbose=4"])
                .arg(&app)
                .output()?;
            let details = String::from_utf8_lossy(&output.stderr);
            anyhow::ensure!(
                output.status.success()
                    && details
                        .lines()
                        .any(|line| line.trim() == "TeamIdentifier=Q6L2SF6YDW"),
                "应用签名不是 Anthropic 发布者"
            );
            Ok(())
        })();
        let _ = tokio::process::Command::new("hdiutil")
            .arg("detach")
            .arg(&mount)
            .output()
            .await;
        let _ = std::fs::remove_dir_all(&mount);
        verify?;
        let status = std::process::Command::new("open").arg(&file).status()?;
        anyhow::ensure!(status.success(), "无法打开安装映像");
        progress(
            sink,
            "已打开经过校验的安装映像，请将 Claude.app 拖到“应用程序”后刷新状态",
        );
        Ok("已打开安装映像，请拖动 Claude.app 完成安装后刷新状态".into())
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let output = std::process::Command::new("osascript")
            .args(["-e", "POSIX path of (choose file with prompt \"选择 Claude Desktop DMG\" of type {\"dmg\"})"])
            .output()?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(
            String::from_utf8_lossy(&output.stdout).trim(),
        )))
    }

    pub fn launch() -> anyhow::Result<()> {
        let info = detect().ok_or_else(|| anyhow::anyhow!("未检测到 Claude Desktop"))?;
        std::process::Command::new("open")
            .arg(&info.install_location)
            .spawn()?;
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;
    pub fn detect() -> Option<DesktopAppInfo> {
        None
    }
    pub async fn install_file(_path: &Path, _sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::bail!("当前平台暂不支持安装")
    }
    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        anyhow::bail!("当前平台暂不支持导入")
    }
    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("当前平台暂不支持启动")
    }
}

pub use platform::{detect, launch};

pub async fn install(sink: ProgressSink, mirror: Option<String>) -> anyhow::Result<String> {
    let path = download_installer(
        &sink,
        mirror.as_deref().filter(|value| !value.trim().is_empty()),
    )
    .await?;
    platform::install_file(&path, &sink).await
}

pub async fn import(sink: ProgressSink) -> anyhow::Result<String> {
    installer_spec()?;
    let Some(path) = tokio::task::spawn_blocking(platform::pick_installer).await?? else {
        return Ok("已取消导入".into());
    };
    platform::install_file(&path, &sink).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_insecure_or_embedded_credentials() {
        for url in [
            "http://example.com/Claude.msix",
            "https://user:pass@example.com/Claude.msix",
            "file:///tmp/Claude.msix",
            "https://example.com/Claude.msix#hash",
        ] {
            assert!(validate_mirror(url).is_err(), "{url}");
        }
        assert!(validate_mirror("https://example.com/Claude.msix?version=1").is_ok());
    }

    #[test]
    fn rejects_wrong_or_empty_local_package() {
        let path =
            std::env::temp_dir().join(format!("claude-desktop-test-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"test").unwrap();
        assert!(validate_local_file(&path, "msix").is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn rejects_html_as_installer() {
        let path =
            std::env::temp_dir().join(format!("claude-desktop-test-{}.msix", uuid::Uuid::new_v4()));
        std::fs::write(&path, vec![b'<'; 1024]).unwrap();
        assert!(validate_local_file(&path, "msix").is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn official_download_is_not_windows_bootstrapper() {
        assert!(WINDOWS_URL.ends_with("/msix/latest/redirect"));
        assert!(MACOS_URL.ends_with("/dmg/latest/redirect"));
    }
}
