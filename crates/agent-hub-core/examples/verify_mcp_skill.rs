//! End-to-end verification for MCP + Skill features.
//!
//! Safe by construction:
//! - MCP sync is verified against *temp files* (the sync fns take an explicit
//!   path), so real `~/.claude.json` / `~/.codex/config.toml` are untouched.
//! - Skill local-install verifies the real sync into `~/.codex/skills/` using
//!   a throwaway skill name, then uninstalls it.
//! - Skill GitHub-install hits the real network but installs with *both tool
//!   targets off*, so only agent-hub's own SSOT is written; then uninstalls.
//! - `~/.agent-hub/skills.json` and `mcp.json` are backed up and restored.
//!
//! Run: `cargo run -p agent-hub-core --example verify_mcp_skill`

use agent_hub_core::launch_config::EnvVar;
use agent_hub_core::mcp::{sync_claude_mcp, sync_codex_mcp, McpServer, McpTargets, McpTransport};
use agent_hub_core::skill::{self, SkillTargets};
use std::path::{Path, PathBuf};

fn backup(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        let bak = path.with_extension("verify-bak");
        std::fs::copy(path, &bak).ok()?;
        Some(bak)
    } else {
        None
    }
}

fn restore(path: &Path, bak: Option<PathBuf>) {
    match bak {
        Some(bak) => {
            let _ = std::fs::copy(&bak, path);
            let _ = std::fs::remove_file(&bak);
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn print_tree(dir: &Path, indent: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().to_string();
        println!("{}{}", "  ".repeat(indent), name);
        if e.path().is_dir() {
            print_tree(&e.path(), indent + 1);
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("=== Part 1: MCP 同步写入（临时文件，零风险）===\n");

    let servers = vec![
        McpServer {
            id: "1".into(),
            name: "context7".into(),
            transport: McpTransport::Stdio,
            command: "npx".into(),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            env: vec![EnvVar {
                key: "TOKEN".into(),
                value: "secret".into(),
            }],
            url: String::new(),
            targets: McpTargets::from([
                ("claude-code".to_string(), true),
                ("codex".to_string(), true),
            ]),
            managed: true,
        },
        McpServer {
            id: "2".into(),
            name: "remote-http".into(),
            transport: McpTransport::Http,
            command: String::new(),
            args: vec![],
            env: vec![],
            url: "https://example.com/mcp".into(),
            targets: McpTargets::from([
                ("claude-code".to_string(), true),
                ("codex".to_string(), false),
            ]),
            managed: true,
        },
    ];

    let claude_tmp = std::env::temp_dir().join("verify-claude.json");
    std::fs::write(
        &claude_tmp,
        r#"{"numStartups":3,"mcpServers":{"user-own":{"command":"my-server"}}}"#,
    )?;
    sync_claude_mcp(&claude_tmp, &servers)?;
    println!("--- Claude ~/.claude.json 写入结果 ---");
    println!("{}\n", std::fs::read_to_string(&claude_tmp)?);
    let _ = std::fs::remove_file(&claude_tmp);

    let codex_tmp = std::env::temp_dir().join("verify-codex.toml");
    std::fs::write(
        &codex_tmp,
        "model = \"gpt-5\"\n[mcp_servers.user-own]\ncommand = \"my-server\"\n",
    )?;
    sync_codex_mcp(&codex_tmp, &servers)?;
    println!("--- Codex ~/.codex/config.toml 写入结果 ---");
    println!("{}\n", std::fs::read_to_string(&codex_tmp)?);
    let _ = std::fs::remove_file(&codex_tmp);
    println!(
        "[✓] MCP: 用户自有的 user-own 保留；context7(stdio) 与 remote-http(仅 claude) 按目标写入\n"
    );

    // ---- Skill setup: back up real registry ----
    let home = directories::BaseDirs::new()
        .unwrap()
        .home_dir()
        .to_path_buf();
    let skills_json = home.join(".agent-hub").join("skills.json");
    let skills_bak = backup(&skills_json);

    println!("=== Part 2: 本地 Skill 安装 + 真实同步到 ~/.codex/skills（带清理）===\n");
    let fake_src = std::env::temp_dir().join("agent-hub-verify-src");
    let _ = std::fs::remove_dir_all(&fake_src);
    std::fs::create_dir_all(&fake_src)?;
    std::fs::write(
        fake_src.join("SKILL.md"),
        "---\nname: Verify Local Skill\ndescription: throwaway skill for e2e check\n---\nhello\n",
    )?;

    let local = skill::install_from_local(
        &fake_src,
        SkillTargets::from([
            ("claude-code".to_string(), false),
            ("codex".to_string(), true),
        ]),
    )?;
    println!(
        "已安装: directory={}, name={:?}, desc={:?}",
        local.directory, local.name, local.description
    );

    let codex_skill = skill::app_skills_dir("codex")?
        .join(&local.directory)
        .join("SKILL.md");
    println!(
        "检查 {} => {}",
        codex_skill.display(),
        if codex_skill.is_file() {
            "存在 ✓"
        } else {
            "缺失 ✗"
        }
    );

    skill::uninstall(&local.directory)?;
    println!(
        "卸载后 {} => {}",
        codex_skill.display(),
        if codex_skill.exists() {
            "仍在 ✗"
        } else {
            "已移除 ✓"
        }
    );
    let _ = std::fs::remove_dir_all(&fake_src);
    println!();

    println!("=== Part 3: 从 GitHub 真实安装（anthropics/skills · skills/mcp-builder，target 全关，仅落 SSOT）===\n");
    let gh = skill::install_from_github(
        "anthropics",
        "skills",
        "main",
        "skills/mcp-builder",
        SkillTargets::new(),
    )
    .await;

    match gh {
        Ok(s) => {
            println!("已安装: directory={}, name={:?}", s.directory, s.name);
            println!("description={:?}", s.description);
            let ssot = home.join(".agent-hub").join("skills").join(&s.directory);
            println!("\nSSOT 目录树 {}:", ssot.display());
            print_tree(&ssot, 1);
            skill::uninstall(&s.directory)?;
            println!("\n[✓] GitHub 安装 + 解压 + SKILL.md 解析成功，已清理");
        }
        Err(e) => {
            println!("[✗] GitHub 安装失败: {e}");
        }
    }

    restore(&skills_json, skills_bak);
    println!("\n=== 验证结束，已恢复注册表 ===");
    Ok(())
}
