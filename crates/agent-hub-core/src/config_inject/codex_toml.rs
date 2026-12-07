use super::{backup_before_edit, ProviderConfig};
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use serde_json::{json, Map, Value};
use std::path::Path;
use toml_edit::{value, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

const PROVIDER_KEY: &str = "agent-hub";
pub const CATALOG_FILE_NAME: &str = "agent-hub-models.json";

/// Official Codex base instructions (`openai/codex` `models-manager/prompt.md`,
/// Apache-2.0). Codex's `model_catalog_json` loader rejects any entry that
/// lacks both `base_instructions` and `model_messages.instructions_template`.
const CODEX_BASE_INSTRUCTIONS: &str = include_str!("codex_prompt.md");

fn is_deepseek_slug(slug: &str) -> bool {
    let lower = slug.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    tail.starts_with("deepseek-")
}

/// Checks whether `~/.codex/auth.json` holds a ChatGPT account sign-in.
/// When signed in, Magpie sets `requires_openai_auth = true` on the provider
/// table so the Codex desktop app (`ChatGPT.exe` / `Codex.app`) keeps its
/// ChatGPT account identity, cloud chats, and projects while still sending
/// `experimental_bearer_token` to the local gateway (`codex.go` lines 603–640).
fn codex_chatgpt_signed_in(codex_dir: &Path) -> Option<bool> {
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        return Some(false);
    }
    let raw = std::fs::read_to_string(&auth_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let has_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || val
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || val
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    Some(has_token)
}

/// Builds the Codex model catalog JSON (`{"models": [...]}`) in the exact
/// schema Codex's `model_catalog_json` and `GET /v1/codex/models` expect
/// (modeled after Magpie's `internal/codexcat/codexcat.go`).
pub fn codex_model_catalog(
    models: &[String],
    main_model: &str,
    provider_name: Option<&str>,
) -> Value {
    let mut all_raw: Vec<String> = Vec::new();
    if !main_model.trim().is_empty() {
        all_raw.push(main_model.trim().to_string());
    }
    for m in models {
        let trimmed = m.trim();
        if !trimmed.is_empty() && !all_raw.iter().any(|existing| existing == trimmed) {
            all_raw.push(trimmed.to_string());
        }
    }

    let via_label = provider_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Agent Hub");

    let mut entries: Vec<Value> = Vec::new();
    let mut seen_slugs = std::collections::HashSet::new();

    for (idx, raw) in all_raw.iter().enumerate() {
        let (slug, is_1m) = strip_one_m(raw);
        let slug = slug.trim();
        if slug.is_empty() || !seen_slugs.insert(slug.to_string()) {
            continue;
        }
        let is_ds = is_deepseek_slug(slug);
        let context_window = if is_1m { 1_000_000 } else { 200_000 };
        let auto_compact = if is_1m { 272_000 } else { 180_000 };

        let mut entry = json!({
            "slug": slug,
            "display_name": slug,
            "description": format!("{slug} via {via_label}"),
            "base_instructions": CODEX_BASE_INSTRUCTIONS,
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                {
                    "effort": "low",
                    "description": "Fast responses with lighter reasoning"
                },
                {
                    "effort": "medium",
                    "description": "Balanced reasoning depth and latency"
                },
                {
                    "effort": "high",
                    "description": "Deeper reasoning for complex coding tasks"
                },
                {
                    "effort": "xhigh",
                    "description": "Extra-high reasoning effort"
                }
            ],
            "shell_type": if is_ds { "shell_command" } else { "unified_exec" },
            "visibility": "list",
            "supported_in_api": true,
            "priority": idx + 1,
            "support_verbosity": is_ds,
            "default_verbosity": if is_ds { Value::String("low".into()) } else { Value::Null },
            "apply_patch_tool_type": "freeform",
            "truncation_policy": {
                "mode": "tokens",
                "limit": 10000
            },
            "experimental_supported_tools": [],
            "input_modalities": ["text", "image"],
            "context_window": context_window,
            "auto_compact_token_limit": auto_compact,
            "service_tiers": [],
            "supports_search_tool": true,
            "supports_parallel_tool_calls": true,
            "supports_reasoning_summaries": true
        });

        if is_ds {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("default_reasoning_summary".into(), json!("none"));
                obj.insert("multi_agent_version".into(), json!("v2"));
                obj.insert("supports_image_detail_original".into(), json!(true));
            }
        }

        entries.push(entry);
    }

    json!({ "models": entries })
}

const OWNED_CATALOG_KEYS: &[&str] = &[
    "slug",
    "display_name",
    "description",
    "base_instructions",
    "model_messages",
    "default_reasoning_level",
    "supported_reasoning_levels",
    "shell_type",
    "visibility",
    "supported_in_api",
    "priority",
    "support_verbosity",
    "default_verbosity",
    "apply_patch_tool_type",
    "truncation_policy",
    "experimental_supported_tools",
    "input_modalities",
    "context_window",
    "auto_compact_token_limit",
    "max_context_window",
    "service_tiers",
    "supports_search_tool",
    "supports_parallel_tool_calls",
    "supports_reasoning_summaries",
    "multi_agent_version",
    "multi_agent_reasoning_effort",
    "auto_review_model_override",
    "availability_nux",
    "upgrade",
];

/// Preserves custom keys the user added by hand to entries in an existing
/// `agent-hub-models.json` (`codexcat.Keep`).
fn merge_kept_catalog_fields(existing_raw: &str, mut fresh: Value) -> Value {
    let Ok(existing) = serde_json::from_str::<Value>(existing_raw) else {
        return fresh;
    };
    let Some(old_models) = existing.get("models").and_then(Value::as_array) else {
        return fresh;
    };
    let mut extras_by_slug: std::collections::HashMap<String, Map<String, Value>> =
        std::collections::HashMap::new();
    for old_entry in old_models {
        let Some(obj) = old_entry.as_object() else {
            continue;
        };
        let Some(slug) = obj.get("slug").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        for (k, v) in obj {
            if !OWNED_CATALOG_KEYS.contains(&k.as_str()) {
                extras_by_slug
                    .entry(slug.to_string())
                    .or_default()
                    .insert(k.clone(), v.clone());
            }
        }
    }
    if extras_by_slug.is_empty() {
        return fresh;
    }
    if let Some(new_models) = fresh.get_mut("models").and_then(Value::as_array_mut) {
        for new_entry in new_models {
            if let Some(obj) = new_entry.as_object_mut() {
                if let Some(slug) = obj
                    .get("slug")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(extras) = extras_by_slug.get(&slug) {
                        for (k, v) in extras {
                            obj.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                }
            }
        }
    }
    fresh
}

fn catalog_ref_for_platform(catalog_path: &Path) -> String {
    if cfg!(windows) {
        // On Windows, a relative filename lets both native Windows Codex and
        // WSL Codex reading the same `config.toml` resolve the catalog inside
        // `~/.codex/` (`codex.go` line 286).
        CATALOG_FILE_NAME.to_string()
    } else {
        catalog_path.to_string_lossy().into_owned()
    }
}

fn is_our_catalog_ref(val: &str, codex_dir: &Path) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == CATALOG_FILE_NAME || trimmed == "magpie-models.json" {
        return true;
    }
    let expected = codex_dir.join(CATALOG_FILE_NAME);
    Path::new(trimmed) == expected
}

/// Merges an `[model_providers.agent-hub]` table into `~/.codex/config.toml`
/// pointing at the local proxy's OpenAI Responses API (`/v1/responses`),
/// writes `~/.codex/agent-hub-models.json` for Codex's model picker, and sets
/// `agent-hub` as the active provider — matching Magpie's `internal/agent/codex.go`.
pub fn read_codex_gateway_status(config_file: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = std::fs::read_to_string(config_file) else {
        return (None, None);
    };
    let Ok(doc) = raw.parse::<DocumentMut>() else {
        return (None, None);
    };
    let provider = doc
        .get("model_provider")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let base_url = provider.as_deref().and_then(|p| {
        doc.get("model_providers")
            .and_then(|t| t.as_table())
            .and_then(|t| t.get(p))
            .and_then(|t| t.as_table())
            .and_then(|t| t.get("base_url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    (provider, base_url)
}

pub fn inject_codex_config(config_file: &Path, provider: &ProviderConfig) -> anyhow::Result<()> {
    backup_before_edit(config_file)?;

    let raw = if config_file.exists() {
        std::fs::read_to_string(config_file)?
    } else {
        String::new()
    };
    let mut doc = raw.parse::<DocumentMut>()?;
    let codex_dir = config_file.parent().unwrap_or_else(|| Path::new("."));

    // Inspect any existing `[model_providers.agent-hub]` table to preserve
    // user-owned fields (`requires_openai_auth = false`, `capabilities`, and
    // extra `http_headers`).
    let existing_provider = doc
        .get("model_providers")
        .and_then(|p| p.as_table_like())
        .and_then(|t| t.get(PROVIDER_KEY))
        .and_then(|item| item.as_table_like());

    let user_forced_no_auth = existing_provider
        .and_then(|t| t.get("requires_openai_auth"))
        .and_then(|v| v.as_bool())
        == Some(false);

    let kept_capabilities = existing_provider
        .and_then(|t| t.get("capabilities"))
        .cloned();

    let mut http_headers = InlineTable::new();
    if let Some(existing_headers) = existing_provider
        .and_then(|t| t.get("http_headers"))
        .and_then(|h| h.as_table_like())
    {
        for (k, v) in existing_headers.iter() {
            if let Some(val) = v.as_value() {
                http_headers.insert(k, val.clone());
            }
        }
    }
    // Codex offers its built-in actor tools (`image_gen`, etc.) only to a
    // provider carrying `x-openai-actor-authorization` (`codex.go` line 659).
    http_headers.insert(
        "x-openai-actor-authorization",
        TomlValue::from(PROVIDER_KEY),
    );

    let bearer_token = crate::desktop_apps::claude_desktop_config::gateway_token()
        .unwrap_or_else(|_| "agent-hub-managed".to_string());

    let providers = doc
        .entry("model_providers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("model_providers is not a table"))?;

    let mut provider_table = Table::new();
    provider_table["name"] = value("Agent Hub");
    provider_table["base_url"] = value(format!("{}/v1", provider.base_url.trim_end_matches('/')));
    // Modern Codex requires `wire_api = "responses"` (`wire_api = "chat"` was
    // removed in Codex 0.84+). Our local proxy translates `/v1/responses` to
    // upstream `/v1/chat/completions`.
    provider_table["wire_api"] = value("responses");
    provider_table["experimental_bearer_token"] = value(bearer_token);
    provider_table["http_headers"] = Item::Value(TomlValue::InlineTable(http_headers));

    if let Some(caps) = kept_capabilities {
        provider_table.insert("capabilities", caps);
    }

    if user_forced_no_auth {
        provider_table["requires_openai_auth"] = value(false);
    } else if codex_chatgpt_signed_in(codex_dir) == Some(true) {
        provider_table["requires_openai_auth"] = value(true);
    }

    providers.insert(PROVIDER_KEY, Item::Table(provider_table));

    let (bare_main, _) = strip_one_m(&provider.model);
    let effective_main = if bare_main.is_empty() {
        provider.model.trim()
    } else {
        bare_main
    };

    doc["model_provider"] = value(PROVIDER_KEY);
    doc["model"] = value(effective_main.to_string());

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
        let catalog_path = parent.join(CATALOG_FILE_NAME);
        let fresh_catalog = codex_model_catalog(
            &provider.models,
            effective_main,
            provider.provider_name.as_deref(),
        );
        let merged_catalog = if let Ok(existing_raw) = std::fs::read_to_string(&catalog_path) {
            merge_kept_catalog_fields(&existing_raw, fresh_catalog)
        } else {
            fresh_catalog
        };
        let catalog_bytes = serde_json::to_vec_pretty(&merged_catalog)?;
        std::fs::write(&catalog_path, catalog_bytes)?;

        // Set `model_catalog_json` unless the user already pointed it at their
        // own custom catalog file.
        let user_custom_catalog = doc
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty() && !is_our_catalog_ref(s, parent));
        if !user_custom_catalog {
            doc["model_catalog_json"] = value(catalog_ref_for_platform(&catalog_path));
        }
    }

    std::fs::write(config_file, doc.to_string())?;
    Ok(())
}

/// Clears `model_provider`, `model`, and `model_catalog_json` when disconnecting
/// `agent-hub`, while keeping the `[model_providers.agent-hub]` table itself
/// (matching Magpie's `codex.go` lines 69–78: threads record the provider they
/// were started on, and Codex refuses to load `config.toml` or reopen those
/// threads if the referenced `model_providers.<id>` table is missing).
pub fn remove_codex_config(config_file: &Path) -> anyhow::Result<()> {
    let codex_dir = config_file.parent().unwrap_or_else(|| Path::new("."));
    let catalog_path = codex_dir.join(CATALOG_FILE_NAME);

    if !config_file.exists() {
        let _ = std::fs::remove_file(&catalog_path);
        return Ok(());
    }
    let raw = std::fs::read_to_string(config_file)?;
    let mut doc = raw.parse::<DocumentMut>()?;

    // Ensure any surviving `[model_providers.agent-hub]` table has
    // `wire_api = "responses"` so Codex never fails validation on an older
    // `"chat"` entry when the user turns the proxy off.
    if let Some(provider_table) = doc
        .get_mut("model_providers")
        .and_then(|p| p.as_table_mut())
        .and_then(|t| t.get_mut(PROVIDER_KEY))
        .and_then(|item| item.as_table_mut())
    {
        provider_table["wire_api"] = value("responses");
    }

    let was_active = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(|s| s == PROVIDER_KEY)
        .unwrap_or(false);
    if was_active {
        doc.remove("model_provider");
        doc.remove("model");
    }

    let points_to_our_catalog = doc
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .is_some_and(|s| is_our_catalog_ref(s, codex_dir));
    if points_to_our_catalog {
        doc.remove("model_catalog_json");
    }
    let _ = std::fs::remove_file(&catalog_path);

    std::fs::write(config_file, doc.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn provider() -> ProviderConfig {
        ProviderConfig {
            base_url: "http://127.0.0.1:9999".to_string(),
            model: "deepseek-chat".to_string(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            models: vec!["deepseek-chat".to_string(), "glm-4.6[1m]".to_string()],
            provider_name: Some("TestProvider".to_string()),
        }
    }

    #[test]
    fn injects_responses_wire_api_and_writes_model_catalog() {
        let dir = std::env::temp_dir().join("agent-hub-test-codex-fresh-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");

        inject_codex_config(&tmp, &provider()).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["model_provider"].as_str(), Some(PROVIDER_KEY));
        assert_eq!(doc["model"].as_str(), Some("deepseek-chat"));
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["base_url"].as_str(),
            Some("http://127.0.0.1:9999/v1")
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["http_headers"]["x-openai-actor-authorization"]
                .as_str(),
            Some(PROVIDER_KEY)
        );
        assert!(doc.get("model_catalog_json").is_some());

        let catalog_raw = fs::read_to_string(dir.join(CATALOG_FILE_NAME)).unwrap();
        let catalog: Value = serde_json::from_str(&catalog_raw).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["slug"], "deepseek-chat");
        assert_eq!(models[0]["shell_type"], "shell_command");
        assert_eq!(models[1]["slug"], "glm-4.6");
        assert_eq!(models[1]["context_window"], 1_000_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_unrelated_tables_when_merging() {
        let dir = std::env::temp_dir().join("agent-hub-test-codex-merge-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");
        fs::write(&tmp, "some_other_key = \"keep-me\"\n").unwrap();

        inject_codex_config(&tmp, &provider()).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["some_other_key"].as_str(), Some("keep-me"));
        assert_eq!(doc["model_provider"].as_str(), Some(PROVIDER_KEY));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_clears_active_selection_and_catalog_but_keeps_provider_table_for_threads() {
        let dir = std::env::temp_dir().join("agent-hub-test-codex-remove-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");
        fs::write(&tmp, "some_other_key = \"keep-me\"\n").unwrap();

        inject_codex_config(&tmp, &provider()).unwrap();
        remove_codex_config(&tmp).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["some_other_key"].as_str(), Some("keep-me"));
        assert!(doc.get("model_provider").is_none());
        assert!(doc.get("model").is_none());
        assert!(doc.get("model_catalog_json").is_none());
        assert!(!dir.join(CATALOG_FILE_NAME).exists());
        // Provider table stays so past threads started on agent-hub still open
        assert!(doc["model_providers"].get(PROVIDER_KEY).is_some());
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["wire_api"].as_str(),
            Some("responses")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_leaves_other_active_provider_untouched() {
        let dir = std::env::temp_dir().join("agent-hub-test-codex-remove-other-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");
        fs::write(
            &tmp,
            "model_provider = \"someone-else\"\n[model_providers.someone-else]\nbase_url = \"https://example.com\"\n",
        )
        .unwrap();

        inject_codex_config(&tmp, &provider()).unwrap();
        let raw = fs::read_to_string(&tmp).unwrap();
        let mut doc = raw.parse::<DocumentMut>().unwrap();
        doc["model_provider"] = value("someone-else");
        fs::write(&tmp, doc.to_string()).unwrap();

        remove_codex_config(&tmp).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["model_provider"].as_str(), Some("someone-else"));
        let _ = fs::remove_dir_all(&dir);
    }
}
