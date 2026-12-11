use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};

const TOOL_ID: &str = "antigravity-desktop";
const DOWNLOAD_PAGE_URL: &str = "https://antigravity.google/download";
const FALLBACK_BUILD: &str = "2.39.0-6460267027103744";
const GCS_HUB_PREFIX: &str = "https://storage.googleapis.com/antigravity-public/antigravity-hub/";
const DEFAULT_MIRROR_REPO: &str = "youbai1995/antigravity-desktop-mirror";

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

fn platform_artifact() -> anyhow::Result<(&'static str, &'static str, &'static [&'static str])> {
    if let Some(reason) = unsupported_reason() {
        anyhow::bail!("{reason}");
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok((
            "windows-x64",
            "Antigravity-x64.exe",
            &["Antigravity-x64.exe"],
        )),
        ("windows", "aarch64") => Ok((
            "windows-arm",
            "Antigravity-arm64.exe",
            &["Antigravity-arm64.exe"],
        )),
        ("macos", "aarch64") => Ok((
            "darwin-arm",
            "Antigravity.dmg",
            &[
                "Antigravity-darwin-arm64.dmg",
                "Antigravity-arm64.dmg",
                "Antigravity.dmg",
            ],
        )),
        ("macos", "x86_64") => Ok((
            "darwin-x64",
            "Antigravity.dmg",
            &[
                "Antigravity-darwin-x64.dmg",
                "Antigravity-x64.dmg",
                "Antigravity.dmg",
            ],
        )),
        _ => anyhow::bail!("不支持的平台架构"),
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

async fn resolve_via_mirror_repo(
    client: &reqwest::Client,
    mirror_asset_names: &[&str],
) -> anyhow::Result<String> {
    let repo = std::env::var("WIRELOOM_ANTIGRAVITY_MIRROR_REPO")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_MIRROR_REPO.to_string());
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let json: serde_json::Value = client
        .get(&url)
        .header("User-Agent", "wireloom-desktop-installer")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("镜像仓库 Release 缺少 assets"))?;

    for wanted in mirror_asset_names {
        if let Some(asset) = assets.iter().find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
        }) {
            if let Some(dl) = asset
                .get("browser_download_url")
                .and_then(|u| u.as_str())
                .filter(|s| !s.is_empty())
            {
                return Ok(dl.to_string());
            }
        }
    }
    anyhow::bail!("镜像仓库 Release 中未找到当前平台安装包")
}

async fn resolve_official_installer_url(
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

async fn download_from_url(
    client: &reqwest::Client,
    url: &str,
    temp: &Path,
    dest: &Path,
    sink: &ProgressSink,
) -> anyhow::Result<PathBuf> {
    let result = crate::download_util::download_parallel(
        client,
        url,
        temp,
        crate::download_util::progress_reporter(TOOL_ID, sink.clone()),
    )
    .await
    .and_then(|()| {
        let actual = std::fs::metadata(temp)?.len();
        anyhow::ensure!(actual > 1024, "下载的安装包文件过小或不完整");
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
    let (platform_slug, filename, mirror_asset_names) = platform_artifact()?;
    if let Some(url) = mirror {
        validate_mirror(url)?;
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
                format!("正在从备用地址 ({net_label}) 下载 Antigravity 桌面版安装包..."),
            );
            match download_from_url(client, custom_url, &temp, &dest, sink).await {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("备用地址({net_label}): {e}")),
            }
        }
    }

    // 2. Unified GitHub Release Mirror repository (`youbai1995/wireloom-mirrors`)
    //    with domestic GHProxy acceleration nodes tried first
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
                        "正在从镜像源 ({url_label} · {net_label}) 下载 Antigravity 桌面版 {}...",
                        asset.version
                    ),
                );
                match download_from_url(client, &candidate_url, &temp, &dest, sink).await {
                    Ok(p) => return Ok(p),
                    Err(e) => errors.push(format!("镜像源({url_label}/{net_label}): {e}")),
                }
            }
        } else if let Ok(mirror_url) = resolve_via_mirror_repo(client, mirror_asset_names).await {
            for (url_label, candidate_url) in
                crate::download_util::github_release_candidate_urls(&mirror_url)
            {
                progress(
                    sink,
                    format!("正在从镜像源 ({url_label} · {net_label}) 下载 Antigravity 桌面版安装包..."),
                );
                match download_from_url(client, &candidate_url, &temp, &dest, sink).await {
                    Ok(p) => return Ok(p),
                    Err(e) => errors.push(format!("镜像源({url_label}/{net_label}): {e}")),
                }
            }
        }
    }

    // 3. Google Official Hub (direct or via configured provider proxy)
    for (net_label, client) in &clients {
        progress(
            sink,
            format!("正在从 Google 官方源 ({net_label}) 下载 Antigravity 桌面版安装包..."),
        );
        let official_url = resolve_official_installer_url(client, platform_slug, filename).await;
        match download_from_url(client, &official_url, &temp, &dest, sink).await {
            Ok(p) => return Ok(p),
            Err(e) => errors.push(format!("Google 官方源({net_label}): {e}")),
        }
    }

    anyhow::bail!(
        "下载失败（{}）。可填入备用 HTTPS 镜像地址重试，或导入本地已下载的安装包。",
        errors.join("；")
    )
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

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn parse_macos_plist_json(json: &serde_json::Value, require_bundle_match: bool) -> Option<String> {
    let bundle_id = json
        .get("CFBundleIdentifier")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let bundle_name = json
        .get("CFBundleName")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let display_name = json
        .get("CFBundleDisplayName")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if require_bundle_match {
        let id_lower = bundle_id.to_ascii_lowercase();
        let id_matches =
            id_lower == "com.google.antigravity" || id_lower.starts_with("com.google.antigravity.");
        let name_matches = id_lower.contains("antigravity")
            && (is_agy_desktop_display_name(bundle_name)
                || is_agy_desktop_display_name(display_name));
        if !id_matches && !name_matches {
            return None;
        }
    }

    let version = json
        .get("CFBundleShortVersionString")
        .and_then(|v| v.as_str())
        .or_else(|| json.get("CFBundleVersion").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("已安装")
        .to_string();
    Some(version)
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

    pub async fn install_file(installer: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::ensure!(installer.is_file(), "安装包文件不存在");
        progress(sink, "校验 Windows 安装包数字签名...");
        verify_signature(installer)?;
        std::process::Command::new(installer).spawn()?;
        progress(sink, "已打开官方安装器，请按提示完成安装后刷新状态。");
        Ok("已打开官方安装器，请按提示完成安装后刷新状态。".to_string())
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.OpenFileDialog; $d.Filter='Google Antigravity Installer (*.exe)|*.exe'; if ($d.ShowDialog() -eq 'OK') { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; [Console]::Write($d.FileName) }";
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        anyhow::ensure!(output.status.success(), "无法打开文件选择器");
        let path = String::from_utf8(output.stdout)?;
        Ok((!path.is_empty()).then(|| PathBuf::from(path)))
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
    use std::process::Stdio;

    fn read_plist_json(plist: &Path) -> Option<serde_json::Value> {
        let output = std::process::Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(plist)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        serde_json::from_slice(&output.stdout).ok()
    }

    fn inspect_app_bundle(app: &Path, require_bundle_match: bool) -> Option<DesktopAppInfo> {
        let plist = app.join("Contents/Info.plist");
        if !app.is_dir() || !plist.is_file() {
            return None;
        }
        // Exclude legacy VS Code-based Antigravity IDE bundles.
        if app.join("Contents/Resources/app/product.json").exists() {
            return None;
        }
        let version = if let Some(json) = read_plist_json(&plist) {
            parse_macos_plist_json(&json, require_bundle_match)?
        } else if !require_bundle_match {
            std::process::Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleShortVersionString"])
                .arg(&plist)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "已安装".to_string())
        } else {
            return None;
        };
        Some(DesktopAppInfo {
            version,
            install_location: app.to_path_buf(),
            executable_path: app.to_path_buf(),
        })
    }

    fn application_dirs() -> Vec<PathBuf> {
        let mut dirs = vec![PathBuf::from("/Applications")];
        if let Some(base) = directories::BaseDirs::new() {
            dirs.push(base.home_dir().join("Applications"));
        }
        dirs
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        if unsupported_reason().is_some() {
            return None;
        }
        let app_dirs = application_dirs();
        for dir in &app_dirs {
            for name in ["Antigravity.app", "Google Antigravity.app"] {
                if let Some(info) = inspect_app_bundle(&dir.join(name), false) {
                    return Some(info);
                }
            }
        }
        // Fallback scan in case the app bundle was renamed (e.g. `Antigravity 2.app`).
        for dir in &app_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "app") {
                    continue;
                }
                let file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !file_name.contains("antigravity") {
                    continue;
                }
                if let Some(info) = inspect_app_bundle(&path, true) {
                    return Some(info);
                }
            }
        }
        None
    }

    fn find_app_in_mount(mount_point: &Path) -> Option<PathBuf> {
        for name in ["Antigravity.app", "Google Antigravity.app"] {
            let candidate = mount_point.join(name);
            if inspect_app_bundle(&candidate, false).is_some() {
                return Some(candidate);
            }
        }
        let entries = std::fs::read_dir(mount_point).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "app")
                && inspect_app_bundle(&path, true).is_some()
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

    async fn try_auto_install_dmg(installer: &Path, sink: &ProgressSink) -> anyhow::Result<DesktopAppInfo> {
        let mount_point = crate::tools_dir()?
            .join(TOOL_ID)
            .join(format!("mount-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&mount_point)?;

        progress(sink, "正在挂载 Antigravity 磁盘映像...");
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
                .ok_or_else(|| anyhow::anyhow!("磁盘映像中未找到 Antigravity.app"))?;
            progress(sink, "正在将 Antigravity.app 安装到应用程序目录...");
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
            .or_else(|| inspect_app_bundle(&installed_path, false))
            .ok_or_else(|| anyhow::anyhow!("应用已复制但未能检测到安装结果"))
    }

    pub async fn install_file(installer: &Path, sink: &ProgressSink) -> anyhow::Result<String> {
        anyhow::ensure!(installer.is_file(), "安装包文件不存在");
        match try_auto_install_dmg(installer, sink).await {
            Ok(info) => {
                let msg = format!("Google Antigravity 桌面版 {} 安装完成。", info.version);
                progress(sink, msg.as_str());
                Ok(msg)
            }
            Err(_) => {
                let status = std::process::Command::new("open").arg(installer).status()?;
                anyhow::ensure!(status.success(), "无法打开 Antigravity 官方磁盘映像");
                let msg = "已打开官方磁盘映像，请将 Antigravity.app 拖入 Applications 完成安装后点击“刷新”。".to_string();
                progress(sink, msg.as_str());
                Ok(msg)
            }
        }
    }

    pub fn pick_installer() -> anyhow::Result<Option<PathBuf>> {
        let output = std::process::Command::new("osascript")
            .args([
                "-e",
                "POSIX path of (choose file with prompt \"选择 Google Antigravity DMG\" of type {\"dmg\"})",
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
    platform_artifact()?;
    let Some(path) = tokio::task::spawn_blocking(platform::pick_installer).await?? else {
        return Ok("已取消导入".into());
    };
    platform::install_file(&path, &sink).await
}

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

    #[test]
    fn validates_mirror_url_security() {
        assert!(validate_mirror("https://github.com/youbai1995/antigravity-desktop-mirror/releases/download/v2.39.0/Antigravity-x64.exe").is_ok());
        assert!(validate_mirror("http://insecure.example.com/Antigravity.exe").is_err());
        assert!(validate_mirror("https://user:pass@example.com/Antigravity.exe").is_err());
    }

    #[test]
    fn parses_macos_plist_metadata() {
        let valid = serde_json::json!({
            "CFBundleIdentifier": "com.google.antigravity",
            "CFBundleName": "Antigravity",
            "CFBundleDisplayName": "Antigravity",
            "CFBundleShortVersionString": "2.39.0"
        });
        assert_eq!(parse_macos_plist_json(&valid, true).as_deref(), Some("2.39.0"));

        let fallback_ver = serde_json::json!({
            "CFBundleIdentifier": "com.google.antigravity.desktop",
            "CFBundleVersion": "2.40.0"
        });
        assert_eq!(parse_macos_plist_json(&fallback_ver, true).as_deref(), Some("2.40.0"));

        let unrelated = serde_json::json!({
            "CFBundleIdentifier": "com.example.other",
            "CFBundleName": "Antigravity IDE",
            "CFBundleShortVersionString": "1.0.0"
        });
        assert!(parse_macos_plist_json(&unrelated, true).is_none());
    }
}
