use super::{backup_before_edit, ProviderConfig};
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const AGY_PROXY_PREFIX: &str = "/agy";

fn antigravity_admin_settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .map(|d| d.join("Antigravity").join("admin_settings.json"))
    }
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from(
            "/Library/Application Support/Antigravity/admin_settings.json",
        ))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Some(PathBuf::from("/etc/antigravity/admin_settings.json"))
    }
}

/// Checks whether an enterprise `admin_settings.json` or `AGY_LLM_GATEWAY_URL`
/// environment variable overrides the user's `~/.gemini/config/config.json`
/// gateway (matching Magpie's `antigravity.go`).
pub fn detect_antigravity_override(expected_gateway_url: &str) -> Option<String> {
    let expected = expected_gateway_url.trim_end_matches('/');
    if let Ok(env_url) = std::env::var("AGY_LLM_GATEWAY_URL") {
        let trimmed = env_url.trim().trim_end_matches('/');
        if !trimmed.is_empty() && trimmed != expected {
            return Some(format!(
                "环境变量 AGY_LLM_GATEWAY_URL ({trimmed}) 覆盖了 WireLoom 网关"
            ));
        }
    }
    if let Some(admin_path) = antigravity_admin_settings_path() {
        if let Ok(raw) = std::fs::read_to_string(&admin_path) {
            if let Ok(root) = serde_json::from_str::<Value>(&raw) {
                if let Some(admin_url) = root
                    .pointer("/gateway/url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if admin_url.trim_end_matches('/') != expected {
                        return Some(format!(
                            "系统级 admin_settings.json 网关 ({admin_url}) 覆盖了本地配置"
                        ));
                    }
                }
            }
        }
    }
    None
}

/// Resolves legacy `~/.antigravity/settings.json` (read by Antigravity <= 2.29)
/// from `~/.gemini/config/config.json`.
fn legacy_settings_path(config_file: &Path) -> Option<PathBuf> {
    let gemini_dir = config_file.parent()?.parent()?;
    if gemini_dir.file_name().and_then(|n| n.to_str()) != Some(".gemini") {
        return None;
    }
    let home = gemini_dir.parent()?;
    let legacy_dir = home.join(".antigravity");
    let legacy_file = legacy_dir.join("settings.json");
    if legacy_dir.is_dir() || legacy_file.is_file() {
        Some(legacy_file)
    } else {
        None
    }
}

pub fn read_antigravity_gateway_status(config_file: &Path) -> (bool, Option<String>) {
    let Ok(raw) = std::fs::read_to_string(config_file) else {
        return (false, None);
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return (false, None);
    };
    let enabled = root
        .pointer("/gateway/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let url = root
        .pointer("/gateway/url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (enabled, url)
}

fn collect_catalog_models(provider: &ProviderConfig) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut push_raw = |raw: &str| {
        let (bare, is_1m) = strip_one_m(raw.trim());
        let bare = bare.trim();
        if bare.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|(id, _)| id == bare) {
            existing.1 |= is_1m;
        } else {
            out.push((bare.to_string(), is_1m));
        }
    };
    if !provider.model.trim().is_empty() {
        push_raw(&provider.model);
    }
    for m in &provider.models {
        push_raw(m);
    }
    out
}

/// Releases any legacy `modelProvider` field in `~/.gemini/antigravity-cli/settings.json`
/// so Enterprise Gateway (`~/.gemini/config/config.json`) takes effect cleanly.
fn release_legacy_cli_model_provider(config_file: &Path) {
    let Some(gemini_dir) = config_file.parent().and_then(|p| p.parent()) else {
        return;
    };
    let settings_path = gemini_dir.join("antigravity-cli").join("settings.json");
    if !settings_path.is_file() {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&settings_path) else {
        return;
    };
    let Ok(mut root) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    if let Some(obj) = root.as_object_mut() {
        if obj.remove("modelProvider").is_some() {
            if let Ok(pretty) = serde_json::to_string_pretty(&root) {
                let _ = std::fs::write(&settings_path, pretty);
            }
        }
    }
}

fn inject_antigravity_file(config_file: &Path, provider: &ProviderConfig) -> anyhow::Result<()> {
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

    let gateway_url = format!(
        "{}{}",
        provider.base_url.trim_end_matches('/'),
        AGY_PROXY_PREFIX
    );
    let list_source = format!("{gateway_url}/v1/models?format=antigravity");

    let catalog = collect_catalog_models(provider);
    let (bare_main, main_1m) = strip_one_m(provider.model.trim());
    let default_model = if !bare_main.trim().is_empty() {
        bare_main.trim().to_string()
    } else {
        catalog
            .first()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "default".to_string())
    };

    let mut model_entries: Vec<Value> = catalog
        .into_iter()
        .map(|(id, is_1m)| {
            // Antigravity requires `maxTokens` >= 2 * `maxOutputTokens` for
            // non-Gemini/GPT/Claude model families; 262_144 / 64_000 satisfies
            // this rule for all models.
            let max_tokens: u64 = if is_1m { 1_000_000 } else { 262_144 };
            json!({
                "modelId": id,
                "displayName": id,
                "maxTokens": max_tokens,
                "maxOutputTokens": 64_000u64,
                "supportsThinking": true,
            })
        })
        .collect();

    if model_entries.is_empty() {
        let max_tokens: u64 = if main_1m { 1_000_000 } else { 262_144 };
        model_entries.push(json!({
            "modelId": default_model,
            "displayName": default_model,
            "maxTokens": max_tokens,
            "maxOutputTokens": 64_000u64,
            "supportsThinking": true,
        }));
    }

    let root_obj = root.as_object_mut().unwrap();
    root_obj.insert(
        "gateway".into(),
        json!({
            "enabled": true,
            "url": gateway_url,
            "apiKey": "agent-hub-managed",
            "wireProtocol": "openai",
        }),
    );
    root_obj.insert(
        "models".into(),
        json!({
            "defaultModelId": default_model,
            "listSource": list_source,
            "list": model_entries,
        }),
    );

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pretty = serde_json::to_string_pretty(&root)?;
    std::fs::write(config_file, pretty)?;
    Ok(())
}

/// Writes WireLoom's local proxy gateway and model catalog into
/// `~/.gemini/config/config.json` (shared by both `agy` CLI and Antigravity
/// Desktop >= 2.30), and mirrors into legacy `~/.antigravity/settings.json`
/// when present, preserving unrelated top-level keys (`plugins`, `sidecars`,
/// `userSettings`, etc.).
pub fn inject_antigravity_config(
    config_file: &Path,
    provider: &ProviderConfig,
) -> anyhow::Result<()> {
    inject_antigravity_file(config_file, provider)?;
    if let Some(legacy) = legacy_settings_path(config_file) {
        let _ = inject_antigravity_file(&legacy, provider);
    }
    release_legacy_cli_model_provider(config_file);
    Ok(())
}

/// Returns `true` when `root`'s `gateway` block belongs to WireLoom rather
/// than an external tool (such as CodeMaker Hub or a corporate gateway), so
/// restoring never deletes another tool's gateway configuration.
fn is_wireloom_antigravity_config(root: &Value) -> bool {
    let api_key = root
        .pointer("/gateway/apiKey")
        .and_then(Value::as_str)
        .map(str::trim);
    if matches!(api_key, Some("agent-hub-managed" | "wireloom-managed")) {
        return true;
    }
    let url = root
        .pointer("/gateway/url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    (url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:"))
        && url.contains("/agy")
}

fn remove_antigravity_file(config_file: &Path) -> anyhow::Result<()> {
    if !config_file.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(config_file)?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: Value = serde_json::from_str(&raw)?;
    if !is_wireloom_antigravity_config(&root) {
        return Ok(());
    }
    if let Some(root_obj) = root.as_object_mut() {
        root_obj.remove("gateway");
        root_obj.remove("models");
    }
    std::fs::write(config_file, serde_json::to_string_pretty(&root)?)?;
    Ok(())
}

/// Removes `gateway` and `models` from `~/.gemini/config/config.json` (and
/// legacy `~/.antigravity/settings.json` if present) so Antigravity CLI (`agy`)
/// and Antigravity Desktop return to native Google account login, preserving
/// all other settings (`plugins`, `userSettings`, …).
pub fn remove_antigravity_config(config_file: &Path) -> anyhow::Result<()> {
    remove_antigravity_file(config_file)?;
    if let Some(legacy) = legacy_settings_path(config_file) {
        let _ = remove_antigravity_file(&legacy);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_provider() -> ProviderConfig {
        ProviderConfig {
            base_url: "http://127.0.0.1:18999".to_string(),
            model: "glm-5.3[1m]".to_string(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            models: vec!["glm-5.3[1m]".to_string(), "deepseek-v4-pro".to_string()],
            provider_name: Some("GLM".to_string()),
            codex_keep_chatgpt_auth: false,
        }
    }

    #[test]
    fn remove_leaves_external_antigravity_gateway_untouched() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-agy-ext-{}",
            uuid::Uuid::new_v4()
        ));
        let cfg = dir.join(".gemini").join("config").join("config.json");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let external = json!({
            "gateway": {
                "enabled": true,
                "url": "http://127.0.0.1:15721/antigravity",
                "apiKey": "codemaker-managed"
            },
            "models": { "defaultModelId": "gemini-4-argon" }
        });
        fs::write(&cfg, serde_json::to_string_pretty(&external).unwrap()).unwrap();

        remove_antigravity_config(&cfg).unwrap();

        let after: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(after, external);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn injects_and_removes_antigravity_gateway_preserving_other_keys() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-agy-cfg-{}",
            uuid::Uuid::new_v4()
        ));
        let cfg = dir.join(".gemini").join("config").join("config.json");
        let legacy = dir.join(".antigravity").join("settings.json");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(
            &cfg,
            r#"{"plugins":{"foo":true},"userSettings":{"theme":"dark"}}"#,
        )
        .unwrap();
        fs::write(&legacy, r#"{"theme":"light"}"#).unwrap();

        inject_antigravity_config(&cfg, &sample_provider()).unwrap();

        let (enabled, url) = read_antigravity_gateway_status(&cfg);
        assert!(enabled);
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:18999/agy"));

        let root: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(root["plugins"]["foo"], true);
        assert_eq!(root["userSettings"]["theme"], "dark");
        assert_eq!(root["gateway"]["wireProtocol"], "openai");
        assert_eq!(root["models"]["defaultModelId"], "glm-5.3");
        assert_eq!(
            root["models"]["listSource"],
            "http://127.0.0.1:18999/agy/v1/models?format=antigravity"
        );
        let list = root["models"]["list"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["modelId"], "glm-5.3");
        assert_eq!(list[0]["maxTokens"], 1_000_000);
        assert_eq!(list[1]["modelId"], "deepseek-v4-pro");
        assert_eq!(list[1]["maxTokens"], 262_144);

        // Legacy `~/.antigravity/settings.json` also mirrored while preserving keys
        let legacy_root: Value =
            serde_json::from_str(&fs::read_to_string(&legacy).unwrap()).unwrap();
        assert_eq!(legacy_root["theme"], "light");
        assert_eq!(legacy_root["gateway"]["enabled"], true);
        assert_eq!(
            legacy_root["models"]["listSource"],
            "http://127.0.0.1:18999/agy/v1/models?format=antigravity"
        );

        remove_antigravity_config(&cfg).unwrap();
        let (enabled, url) = read_antigravity_gateway_status(&cfg);
        assert!(!enabled);
        assert!(url.is_none());

        let root: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(root["plugins"]["foo"], true);
        assert_eq!(root["userSettings"]["theme"], "dark");
        assert!(root.get("gateway").is_none());
        assert!(root.get("models").is_none());

        let legacy_root: Value =
            serde_json::from_str(&fs::read_to_string(&legacy).unwrap()).unwrap();
        assert_eq!(legacy_root["theme"], "light");
        assert!(legacy_root.get("gateway").is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
