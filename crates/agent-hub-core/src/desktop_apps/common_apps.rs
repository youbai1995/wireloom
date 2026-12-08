use super::DesktopAppInfo;
use std::path::PathBuf;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CommonDesktopAppStatus {
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub download_url: &'static str,
    pub installed: Option<DesktopAppInfo>,
}

struct CommonDesktopSpec {
    id: &'static str,
    display_name: &'static str,
    description: &'static str,
    download_url: &'static str,
    win_rel_paths: &'static [&'static str],
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    mac_app_name: &'static str,
    bin_names: &'static [&'static str],
}

const SPECS: &[CommonDesktopSpec] = &[
    CommonDesktopSpec {
        id: "cursor",
        display_name: "Cursor",
        description: "AI 原生代码编辑器，已支持 MCP 与 Skill 同步。",
        download_url: "https://cursor.com/downloads",
        win_rel_paths: &[
            "Programs\\cursor\\Cursor.exe",
            "Programs\\Cursor\\Cursor.exe",
        ],
        mac_app_name: "Cursor.app",
        bin_names: &["cursor"],
    },
    CommonDesktopSpec {
        id: "windsurf",
        display_name: "Windsurf",
        description: "Codeium 推出的 AI 编码 IDE，支持 Skill 同步。",
        download_url: "https://windsurf.com/download",
        win_rel_paths: &[
            "Programs\\windsurf\\Windsurf.exe",
            "Programs\\Windsurf\\Windsurf.exe",
        ],
        mac_app_name: "Windsurf.app",
        bin_names: &["windsurf"],
    },
    CommonDesktopSpec {
        id: "trae",
        display_name: "Trae",
        description: "字节跳动推出的 AI IDE，支持 MCP 与 Skill 同步。",
        download_url: "https://www.trae.ai/download",
        win_rel_paths: &["Programs\\Trae\\Trae.exe", "Programs\\trae\\Trae.exe"],
        mac_app_name: "Trae.app",
        bin_names: &["trae"],
    },
    CommonDesktopSpec {
        id: "opencode-desktop",
        display_name: "OpenCode 桌面版",
        description: "OpenCode 官方桌面客户端，支持多模型编码会话。",
        download_url: "https://opencode.ai/download",
        win_rel_paths: &[
            "Programs\\OpenCode\\OpenCode.exe",
            "OpenCode\\OpenCode.exe",
        ],
        mac_app_name: "OpenCode.app",
        bin_names: &[],
    },
];

fn detect_spec(spec: &CommonDesktopSpec) -> Option<DesktopAppInfo> {
    #[cfg(target_os = "windows")]
    {
        for env_key in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
                for rel in spec.win_rel_paths {
                    let candidate = base.join(rel);
                    if candidate.is_file() {
                        let install_location = candidate
                            .parent()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| candidate.clone());
                        return Some(DesktopAppInfo {
                            version: "已安装".to_string(),
                            install_location,
                            executable_path: candidate,
                        });
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        for base in ["/Applications", "/System/Applications"] {
            let app_path = PathBuf::from(base).join(spec.mac_app_name);
            if app_path.is_dir() {
                return Some(DesktopAppInfo {
                    version: "已安装".to_string(),
                    install_location: app_path.clone(),
                    executable_path: app_path,
                });
            }
        }
    }

    for bin in spec.bin_names {
        if let Ok(exe) = which::which(bin) {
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

pub fn list_common_desktop_apps() -> Vec<CommonDesktopAppStatus> {
    SPECS
        .iter()
        .filter_map(|spec| {
            let installed = detect_spec(spec);
            if installed.is_none()
                && matches!(spec.id, "windsurf" | "trae" | "opencode-desktop")
            {
                return None;
            }
            Some(CommonDesktopAppStatus {
                id: spec.id,
                display_name: spec.display_name,
                description: spec.description,
                download_url: spec.download_url,
                installed,
            })
        })
        .collect()
}

pub fn launch_common_desktop_app(id: &str) -> anyhow::Result<()> {
    let spec = SPECS
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| anyhow::anyhow!("未知桌面应用: {id}"))?;
    let info = detect_spec(spec)
        .ok_or_else(|| anyhow::anyhow!("未检测到 {}，请先前往官网下载安装", spec.display_name))?;

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&info.executable_path)
            .spawn()?;
        return Ok(());
    }

    #[cfg(not(target_os = "macos"))]
    {
        std::process::Command::new(&info.executable_path).spawn()?;
        Ok(())
    }
}
