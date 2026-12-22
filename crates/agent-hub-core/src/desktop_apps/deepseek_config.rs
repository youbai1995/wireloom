//! DeepSeek Harness (`~/.dsh/profiles/desktop/cordis.patch.yml`) gateway configuration.
//!
//! DeepSeek Harness mounts `@deepseek-ai/dsh-llm-pi-ai` (`id: llm-pi-ai`) in its
//! base bundle, dormant until `cordis.patch.yml` declares provider profiles under
//! `config.providers`. We register a dedicated `agent-hub` provider route there
//! pointing at `http://127.0.0.1:<port>/dsh/v1` with `api: openai-completions` and
//! `Authorization: Bearer agent-hub-managed`, plus the provider's model catalog,
//! and point `agent-default-model` at `provider: agent-hub`.
//!
//! Because `cordis.patch.yml` can contain `!!js` tags and comments in unrelated
//! entries, we patch only the top-level `- id: llm-pi-ai` and
//! `- id: agent-default-model` blocks while preserving every other block verbatim.

use crate::config_inject::backup_before_edit;
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use crate::proxy::{self, ProviderProfile, ProviderProtocol};
use anyhow::Context;
use serde::Serialize;
use std::path::{Path, PathBuf};

const PREV_DEFAULT_MODEL_FILE: &str = "dsh-default-model-backup.yml";
const DSH_KEY_REF: &str = "AGENT_HUB_GATEWAY_KEY";
const DSH_KEY_VALUE: &str = "agent-hub-managed";
const DSH_IDLE_TIMEOUT_MS: u64 = 600_000;
const DSH_HEADROOM: u64 = 65_536;
const DSH_PROFILE_TEMPLATE_HEADER: &str = "# Your patch layer for this dsh profile, applied after every bundle layer:\n# a top-level YAML array of loader patch entries (id-targeted config\n# overrides, disables, and insert lists; `!!js` expressions allowed).\n";

/// Matches Magpie's `dshMaxTokens`: DeepSeek Harness reserves `maxTokens + 65536`
/// out of `contextWindow` before deciding when to compact (`min(0.8 * window,
/// window - maxTokens - 65536)`). Holding `maxTokens` to `max(window / 4,
/// window / 2 - 65536)` leaves DSH at least half the context window before
/// compacting.
fn dsh_max_tokens(ctx_window: u64, default_max: u64) -> u64 {
    let quarter = ctx_window / 4;
    let half_minus_headroom = (ctx_window / 2).saturating_sub(DSH_HEADROOM);
    let room = quarter.max(half_minus_headroom).max(1);
    default_max.min(room)
}

#[derive(Debug, Serialize)]
pub struct DeepSeekGatewayStatus {
    pub configured: bool,
    pub url: Option<String>,
    pub model: Option<String>,
    pub enabled: bool,
    pub provider_id: Option<String>,
}

fn dsh_home_dir() -> anyhow::Result<PathBuf> {
    if let Some(custom) = std::env::var_os("DSH_HOME") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return Ok(p);
        }
    }
    let base = directories::BaseDirs::new().context("无法找到用户主目录")?;
    Ok(base.home_dir().join(".dsh"))
}

pub fn patch_file_path() -> anyhow::Result<PathBuf> {
    Ok(dsh_home_dir()?
        .join("profiles")
        .join("desktop")
        .join("cordis.patch.yml"))
}

fn prev_default_backup_path() -> anyhow::Result<PathBuf> {
    Ok(crate::home_dir()?.join(PREV_DEFAULT_MODEL_FILE))
}

fn gateway_url(port: u16) -> String {
    format!("{}/dsh/v1", proxy::proxy_base_url(port))
}

pub fn status(proxy_port: Option<u16>) -> anyhow::Result<DeepSeekGatewayStatus> {
    let selection = proxy::active_selection().unwrap_or_default().deepseek_desktop;
    let path = patch_file_path()?;
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let expected_url = proxy_port.map(gateway_url);

    let (configured, url, model) = inspect_patch(&raw, expected_url.as_deref());
    Ok(DeepSeekGatewayStatus {
        configured,
        url,
        model,
        enabled: selection.enabled,
        provider_id: selection.provider_id,
    })
}

pub fn sync(provider: &ProviderProfile, port: u16) -> anyhow::Result<()> {
    let dsh_dir = dsh_home_dir()?;
    let path = patch_file_path()?;
    let backup_slot = prev_default_backup_path()?;
    sync_in(&path, &backup_slot, provider, port)?;

    // Also sync any other existing profiles (e.g. `web`) and the home-layer
    // `cordis.patch.yml` if it already overrides `llm-pi-ai` (`dsh.go`).
    let profiles_dir = dsh_dir.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&profiles_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("cordis.patch.yml");
            if candidate != path && candidate.is_file() {
                let other_backup = crate::home_dir()?.join(format!(
                    "dsh-{}-default-model-backup.yml",
                    entry.file_name().to_string_lossy()
                ));
                let _ = sync_in(&candidate, &other_backup, provider, port);
            }
        }
    }
    let home_patch = dsh_dir.join("cordis.patch.yml");
    if home_patch.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&home_patch) {
            let (_, blocks) = split_top_blocks(&raw);
            if blocks
                .iter()
                .any(|b| matches!(b.id.as_deref(), Some("llm-pi-ai") | Some("agent-default-model")))
            {
                let home_backup = crate::home_dir()?.join("dsh-home-default-model-backup.yml");
                let _ = sync_in(&home_patch, &home_backup, provider, port);
            }
        }
    }

    sync_dsh_credentials(&dsh_dir, true)?;
    Ok(())
}

pub fn restore() -> anyhow::Result<()> {
    let dsh_dir = dsh_home_dir()?;
    let path = patch_file_path()?;
    let backup_slot = prev_default_backup_path()?;
    restore_in(&path, &backup_slot)?;

    let profiles_dir = dsh_dir.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&profiles_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("cordis.patch.yml");
            if candidate != path && candidate.is_file() {
                let other_backup = crate::home_dir()?.join(format!(
                    "dsh-{}-default-model-backup.yml",
                    entry.file_name().to_string_lossy()
                ));
                let _ = restore_in(&candidate, &other_backup);
            }
        }
    }
    let home_patch = dsh_dir.join("cordis.patch.yml");
    if home_patch.is_file() {
        let home_backup = crate::home_dir()?.join("dsh-home-default-model-backup.yml");
        let _ = restore_in(&home_patch, &home_backup);
    }

    let _ = sync_dsh_credentials(&dsh_dir, false);
    Ok(())
}

/// Writes `AGENT_HUB_GATEWAY_KEY` into both `~/.dsh/.env` (used by DSH CLI)
/// and `~/.dsh/.credentials.yaml` (`version: 1`, `refs:`, read by the DSH
/// desktop app — see Magpie `dsh.go` `#969`).
fn sync_dsh_credentials(dsh_dir: &Path, enabled: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(dsh_dir)?;

    // 1. `~/.dsh/.env`
    let env_path = dsh_dir.join(".env");
    let existing_env = std::fs::read_to_string(&env_path).unwrap_or_default();
    let mut env_lines: Vec<String> = existing_env
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with(&format!("{DSH_KEY_REF}="))
        })
        .map(str::to_string)
        .collect();
    if enabled {
        env_lines.push(format!("{DSH_KEY_REF}={DSH_KEY_VALUE}"));
    }
    if env_lines.is_empty() {
        if env_path.exists() {
            let _ = std::fs::write(&env_path, "");
        }
    } else {
        std::fs::write(&env_path, format!("{}\n", env_lines.join("\n")))?;
    }

    // 2. `~/.dsh/.credentials.yaml`
    let creds_path = dsh_dir.join(".credentials.yaml");
    let existing_creds = std::fs::read_to_string(&creds_path).unwrap_or_default();
    if existing_creds.trim().is_empty() {
        if enabled {
            let content = format!("version: 1\nrefs:\n  {DSH_KEY_REF}: \"{DSH_KEY_VALUE}\"\n");
            write_owner_only(&creds_path, content.as_bytes())?;
        }
        return Ok(());
    }

    // Only touch version 1 credential stores (`dshCredsOurs`).
    let is_v1 = existing_creds
        .lines()
        .any(|l| l.trim() == "version: 1" || l.trim() == "version: '1'" || l.trim() == "version: \"1\"");
    if !is_v1 {
        return Ok(());
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut had_refs = false;
    let mut inserted = false;
    for line in existing_creds.lines() {
        if line.trim_start().starts_with(&format!("{DSH_KEY_REF}:")) {
            continue;
        }
        out_lines.push(line.to_string());
        if line.trim() == "refs:" {
            had_refs = true;
            if enabled && !inserted {
                out_lines.push(format!("  {DSH_KEY_REF}: \"{DSH_KEY_VALUE}\""));
                inserted = true;
            }
        }
    }
    if enabled && !had_refs {
        out_lines.push("refs:".to_string());
        out_lines.push(format!("  {DSH_KEY_REF}: \"{DSH_KEY_VALUE}\""));
    }
    write_owner_only(&creds_path, format!("{}\n", out_lines.join("\n")).as_bytes())?;
    Ok(())
}

fn write_owner_only(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

fn yaml_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn build_agent_hub_provider_entry(provider: &ProviderProfile, port: u16) -> String {
    let url = gateway_url(port);
    let display_name = format!("WireLoom ({})", provider.name.trim());
    let raw_models = provider.available_models();
    let mut model_entries = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for raw in raw_models {
        let (bare, is_one_m) = strip_one_m(&raw);
        let id = bare.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let ctx_window = if is_one_m { 1_000_000 } else { 262_144 };
        let max_tokens = dsh_max_tokens(ctx_window, 64_000);
        model_entries.push(format!(
            "          - id: {}\n            name: {}\n            contextWindow: {}\n            maxTokens: {}\n            input:\n              - text\n              - image\n            reasoningEfforts:\n              off: \"none\"\n              low: \"low\"\n              medium: \"medium\"\n              high: \"high\"\n              xhigh: \"xhigh\"\n              max: \"max\"",
            yaml_quote(id),
            yaml_quote(id),
            ctx_window,
            max_tokens
        ));
    }

    if model_entries.is_empty() {
        let (fallback, _) = strip_one_m(&provider.model);
        let id = if fallback.trim().is_empty() {
            "default"
        } else {
            fallback.trim()
        };
        let max_tokens = dsh_max_tokens(262_144, 64_000);
        model_entries.push(format!(
            "          - id: {}\n            name: {}\n            contextWindow: 262144\n            maxTokens: {}\n            input:\n              - text\n              - image\n            reasoningEfforts:\n              off: \"none\"\n              low: \"low\"\n              medium: \"medium\"\n              high: \"high\"\n              xhigh: \"xhigh\"\n              max: \"max\"",
            yaml_quote(id),
            yaml_quote(id),
            max_tokens
        ));
    }

    let pi_ai_api = match provider.protocol_kind() {
        ProviderProtocol::OpenAiChat => "openai-completions",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::Anthropic => "anthropic-messages",
    };

    format!(
        "      agent-hub:\n        displayName: {}\n        apiKeyEnv: {}\n        api: {}\n        baseURL: {}\n        streamIdleTimeoutMs: {}\n        headers:\n          Authorization: \"Bearer agent-hub-managed\"\n        models:\n{}\n",
        yaml_quote(&display_name),
        yaml_quote(DSH_KEY_REF),
        pi_ai_api,
        yaml_quote(&url),
        DSH_IDLE_TIMEOUT_MS,
        model_entries.join("\n")
    )
}

fn build_pi_ai_block(provider: &ProviderProfile, port: u16) -> String {
    format!(
        "- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n  config:\n    providers:\n{}",
        build_agent_hub_provider_entry(provider, port)
    )
}

fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

/// Removes the `agent-hub:` route inside an existing `- id: llm-pi-ai` block
/// while preserving any other custom providers the user configured there
/// (matching Magpie's `dsh.go` route-level merge). Returns `(updated_text,
/// has_other_providers, had_providers_section)`.
fn strip_agent_hub_provider(block_text: &str) -> (String, bool, bool) {
    let lines: Vec<&str> = block_text.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut providers_indent: Option<usize> = None;
    let mut skipping_indent: Option<usize> = None;
    let mut has_other_providers = false;
    let mut had_providers_section = false;

    for line in lines {
        let trimmed = line.trim();
        let ind = indent_of(line);

        if let Some(skip_ind) = skipping_indent {
            if trimmed.is_empty() || trimmed.starts_with('#') || ind > skip_ind {
                continue;
            }
            skipping_indent = None;
        }

        if let Some(p_ind) = providers_indent {
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                if ind <= p_ind {
                    providers_indent = None;
                } else if ind == p_ind + 2 {
                    let key = trimmed.split(':').next().unwrap_or("").trim().trim_matches('"').trim_matches('\'');
                    if key == "agent-hub" {
                        skipping_indent = Some(ind);
                        continue;
                    } else if !key.is_empty() {
                        has_other_providers = true;
                    }
                }
            }
        }

        if trimmed == "providers:" {
            providers_indent = Some(ind);
            had_providers_section = true;
        }
        out.push(line);
    }

    let mut rendered = out.join("\n");
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    (rendered, has_other_providers, had_providers_section)
}

/// Merges WireLoom's `agent-hub:` route into an existing `- id: llm-pi-ai`
/// block without clobbering sibling user-configured providers.
fn merge_pi_ai_block(existing_block: &str, provider: &ProviderProfile, port: u16) -> String {
    let (cleaned, _, had_providers) = strip_agent_hub_provider(existing_block);
    if !had_providers {
        return build_pi_ai_block(provider, port);
    }
    let entry = build_agent_hub_provider_entry(provider, port);
    let mut out = String::new();
    let mut inserted = false;
    for line in cleaned.lines() {
        out.push_str(line);
        out.push('\n');
        if !inserted && line.trim() == "providers:" {
            out.push_str(&entry);
            inserted = true;
        }
    }
    if !inserted {
        return build_pi_ai_block(provider, port);
    }
    out
}

fn build_default_model_block(provider: &ProviderProfile) -> String {
    let (bare, _) = strip_one_m(&provider.model);
    let model_id = if bare.trim().is_empty() {
        provider
            .models
            .first()
            .map(|m| strip_one_m(m).0.trim())
            .unwrap_or("default")
    } else {
        bare.trim()
    };
    format!(
        "- id: agent-default-model\n  name: \"@deepseek-ai/dsh-agent-default-model\"\n  config:\n    provider: agent-hub\n    model: {}\n",
        yaml_quote(model_id)
    )
}

#[derive(Debug, Clone)]
struct TopBlock {
    id: Option<String>,
    text: String,
}

/// Splits `cordis.patch.yml` into a leading preamble (comments/blank lines) and
/// top-level `- ...` sequence items.
fn split_top_blocks(raw: &str) -> (String, Vec<TopBlock>) {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.trim() == "[]" {
        return (String::new(), Vec::new());
    }
    let mut preamble = String::new();
    let mut blocks: Vec<TopBlock> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut current_id: Option<String> = None;
    let mut started_items = false;

    for line in normalized.lines() {
        if line.starts_with("- ") || line == "-" {
            if started_items && !current_lines.is_empty() {
                blocks.push(TopBlock {
                    id: current_id.take(),
                    text: format!("{}\n", current_lines.join("\n")),
                });
                current_lines.clear();
            }
            started_items = true;
            current_id = line
                .strip_prefix("- id:")
                .map(|rest| rest.trim().trim_matches('"').trim_matches('\'').to_string());
            current_lines.push(line);
        } else if started_items {
            if current_id.is_none() {
                let trimmed = line.trim_start();
                if line.starts_with("  ") && !line.starts_with("    ") {
                    if let Some(rest) = trimmed.strip_prefix("id:") {
                        current_id = Some(
                            rest.trim().trim_matches('"').trim_matches('\'').to_string(),
                        );
                    }
                }
            }
            current_lines.push(line);
        } else if line.trim() != "[]" {
            preamble.push_str(line);
            preamble.push('\n');
        }
    }

    if started_items && !current_lines.is_empty() {
        blocks.push(TopBlock {
            id: current_id.take(),
            text: format!("{}\n", current_lines.join("\n")),
        });
    }

    (preamble, blocks)
}

fn inspect_patch(raw: &str, expected_url: Option<&str>) -> (bool, Option<String>, Option<String>) {
    let (_, blocks) = split_top_blocks(raw);
    let mut url: Option<String> = None;
    let mut has_pi_ai = false;
    for b in &blocks {
        if b.id.as_deref() == Some("llm-pi-ai") && b.text.contains("agent-hub:") {
            has_pi_ai = true;
            for line in b.text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("baseURL:") {
                    url = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
                }
            }
        }
    }
    let mut default_is_ours = false;
    let mut model: Option<String> = None;
    for b in &blocks {
        if b.id.as_deref() == Some("agent-default-model") {
            let mut prov = None;
            let mut mdl = None;
            for line in b.text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("provider:") {
                    prov = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
                } else if let Some(rest) = t.strip_prefix("model:") {
                    mdl = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
                }
            }
            if prov.as_deref() == Some("agent-hub") {
                default_is_ours = true;
                model = mdl;
            }
        }
    }
    let url_matches = match (expected_url, url.as_deref()) {
        (Some(exp), Some(actual)) => actual.trim_end_matches('/') == exp.trim_end_matches('/'),
        (None, Some(_)) => true,
        _ => false,
    };
    let configured = has_pi_ai && default_is_ours && url_matches;
    (configured, url, model)
}

fn sync_in(
    patch_path: &Path,
    default_backup_path: &Path,
    provider: &ProviderProfile,
    port: u16,
) -> anyhow::Result<()> {
    let _ = backup_before_edit(patch_path);

    let raw = if patch_path.exists() {
        std::fs::read_to_string(patch_path)?
    } else {
        format!("{DSH_PROFILE_TEMPLATE_HEADER}[]\n")
    };
    let (preamble, mut blocks) = split_top_blocks(&raw);

    // Save the user's previous `agent-default-model` block if it wasn't ours.
    if let Some(existing_default) = blocks
        .iter()
        .find(|b| b.id.as_deref() == Some("agent-default-model"))
    {
        if !existing_default.text.contains("provider: agent-hub")
            && !existing_default.text.contains("provider: \"agent-hub\"")
        {
            if let Some(parent) = default_backup_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(default_backup_path, &existing_default.text);
        }
    }

    if let Some(slot) = blocks
        .iter_mut()
        .find(|b| b.id.as_deref() == Some("llm-pi-ai"))
    {
        slot.text = merge_pi_ai_block(&slot.text, provider, port);
    } else {
        blocks.push(TopBlock {
            id: Some("llm-pi-ai".to_string()),
            text: build_pi_ai_block(provider, port),
        });
    }

    let default_block = TopBlock {
        id: Some("agent-default-model".to_string()),
        text: build_default_model_block(provider),
    };
    if let Some(slot) = blocks
        .iter_mut()
        .find(|b| b.id.as_deref() == Some("agent-default-model"))
    {
        *slot = default_block;
    } else {
        blocks.push(default_block);
    }

    write_blocks_atomic(patch_path, &preamble, &blocks)
}

fn restore_in(patch_path: &Path, default_backup_path: &Path) -> anyhow::Result<()> {
    if !patch_path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(patch_path)?;
    let (preamble, mut blocks) = split_top_blocks(&raw);

    let mut i = 0;
    while i < blocks.len() {
        if blocks[i].id.as_deref() == Some("llm-pi-ai") && blocks[i].text.contains("agent-hub:") {
            let (cleaned, has_others, _) = strip_agent_hub_provider(&blocks[i].text);
            if has_others {
                blocks[i].text = cleaned;
                i += 1;
            } else {
                blocks.remove(i);
            }
        } else {
            i += 1;
        }
    }

    if let Some(idx) = blocks
        .iter()
        .position(|b| b.id.as_deref() == Some("agent-default-model"))
    {
        let is_ours = blocks[idx].text.contains("provider: agent-hub")
            || blocks[idx].text.contains("provider: \"agent-hub\"");
        if is_ours {
            if let Ok(prev) = std::fs::read_to_string(default_backup_path) {
                if !prev.trim().is_empty() {
                    blocks[idx] = TopBlock {
                        id: Some("agent-default-model".to_string()),
                        text: if prev.ends_with('\n') {
                            prev
                        } else {
                            format!("{prev}\n")
                        },
                    };
                } else {
                    blocks.remove(idx);
                }
            } else {
                blocks.remove(idx);
            }
            let _ = std::fs::remove_file(default_backup_path);
        }
    }

    write_blocks_atomic(patch_path, &preamble, &blocks)
}

fn write_blocks_atomic(
    patch_path: &Path,
    preamble: &str,
    blocks: &[TopBlock],
) -> anyhow::Result<()> {
    if let Some(parent) = patch_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = String::new();
    out.push_str(preamble);
    if blocks.is_empty() {
        out.push_str("[]\n");
    } else {
        for b in blocks {
            out.push_str(&b.text);
        }
    }
    let tmp = patch_path.with_extension("yml.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, patch_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_provider() -> ProviderProfile {
        ProviderProfile {
            id: "p1".into(),
            name: "GLM 主力".into(),
            base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
            api_key: "secret".into(),
            model: "glm-5.3[1m]".into(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            models: vec!["glm-5.3[1m]".into(), "deepseek-v4-pro".into()],
            model_meta: Default::default(),
            auto_sync_models: true,
            category: String::new(),
            website_url: String::new(),
            notes: String::new(),
            protocol: String::new(),
            proxy_url: String::new(),
        }
    }

    #[test]
    fn sync_and_restore_preserve_existing_patch_entries() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-dsh-config-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let patch = dir.join("cordis.patch.yml");
        let backup = dir.join("default-backup.yml");

        let original = "# Header comment\n- id: llm-deepseek\n  name: \"@deepseek-ai/dsh-llm-deepseek-api-key\"\n  config:\n    apiKeyEnv: DEEPSEEK_API_KEY\n- id: agent-default-model\n  name: \"@deepseek-ai/dsh-agent-default-model\"\n  config:\n    provider: deepseek-official\n    model: deepseek-v4-pro\n- id: ui-chat\n  name: \"@deepseek-ai/dsh-client-ui-chat\"\n  config:\n    transcriptView: standard\n";
        std::fs::write(&patch, original).unwrap();

        let provider = sample_provider();
        sync_in(&patch, &backup, &provider, 18999).unwrap();

        let synced = std::fs::read_to_string(&patch).unwrap();
        let (configured, url, model) =
            inspect_patch(&synced, Some("http://127.0.0.1:18999/dsh/v1"));
        assert!(configured);
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:18999/dsh/v1"));
        assert_eq!(model.as_deref(), Some("glm-5.3"));
        assert!(synced.contains("- id: llm-deepseek"));
        assert!(synced.contains("- id: ui-chat"));

        restore_in(&patch, &backup).unwrap();
        let restored = std::fs::read_to_string(&patch).unwrap();
        assert_eq!(restored, original);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_and_restore_handle_fresh_profile_template_with_empty_array() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-dsh-template-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let patch = dir.join("cordis.patch.yml");
        let backup = dir.join("default-backup.yml");

        let template = format!("{DSH_PROFILE_TEMPLATE_HEADER}[]\n");
        std::fs::write(&patch, &template).unwrap();

        let provider = sample_provider();
        sync_in(&patch, &backup, &provider, 18999).unwrap();

        let synced = std::fs::read_to_string(&patch).unwrap();
        assert!(!synced.contains("\n[]\n"));
        assert!(synced.contains("- id: llm-pi-ai"));

        restore_in(&patch, &backup).unwrap();
        let restored = std::fs::read_to_string(&patch).unwrap();
        assert_eq!(restored, template);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_pi_ai_block_matches_provider_protocol() {
        let mut p = sample_provider();
        assert!(build_pi_ai_block(&p, 18999).contains("api: openai-completions"));
        p.protocol = "openai_responses".into();
        assert!(build_pi_ai_block(&p, 18999).contains("api: openai-responses"));
        p.protocol = "anthropic".into();
        assert!(build_pi_ai_block(&p, 18999).contains("api: anthropic-messages"));
    }

    #[test]
    fn sync_and_restore_preserve_sibling_custom_providers_in_llm_pi_ai() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-dsh-sibling-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let patch = dir.join("cordis.patch.yml");
        let backup = dir.join("default-backup.yml");

        let original = "- id: llm-pi-ai\n  name: \"@deepseek-ai/dsh-llm-pi-ai\"\n  config:\n    providers:\n      my-custom:\n        displayName: \"My Custom\"\n        api: openai-completions\n        baseURL: \"https://custom.example/v1\"\n        models:\n          - id: \"custom-1\"\n";
        std::fs::write(&patch, original).unwrap();

        let provider = sample_provider();
        sync_in(&patch, &backup, &provider, 18999).unwrap();
        let synced = std::fs::read_to_string(&patch).unwrap();
        assert!(synced.contains("agent-hub:"));
        assert!(synced.contains("my-custom:"));
        assert!(synced.contains("https://custom.example/v1"));

        restore_in(&patch, &backup).unwrap();
        let restored = std::fs::read_to_string(&patch).unwrap();
        assert!(!restored.contains("agent-hub:"));
        assert!(restored.contains("my-custom:"));
        assert!(restored.contains("https://custom.example/v1"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
