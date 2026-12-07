use super::npm;
use super::{CliTool, ConfigPaths, InstallProgress, InstalledInfo, ProgressSink};
use std::path::{Path, PathBuf};

fn hidden_cmd(exe: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

struct NpmCliSpec {
    id: &'static str,
    display_name: &'static str,
    npm_package: &'static str,
    bin_name: &'static str,
    config_rel: &'static [&'static str],
}

const GEMINI_SPEC: NpmCliSpec = NpmCliSpec {
    id: "gemini-cli",
    display_name: "Gemini CLI",
    npm_package: "@google/gemini-cli",
    bin_name: "gemini",
    config_rel: &[".gemini", "settings.json"],
};

const OPENCODE_SPEC: NpmCliSpec = NpmCliSpec {
    id: "opencode",
    display_name: "OpenCode",
    npm_package: "opencode-ai",
    bin_name: "opencode",
    config_rel: &[".config", "opencode", "opencode.json"],
};

const OPENCLAW_SPEC: NpmCliSpec = NpmCliSpec {
    id: "openclaw",
    display_name: "OpenClaw",
    npm_package: "openclaw",
    bin_name: "openclaw",
    config_rel: &[".openclaw", "openclaw.json"],
};

pub struct GeminiCliTool;
pub struct OpenCodeTool;
pub struct OpenClawTool;

fn managed_root(id: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::tools_dir()?.join(id))
}

fn managed_bin_in(version_dir: &Path, bin_name: &str) -> Option<PathBuf> {
    let bin_dir = version_dir.join("node_modules").join(".bin");
    if cfg!(windows) {
        let cmd = bin_dir.join(format!("{bin_name}.cmd"));
        if cmd.is_file() {
            return Some(cmd);
        }
        let exe = bin_dir.join(format!("{bin_name}.exe"));
        if exe.is_file() {
            return Some(exe);
        }
    }
    let plain = bin_dir.join(bin_name);
    plain.is_file().then_some(plain)
}

fn latest_managed_install(spec: &NpmCliSpec) -> Option<(String, PathBuf)> {
    let root = managed_root(spec.id).ok()?;
    let entries = std::fs::read_dir(&root).ok()?;
    let mut versions: Vec<(semver::Version, String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let raw = e.file_name().to_str()?.to_string();
            let parsed = semver::Version::parse(&raw).ok()?;
            let exe = managed_bin_in(&e.path(), spec.bin_name)?;
            Some((parsed, raw, exe))
        })
        .collect();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    versions
        .into_iter()
        .last()
        .map(|(_, raw, exe)| (raw, exe))
}

fn read_cli_version(exe: &Path) -> String {
    let out = hidden_cmd(exe).arg("--version").output();
    if let Ok(o) = out {
        if o.status.success() {
            let text = String::from_utf8_lossy(&o.stdout);
            if let Some(first) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                return first.to_string();
            }
        }
    }
    "unknown".to_string()
}

fn detect_spec(spec: &NpmCliSpec) -> Option<InstalledInfo> {
    if let Some((version, executable_path)) = latest_managed_install(spec) {
        return Some(InstalledInfo {
            version,
            executable_path,
            externally_managed: false,
        });
    }
    if let Ok(executable_path) = which::which(spec.bin_name) {
        let version = read_cli_version(&executable_path);
        return Some(InstalledInfo {
            version,
            executable_path,
            externally_managed: true,
        });
    }
    None
}

fn config_paths_spec(spec: &NpmCliSpec) -> ConfigPaths {
    let mut path = directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .unwrap_or_default();
    for part in spec.config_rel {
        path.push(part);
    }
    ConfigPaths { config_file: path }
}

async fn install_spec(spec: &NpmCliSpec, progress: ProgressSink) -> anyhow::Result<InstalledInfo> {
    let send = |msg: String| {
        let _ = progress.send(InstallProgress {
            tool_id: spec.id,
            message: msg,
        });
    };

    let npm_exe = which::which(if cfg!(windows) { "npm.cmd" } else { "npm" })
        .or_else(|_| which::which("npm"))
        .map_err(|_| {
            anyhow::anyhow!("未检测到 npm，请先安装 Node.js (https://nodejs.org) 后再试")
        })?;

    send(format!("正在查询 {} 最新版本…", spec.npm_package));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let version = npm::latest_version(&client, spec.npm_package).await?;

    let tool_root = managed_root(spec.id)?;
    std::fs::create_dir_all(&tool_root)?;
    let staging_dir = tool_root.join(format!(".partial-{version}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&staging_dir)?;

    let pkg_spec = format!("{}@{}", spec.npm_package, version);
    let registry = npm::registry_base();
    send(format!("正在通过 npm 安装 {pkg_spec}…"));

    let target_clone = staging_dir.clone();
    let npm_clone = npm_exe.clone();
    let pkg_clone = pkg_spec.clone();
    let reg_clone = registry.clone();

    let output = tokio::task::spawn_blocking(move || {
        hidden_cmd(&npm_clone)
            .args([
                "install",
                "--prefix",
                &target_clone.to_string_lossy(),
                "--no-save",
                "--no-audit",
                "--no-fund",
                "--registry",
                &reg_clone,
                &pkg_clone,
            ])
            .output()
    })
    .await;

    let output = match output {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(e.into());
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(e.into());
        }
    };

    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let snippet: String = stderr.chars().take(400).collect();
        anyhow::bail!("npm 安装失败: {}", snippet.trim());
    }

    if managed_bin_in(&staging_dir, spec.bin_name).is_none() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        anyhow::bail!(
            "安装完成但未找到可执行文件 {} (位于 {})",
            spec.bin_name,
            staging_dir.display()
        );
    }

    let final_dir = npm::commit_staged_version_dir(&tool_root, &version, &staging_dir)?;
    let executable_path = managed_bin_in(&final_dir, spec.bin_name).ok_or_else(|| {
        anyhow::anyhow!(
            "安装完成但未找到可执行文件 {} (位于 {})",
            spec.bin_name,
            final_dir.display()
        )
    })?;

    send(format!("{} {version} 安装完成", spec.display_name));
    Ok(InstalledInfo {
        version,
        executable_path,
        externally_managed: false,
    })
}

async fn uninstall_spec(spec: &NpmCliSpec) -> anyhow::Result<()> {
    if let Some(info) = detect_spec(spec) {
        if info.externally_managed {
            anyhow::bail!("{} 为外部安装，WireLoom 不会删除非托管文件", spec.display_name);
        }
    }
    let root = managed_root(spec.id)?;
    if root.exists() {
        std::fs::remove_dir_all(&root)?;
    }
    Ok(())
}

macro_rules! impl_npm_cli_tool {
    ($ty:ident, $spec:expr) => {
        #[async_trait::async_trait]
        impl CliTool for $ty {
            fn id(&self) -> &'static str {
                $spec.id
            }

            fn display_name(&self) -> &'static str {
                $spec.display_name
            }

            fn detect(&self) -> Option<InstalledInfo> {
                detect_spec(&$spec)
            }

            async fn install(&self, progress: ProgressSink) -> anyhow::Result<InstalledInfo> {
                install_spec(&$spec, progress).await
            }

            fn config_paths(&self) -> ConfigPaths {
                config_paths_spec(&$spec)
            }

            async fn uninstall(&self) -> anyhow::Result<()> {
                uninstall_spec(&$spec).await
            }
        }
    };
}

impl_npm_cli_tool!(GeminiCliTool, GEMINI_SPEC);
impl_npm_cli_tool!(OpenCodeTool, OPENCODE_SPEC);
impl_npm_cli_tool!(OpenClawTool, OPENCLAW_SPEC);
