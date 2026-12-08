//! Skill management.
//!
//! Mirrors the MCP module's shape and cc-switch's SSOT idea: installed
//! skills live once under `~/.agent-hub/skills/<directory>/` and are copied
//! into each enabled tool's own `skills/` directory
//! (`~/.claude/skills/`, `~/.codex/skills/`, `~/.dsh/skills/`, etc.). agent-hub
//! only ever touches directories whose names are in its own registry, so a
//! skill the user dropped into `~/.claude/skills` by hand is never disturbed.
//!
//! Copy (not symlink) is used for cross-tool sync: it needs no Developer
//! Mode / admin rights on Windows and can't be broken by the user moving
//! the SSOT directory.

mod github;

pub use github::install_from_github;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// Which tools a skill is synced into, keyed by tool id (e.g. `"claude-code"`,
/// `"codex"`, `"deepseek-harness"`, `"agents"`, `"cursor"`, …).
pub type SkillTargets = BTreeMap<String, bool>;

/// Built-in adapter entry for a tool that supports a global `skills/` directory.
#[derive(Debug, Clone)]
pub struct KnownSkillAgent {
    pub id: &'static str,
    pub display_name: &'static str,
    /// Dot-directory under the user's home directory, e.g. `".claude"`.
    pub home_dot_dir: &'static str,
    /// Subdirectory holding skill bundles, usually `"skills"`.
    pub skills_subdir: &'static str,
    /// Core tools (`"claude-code"`, `"codex"`) are always surfaced as primary
    /// targets; other tools are surfaced when their home dot-directory or
    /// skills directory exists on disk.
    pub always_surface: bool,
}

/// All tools whose global `skills/` directory agent-hub knows how to scan and
/// sync into. Ordered so primary CLIs and desktop harnesses come first,
/// followed by shared `.agents` and IDE/agent tools.
pub const KNOWN_SKILL_AGENTS: &[KnownSkillAgent] = &[
    KnownSkillAgent {
        id: "claude-code",
        display_name: "Claude Code",
        home_dot_dir: ".claude",
        skills_subdir: "skills",
        always_surface: true,
    },
    KnownSkillAgent {
        id: "codex",
        display_name: "Codex",
        home_dot_dir: ".codex",
        skills_subdir: "skills",
        always_surface: true,
    },
    KnownSkillAgent {
        id: "antigravity",
        display_name: "Antigravity",
        home_dot_dir: ".gemini/config",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "deepseek-harness",
        display_name: "DeepSeek Harness",
        home_dot_dir: ".dsh",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "agents",
        display_name: "Agents 通用 (.agents)",
        home_dot_dir: ".agents",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "cursor",
        display_name: "Cursor",
        home_dot_dir: ".cursor",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "trae",
        display_name: "Trae",
        home_dot_dir: ".trae",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "codebuddy",
        display_name: "CodeBuddy",
        home_dot_dir: ".codebuddy",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "workbuddy",
        display_name: "WorkBuddy",
        home_dot_dir: ".workbuddy",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "openclaw",
        display_name: "OpenClaw",
        home_dot_dir: ".openclaw",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "gemini-cli",
        display_name: "Gemini CLI",
        home_dot_dir: ".gemini",
        skills_subdir: "skills",
        always_surface: false,
    },
    KnownSkillAgent {
        id: "windsurf",
        display_name: "Windsurf",
        home_dot_dir: ".codeium/windsurf",
        skills_subdir: "skills",
        always_surface: false,
    },
];

/// Summary of one detected/known skill-capable tool returned to the GUI so the
/// Skill page can render columns and checkboxes dynamically.
#[derive(Debug, Clone, Serialize)]
pub struct SkillAgentInfo {
    pub id: String,
    pub display_name: String,
    pub skills_dir: String,
    pub installed: bool,
}

fn user_home_dir() -> anyhow::Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("无法定位用户主目录"))
}

fn is_agent_installed_in(home: &Path, agent: &KnownSkillAgent) -> bool {
    let base = home.join(agent.home_dot_dir);
    if agent.id == "gemini-cli" {
        return crate::cli_manager::GeminiCliTool.detect().is_some()
            || base.join("skills").is_dir()
            || base.join("tmp").is_dir()
            || base.join("settings.json").is_file();
    }
    if base.is_dir() {
        return true;
    }
    match agent.id {
        "claude-code" => crate::cli_manager::ClaudeCodeTool.detect().is_some(),
        "codex" => {
            crate::cli_manager::CodexTool.detect().is_some()
                || crate::desktop_apps::detect_codex_desktop().is_some()
        }
        "antigravity" => {
            crate::cli_manager::AntigravityTool.detect().is_some()
                || crate::desktop_apps::detect_antigravity_desktop().is_some()
                || home.join(".gemini/antigravity").is_dir()
                || home.join(".gemini/antigravity-cli").is_dir()
        }
        "deepseek-harness" => {
            crate::desktop_apps::detect_deepseek_desktop().is_some()
                || which::which("dsh").is_ok()
        }
        _ => false,
    }
}

use crate::cli_manager::CliTool;

/// Lists all skill-capable tools detected on this machine (plus core tools if
/// nothing at all is detected yet).
pub fn list_skill_agents() -> anyhow::Result<Vec<SkillAgentInfo>> {
    let home = user_home_dir()?;
    let mut out = Vec::new();
    for agent in KNOWN_SKILL_AGENTS {
        let installed = is_agent_installed_in(&home, agent);
        if installed || agent.always_surface {
            let skills_dir = home.join(agent.home_dot_dir).join(agent.skills_subdir);
            out.push(SkillAgentInfo {
                id: agent.id.to_string(),
                display_name: agent.display_name.to_string(),
                skills_dir: skills_dir.display().to_string(),
                installed,
            });
        }
    }
    // If at least one tool is genuinely installed, hide un-installed fallback entries
    // so the UI only shows what the user actually has.
    if out.iter().any(|a| a.installed) {
        out.retain(|a| a.installed);
    }
    Ok(out)
}

/// Default targets when none are specified: enable all currently detected tools
/// (or `claude-code` + `codex` as a fallback).
pub fn default_targets() -> SkillTargets {
    let mut map = SkillTargets::new();
    if let Ok(agents) = list_skill_agents() {
        for a in agents {
            if a.installed {
                map.insert(a.id, true);
            }
        }
    }
    if map.is_empty() {
        map.insert("claude-code".to_string(), true);
        map.insert("codex".to_string(), true);
    }
    map
}

fn default_true() -> bool {
    true
}

/// One installed skill. `directory` is both the SSOT subfolder name and the
/// key written into each tool's `skills/` dir, so it must be unique and
/// filesystem-safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledSkill {
    pub directory: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Where it came from: `"local"`, `"existing"` (adopted from a tool's
    /// own `skills/` dir), or `"github:owner/repo@branch/subdir"`.
    #[serde(default)]
    pub source: String,
    #[serde(default = "default_targets")]
    pub targets: SkillTargets,
    /// Master on/off switch. When `false`, the skill is removed from every
    /// tool's `skills/` dir (so the CLIs stop seeing it) but the SSOT copy
    /// and this registry entry are kept, so it can be re-enabled later.
    /// Defaults to `true` so pre-existing registry entries stay enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// One skill found in a tool's own `skills/` directory that agent-hub is not
/// yet managing (no matching registry entry). Surfaced by `discover_unmanaged`
/// so the user can adopt it into management.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredSkill {
    pub directory: String,
    pub name: String,
    pub description: String,
    /// Which tools currently have this skill on disk.
    pub present_in: SkillTargets,
    /// True if any on-disk copy is a symlink (e.g. a hand-linked skill).
    /// Adopting one replaces the link with a real copy in the SSOT.
    pub is_symlink: bool,
}

/// A single row of the unified "全局 Skill 管理" view: one skill, however it
/// got onto disk, with its real per-tool presence right now. `present`
/// reflects the actual `skills/` directories (not just the registry), so a
/// skill dropped in by hand and one agent-hub installed appear side by side.
#[derive(Debug, Clone, Serialize)]
pub struct UnifiedSkill {
    pub directory: String,
    pub name: String,
    pub description: String,
    /// Origin badge: `"github"`, `"local"`, or `"local-config"` (found on
    /// disk / adopted).
    pub source: String,
    /// Whether agent-hub already tracks it in its registry (has an SSOT copy).
    pub managed: bool,
    /// Which tools currently have this skill in their `skills/` dir.
    pub present: SkillTargets,
    pub is_symlink: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SkillFile {
    #[serde(default)]
    skills: Vec<InstalledSkill>,
}

fn file_path_in(dir: &Path) -> PathBuf {
    dir.join("skills.json")
}

fn load_file_in(dir: &Path) -> anyhow::Result<SkillFile> {
    let path = file_path_in(dir);
    if !path.exists() {
        return Ok(SkillFile::default());
    }
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

fn save_file_in(dir: &Path, file: &SkillFile) -> anyhow::Result<()> {
    let path = file_path_in(dir);
    let mut tmp_path = path.clone();
    tmp_path.set_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(file)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

pub fn list_skills() -> anyhow::Result<Vec<InstalledSkill>> {
    Ok(load_file_in(&crate::home_dir()?)?.skills)
}

/// Rejects names that could escape the skills directory (path separators,
/// `.`/`..`, leading dots, or empties). The name comes from a folder
/// basename or a GitHub subdir, both attacker-influenceable, so this guards
/// every write.
pub fn sanitize_directory(name: &str) -> anyhow::Result<String> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("skill 目录名不能为空");
    }
    if name.starts_with('.') {
        anyhow::bail!("skill 目录名不能以点开头: {name}");
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => anyhow::bail!("非法的 skill 目录名: {name}"),
    }
    Ok(name.to_string())
}

fn find_known_agent(tool_id: &str) -> Option<&'static KnownSkillAgent> {
    KNOWN_SKILL_AGENTS.iter().find(|a| a.id == tool_id)
}

/// The `skills/` directory of a supported tool, where enabled skills are copied.
pub fn app_skills_dir(tool_id: &str) -> anyhow::Result<PathBuf> {
    let home = user_home_dir()?;
    let agent =
        find_known_agent(tool_id).ok_or_else(|| anyhow::anyhow!("unknown tool: {tool_id}"))?;
    Ok(home.join(agent.home_dot_dir).join(agent.skills_subdir))
}

fn target_enabled(targets: &SkillTargets, tool_id: &str) -> bool {
    targets.get(tool_id).copied().unwrap_or(false)
}

/// Parses `name`/`description` out of a skill's `SKILL.md` YAML frontmatter
/// (the `---` … `---` block at the top). Falls back to the directory name
/// when there's no frontmatter or no `name:` key. Kept deliberately small —
/// a couple of `key: value` lines, not a full YAML parser.
fn read_skill_meta(skill_dir: &Path, fallback_name: &str) -> (String, String) {
    let md = skill_dir.join("SKILL.md");
    let mut name = fallback_name.to_string();
    let mut description = String::new();
    if let Ok(raw) = std::fs::read_to_string(&md) {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("---") {
            if let Some(end) = rest.find("\n---") {
                let front = &rest[..end];
                for line in front.lines() {
                    let line = line.trim();
                    if let Some(v) = line.strip_prefix("name:") {
                        let v = v.trim().trim_matches('"').trim_matches('\'');
                        if !v.is_empty() {
                            name = v.to_string();
                        }
                    } else if let Some(v) = line.strip_prefix("description:") {
                        let v = v.trim().trim_matches('"').trim_matches('\'');
                        description = v.to_string();
                    }
                }
            }
        }
    }
    (name, description)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Checks whether a directory entry is a symlink or a Windows junction/reparse
/// point. On Windows, `FileType::is_symlink()` can return `false` for directory
/// junctions (`IO_REPARSE_TAG_MOUNT_POINT`), which tools like `codebuddy`,
/// `trae`, and `openclaw` create when linking skills from `~/.agents/skills`.
fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Removes a skill copy that may be a real directory OR a symlink/junction
/// pointing at one, without ever following the link. `remove_dir_all` on a
/// directory symlink/junction can be risky across platforms, so a linked skill
/// is unlinked via `remove_dir`/`remove_file` first, never recursed into — its
/// target is left untouched. Missing paths are a no-op.
fn remove_skill_copy(path: &Path) -> anyhow::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if is_symlink_or_reparse(&meta) {
        std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))?;
    } else if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Copies the skill's SSOT folder into each enabled tool's `skills/` dir and
/// removes it from disabled ones. A skill that is not `enabled` is removed
/// from every tool regardless of its `targets`. Overwrites any prior copy so
/// an updated SSOT re-syncs cleanly.
fn sync_skill(skill: &InstalledSkill) -> anyhow::Result<()> {
    let src = crate::skills_dir()?.join(&skill.directory);
    for agent in KNOWN_SKILL_AGENTS {
        let dst = app_skills_dir(agent.id)?.join(&skill.directory);
        if skill.enabled && target_enabled(&skill.targets, agent.id) {
            remove_skill_copy(&dst)?;
            copy_dir_recursive(&src, &dst)?;
        } else {
            remove_skill_copy(&dst)?;
        }
    }
    Ok(())
}

/// Records a freshly-materialized SSOT skill (its folder must already be at
/// `~/.agent-hub/skills/<directory>/`), reading its metadata and syncing it
/// into the enabled tools.
fn register_and_sync(
    dir: &Path,
    directory: String,
    source: String,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    let ssot = dir.join("skills").join(&directory);
    let (name, description) = read_skill_meta(&ssot, &directory);
    let skill = InstalledSkill {
        directory: directory.clone(),
        name,
        description,
        source,
        targets,
        enabled: true,
    };

    let mut file = load_file_in(dir)?;
    file.skills.retain(|s| s.directory != directory);
    file.skills.push(skill.clone());
    save_file_in(dir, &file)?;

    sync_skill(&skill)?;
    Ok(skill)
}

/// Installs a skill from a local folder (which must contain a `SKILL.md`).
/// Copies it into the SSOT under its basename, then syncs to enabled tools.
pub fn install_from_local(src: &Path, targets: SkillTargets) -> anyhow::Result<InstalledSkill> {
    install_from_local_in(&crate::home_dir()?, src, targets)
}

fn install_from_local_in(
    dir: &Path,
    src: &Path,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    if !src.is_dir() {
        anyhow::bail!("路径不是文件夹: {}", src.display());
    }
    if !src.join("SKILL.md").is_file() {
        anyhow::bail!("文件夹里没有 SKILL.md，不是有效的 skill: {}", src.display());
    }
    let basename = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("无法解析文件夹名: {}", src.display()))?;
    let directory = sanitize_directory(basename)?;

    let ssot = dir.join("skills").join(&directory);
    if ssot.exists() {
        std::fs::remove_dir_all(&ssot)?;
    }
    copy_dir_recursive(src, &ssot)?;

    register_and_sync(dir, directory, "local".to_string(), targets)
}

/// Updates which tools a skill syncs to, then re-syncs (adding to newly
/// enabled tools, removing from newly disabled ones).
pub fn set_targets(directory: &str, targets: SkillTargets) -> anyhow::Result<InstalledSkill> {
    set_targets_in(&crate::home_dir()?, directory, targets)
}

fn set_targets_in(
    dir: &Path,
    directory: &str,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    let mut file = load_file_in(dir)?;
    let entry = file
        .skills
        .iter_mut()
        .find(|s| s.directory == directory)
        .ok_or_else(|| anyhow::anyhow!("skill 不存在: {directory}"))?;
    entry.targets = targets;
    let updated = entry.clone();
    save_file_in(dir, &file)?;
    sync_skill(&updated)?;
    Ok(updated)
}

/// Flips a skill's master enabled flag, then re-syncs (removing it from every
/// tool when disabled, restoring it to its `targets` when enabled).
pub fn set_enabled(directory: &str, enabled: bool) -> anyhow::Result<InstalledSkill> {
    set_enabled_in(&crate::home_dir()?, directory, enabled)
}

fn set_enabled_in(dir: &Path, directory: &str, enabled: bool) -> anyhow::Result<InstalledSkill> {
    let mut file = load_file_in(dir)?;
    let entry = file
        .skills
        .iter_mut()
        .find(|s| s.directory == directory)
        .ok_or_else(|| anyhow::anyhow!("skill 不存在: {directory}"))?;
    entry.enabled = enabled;
    let updated = entry.clone();
    save_file_in(dir, &file)?;
    sync_skill(&updated)?;
    Ok(updated)
}

/// Scans each known tool's `skills/` directory for skill folders (those with a
/// `SKILL.md`) that agent-hub is not yet managing, so the user can adopt them.
pub fn discover_unmanaged() -> anyhow::Result<Vec<DiscoveredSkill>> {
    discover_unmanaged_in(&crate::home_dir()?)
}

fn discover_unmanaged_in(dir: &Path) -> anyhow::Result<Vec<DiscoveredSkill>> {
    let managed: std::collections::HashSet<String> = load_file_in(dir)?
        .skills
        .into_iter()
        .map(|s| s.directory)
        .collect();

    let mut found: BTreeMap<String, DiscoveredSkill> = BTreeMap::new();
    for agent in KNOWN_SKILL_AGENTS {
        let tool_dir = app_skills_dir(agent.id)?;
        if !tool_dir.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&tool_dir)? {
            let entry = entry?;
            let file_name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(_) => continue,
            };
            if sanitize_directory(&file_name).is_err() {
                continue;
            }
            let path = entry.path();
            if managed.contains(&file_name) {
                continue;
            }
            if !path.is_dir() || !path.join("SKILL.md").is_file() {
                continue;
            }
            let is_symlink = std::fs::symlink_metadata(&path)
                .map(|m| is_symlink_or_reparse(&m))
                .unwrap_or(false);

            let slot = found.entry(file_name.clone()).or_insert_with(|| {
                let (name, description) = read_skill_meta(&path, &file_name);
                DiscoveredSkill {
                    directory: file_name.clone(),
                    name,
                    description,
                    present_in: SkillTargets::new(),
                    is_symlink: false,
                }
            });
            slot.present_in.insert(agent.id.to_string(), true);
            slot.is_symlink |= is_symlink;
        }
    }

    Ok(found.into_values().collect())
}

/// Adopts a skill that already lives in a tool's `skills/` dir into agent-hub's
/// management: copies its contents into the SSOT and registers it, with
/// `targets` reflecting exactly which tools currently have it.
pub fn adopt_existing(directory: &str) -> anyhow::Result<InstalledSkill> {
    adopt_existing_in(&crate::home_dir()?, directory)
}

fn adopt_existing_in(dir: &Path, directory: &str) -> anyhow::Result<InstalledSkill> {
    let directory = sanitize_directory(directory)?;

    let mut file = load_file_in(dir)?;
    if file.skills.iter().any(|s| s.directory == directory) {
        anyhow::bail!("skill 已在管理中: {directory}");
    }

    let mut source_path: Option<PathBuf> = None;
    let mut targets = SkillTargets::new();
    for agent in KNOWN_SKILL_AGENTS {
        let path = app_skills_dir(agent.id)?.join(&directory);
        if path.is_dir() && path.join("SKILL.md").is_file() {
            targets.insert(agent.id.to_string(), true);
            source_path.get_or_insert(path);
        }
    }
    let source_path =
        source_path.ok_or_else(|| anyhow::anyhow!("未找到可纳管的已有 skill: {directory}"))?;

    let ssot = dir.join("skills").join(&directory);
    if ssot.exists() {
        std::fs::remove_dir_all(&ssot)?;
    }
    copy_dir_recursive(&source_path, &ssot)?;

    let (name, description) = read_skill_meta(&ssot, &directory);
    let skill = InstalledSkill {
        directory: directory.clone(),
        name,
        description,
        source: "existing".to_string(),
        targets,
        enabled: true,
    };
    file.skills.push(skill.clone());
    save_file_in(dir, &file)?;

    sync_skill(&skill)?;
    Ok(skill)
}

/// Builds the unified skill view: every skill known to agent-hub's registry
/// merged with every valid skill folder found live in any known tool's `skills/`
/// dir, keyed by directory name, each carrying its real per-tool presence.
pub fn list_all() -> anyhow::Result<Vec<UnifiedSkill>> {
    list_all_in(&crate::home_dir()?)
}

fn list_all_in(dir: &Path) -> anyhow::Result<Vec<UnifiedSkill>> {
    let mut out: BTreeMap<String, UnifiedSkill> = BTreeMap::new();

    for s in load_file_in(dir)?.skills {
        let source = if s.source.starts_with("github:") {
            "github".to_string()
        } else if s.source == "local" {
            "local".to_string()
        } else {
            "local-config".to_string()
        };
        out.insert(
            s.directory.clone(),
            UnifiedSkill {
                directory: s.directory,
                name: s.name,
                description: s.description,
                source,
                managed: true,
                present: SkillTargets::new(),
                is_symlink: false,
            },
        );
    }

    for agent in KNOWN_SKILL_AGENTS {
        let tool_dir = app_skills_dir(agent.id)?;
        if !tool_dir.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&tool_dir)? {
            let entry = entry?;
            let file_name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(_) => continue,
            };
            if sanitize_directory(&file_name).is_err() {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() || !path.join("SKILL.md").is_file() {
                continue;
            }
            let is_symlink = std::fs::symlink_metadata(&path)
                .map(|m| is_symlink_or_reparse(&m))
                .unwrap_or(false);

            let slot = out.entry(file_name.clone()).or_insert_with(|| {
                let (name, description) = read_skill_meta(&path, &file_name);
                UnifiedSkill {
                    directory: file_name.clone(),
                    name,
                    description,
                    source: "local-config".to_string(),
                    managed: false,
                    present: SkillTargets::new(),
                    is_symlink: false,
                }
            });
            slot.present.insert(agent.id.to_string(), true);
            slot.is_symlink |= is_symlink;
        }
    }

    Ok(out.into_values().collect())
}

/// Turns a skill on/off for a single tool — the per-agent toggle behind the
/// unified view. An unmanaged (on-disk-only) skill is first adopted into the
/// SSOT, so its content is preserved before presence changes.
pub fn set_presence(directory: &str, tool_id: &str, on: bool) -> anyhow::Result<InstalledSkill> {
    set_presence_in(&crate::home_dir()?, directory, tool_id, on)
}

fn set_presence_in(
    dir: &Path,
    directory: &str,
    tool_id: &str,
    on: bool,
) -> anyhow::Result<InstalledSkill> {
    let directory = sanitize_directory(directory)?;
    if find_known_agent(tool_id).is_none() {
        anyhow::bail!("unknown tool: {tool_id}");
    }

    if !load_file_in(dir)?
        .skills
        .iter()
        .any(|s| s.directory == directory)
    {
        adopt_existing_in(dir, &directory)?;
    }

    let mut file = load_file_in(dir)?;
    let entry = file
        .skills
        .iter_mut()
        .find(|s| s.directory == directory)
        .ok_or_else(|| anyhow::anyhow!("skill 不存在: {directory}"))?;
    entry.targets.insert(tool_id.to_string(), on);
    if on {
        entry.enabled = true;
    }
    let updated = entry.clone();
    save_file_in(dir, &file)?;
    sync_skill(&updated)?;
    Ok(updated)
}

/// Removes a skill from every tool's `skills/` dir, from the SSOT, and from
/// the registry.
pub fn uninstall(directory: &str) -> anyhow::Result<()> {
    uninstall_in(&crate::home_dir()?, directory)
}

fn uninstall_in(dir: &Path, directory: &str) -> anyhow::Result<()> {
    let directory = sanitize_directory(directory)?;
    let mut file = load_file_in(dir)?;
    if !file.skills.iter().any(|s| s.directory == directory) {
        anyhow::bail!("skill 不存在: {directory}");
    }

    for agent in KNOWN_SKILL_AGENTS {
        let dst = app_skills_dir(agent.id)?.join(&directory);
        remove_skill_copy(&dst)?;
    }
    let ssot = dir.join("skills").join(&directory);
    if ssot.exists() {
        std::fs::remove_dir_all(&ssot)?;
    }

    file.skills.retain(|s| s.directory != directory);
    save_file_in(dir, &file)?;
    Ok(())
}

/// Materializes a downloaded skill folder into the SSOT and registers it.
pub(crate) fn adopt_into_ssot(
    staged: &Path,
    directory: &str,
    source: String,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    adopt_into_ssot_in(&crate::home_dir()?, staged, directory, source, targets)
}

fn adopt_into_ssot_in(
    dir: &Path,
    staged: &Path,
    directory: &str,
    source: String,
    targets: SkillTargets,
) -> anyhow::Result<InstalledSkill> {
    let directory = sanitize_directory(directory)?;
    if !staged.join("SKILL.md").is_file() {
        anyhow::bail!("下载的目录里没有 SKILL.md，不是有效的 skill");
    }
    let ssot = dir.join("skills").join(&directory);
    if ssot.exists() {
        std::fs::remove_dir_all(&ssot)?;
    }
    copy_dir_recursive(staged, &ssot)?;
    register_and_sync(dir, directory, source, targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("agent-hub-test-skill-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_skill_src(dir: &Path, name: &str, front: &str) -> PathBuf {
        let src = dir.join(name);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("SKILL.md"), front).unwrap();
        src
    }

    #[test]
    fn sanitize_rejects_traversal() {
        assert!(sanitize_directory("../evil").is_err());
        assert!(sanitize_directory("a/b").is_err());
        assert!(sanitize_directory(".hidden").is_err());
        assert!(sanitize_directory("").is_err());
        assert_eq!(sanitize_directory("pdf-tools").unwrap(), "pdf-tools");
    }

    #[test]
    fn reads_frontmatter_name_and_description() {
        let dir = TempDir::new();
        let src = make_skill_src(
            &dir.0,
            "pdf",
            "---\nname: PDF Processing\ndescription: Extract text from PDFs\n---\nbody",
        );
        let (name, desc) = read_skill_meta(&src, "pdf");
        assert_eq!(name, "PDF Processing");
        assert_eq!(desc, "Extract text from PDFs");
    }

    #[test]
    fn falls_back_to_dir_name_without_frontmatter() {
        let dir = TempDir::new();
        let src = make_skill_src(&dir.0, "raw", "no frontmatter here");
        let (name, desc) = read_skill_meta(&src, "raw");
        assert_eq!(name, "raw");
        assert!(desc.is_empty());
    }

    #[test]
    fn install_local_rejects_folder_without_skill_md() {
        let dir = TempDir::new();
        let bad = dir.0.join("empty");
        std::fs::create_dir_all(&bad).unwrap();
        let err = install_from_local_in(&dir.0, &bad, SkillTargets::new()).unwrap_err();
        assert!(err.to_string().contains("SKILL.md"));
    }

    #[test]
    fn install_local_copies_into_ssot_and_registers() {
        let dir = TempDir::new();
        let src = make_skill_src(&dir.0, "greeter", "---\nname: Greeter\n---\n");
        let skill = install_from_local_in(&dir.0, &src, SkillTargets::new()).unwrap();
        assert_eq!(skill.directory, "greeter");
        assert_eq!(skill.name, "Greeter");
        assert!(dir
            .0
            .join("skills")
            .join("greeter")
            .join("SKILL.md")
            .is_file());
        assert_eq!(load_file_in(&dir.0).unwrap().skills.len(), 1);
    }

    #[test]
    fn uninstall_removes_ssot_and_registry_entry() {
        let dir = TempDir::new();
        let src = make_skill_src(&dir.0, "greeter", "---\nname: Greeter\n---\n");
        install_from_local_in(&dir.0, &src, SkillTargets::new()).unwrap();

        uninstall_in(&dir.0, "greeter").unwrap();
        assert!(!dir.0.join("skills").join("greeter").exists());
        assert!(load_file_in(&dir.0).unwrap().skills.is_empty());
    }

    #[test]
    fn enabled_defaults_to_true_for_entries_without_the_field() {
        let skill: InstalledSkill = serde_json::from_str(
            r#"{"directory":"x","name":"X","targets":{"claude-code":true,"codex":true}}"#,
        )
        .unwrap();
        assert!(skill.enabled);
        assert_eq!(skill.targets.get("claude-code"), Some(&true));
    }

    #[test]
    fn set_enabled_flips_the_flag_and_persists() {
        let dir = TempDir::new();
        let src = make_skill_src(&dir.0, "greeter", "---\nname: Greeter\n---\n");
        install_from_local_in(&dir.0, &src, SkillTargets::new()).unwrap();

        let updated = set_enabled_in(&dir.0, "greeter", false).unwrap();
        assert!(!updated.enabled);
        assert!(!load_file_in(&dir.0).unwrap().skills[0].enabled);
        assert!(dir
            .0
            .join("skills")
            .join("greeter")
            .join("SKILL.md")
            .is_file());

        let updated = set_enabled_in(&dir.0, "greeter", true).unwrap();
        assert!(updated.enabled);
    }

    #[test]
    fn set_enabled_errors_for_unknown_skill() {
        let dir = TempDir::new();
        assert!(set_enabled_in(&dir.0, "nope", false).is_err());
    }

    #[test]
    fn set_presence_rejects_unknown_tool() {
        let dir = TempDir::new();
        let src = make_skill_src(&dir.0, "greeter", "---\nname: Greeter\n---\n");
        install_from_local_in(&dir.0, &src, SkillTargets::new()).unwrap();
        assert!(set_presence_in(&dir.0, "greeter", "unknown-tool-xyz", true).is_err());
    }

    #[test]
    fn set_presence_errors_when_skill_is_neither_managed_nor_on_disk() {
        let dir = TempDir::new();
        assert!(set_presence_in(&dir.0, "definitely-not-a-real-skill-xyz", "codex", true).is_err());
    }

    #[test]
    fn remove_skill_copy_handles_dir_and_missing() {
        let dir = TempDir::new();
        remove_skill_copy(&dir.0.join("absent")).unwrap();
        let d = dir.0.join("present");
        std::fs::create_dir_all(d.join("nested")).unwrap();
        std::fs::write(d.join("nested").join("f.txt"), "x").unwrap();
        remove_skill_copy(&d).unwrap();
        assert!(!d.exists());
    }
}
