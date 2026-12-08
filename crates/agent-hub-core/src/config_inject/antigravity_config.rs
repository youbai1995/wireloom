use super::{backup_before_edit, ProviderConfig};
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use serde_json::{json, Value};
use std::path::Path;

pub const AGY_PROXY_PREFIX: &str = "/agy";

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

/// Writes WireLoom's local proxy gateway and model catalog into
/// `~/.gemini/config/config.json` (shared by both `agy` CLI and Antigravity
/// Desktop), preserving unrelated top-level keys (`plugins`, `sidecars`,
/// `userSettings`, etc.).
pub fn inject_antigravity_config(
    config_file: &Path,
    provider: &ProviderConfig,
) -> anyhow::Result<()> {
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
            "list": model_entries,
        }),
    );

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pretty = serde_json::to_string_pretty(&root)?;
    std::fs::write(config_file, pretty)?;
    release_legacy_cli_model_provider(config_file);
    Ok(())
}

/// Removes `gateway` and `models` from `~/.gemini/config/config.json` so
/// Antigravity CLI (`agy`) and Antigravity Desktop return to native Google
/// account login, preserving all other settings (`plugins`, `userSettings`, …).
pub fn remove_antigravity_config(config_file: &Path) -> anyhow::Result<()> {
    if !config_file.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(config_file)?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: Value = serde_json::from_str(&raw)?;
    if let Some(root_obj) = root.as_object_mut() {
        root_obj.remove("gateway");
        root_obj.remove("models");
    }
    std::fs::write(config_file, serde_json::to_string_pretty(&root)?)?;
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
        }
    }

    #[test]
    fn injects_and_removes_antigravity_gateway_preserving_other_keys() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-agy-cfg-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        fs::write(
            &cfg,
            r#"{"plugins":{"foo":true},"userSettings":{"theme":"dark"}}"#,
        )
        .unwrap();

        inject_antigravity_config(&cfg, &sample_provider()).unwrap();

        let (enabled, url) = read_antigravity_gateway_status(&cfg);
        assert!(enabled);
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:18999/agy"));

        let root: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(root["plugins"]["foo"], true);
        assert_eq!(root["userSettings"]["theme"], "dark");
        assert_eq!(root["gateway"]["wireProtocol"], "openai");
        assert_eq!(root["models"]["defaultModelId"], "glm-5.3");
        let list = root["models"]["list"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["modelId"], "glm-5.3");
        assert_eq!(list[0]["maxTokens"], 1_000_000);
        assert_eq!(list[1]["modelId"], "deepseek-v4-pro");
        assert_eq!(list[1]["maxTokens"], 262_144);

        remove_antigravity_config(&cfg).unwrap();
        let (enabled, url) = read_antigravity_gateway_status(&cfg);
        assert!(!enabled);
        assert!(url.is_none());

        let root: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(root["plugins"]["foo"], true);
        assert_eq!(root["userSettings"]["theme"], "dark");
        assert!(root.get("gateway").is_none());
        assert!(root.get("models").is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
