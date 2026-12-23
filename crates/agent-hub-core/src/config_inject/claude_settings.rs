use super::{backup_before_edit, ProviderConfig};
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use serde_json::{json, Value};
use std::path::Path;

fn is_our_model_picker(picker: &Value) -> bool {
    let Some(options) = picker.get("options").and_then(Value::as_array) else {
        return false;
    };
    !options.is_empty()
        && options.iter().all(|row| {
            row.get("description").and_then(Value::as_str).is_some_and(|d| {
                d.contains("via WireLoom")
                    || d.contains("via Agent Hub")
                    || d.contains("via magpie")
            })
        })
}

fn collect_catalog_models(provider: &ProviderConfig) -> Vec<String> {
    let mut all_models: Vec<String> = Vec::new();
    if !provider.model.trim().is_empty() {
        all_models.push(provider.model.trim().to_string());
    }
    for m in &provider.models {
        let trimmed = m.trim();
        if !trimmed.is_empty()
            && !all_models
                .iter()
                .any(|existing| strip_one_m(existing).0 == strip_one_m(trimmed).0)
        {
            all_models.push(trimmed.to_string());
        }
    }
    all_models
}

fn build_model_picker(provider: &ProviderConfig) -> Option<Value> {
    let all_models = collect_catalog_models(provider);
    if all_models.is_empty() {
        return None;
    }

    let note = match provider
        .provider_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{name} · via WireLoom"),
        None => "via WireLoom".to_string(),
    };

    let options: Vec<Value> = all_models
        .into_iter()
        .filter_map(|raw| {
            let (bare, is_1m) = strip_one_m(&raw);
            let bare = bare.trim();
            if bare.is_empty() {
                return None;
            }
            let model_str = if is_1m {
                format!("{bare}[1m]")
            } else {
                bare.to_string()
            };
            Some(json!({
                "model": model_str,
                "label": bare,
                "description": note,
            }))
        })
        .collect();

    if options.is_empty() {
        return None;
    }

    Some(json!({
        "options": options,
        "replaceBuiltInOptions": true,
    }))
}

fn build_model_capabilities(provider: &ProviderConfig) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for raw in collect_catalog_models(provider) {
        let (bare, _) = strip_one_m(&raw);
        let bare = bare.trim();
        if bare.is_empty() {
            continue;
        }
        let entry = format!("{bare}=effort,xhigh_effort,max_effort");
        if !parts.contains(&entry) {
            parts.push(entry);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// Cloud provider switches in Claude Code that completely bypass
/// `ANTHROPIC_BASE_URL` when truthy (matching Magpie's `claudeClouds`).
const CLAUDE_CLOUD_SWITCHES: &[(&str, &str)] = &[
    ("CLAUDE_CODE_USE_BEDROCK", "Amazon Bedrock"),
    ("CLAUDE_CODE_USE_VERTEX", "Google Vertex AI"),
    ("CLAUDE_CODE_USE_FOUNDRY", "Microsoft Foundry"),
    ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "Claude Platform on AWS"),
    (
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
        "Claude Platform on Google Cloud",
    ),
    ("CLAUDE_CODE_USE_MANTLE", "Amazon Bedrock (Mantle)"),
];

/// Tier description/capability metadata env vars that can go stale and show a
/// wrong model name in Claude Code's `/model` picker when tiers change.
const CLAUDE_TIER_ABOUT_KEYS: &[&str] = &[
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES",
];

fn claude_switch_on(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Checks whether a cloud provider switch (`CLAUDE_CODE_USE_BEDROCK`, etc.) is
/// enabled in `settings.json` or the current environment, which causes Claude
/// Code to bypass `ANTHROPIC_BASE_URL` and ignore WireLoom's local gateway.
pub fn detect_claude_cloud_conflict(config_file: &Path) -> Option<String> {
    let settings_env = std::fs::read_to_string(config_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|root| root.get("env").cloned());

    for &(var, cloud_name) in CLAUDE_CLOUD_SWITCHES {
        if let Some(val) = settings_env
            .as_ref()
            .and_then(|e| e.get(var))
            .and_then(Value::as_str)
        {
            if claude_switch_on(val) {
                return Some(format!(
                    "settings.json 中启用了 {var}（{cloud_name}），会绕过 WireLoom 代理"
                ));
            }
            continue;
        }
        if let Ok(val) = std::env::var(var) {
            if claude_switch_on(&val) {
                return Some(format!(
                    "环境变量中启用了 {var}（{cloud_name}），会绕过 WireLoom 代理"
                ));
            }
        }
    }
    None
}

/// Merges agent-hub's managed keys into `~/.claude/settings.json` without
/// touching anything else the user (or Claude Code itself) has put there,
/// following Magpie's `internal/agent/claude.go`:
/// - Points `env.ANTHROPIC_BASE_URL` at the local proxy
/// - Sets top-level `model` (and removes `env.ANTHROPIC_MODEL`, which outranks
///   `model` and makes `/model` picks reset on restart) + tier defaults
///   (`HAIKU`, `SONNET`, `OPUS`, `ANTHROPIC_SMALL_FAST_MODEL`)
/// - Populates `modelPicker` with the provider's catalog so `/model` inside
///   Claude Code CLI lists every ticked model
/// - Sets `CLAUDE_CODE_AUTO_MODE_SERVER = "0"` and `ENABLE_TOOL_SEARCH = "true"`
pub fn read_claude_base_url(config_file: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(config_file).ok()?;
    let root: Value = serde_json::from_str(&raw).ok()?;
    root.pointer("/env/ANTHROPIC_BASE_URL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn inject_claude_settings(config_file: &Path, provider: &ProviderConfig) -> anyhow::Result<()> {
    backup_before_edit(config_file)?;

    let mut root: Value = if config_file.exists() {
        let raw = std::fs::read_to_string(config_file)?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)?
        }
    } else {
        json!({})
    };

    if !root.is_object() {
        anyhow::bail!(
            "{} is not a JSON object; refusing to merge",
            config_file.display()
        );
    }

    let root_obj = root.as_object_mut().unwrap();
    root_obj.insert("model".into(), json!(provider.model));

    if let Some(picker) = build_model_picker(provider) {
        let can_write_picker = root_obj
            .get("modelPicker")
            .map(is_our_model_picker)
            .unwrap_or(true);
        if can_write_picker {
            root_obj.insert("modelPicker".into(), picker);
        }
    }

    let env = root_obj.entry("env").or_insert_with(|| json!({}));
    if !env.is_object() {
        *env = json!({});
    }
    let env = env.as_object_mut().unwrap();

    env.insert("ANTHROPIC_BASE_URL".into(), json!(provider.base_url));
    env.insert("ANTHROPIC_AUTH_TOKEN".into(), json!("agent-hub-managed"));
    // Remove `env.ANTHROPIC_MODEL` (matching latest Magpie `claude.go:31-33`):
    // `ANTHROPIC_MODEL` overrides top-level `settings.json` `model`, causing
    // models switched via `/model` inside Claude Code CLI to revert on restart.
    env.remove("ANTHROPIC_MODEL");
    for key in CLAUDE_TIER_ABOUT_KEYS {
        env.remove(*key);
    }
    for (key, tier) in [
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", &provider.haiku_model),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL", &provider.sonnet_model),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", &provider.opus_model),
    ] {
        if let Some(m) = tier {
            env.insert(key.into(), json!(m));
        } else {
            env.remove(key);
        }
    }
    if let Some(haiku) = &provider.haiku_model {
        env.insert("ANTHROPIC_SMALL_FAST_MODEL".into(), json!(haiku));
        if strip_one_m(haiku).0 != strip_one_m(&provider.model).0 {
            env.entry("CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP".to_string())
                .or_insert_with(|| json!("1"));
        } else {
            env.remove("CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP");
        }
    } else {
        env.remove("ANTHROPIC_SMALL_FAST_MODEL");
        env.remove("CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP");
    }

    if let Some(caps) = build_model_capabilities(provider) {
        env.insert("CLAUDE_CODE_MODEL_CAPABILITIES".into(), json!(caps));
    }

    // Magpie's `writeReview`, `writeSearch`, and `claudeOutputKey`: disable
    // server-side auto-mode action review (which fails behind a local gateway),
    // enable tool search, and lift output token budget unless the user already
    // configured them.
    env.entry("CLAUDE_CODE_AUTO_MODE_SERVER".to_string())
        .or_insert_with(|| json!("0"));
    env.entry("ENABLE_TOOL_SEARCH".to_string())
        .or_insert_with(|| json!("true"));
    env.entry("CLAUDE_CODE_MAX_OUTPUT_TOKENS".to_string())
        .or_insert_with(|| json!("64000"));

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pretty = serde_json::to_string_pretty(&root)?;
    std::fs::write(config_file, pretty)?;
    Ok(())
}

/// Returns `true` when `root` appears to be configured by WireLoom rather than
/// an external tool (such as CodeMaker Hub, CC Switch, or a user's manual
/// Anthropic relay), so `remove_claude_settings` never wipes another tool's
/// active gateway configuration.
fn is_wireloom_claude_settings(root: &Value) -> bool {
    let token = root
        .pointer("/env/ANTHROPIC_AUTH_TOKEN")
        .and_then(Value::as_str)
        .map(str::trim);
    if matches!(token, Some("agent-hub-managed" | "wireloom-managed")) {
        return true;
    }
    root.get("modelPicker").is_some_and(is_our_model_picker)
}

/// Removes the keys we manage, restoring the file to however it looked
/// before agent-hub touched it (best-effort — clears our keys rather than
/// full byte-for-byte restore; use the timestamped backup for that).
///
/// Leaves the file untouched if its active `ANTHROPIC_AUTH_TOKEN` /
/// `modelPicker` belongs to another tool (e.g. CodeMaker Hub or CC Switch).
pub fn remove_claude_settings(config_file: &Path) -> anyhow::Result<()> {
    if !config_file.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(config_file)?;
    let mut root: Value = serde_json::from_str(&raw)?;
    if !is_wireloom_claude_settings(&root) {
        return Ok(());
    }
    if let Some(root_obj) = root.as_object_mut() {
        root_obj.remove("model");
        if root_obj
            .get("modelPicker")
            .is_some_and(is_our_model_picker)
        {
            root_obj.remove("modelPicker");
        }
        if let Some(env) = root_obj.get_mut("env").and_then(|e| e.as_object_mut()) {
            for key in [
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_FABLE_MODEL",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "CLAUDE_CODE_SUBAGENT_MODEL",
                "CLAUDE_CODE_DISABLE_EXPLORE_INHERIT_CAP",
                "CLAUDE_CODE_MODEL_CAPABILITIES",
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                "CLAUDE_CODE_AUTO_MODE_SERVER",
                "ENABLE_TOOL_SEARCH",
            ] {
                env.remove(key);
            }
            for key in CLAUDE_TIER_ABOUT_KEYS {
                env.remove(*key);
            }
        }
    }
    std::fs::write(config_file, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn provider() -> ProviderConfig {
        ProviderConfig {
            base_url: "http://127.0.0.1:9999".to_string(),
            model: "test-model".to_string(),
            haiku_model: Some("test-haiku".to_string()),
            sonnet_model: None,
            opus_model: None,
            models: vec!["test-model".to_string(), "deepseek-v4-pro[1m]".to_string()],
            provider_name: Some("TestProvider".to_string()),
            codex_keep_chatgpt_auth: false,
        }
    }

    #[test]
    fn injects_into_fresh_file() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-settings-fresh.json");
        let _ = fs::remove_file(&tmp);

        inject_claude_settings(&tmp, &provider()).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:9999");
        assert!(root["env"].get("ANTHROPIC_MODEL").is_none());
        assert_eq!(root["model"], "test-model");
        assert_eq!(root["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "test-haiku");
        assert_eq!(root["env"]["ANTHROPIC_SMALL_FAST_MODEL"], "test-haiku");
        assert_eq!(root["env"]["CLAUDE_CODE_AUTO_MODE_SERVER"], "0");
        assert_eq!(root["env"]["ENABLE_TOOL_SEARCH"], "true");
        let picker_opts = root["modelPicker"]["options"].as_array().unwrap();
        assert_eq!(picker_opts.len(), 2);
        assert_eq!(picker_opts[1]["model"], "deepseek-v4-pro[1m]");
        assert_eq!(picker_opts[1]["label"], "deepseek-v4-pro");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn preserves_unrelated_keys_when_merging_and_strips_stale_anthropic_model() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-settings-merge.json");
        fs::write(
            &tmp,
            r#"{"theme":"dark","env":{"SOME_OTHER_VAR":"keep-me","ANTHROPIC_MODEL":"stale-model","ANTHROPIC_DEFAULT_SONNET_MODEL_NAME":"old-sonnet"}}"#,
        )
        .unwrap();

        inject_claude_settings(&tmp, &provider()).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["theme"], "dark");
        assert_eq!(root["env"]["SOME_OTHER_VAR"], "keep-me");
        assert!(root["env"].get("ANTHROPIC_MODEL").is_none());
        assert!(root["env"]
            .get("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME")
            .is_none());
        assert_eq!(root["model"], "test-model");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn remove_leaves_third_party_or_codemaker_settings_untouched() {
        let path = std::env::temp_dir().join(format!(
            "agent-hub-test-claude-preserve-{}.json",
            uuid::Uuid::new_v4()
        ));
        let original = json!({
            "model": "deepseek-flash[1m]",
            "env": {
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                "ANTHROPIC_AUTH_TOKEN": "codemaker-managed"
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();

        remove_claude_settings(&path).unwrap();

        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, original);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn detects_cloud_provider_switch_conflict_in_settings() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-cloud-conflict.json");
        fs::write(&tmp, r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1"}}"#).unwrap();
        let conflict = detect_claude_cloud_conflict(&tmp);
        assert!(conflict
            .as_deref()
            .is_some_and(|m| m.contains("CLAUDE_CODE_USE_BEDROCK")));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn remove_clears_only_managed_keys() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-settings-remove.json");
        fs::write(
            &tmp,
            r#"{"theme":"dark","env":{"SOME_OTHER_VAR":"keep-me"}}"#,
        )
        .unwrap();

        inject_claude_settings(&tmp, &provider()).unwrap();
        remove_claude_settings(&tmp).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["theme"], "dark");
        assert_eq!(root["env"]["SOME_OTHER_VAR"], "keep-me");
        assert!(root["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(root["env"].get("ANTHROPIC_MODEL").is_none());
        assert!(root.get("model").is_none());
        assert!(root.get("modelPicker").is_none());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn writes_and_clears_every_model_tier() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-settings-tiers.json");
        let _ = fs::remove_file(&tmp);

        let mut config = provider();
        config.sonnet_model = Some("test-sonnet".to_string());
        config.opus_model = Some("test-opus".to_string());
        inject_claude_settings(&tmp, &config).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "test-haiku");
        assert_eq!(root["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"], "test-sonnet");
        assert_eq!(root["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"], "test-opus");

        remove_claude_settings(&tmp).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        for key in [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
        ] {
            assert!(root["env"].get(key).is_none(), "{key} survived restore");
        }
        let _ = fs::remove_file(&tmp);
    }

    /// An unset tier must leave no key behind — not an empty-string model id,
    /// which an upstream would reject — and switching from a provider with a
    /// tier to one without it must clear the old tier key.
    #[test]
    fn unset_tiers_write_no_keys_and_clear_previous_tiers() {
        let tmp = std::env::temp_dir().join("agent-hub-test-claude-settings-notiers.json");
        let _ = fs::remove_file(&tmp);

        inject_claude_settings(&tmp, &provider()).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(root["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "test-haiku");

        let mut config = provider();
        config.haiku_model = None;
        inject_claude_settings(&tmp, &config).unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert!(root["env"].get("ANTHROPIC_DEFAULT_HAIKU_MODEL").is_none());
        assert!(root["env"].get("ANTHROPIC_SMALL_FAST_MODEL").is_none());
        assert!(root["env"].get("ANTHROPIC_MODEL").is_none());
        assert_eq!(root["model"], "test-model");
        let _ = fs::remove_file(&tmp);
    }
}
