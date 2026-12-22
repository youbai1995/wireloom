use super::DesktopAppInfo;
use crate::cli_manager::{InstallProgress, ProgressSink};
use std::path::{Path, PathBuf};

const TOOL_ID: &str = "codex-desktop";

fn progress(progress: &ProgressSink, message: impl Into<String>) {
    let _ = progress.send(InstallProgress {
        tool_id: TOOL_ID,
        message: message.into(),
    });
}

// ---------------------------------------------------------------------
// Windows: distributed as an MSIX through the Microsoft Store (product id
// 9PLM9XGG6VKS). As of the 2026-07 ChatGPT/Codex brand merge the Store
// listing is named "ChatGPT" but the package identity is still
// `OpenAI.Codex`, and the app entry point can be either `app\ChatGPT.exe`
// (new) or `app\Codex.exe` (old) depending on what version last installed.
// ---------------------------------------------------------------------
#[cfg(windows)]
mod windows_impl {
    use super::*;
    use crate::process_util::read_lines_lossy;
    use std::os::windows::process::CommandExt;
    use tokio::process::Command as AsyncCommand;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const MS_STORE_PRODUCT_ID: &str = "9PLM9XGG6VKS";
    const MIRROR_REPO: &str = "NNNaughtyDog/codex-desktop-mirror-plus";

    struct ResolvedPackage {
        version: String,
        download_url: String,
    }

    /// Queries Microsoft's own (undocumented, but the same one winget and
    /// other community installers rely on) product catalog endpoint for a
    /// direct CDN download URL. Best-effort: this is a reverse-engineered
    /// API with no stability guarantee from Microsoft, so any shape
    /// mismatch here is treated as a normal error and the caller falls
    /// back to the community mirror rather than panicking.
    async fn resolve_via_ms_store(client: &reqwest::Client) -> anyhow::Result<ResolvedPackage> {
        let url = format!(
            "https://displaycatalog.mp.microsoft.com/v7.0/products/{MS_STORE_PRODUCT_ID}?market=US&languages=en-us"
        );
        let json: serde_json::Value = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let packages = json
            .pointer("/Product/DisplaySkuAvailabilities/0/Sku/Properties/Packages")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("unexpected Microsoft Store response shape"))?;

        let pkg = packages
            .iter()
            .find(|p| {
                p.get("Architectures")
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().any(|arch| arch.as_str() == Some("x64")))
                    .unwrap_or(false)
            })
            .ok_or_else(|| anyhow::anyhow!("no x64 package listed in Microsoft Store response"))?;

        let download_url = pkg
            .get("PackageUri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Microsoft Store response missing PackageUri"))?
            .to_string();

        // The DisplayCatalog API sometimes "succeeds" with a PackageUri
        // that's just a blob container's bare root (no path, no SAS query
        // string) — technically a URL, but not a downloadable one. That's
        // silent-failure shaped: no HTTP error to catch here, just a 400
        // later when we try to GET it. Catch it now so we fall back to the
        // mirror instead of reporting a confusing blob-storage error.
        let has_path_beyond_root = download_url
            .splitn(4, '/')
            .nth(3)
            .map(|rest| !rest.is_empty())
            .unwrap_or(false);
        if !has_path_beyond_root || !download_url.contains('?') {
            anyhow::bail!(
                "Microsoft Store PackageUri looks incomplete ({download_url}) — no signed \
                 download path, just a container root"
            );
        }

        let version = pkg
            .get("Version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        Ok(ResolvedPackage {
            version,
            download_url,
        })
    }

    /// Fallback source: a community-maintained mirror that republishes the
    /// same Store-signed MSIX as a plain GitHub release asset. Used only
    /// when the direct Microsoft Store query above fails.
    async fn resolve_via_mirror(client: &reqwest::Client) -> anyhow::Result<ResolvedPackage> {
        let url = format!("https://api.github.com/repos/{MIRROR_REPO}/releases/latest");
        let json: serde_json::Value = client
            .get(&url)
            .header("User-Agent", "agent-hub-desktop-installer")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let assets = json
            .get("assets")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("mirror release has no assets"))?;
        let asset = assets
            .iter()
            .find(|a| {
                a.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.contains("_x64__") && n.ends_with(".msix"))
                    .unwrap_or(false)
            })
            .ok_or_else(|| anyhow::anyhow!("mirror release has no x64 msix asset"))?;

        let download_url = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("mirror asset missing download url"))?
            .to_string();
        let version = json
            .get("tag_name")
            .and_then(|v| v.as_str())
            .and_then(|tag| tag.rsplit('-').next())
            .unwrap_or("unknown")
            .to_string();

        Ok(ResolvedPackage {
            version,
            download_url,
        })
    }

    async fn resolve_package(
        client: &reqwest::Client,
        sink: &ProgressSink,
    ) -> anyhow::Result<ResolvedPackage> {
        let unified_repo = crate::download_util::mirror_repo();
        if let Ok(asset) = crate::download_util::resolve_github_mirror_asset(
            client,
            &unified_repo,
            &["Codex-Desktop-win32-x64.msix", "OpenAI.Codex.msix"],
        )
        .await
        {
            return Ok(ResolvedPackage {
                version: asset.version,
                download_url: asset.url,
            });
        }
        match resolve_via_ms_store(client).await {
            Ok(pkg) => Ok(pkg),
            Err(err) => {
                progress(sink, format!("官方接口解析失败（{err}），改用镜像源..."));
                resolve_via_mirror(client).await
            }
        }
    }

    async fn download_to_file(
        client: &reqwest::Client,
        url: &str,
        dest: &Path,
        sink: &ProgressSink,
    ) -> anyhow::Result<()> {
        let mut last_err = None;
        for (label, candidate_url) in crate::download_util::github_release_candidate_urls(url) {
            let res = crate::download_util::download_parallel(
                client,
                &candidate_url,
                dest,
                crate::download_util::progress_reporter(TOOL_ID, sink.clone()),
            )
            .await;
            match res {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let _ = std::fs::remove_file(dest);
                    last_err = Some(anyhow::anyhow!("{label}: {e}"));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("下载失败")))
    }

    /// Drains a child process's stdout/stderr and returns the captured
    /// stderr lines once both pipes are fully closed. Mirrors the
    /// race-condition-safe pattern used by the Claude Code installer: we
    /// must await the reader tasks before inspecting the buffer, not just
    /// `child.wait()`.
    async fn run_powershell_capturing_stderr(command: &str) -> anyhow::Result<()> {
        let mut cmd = AsyncCommand::new("powershell.exe");
        // Force UTF-8 output — see the comment on the Claude Code installer
        // for why (GBK-mangled error text on zh-CN Windows otherwise).
        let full_command = format!(
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
             $OutputEncoding = [System.Text.Encoding]::UTF8; \
             {command}"
        );
        cmd.args(["-NoProfile", "-Command", &full_command]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;

        let stdout_task = child.stdout.take().map(|stdout| {
            tokio::spawn(async move {
                read_lines_lossy(stdout, |_| {}).await;
            })
        });

        let stderr_lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let stderr_task = child.stderr.take().map(|stderr| {
            let stderr_lines = stderr_lines.clone();
            tokio::spawn(async move {
                read_lines_lossy(stderr, |line| {
                    stderr_lines.lock().unwrap().push(line);
                })
                .await;
            })
        });

        let status = child.wait().await?;
        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }

        if !status.success() {
            let captured = stderr_lines.lock().unwrap().join("\n");
            if captured.is_empty() {
                anyhow::bail!("command exited with status {status}");
            }
            anyhow::bail!("command exited with status {status}: {captured}");
        }
        Ok(())
    }

    struct DetectedPackage {
        version: String,
        install_location: PathBuf,
        package_family_name: String,
        package_full_name: String,
    }

    fn detect_package() -> Option<DetectedPackage> {
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "Get-AppxPackage -Name 'OpenAI.Codex' | Select-Object -First 1 -Property Version,InstallLocation,PackageFamilyName,PackageFullName | ConvertTo-Json -Compress",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let json: serde_json::Value = serde_json::from_str(text).ok()?;
        Some(DetectedPackage {
            version: json
                .get("Version")?
                .as_str()
                .unwrap_or("unknown")
                .to_string(),
            install_location: PathBuf::from(json.get("InstallLocation")?.as_str()?),
            package_family_name: json.get("PackageFamilyName")?.as_str()?.to_string(),
            package_full_name: json.get("PackageFullName")?.as_str()?.to_string(),
        })
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        let pkg = detect_package()?;
        let exe = ["app/ChatGPT.exe", "app/Codex.exe"]
            .into_iter()
            .map(|rel| pkg.install_location.join(rel))
            .find(|p| p.is_file())?;
        Some(DesktopAppInfo {
            version: pkg.version,
            install_location: pkg.install_location,
            executable_path: exe,
        })
    }

    pub async fn install(sink: ProgressSink) -> anyhow::Result<DesktopAppInfo> {
        let client = reqwest::Client::builder()
            .user_agent("agent-hub-desktop-installer")
            .build()?;

        progress(&sink, "解析 Codex 桌面版下载地址...");
        let pkg = resolve_package(&client, &sink).await?;

        let dest_dir = crate::tools_dir()?.join("codex-desktop");
        std::fs::create_dir_all(&dest_dir)?;
        let msix_path = dest_dir.join(format!("OpenAI.Codex_{}.msix", pkg.version));

        progress(
            &sink,
            format!(
                "下载 Codex 桌面版 {}（体积较大，请耐心等待）...",
                pkg.version
            ),
        );
        download_to_file(&client, &pkg.download_url, &msix_path, &sink).await?;

        progress(&sink, "安装中（Add-AppxPackage）...");
        let command = format!("Add-AppxPackage -Path \"{}\"", msix_path.display());
        run_powershell_capturing_stderr(&command).await?;

        progress(&sink, "安装完成。");
        detect().ok_or_else(|| {
            anyhow::anyhow!("install finished but Codex desktop app was not detected")
        })
    }

    pub async fn uninstall() -> anyhow::Result<()> {
        let pkg = detect_package()
            .ok_or_else(|| anyhow::anyhow!("Codex desktop app is not installed"))?;
        let command = format!("Remove-AppxPackage -Package \"{}\"", pkg.package_full_name);
        run_powershell_capturing_stderr(&command).await
    }

    pub fn launch() -> anyhow::Result<()> {
        let pkg = detect_package()
            .ok_or_else(|| anyhow::anyhow!("Codex desktop app is not installed"))?;
        std::process::Command::new("explorer.exe")
            .arg(format!("shell:AppsFolder\\{}!App", pkg.package_family_name))
            .spawn()?;
        Ok(())
    }

    pub fn restart() -> anyhow::Result<()> {
        let pkg = detect_package()
            .ok_or_else(|| anyhow::anyhow!("Codex desktop app is not installed"))?;
        let install_prefix = pkg.install_location.to_string_lossy().replace('\'', "''");
        let kill_cmd = format!(
            "Get-Process | Where-Object {{ $_.Path -and $_.Path.StartsWith('{install_prefix}', [System.StringComparison]::OrdinalIgnoreCase) }} | Stop-Process -Force -ErrorAction SilentlyContinue"
        );
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &kill_cmd])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        std::thread::sleep(std::time::Duration::from_millis(600));
        launch()
    }
}

// ---------------------------------------------------------------------
// macOS: OpenAI publishes a single always-latest .dmg at a stable URL
// (same app bundle now covers both ChatGPT and Codex desktop since the
// 2026-07 brand merge), so there's no version-resolution step needed here
// unlike Windows' Store-distributed MSIX.
// ---------------------------------------------------------------------
#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;

    const DMG_URL: &str =
        "https://persistent.oaistatic.com/sidekick/public/ChatGPT_Desktop_public_latest.dmg";
    const APP_NAMES: [&str; 2] = ["ChatGPT.app", "Codex.app"];

    fn installed_app() -> Option<PathBuf> {
        APP_NAMES
            .into_iter()
            .map(|name| PathBuf::from("/Applications").join(name))
            .find(|p| p.is_dir())
    }

    pub fn detect() -> Option<DesktopAppInfo> {
        let app = installed_app()?;
        Some(DesktopAppInfo {
            version: "unknown".to_string(),
            install_location: app.clone(),
            executable_path: app,
        })
    }

    pub async fn install(sink: ProgressSink) -> anyhow::Result<DesktopAppInfo> {
        let client = reqwest::Client::builder()
            .user_agent("agent-hub-desktop-installer")
            .build()?;

        progress(&sink, "下载 ChatGPT/Codex 桌面版...");
        let dest_dir = crate::tools_dir()?.join("codex-desktop");
        std::fs::create_dir_all(&dest_dir)?;
        let dmg_path = dest_dir.join("ChatGPT_Desktop_latest.dmg");
        crate::download_util::download_parallel(
            &client,
            DMG_URL,
            &dmg_path,
            crate::download_util::progress_reporter(TOOL_ID, sink.clone()),
        )
        .await?;

        let mount_point = dest_dir.join("mount");
        std::fs::create_dir_all(&mount_point)?;

        progress(&sink, "挂载安装包...");
        let attach = tokio::process::Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-mountpoint"])
            .arg(&mount_point)
            .arg(&dmg_path)
            .output()
            .await?;
        if !attach.status.success() {
            anyhow::bail!(
                "hdiutil attach failed: {}",
                String::from_utf8_lossy(&attach.stderr)
            );
        }

        let app_source = APP_NAMES
            .into_iter()
            .map(|name| mount_point.join(name))
            .find(|p| p.is_dir())
            .ok_or_else(|| anyhow::anyhow!("no ChatGPT.app/Codex.app found in downloaded image"));

        let copy_result = match &app_source {
            Ok(source) => {
                progress(&sink, "安装到 /Applications...");
                let dest = PathBuf::from("/Applications").join(source.file_name().unwrap());
                let _ = std::fs::remove_dir_all(&dest);
                tokio::process::Command::new("cp")
                    .args(["-R"])
                    .arg(source)
                    .arg(&dest)
                    .status()
                    .await
                    .map(|s| s.success())
                    .unwrap_or(false)
            }
            Err(_) => false,
        };

        let _ = tokio::process::Command::new("hdiutil")
            .args(["detach"])
            .arg(&mount_point)
            .output()
            .await;

        app_source?;
        if !copy_result {
            anyhow::bail!("failed to copy app bundle into /Applications");
        }

        progress(&sink, "安装完成。");
        detect().ok_or_else(|| anyhow::anyhow!("install finished but the app was not detected"))
    }

    pub async fn uninstall() -> anyhow::Result<()> {
        let app =
            installed_app().ok_or_else(|| anyhow::anyhow!("Codex desktop app is not installed"))?;
        std::fs::remove_dir_all(&app)?;
        Ok(())
    }

    pub fn launch() -> anyhow::Result<()> {
        let app =
            installed_app().ok_or_else(|| anyhow::anyhow!("Codex desktop app is not installed"))?;
        std::process::Command::new("open").arg(&app).spawn()?;
        Ok(())
    }

    pub fn restart() -> anyhow::Result<()> {
        let _ = std::process::Command::new("killall")
            .args(["-9", "ChatGPT", "Codex"])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(500));
        launch()
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod unsupported_impl {
    use super::*;

    pub fn detect() -> Option<DesktopAppInfo> {
        None
    }

    pub async fn install(_sink: ProgressSink) -> anyhow::Result<DesktopAppInfo> {
        anyhow::bail!("Codex desktop app installer is only supported on Windows and macOS")
    }

    pub async fn uninstall() -> anyhow::Result<()> {
        anyhow::bail!("Codex desktop app is not supported on this platform")
    }

    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("Codex desktop app is not supported on this platform")
    }

    pub fn restart() -> anyhow::Result<()> {
        anyhow::bail!("Codex desktop app is not supported on this platform")
    }
}

#[cfg(target_os = "macos")]
pub use macos_impl::{detect, install, launch, restart, uninstall};
#[cfg(not(any(windows, target_os = "macos")))]
pub use unsupported_impl::{detect, install, launch, restart, uninstall};
#[cfg(windows)]
pub use windows_impl::{detect, install, launch, restart, uninstall};
