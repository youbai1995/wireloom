use super::{backup_before_edit, ProviderConfig};
use crate::desktop_apps::claude_desktop_models::strip_one_m;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use toml_edit::{value, Array, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

const PROVIDER_KEY: &str = "agent-hub";
pub const CATALOG_FILE_NAME: &str = "agent-hub-models.json";
const RETAG_MANIFEST_FILE_NAME: &str = ".agent-hub-retagged-threads.json";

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
/// Used only when the user opts into `codex_keep_chatgpt_auth = true`
/// (matching Magpie's `magpie API` mode). By default WireLoom uses pure
/// gateway mode (`requires_openai_auth = false`, matching Magpie's
/// `Always magpie`) so Codex Desktop doesn't stay trapped on the user's
/// personal ChatGPT account / cloud model picker.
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
    // Track per-slug 1M flag across both `main_model` and `models` so even if
    // `main_model` had `[1m]` stripped earlier while `models` carries `{id}[1m]`
    // (or vice versa), the catalog entry preserves the full 1M context window.
    let mut ordered_slugs: Vec<String> = Vec::new();
    let mut one_m_by_slug: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();

    let mut push_raw = |raw: &str| {
        let (bare, is_1m) = strip_one_m(raw);
        let slug = bare.trim();
        if slug.is_empty() {
            return;
        }
        if let Some(flag) = one_m_by_slug.get_mut(slug) {
            *flag |= is_1m;
        } else {
            ordered_slugs.push(slug.to_string());
            one_m_by_slug.insert(slug.to_string(), is_1m);
        }
    };

    push_raw(main_model);
    for m in models {
        push_raw(m);
    }

    let via_label = provider_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("WireLoom");

    let mut entries: Vec<Value> = Vec::new();

    for (idx, slug) in ordered_slugs.iter().enumerate() {
        let is_1m = one_m_by_slug.get(slug).copied().unwrap_or(false);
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
                },
                {
                    "effort": "max",
                    "description": "Maximum reasoning depth for the hardest tasks"
                }
            ],
            "shell_type": if is_ds { "shell_command" } else { "unified_exec" },
            "tool_mode": "code_mode_only",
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
            "max_context_window": context_window,
            "auto_compact_token_limit": auto_compact,
            "service_tiers": [],
            "multi_agent_version": "v2",
            "supports_image_detail_original": true,
            "supports_search_tool": true,
            "supports_parallel_tool_calls": true,
            "supports_reasoning_summaries": true
        });

        if is_ds {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("default_reasoning_summary".into(), json!("none"));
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
    "tool_mode",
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
    "supports_image_detail_original",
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
        let Some(slug) = obj
            .get("slug")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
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

fn is_loopback_proxy_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1:") || lower.starts_with("http://localhost:")
}

/// Ensures `[desktop] enabled-reasoning-efforts` exposes all catalog reasoning
/// levels (including `max`) when `[desktop]` is present, matching Magpie's
/// `codexEnableEfforts`.
fn ensure_desktop_reasoning_efforts(doc: &mut DocumentMut) {
    let Some(desktop) = doc.get_mut("desktop").and_then(|item| item.as_table_mut()) else {
        return;
    };
    let required = ["low", "medium", "high", "xhigh", "max"];
    let mut existing: Vec<String> = Vec::new();
    if let Some(item) = desktop.get("enabled-reasoning-efforts") {
        let Some(arr) = item.as_array() else {
            return;
        };
        for elem in arr.iter() {
            if let Some(s) = elem.as_str() {
                existing.push(s.to_string());
            } else {
                return;
            }
        }
    }
    let mut changed = existing.is_empty();
    for level in required {
        if !existing.iter().any(|e| e == level) {
            existing.push(level.to_string());
            changed = true;
        }
    }
    if !changed {
        return;
    }
    let mut arr = Array::new();
    for level in existing {
        arr.push(level);
    }
    desktop["enabled-reasoning-efforts"] = value(arr);
}

/// Locates Codex's latest `state_<n>.sqlite` database in `codex_dir`
/// (e.g. `state_5.sqlite`), returning the highest-numbered one.
fn find_codex_state_db(codex_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(codex_dir).ok()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(num_str) = name
            .strip_prefix("state_")
            .and_then(|rest| rest.strip_suffix(".sqlite"))
        else {
            continue;
        };
        let Ok(num) = num_str.parse::<u32>() else {
            continue;
        };
        if best.as_ref().is_none_or(|(prev, _)| num > *prev) {
            best = Some((num, path));
        }
    }
    best.map(|(_, p)| p)
}

fn collect_profile_providers(doc: &DocumentMut) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(profiles) = doc.get("profiles").and_then(|p| p.as_table_like()) {
        for (_, item) in profiles.iter() {
            if let Some(prov) = item
                .as_table_like()
                .and_then(|t| t.get("model_provider"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.insert(prov.to_string());
            }
        }
    }
    out
}

/// Retags existing threads in Codex's `state_*.sqlite` onto `agent-hub` while
/// WireLoom is the active provider (matching Magpie's `bringOver` /
/// `RetagPagedCodexThreads`). Codex 0.166+ refuses to resume or switch models
/// on a thread whose recorded `model_provider` differs from `config.toml`'s
/// active `model_provider`, so without retagging, every prior `openai` / relay
/// conversation is locked out and forces the user to open a new session.
///
/// Original per-thread providers are saved in `.agent-hub-retagged-threads.json`
/// so `bring_back_codex_threads` restores them cleanly on disconnect.
fn bring_over_codex_threads(codex_dir: &Path, profile_providers: &HashSet<String>) {
    let Some(db_path) = find_codex_state_db(codex_dir) else {
        return;
    };
    let Ok(mut conn) = rusqlite::Connection::open(&db_path) else {
        return;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));

    let rows: Vec<(String, String)> = {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, model_provider FROM threads WHERE model_provider IS NOT NULL AND model_provider != ?1",
        ) else {
            return;
        };
        let Ok(iter) = stmt.query_map([PROVIDER_KEY], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            return;
        };
        iter.filter_map(Result::ok)
            .filter(|(_, prov)| !prov.is_empty() && !profile_providers.contains(prov))
            .collect()
    };

    if rows.is_empty() {
        return;
    }

    let manifest_path = codex_dir.join(RETAG_MANIFEST_FILE_NAME);
    let mut manifest: BTreeMap<String, String> = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    let Ok(tx) = conn.transaction() else {
        return;
    };
    let mut updated = 0usize;
    for (id, orig_provider) in &rows {
        if tx
            .execute(
                "UPDATE threads SET model_provider = ?1 WHERE id = ?2 AND model_provider = ?3",
                rusqlite::params![PROVIDER_KEY, id, orig_provider],
            )
            .is_ok_and(|n| n > 0)
        {
            manifest
                .entry(id.clone())
                .or_insert_with(|| orig_provider.clone());
            updated += 1;
        }
    }
    if updated > 0 && tx.commit().is_ok() {
        if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
            let _ = std::fs::write(&manifest_path, bytes);
        }
    }
}

/// Restores threads retagged by `bring_over_codex_threads` back to their
/// original provider when WireLoom is disconnected, and moves any threads
/// created while on `agent-hub` onto `"openai"` so Codex Desktop keeps listing
/// and resuming them after returning to official login (matching Magpie's
/// `bringBack`).
fn bring_back_codex_threads(codex_dir: &Path) {
    let manifest_path = codex_dir.join(RETAG_MANIFEST_FILE_NAME);
    let Some(db_path) = find_codex_state_db(codex_dir) else {
        let _ = std::fs::remove_file(&manifest_path);
        return;
    };
    let Ok(mut conn) = rusqlite::Connection::open(&db_path) else {
        return;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));

    let manifest: BTreeMap<String, String> = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    let Ok(tx) = conn.transaction() else {
        return;
    };
    for (id, orig_provider) in &manifest {
        let target = if orig_provider.trim().is_empty() {
            "openai"
        } else {
            orig_provider.as_str()
        };
        let _ = tx.execute(
            "UPDATE threads SET model_provider = ?1 WHERE id = ?2 AND model_provider = ?3",
            rusqlite::params![target, id, PROVIDER_KEY],
        );
    }
    let _ = tx.execute(
        "UPDATE threads SET model_provider = 'openai' WHERE model_provider = ?1",
        rusqlite::params![PROVIDER_KEY],
    );
    if tx.commit().is_ok() {
        let _ = std::fs::remove_file(&manifest_path);
    }
}

/// Merges an `[model_providers.agent-hub]` table into `~/.codex/config.toml`
/// pointing at the local proxy's OpenAI Responses API (`/v1/responses`),
/// writes `~/.codex/agent-hub-models.json` for Codex's model picker, sets
/// `agent-hub` as the active provider, and retags existing threads in
/// `state_*.sqlite` so they work immediately without needing a new session.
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
    let profile_providers = collect_profile_providers(&doc);

    // Inspect any existing `[model_providers.agent-hub]` table to preserve
    // user-owned fields (`capabilities` and extra `http_headers`).
    let existing_provider = doc
        .get("model_providers")
        .and_then(|p| p.as_table_like())
        .and_then(|t| t.get(PROVIDER_KEY))
        .and_then(|item| item.as_table_like());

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
    let v1_url = format!("{}/v1", provider.base_url.trim_end_matches('/'));

    let providers = doc
        .entry("model_providers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("model_providers is not a table"))?;

    let mut provider_table = Table::new();
    provider_table["name"] = value("WireLoom");
    provider_table["base_url"] = value(v1_url.clone());
    // Modern Codex requires `wire_api = "responses"` (`wire_api = "chat"` was
    // removed in Codex 0.84+). Our local proxy translates `/v1/responses` to
    // upstream `/v1/chat/completions` (or forwards native Responses).
    provider_table["wire_api"] = value("responses");
    provider_table["supports_websockets"] = value(false);
    provider_table["experimental_bearer_token"] = value(bearer_token);
    provider_table["http_headers"] = Item::Value(TomlValue::InlineTable(http_headers));

    if let Some(caps) = kept_capabilities {
        provider_table.insert("capabilities", caps);
    }

    // Default to pure WireLoom gateway mode (`requires_openai_auth = false`,
    // matching Magpie's `Always magpie`) so Codex Desktop doesn't stay bound to
    // the user's personal ChatGPT account / cloud model picker or get blocked
    // when a Free/personal quota runs out. Only keep ChatGPT account auth when
    // the user explicitly opts in via `codex_keep_chatgpt_auth`.
    if provider.codex_keep_chatgpt_auth && codex_chatgpt_signed_in(codex_dir) == Some(true) {
        provider_table["requires_openai_auth"] = value(true);
    } else {
        provider_table["requires_openai_auth"] = value(false);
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

    // Fallback `openai_base_url` (matching Magpie's `codex.go:2157`): if any
    // built-in OpenAI-routed thread/request still fires, send it through our
    // local proxy instead of hitting official ChatGPT directly. Never overwrite
    // a non-loopback user-configured `openai_base_url`.
    let existing_openai_base = doc
        .get("openai_base_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if existing_openai_base.is_none_or(is_loopback_proxy_url) {
        doc["openai_base_url"] = value(v1_url);
    }

    ensure_desktop_reasoning_efforts(&mut doc);

    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent)?;
        let catalog_path = parent.join(CATALOG_FILE_NAME);
        // Pass raw `&provider.model` (before stripping `[1m]`) so a 1M main
        // model keeps `context_window = 1_000_000` in the catalog.
        let fresh_catalog = codex_model_catalog(
            &provider.models,
            &provider.model,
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
    bring_over_codex_threads(codex_dir, &profile_providers);
    Ok(())
}

/// Clears `model_provider`, `model`, `model_catalog_json`, and loopback
/// `openai_base_url` when disconnecting `agent-hub`, restores any retagged
/// Codex threads back to their original providers, and keeps the
/// `[model_providers.agent-hub]` table itself so any thread referencing it
/// never causes Codex to reject `config.toml`.
pub fn remove_codex_config(config_file: &Path) -> anyhow::Result<()> {
    let codex_dir = config_file.parent().unwrap_or_else(|| Path::new("."));
    let catalog_path = codex_dir.join(CATALOG_FILE_NAME);

    if !config_file.exists() {
        let _ = std::fs::remove_file(&catalog_path);
        bring_back_codex_threads(codex_dir);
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

    if doc
        .get("openai_base_url")
        .and_then(|v| v.as_str())
        .is_some_and(is_loopback_proxy_url)
    {
        doc.remove("openai_base_url");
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
    if was_active {
        bring_back_codex_threads(codex_dir);
    }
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
            codex_keep_chatgpt_auth: false,
        }
    }

    #[test]
    fn injects_responses_wire_api_and_writes_model_catalog() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-fresh-{}",
            uuid::Uuid::new_v4()
        ));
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
            doc["openai_base_url"].as_str(),
            Some("http://127.0.0.1:9999/v1")
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["base_url"].as_str(),
            Some("http://127.0.0.1:9999/v1")
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["wire_api"].as_str(),
            Some("responses")
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["supports_websockets"].as_bool(),
            Some(false)
        );
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["requires_openai_auth"].as_bool(),
            Some(false)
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
        assert_eq!(models[0]["tool_mode"], "code_mode_only");
        assert_eq!(models[1]["slug"], "glm-4.6");
        assert_eq!(models[1]["context_window"], 1_000_000);
        assert_eq!(models[1]["max_context_window"], 1_000_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_one_m_context_window_for_main_model() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-1m-main-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");

        let mut cfg = provider();
        cfg.model = "gpt-6.3-astra[1m]".to_string();
        cfg.models = vec!["gpt-6.3-astra[1m]".to_string()];

        inject_codex_config(&tmp, &cfg).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["model"].as_str(), Some("gpt-6.3-astra"));

        let catalog_raw = fs::read_to_string(dir.join(CATALOG_FILE_NAME)).unwrap();
        let catalog: Value = serde_json::from_str(&catalog_raw).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models[0]["slug"], "gpt-6.3-astra");
        assert_eq!(models[0]["context_window"], 1_000_000);
        assert_eq!(models[0]["max_context_window"], 1_000_000);
        assert_eq!(models[0]["auto_compact_token_limit"], 272_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_to_pure_gateway_even_when_chatgpt_auth_exists_and_honors_opt_in() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-auth-mode-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("auth.json"),
            r#"{"tokens":{"access_token":"eyJ.fake.token"}}"#,
        )
        .unwrap();
        let tmp = dir.join("config.toml");

        // Default: pure gateway mode (`requires_openai_auth = false`)
        inject_codex_config(&tmp, &provider()).unwrap();
        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["requires_openai_auth"].as_bool(),
            Some(false)
        );

        // Opt-in: keep ChatGPT account auth (`requires_openai_auth = true`)
        let mut opt_in = provider();
        opt_in.codex_keep_chatgpt_auth = true;
        inject_codex_config(&tmp, &opt_in).unwrap();
        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["model_providers"][PROVIDER_KEY]["requires_openai_auth"].as_bool(),
            Some(true)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bring_over_and_bring_back_retag_codex_threads_safely() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-threads-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("state_5.sqlite");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads (id, model_provider) VALUES ('t-openai', 'openai'), ('t-newapi', 'newapi')",
                [],
            )
            .unwrap();
        }
        let tmp = dir.join("config.toml");

        // Connect -> existing threads retagged to `agent-hub`
        inject_codex_config(&tmp, &provider()).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let p1: String = conn
                .query_row("SELECT model_provider FROM threads WHERE id = 't-openai'", [], |r| r.get(0))
                .unwrap();
            let p2: String = conn
                .query_row("SELECT model_provider FROM threads WHERE id = 't-newapi'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(p1, PROVIDER_KEY);
            assert_eq!(p2, PROVIDER_KEY);

            // Simulate a brand new thread created while on `agent-hub`
            conn.execute(
                "INSERT INTO threads (id, model_provider) VALUES ('t-fresh', ?1)",
                [PROVIDER_KEY],
            )
            .unwrap();
        }

        // Disconnect -> original providers restored, new thread moved to `openai`
        remove_codex_config(&tmp).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let p1: String = conn
                .query_row("SELECT model_provider FROM threads WHERE id = 't-openai'", [], |r| r.get(0))
                .unwrap();
            let p2: String = conn
                .query_row("SELECT model_provider FROM threads WHERE id = 't-newapi'", [], |r| r.get(0))
                .unwrap();
            let p3: String = conn
                .query_row("SELECT model_provider FROM threads WHERE id = 't-fresh'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(p1, "openai");
            assert_eq!(p2, "newapi");
            assert_eq!(p3, "openai");
        }
        assert!(!dir.join(RETAG_MANIFEST_FILE_NAME).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_unrelated_tables_when_merging() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-merge-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("config.toml");
        fs::write(&tmp, "some_other_key = \"keep-me\"\n[desktop]\nsansFontSize = 14\n").unwrap();

        inject_codex_config(&tmp, &provider()).unwrap();

        let doc = fs::read_to_string(&tmp)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["some_other_key"].as_str(), Some("keep-me"));
        assert_eq!(doc["model_provider"].as_str(), Some(PROVIDER_KEY));
        assert!(doc["desktop"]["enabled-reasoning-efforts"].is_array());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_clears_active_selection_and_catalog_but_keeps_provider_table_for_threads() {
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-remove-{}",
            uuid::Uuid::new_v4()
        ));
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
        assert!(doc.get("openai_base_url").is_none());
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
        let dir = std::env::temp_dir().join(format!(
            "agent-hub-test-codex-remove-other-{}",
            uuid::Uuid::new_v4()
        ));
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
