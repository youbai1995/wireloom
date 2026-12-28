use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};

const TOOL_ID: &str = "cursor-desktop";
const OFFICIAL_DOWNLOAD_API: &str = "https://cursor.com/api/download";
const MIN_INSTALLER_BYTES: u64 = 1024 * 1024;

fn progress(sink: &ProgressSink, message: impl Into<String>) {
    let _ = sink.send(InstallProgress {
        tool_id: TOOL_ID,
        message: message.into(),
    });
}

pub fn unsupported_reason() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64" | "aarch64") | ("macos", "x86_64" | "aarch64") => None,
        ("windows", _) => Some("Grok Build (Cursor) 仅支持 Windows x64 / ARM64"),
        ("macos", _) => Some("Grok Build (Cursor) 仅支持 macOS Intel / Apple Silicon"),
        _ => Some("当前平台暂不支持自动下载安装 Grok Build (Cursor)"),
    }
}

fn platform_spec() -> anyhow::Result<(&'static str, &'static str, &'static str, &'static [&'static str])>
{
    if let Some(reason) = unsupported_reason() {
        anyhow::bail!("{reason}");
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok((
            "win32-x64-user",
            "GrokBuildUserSetup-x64.exe",
            "exe",
            &["GrokBuild-win32-x64.exe", "Cursor-win32-x64.exe"],
        )),
        ("windows", "aarch64") => Ok((
            "win32-arm64-user",
            "GrokBuildUserSetup-arm64.exe",
            "exe",
            &["GrokBuild-win32-arm64.exe", "Cursor-win32-arm64.exe"],
        )),
        ("macos", "aarch64") => Ok((
            "darwin-arm64",
            "GrokBuild-darwin-arm64.dmg",
            "dmg",
            &["GrokBuild-darwin-arm64.dmg", "Cursor-darwin-arm64.dmg"],
        )),
        ("macos", "x86_64") => Ok((
            "darwin-x64",
            "GrokBuild-darwin-x64.dmg",
            "dmg",
            &["GrokBuild-darwin-x64.dmg", "Cursor-darwin-x64.dmg"],
        )),
        _ => anyhow::bail!("不支持的平台架构"),
    }
}

fn validate_https_url(url: &str, label: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url)?;
    anyhow::ensure!(parsed.scheme() == "https", "{label}必须使用 HTTPS");
    anyhow::ensure!(parsed.host_str().is_some(), "{label}缺少主机名");
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "{label}不得包含账号或密码"
    );
    anyhow::ensure!(parsed.fragment().is_none(), "{label}不得包含片段");
    Ok(())
}

fn validate_installer_content(path: &Path, extension: &str) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    anyhow::ensure!(
        len >= MIN_INSTALLER_BYTES,
        "下载的安装包文件过小或不完整 ({len} 字节)"
    );
    match extension {
        "exe" => {
            let mut magic = [0u8; 2];
            file.read_exact(&mut magic)?;
            anyhow::ensure!(magic == *b"MZ", "下载内容不是有效的 Windows 安装包");
        }
        "dmg" => {
            let mut magic = [0u8; 4];
            file.seek(SeekFrom::End(-512))?;
            file.read_exact(&mut magic)?;
            anyhow::ensure!(magic == *b"koly", "下载内容不是有效的 macOS DMG 磁盘映像");
        }
        _ => anyhow::bail!("不支持的安装包格式"),
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OfficialDownloadInfo {
    version: String,
    download_url: String,
}

fn parse_official_download_json(
    json: &serde_json::Value,
    expected_ext: &str,
) -> anyhow::Result<OfficialDownloadInfo> {
    let download_url = json
        .get("downloadUrl")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("官方下载接口未返回 downloadUrl"))?;
    validate_https_url(download_url, "官方下载地址")?;

    let path_lower = reqwest::Url::parse(download_url)?
        .path()
        .to_ascii_lowercase();
    anyhow::ensure!(
        path_lower.ends_with(&format!(".{expected_ext}")),
        "官方下载地址格式不符合预期（需要 .{expected_ext}）"
    );

    let version = json
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("latest")
        .to_string();

    Ok(OfficialDownloadInfo {
        version,
        download_url: download_url.to_string(),
    })
}

async fn resolve_official_download(
    client: &reqwest::Client,
    api_platform: &str,
    expected_ext: &str,
) -> anyhow::Result<OfficialDownloadInfo> {
    let url = format!("{OFFICIAL_DOWNLOAD_API}?platform={api_platform}&releaseTrack=stable");
    let json: serde_json::Value = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    parse_official_download_json(&json, expected_ext)
}

async fn download_from_url(
    client: &reqwest::Client,
    url: &str,
    temp: &Path,
    dest: &Path,
    extension: &str,
    sink: &ProgressSink,
    expected_sha256: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let result = crate::download_util::download_parallel(
        client,
        url,
        temp,
        crate::download_util::progress_reporter(TOOL_ID, sink.clone()),
    )
    .await
    .and_then(|()| {
        if let Some(sha256) = expected_sha256 {
            crate::download_util::verify_file_sha256(temp, sha256)?;
        }
        validate_installer_content(temp, extension)?;
        if dest.exists() {
            let _ = std::fs::remove_file(dest);
        }
        std::fs::rename(temp, dest)?;
        Ok(())
    });

    if let Err(err) = result {
        let _ = std::fs::remove_file(temp);
        return Err(err);
    }
    Ok(dest.to_path_buf())
}

async fn download_installer(sink: &ProgressSink, mirror: Option<&str>) -> anyhow::Result<PathBuf> {
    let (api_platform, filename, extension, mirror_asset_names) = platform_spec()?;
    if let Some(url) = mirror {
        validate_https_url(url, "备用下载地址")?;
    }

    let dir = crate::tools_dir()?.join(TOOL_ID);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{}-{filename}", uuid::Uuid::new_v4()));
    let temp = dest.with_extension("partial");

    let clients = crate::download_util::candidate_http_clients(900);
    let mirror_repo = crate::download_util::mirror_repo();
    let mut errors = Vec::new();

    // 1. User-supplied custom HTTPS mirror URL (if provided)
    if let Some(custom_url) = mirror {
        for (net_label, client) in &clients {
            progress(
                sink,
                format!("正在从备用地址 ({net_label}) 下载 Grok Build (Cursor) 安装包..."),
            );
            match download_from_url(client, custom_url, &temp, &dest, extension, sink, None).await {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("备用地址({net_label}): {e}")),
            }
        }
    }

    // 2. Unified GitHub Release Mirror repository (`youbai1995/ai-agent-mirrors`)
    for (net_label, client) in &clients {
        if let Ok(asset) = crate::download_util::resolve_github_mirror_asset(
            client,
            &mirror_repo,
            mirror_asset_names,
        )
        .await
        {
            for (url_label, candidate_url) in
                crate::download_util::github_release_candidate_urls(&asset.url)
            {
                progress(
                    sink,
                    format!(
                        "正在从镜像源 ({url_label} · {net_label}) 下载 Grok Build (Cursor) {}...",
                        asset.version
                    ),
                );
                match download_from_url(
                    client,
                    &candidate_url,
                    &temp,
                    &dest,
                    extension,
                    sink,
                    asset.sha256.as_deref(),
                )
                .await
                {
                    Ok(p) => return Ok(p),
                    Err(e) => errors.push(format!("镜像源({url_label}/{net_label}): {e}")),
                }
            }
        }
    }

    // 3. Official Cursor / Grok Build download API (`https://cursor.com/api/download`)
    for (net_label, client) in &clients {
        progress(
            sink,
            format!("正在解析 Grok Build (Cursor) 官方下载地址 ({net_label})..."),
        );
        let resolved = match resolve_official_download(client, api_platform, extension).await {
            Ok(info) => info,
            Err(e) => {
                errors.push(format!("官方接口({net_label}): {e}"));
                continue;
            }
        };
        progress(
            sink,
            format!(
                "正在从官方源 ({net_label}) 下载 Grok Build (Cursor) {}...",
                resolved.version
            ),
        );
        match download_from_url(
            client,
            &resolved.download_url,
            &temp,
            &dest,
            extension,
            sink,
            None,
        )
        .await
        {
            Ok(p) => return Ok(p),
            Err(e) => errors.push(format!("官方源({net_label}): {e}")),
        }
    }

    anyhow::bail!(
        "下载失败（{}）。可填入备用 HTTPS 地址重试，或导入本地已下载的安装包。",
        errors.join("；")
    )
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn is_cursor_or_grok_build_display_name(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let matches_prefix = |prefix: &str| {
        lower == prefix
            || lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('(') || rest.starts_with('-'))
    };
    matches_prefix("grok build") || matches_prefix("grokbuild") || matches_prefix("cursor")
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const EXE_NAMES: &[&str] = &["Grok Build.exe", "GrokBuild.exe", "Cursor.exe"];

    fn is_supported_exe_name(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| EXE_NAMES.iter().any(|cand| name.eq_ignore_ascii_case(cand)))
    }

    fn read_package_version(exe: &Path) -> Option<String> {
        let pkg = exe.parent()?.join("resources").join("app").join("package.json");
        let raw = std::fs::read_to_string(pkg).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        val.get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn registry_entries() -> Option<Vec<serde_json::Value>> {
        let script = r#"@('HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') | ForEach-Object { Get-ItemProperty -Path $_ -ErrorAction SilentlyContinue } | Where-Object { $_.DisplayName -like '*Grok*Build*' -or $_.DisplayName -like 'Cursor*' } | Select-Object DisplayName,DisplayVersion,InstallLocation,DisplayIcon,UninstallString | ConvertTo-Json -Compress"#;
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
        if !is_cursor_or_grok_build_display_name(name) {
            return None;
        }
        let reg_version = entry
            .get("DisplayVersion")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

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
                for exe_name in EXE_NAMES {
                    candidates.push(PathBuf::from(loc).join(exe_name));
                }
            }
        }
        if let Some(uninst) = entry.get("UninstallString").and_then(|v| v.as_str()) {
            let cleaned = uninst.trim().trim_matches('"');
            let exe_part = cleaned.split(".exe").next().unwrap_or(cleaned);
            let full = PathBuf::from(format!("{exe_part}.exe"));
            if let Some(parent) = full.parent() {
                for exe_name in EXE_NAMES {
                    candidates.push(parent.join(exe_name));
                }
            }
        }

        for exe in candidates {
            if exe.is_file() && is_supported_exe_name(&exe) {
                let version = reg_version
                    .clone()
                    .or_else(|| read_package_version(&exe))
                    .unwrap_or_else(|| "已安装".to_string());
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
        let rels = [
            "Programs\\grok-build\\Grok Build.exe",
            "Programs\\grok-build\\GrokBuild.exe",
            "Programs\\Grok Build\\Grok Build.exe",
            "Programs\\GrokBuild\\GrokBuild.exe",
            "Programs\\cursor\\Cursor.exe",
            "Programs\\Cursor\\Cursor.exe",
        ];
        for env_key in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
                for rel in rels {
                    out.push(base.join(rel));
                }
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
            if exe.is_file() {
                let version = read_package_version(&exe).unwrap_or_else(|| "已安装".to_string());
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

    pub async fn install_file(installer: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::ensure!(installer.is_file(), "安装包文件不存在");
        validate_installer_content(installer, "exe")?;
        progress(sink, "校验 Windows 安装包数字签名...");
        verify_signature(installer)?;
        std::process::Command::new(installer).spawn()?;
        let msg = "已打开 Grok Build (Cursor) 官方安装器，请按提示完成安装后刷新状态。".to_string();
        progress(sink, msg.as_str());
        Ok(msg)
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.OpenFileDialog; $d.Filter='Grok Build / Cursor Installer (*.exe)|*.exe'; if ($d.ShowDialog() -eq 'OK') { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; [Console]::Write($d.FileName) }";
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        anyhow::ensure!(output.status.success(), "无法打开文件选择器");
        let path = String::from_utf8(output.stdout)?;
        Ok((!path.is_empty()).then(|| PathBuf::from(path)))
    }

    pub fn launch() -> anyhow::Result<()> {
        let app = detect()
            .ok_or_else(|| anyhow::anyhow!("未检测到 Grok Build (Cursor)，请先完成安装"))?;
        std::process::Command::new(app.executable_path).spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use std::process::Stdio;

    const APP_NAMES: &[&str] = &["Grok Build.app", "GrokBuild.app", "Cursor.app"];

    fn application_dirs() -> Vec<PathBuf> {
        let mut dirs = vec![PathBuf::from("/Applications")];
        if let Some(base) = directories::BaseDirs::new() {
            dirs.push(base.home_dir().join("Applications"));
        }
        dirs
    }

    fn read_plist_version(app: &Path) -> String {
        let plist = app.join("Contents/Info.plist");
        std::process::Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleShortVersionString"])
            .arg(&plist)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "已安装".to_string())
    }

    fn inspect_app_bundle(app: &Path) -> Option<DesktopAppInfo> {
        if !app.is_dir() || !app.join("Contents/Info.plist").is_file() {
            return None;
        }
        Some(DesktopAppInfo {
            version: read_plist_version(app),
            install_location: app.to_path_buf(),
            executable_path: app.to_path_buf(),
        })
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        for dir in application_dirs() {
            for name in APP_NAMES {
                if let Some(info) = inspect_app_bundle(&dir.join(name)) {
                    return Some(info);
                }
            }
        }
        None
    }

    fn find_app_in_mount(mount_point: &Path) -> Option<PathBuf> {
        for name in APP_NAMES {
            let candidate = mount_point.join(name);
            if inspect_app_bundle(&candidate).is_some() {
                return Some(candidate);
            }
        }
        let entries = std::fs::read_dir(mount_point).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "app")
                && inspect_app_bundle(&path).is_some()
            {
                return Some(path);
            }
        }
        None
    }

    async fn copy_bundle_into_dir(source: &Path, target_dir: &Path) -> anyhow::Result<PathBuf> {
        std::fs::create_dir_all(target_dir)?;
        let bundle_name = source
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("安装包内的 .app 路径无效"))?;
        let dest = target_dir.join(bundle_name);
        let staging = target_dir.join(format!(
            ".wireloom-install-{}.app",
            uuid::Uuid::new_v4()
        ));
        let backup = target_dir.join(format!(
            ".wireloom-backup-{}.app",
            uuid::Uuid::new_v4()
        ));

        let status = tokio::process::Command::new("ditto")
            .arg(source)
            .arg(&staging)
            .status()
            .await?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&staging);
            anyhow::bail!("ditto 复制应用失败（退出码：{status}）");
        }

        let had_existing = dest.exists();
        if had_existing {
            if let Err(err) = std::fs::rename(&dest, &backup) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(err.into());
            }
        }

        if let Err(err) = std::fs::rename(&staging, &dest) {
            let _ = std::fs::remove_dir_all(&staging);
            if had_existing {
                let _ = std::fs::rename(&backup, &dest);
            }
            return Err(err.into());
        }

        if had_existing {
            let _ = std::fs::remove_dir_all(&backup);
        }
        Ok(dest)
    }

    async fn try_auto_install_dmg(
        installer: &Path,
        sink: &ProgressSink,
    ) -> anyhow::Result<DesktopAppInfo> {
        let mount_point = crate::tools_dir()?
            .join(TOOL_ID)
            .join(format!("mount-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&mount_point)?;

        progress(sink, "正在挂载 Grok Build (Cursor) 磁盘映像...");
        let attach = tokio::process::Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
            .arg(&mount_point)
            .arg(installer)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !attach.status.success() {
            let _ = std::fs::remove_dir_all(&mount_point);
            anyhow::bail!(
                "hdiutil attach 失败: {}",
                String::from_utf8_lossy(&attach.stderr).trim()
            );
        }

        let install_res: anyhow::Result<PathBuf> = async {
            let source = find_app_in_mount(&mount_point)
                .ok_or_else(|| anyhow::anyhow!("磁盘映像中未找到 Grok Build / Cursor 应用"))?;
            progress(sink, "正在安装到应用程序目录...");
            let mut last_err = None;
            for dir in application_dirs() {
                match copy_bundle_into_dir(&source, &dir).await {
                    Ok(installed) => return Ok(installed),
                    Err(err) => last_err = Some(err),
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("无法写入应用程序目录")))
        }
        .await;

        let detach = tokio::process::Command::new("hdiutil")
            .args(["detach"])
            .arg(&mount_point)
            .output()
            .await;
        if !detach.is_ok_and(|o| o.status.success()) {
            let _ = tokio::process::Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&mount_point)
                .output()
                .await;
        }
        let _ = std::fs::remove_dir_all(&mount_point);

        let installed_path = install_res?;
        detect()
            .or_else(|| inspect_app_bundle(&installed_path))
            .ok_or_else(|| anyhow::anyhow!("应用已复制但未能检测到安装结果"))
    }

    pub async fn install_file(installer: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::ensure!(installer.is_file(), "安装包文件不存在");
        validate_installer_content(installer, "dmg")?;
        match try_auto_install_dmg(installer, sink).await {
            Ok(info) => {
                let msg = format!("Grok Build (Cursor) {} 安装完成。", info.version);
                progress(sink, msg.as_str());
                Ok(msg)
            }
            Err(_) => {
                let status = std::process::Command::new("open").arg(installer).status()?;
                anyhow::ensure!(status.success(), "无法打开官方磁盘映像");
                let msg = "已打开官方磁盘映像，请将应用拖入 Applications 完成安装后点击“刷新”。"
                    .to_string();
                progress(sink, msg.as_str());
                Ok(msg)
            }
        }
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let output = std::process::Command::new("osascript")
            .args([
                "-e",
                "POSIX path of (choose file with prompt \"选择 Grok Build / Cursor DMG\" of type {\"dmg\"})",
            ])
            .output()?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(
            String::from_utf8_lossy(&output.stdout).trim(),
        )))
    }

    pub fn launch() -> anyhow::Result<()> {
        let app = detect()
            .ok_or_else(|| anyhow::anyhow!("未检测到 Grok Build (Cursor)，请先完成安装"))?;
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
    pub async fn install_file(_installer: &Path, _sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::bail!("{}", unsupported_reason().unwrap_or("当前平台不支持"))
    }
    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        anyhow::bail!("{}", unsupported_reason().unwrap_or("当前平台不支持"))
    }
    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("{}", unsupported_reason().unwrap_or("当前平台不支持"))
    }
}

#[cfg(target_os = "macos")]
use macos_impl as platform;
#[cfg(not(any(windows, target_os = "macos")))]
use unsupported_impl as platform;
#[cfg(windows)]
use windows_impl as platform;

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
    platform_spec()?;
    let Some(path) = tokio::task::spawn_blocking(platform::pick_installer).await?? else {
        return Ok("已取消导入".into());
    };
    platform::install_file(&path, &sink).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_download_api_response() {
        let win = serde_json::json!({
            "downloadUrl": "https://downloads.cursor.com/production/5bc9968f/win32/x64/user-setup/GrokBuildUserSetup-x64-3.36.4.exe",
            "version": "3.36.4",
            "commitSha": "5bc9968f"
        });
        let parsed = parse_official_download_json(&win, "exe").unwrap();
        assert_eq!(parsed.version, "3.36.4");
        assert!(parsed.download_url.ends_with("GrokBuildUserSetup-x64-3.36.4.exe"));

        let mac = serde_json::json!({
            "downloadUrl": "https://downloads.cursor.com/production/5bc9968f/darwin/arm64/GrokBuild-darwin-arm64.dmg",
            "version": "3.36.4"
        });
        let parsed = parse_official_download_json(&mac, "dmg").unwrap();
        assert!(parsed.download_url.ends_with("GrokBuild-darwin-arm64.dmg"));

        let wrong_ext = serde_json::json!({
            "downloadUrl": "https://downloads.cursor.com/production/5bc9968f/darwin/arm64/GrokBuild-darwin-arm64.dmg"
        });
        assert!(parse_official_download_json(&wrong_ext, "exe").is_err());

        let insecure = serde_json::json!({
            "downloadUrl": "http://downloads.cursor.com/GrokBuildUserSetup-x64-3.36.4.exe"
        });
        assert!(parse_official_download_json(&insecure, "exe").is_err());
    }

    #[test]
    fn filters_cursor_and_grok_build_display_names() {
        assert!(is_cursor_or_grok_build_display_name("Grok Build"));
        assert!(is_cursor_or_grok_build_display_name("Grok Build (User)"));
        assert!(is_cursor_or_grok_build_display_name("GrokBuild 3.36.4"));
        assert!(is_cursor_or_grok_build_display_name("Cursor"));
        assert!(is_cursor_or_grok_build_display_name("Cursor (User)"));
        assert!(is_cursor_or_grok_build_display_name("Cursor IDE"));
        assert!(!is_cursor_or_grok_build_display_name("Custom Cursor"));
        assert!(!is_cursor_or_grok_build_display_name("CursorFX"));
        assert!(!is_cursor_or_grok_build_display_name("Mouse Cursor Highlighter"));
    }

    #[test]
    fn validates_mirror_url_security() {
        assert!(validate_https_url(
            "https://github.com/youbai1995/ai-agent-mirrors/releases/download/sync/GrokBuild-win32-x64.exe",
            "备用下载地址"
        )
        .is_ok());
        assert!(validate_https_url("http://example.com/GrokBuild.exe", "备用下载地址").is_err());
        assert!(
            validate_https_url("https://user:pass@example.com/GrokBuild.exe", "备用下载地址")
                .is_err()
        );
    }

    #[test]
    fn validates_installer_magic_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-cursor-installer-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let tiny = dir.join("tiny.exe");
        std::fs::write(&tiny, b"MZshort").unwrap();
        assert!(validate_installer_content(&tiny, "exe").is_err());

        let html = dir.join("challenge.exe");
        let mut bad_buf = vec![b' '; (MIN_INSTALLER_BYTES + 16) as usize];
        bad_buf[..6].copy_from_slice(b"<html>");
        std::fs::write(&html, &bad_buf).unwrap();
        assert!(validate_installer_content(&html, "exe").is_err());

        let pe = dir.join("setup.exe");
        let mut pe_buf = vec![0u8; (MIN_INSTALLER_BYTES + 16) as usize];
        pe_buf[..2].copy_from_slice(b"MZ");
        std::fs::write(&pe, &pe_buf).unwrap();
        assert!(validate_installer_content(&pe, "exe").is_ok());

        let dmg = dir.join("setup.dmg");
        let mut dmg_buf = vec![0u8; (MIN_INSTALLER_BYTES + 512) as usize];
        let trailer_start = dmg_buf.len() - 512;
        dmg_buf[trailer_start..trailer_start + 4].copy_from_slice(b"koly");
        std::fs::write(&dmg, &dmg_buf).unwrap();
        assert!(validate_installer_content(&dmg, "dmg").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
