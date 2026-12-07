//! Desktop's picker only accepts Claude role names, so upstream model ids stay
//! in the gateway. This mirrors cc-switch's model-route mapping: the three
//! Claude tiers get the well-known route ids, every other model the user picked
//! gets a generated one (`claude-sonnet-5-r2`, `-r3`, …), and `labelOverride` —
//! the text the picker actually shows — carries the real model name. Desktop
//! drops any `inferenceModels` entry whose `name` looks like another vendor's
//! model (`deepseek|gpt|kimi|glm|…`), which is why a raw vendor id can never be
//! written here.
use crate::proxy::ProviderProfile;
use serde_json::{json, Value};

pub const SONNET: &str = "claude-sonnet-5";
pub const OPUS: &str = "claude-opus-5";
pub const HAIKU: &str = "claude-haiku-4-5";

/// Route ids new catalog entries grow from, numbering from `-r2` up — the same
/// scheme cc-switch's `next_catalog_safe_route_id` uses. The three defaults are
/// taken by the tier routes, so generated ids always start past them.
const GENERATED_ROUTE_BASE: &str = SONNET;
const GENERATED_ROUTE_START: usize = 2;

/// Desktop's `inferenceModels` schema allows at most 200 entries, tier routes
/// included — a longer array is rejected outright rather than truncated.
const MAX_ROUTES: usize = 200;

pub struct ModelRoute {
    /// The Claude-safe id Desktop sends back as the request's `model`.
    pub id: String,
    /// The upstream model id the gateway forwards to the provider.
    pub upstream: String,
    /// Display text for the picker (`labelOverride`).
    pub label: String,
    pub supports_1m: bool,
    /// Anthropic family tier (`"sonnet"` / `"opus"` / `"haiku"`) for the three
    /// default tier routes, `None` for extra catalog routes.
    pub tier: Option<&'static str>,
}

/// Splits the `[1m]` / `-1m` marker off a model id. Claude Code's settings and
/// Desktop's 1M picker variant both express "long-context variant" as a suffix,
/// but neither the upstream provider nor the Desktop schema accepts it, so the
/// bare id is what gets stored and forwarded.
pub fn strip_one_m(model: &str) -> (&str, bool) {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in ["[1m]", "-1m"] {
        if lower.ends_with(suffix) {
            let cut = trimmed.len() - suffix.len();
            return (trimmed[..cut].trim_end(), true);
        }
    }
    (trimmed, false)
}

/// The route table written into the Desktop profile and served from the
/// gateway. Tier routes come first and keep their fixed ids so a profile
/// written by an earlier version still resolves; catalog routes are numbered in
/// the order the user saved them, so adding a model later never renumbers the
/// ones already picked in Desktop.
pub fn routes(provider: &ProviderProfile) -> Vec<ModelRoute> {
    let mut routes: Vec<ModelRoute> = [
        (SONNET, "Sonnet", "sonnet", &provider.sonnet_model),
        (OPUS, "Opus", "opus", &provider.opus_model),
        (HAIKU, "Haiku", "haiku", &provider.haiku_model),
    ]
    .into_iter()
    .map(|(id, role, tier, model)| {
        let (upstream, supports_1m) = strip_one_m(model.as_deref().unwrap_or(&provider.model));
        ModelRoute {
            id: id.to_string(),
            label: format!("{upstream} ({role})"),
            upstream: upstream.to_string(),
            supports_1m,
            tier: Some(tier),
        }
    })
    .collect();

    let mut generated = GENERATED_ROUTE_START;
    for model in &provider.models {
        if routes.len() == MAX_ROUTES {
            break;
        }
        let (upstream, supports_1m) = strip_one_m(model);
        // A model already reachable through a tier route needs no second entry.
        if upstream.is_empty() || routes.iter().any(|route| route.upstream == upstream) {
            continue;
        }
        let id = loop {
            let candidate = format!("{GENERATED_ROUTE_BASE}-r{generated}");
            generated += 1;
            if is_safe_model_id(&candidate) && !routes.iter().any(|route| route.id == candidate) {
                break candidate;
            }
        };
        routes.push(ModelRoute {
            id,
            label: upstream.to_string(),
            upstream: upstream.to_string(),
            supports_1m,
            tier: None,
        });
    }
    routes
}

pub fn inference_models(provider: &ProviderProfile) -> anyhow::Result<Value> {
    let routes = routes(provider);
    anyhow::ensure!(
        routes
            .iter()
            .all(|route| !route.upstream.is_empty() && is_safe_model_id(&route.id)),
        "供应商模型 ID 不得为空，且路由名必须是 Desktop 可识别的 Claude 名称"
    );
    Ok(Value::Array(routes.iter().map(inference_model).collect()))
}

/// One `inferenceModels` entry. Always an object: `name` is the route id, which
/// on its own would be shown as `claude-sonnet-5-r2` in the picker, so every
/// entry needs `labelOverride`. `maxEffort` unlocks all effort levels in
/// Desktop's picker, and tier routes declare their `anthropicFamilyTier`.
fn inference_model(route: &ModelRoute) -> Value {
    let mut entry = json!({
        "name": route.id,
        "labelOverride": route.label,
        "maxEffort": "max",
    });
    if let Some(tier) = route.tier {
        entry["anthropicFamilyTier"] = json!(tier);
        entry["isFamilyDefault"] = json!(true);
    }
    if route.supports_1m {
        entry["supports1m"] = json!(true);
    }
    entry
}

/// What the gateway answers on `/claude-desktop/v1/models`: route ids, display
/// labels, context-window metadata, and reasoning-effort levels (matching
/// Magpie's `/v1/models` discovery payload alongside Desktop's own discovery
/// schema).
pub fn model_list(provider: &ProviderProfile) -> Value {
    let routes = routes(provider);
    let data: Vec<Value> = routes
        .iter()
        .map(|route| {
            let context_tokens = if route.supports_1m {
                1_000_000
            } else {
                200_000
            };
            let mut entry = json!({
                "id": route.id,
                "type": "model",
                "object": "model",
                "display_name": route.label,
                "created": 0,
                "created_at": "2026-01-01T00:00:00Z",
                "supports1m": route.supports_1m,
                "supports_1m": route.supports_1m,
                "context_length": context_tokens,
                "context_window": context_tokens,
                "max_input_tokens": context_tokens,
                "max_output_tokens": 64_000,
                "max_effort_level": "max",
                "reasoning": true,
                "supported_reasoning_levels": [
                    {"effort": "low"},
                    {"effort": "medium"},
                    {"effort": "high"},
                    {"effort": "xhigh"},
                    {"effort": "max"}
                ]
            });
            if let Some(tier) = route.tier {
                entry["anthropic_family_tier"] = json!(tier);
                entry["is_family_default"] = json!(true);
            }
            entry
        })
        .collect();
    json!({
        "object": "list",
        "data": data,
        "has_more": false,
        "first_id": routes.first().map(|route| route.id.clone()),
        "last_id": routes.last().map(|route| route.id.clone()),
    })
}

pub fn resolve_model(provider: &ProviderProfile, requested: &str) -> Option<String> {
    let routes = routes(provider);
    // Desktop asks for the long-context variant by suffixing the picked route
    // id, so match on the bare id.
    let (bare, _) = strip_one_m(requested);
    if bare.is_empty() {
        return None;
    }
    // Prefer route ids over legacy real ids in case a real id collides with a role.
    routes
        .iter()
        .find(|route| route.id == bare)
        .map(|route| route.upstream.clone())
        .or_else(|| {
            routes
                .iter()
                .find(|route| route.upstream == bare)
                .map(|route| route.upstream.clone())
        })
        .or_else(|| {
            let (main, _) = strip_one_m(&provider.model);
            (!main.is_empty() && main == bare).then(|| main.to_string())
        })
        .or_else(|| {
            // Subagents and title-generation calls inside Claude Desktop may
            // request a dated official Claude model id (e.g.
            // `claude-haiku-4-5-20251001` or `claude-fable-5`) rather than the
            // short tier route id in `inferenceModels`. Map recognized Claude
            // role ids to the corresponding tier route.
            if !is_safe_model_id(bare) {
                return None;
            }
            let lower = bare.to_ascii_lowercase();
            let tier_route = if lower.contains("haiku") {
                HAIKU
            } else if lower.contains("opus") || lower.contains("fable") || lower.contains("mythos")
            {
                OPUS
            } else if lower.contains("sonnet") {
                SONNET
            } else {
                return None;
            };
            routes
                .iter()
                .find(|route| route.id == tier_route)
                .map(|route| route.upstream.clone())
        })
}

pub fn is_safe_model_id(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    if model.contains("[1m]") {
        return false;
    }
    if matches!(
        model.as_str(),
        "sonnet" | "opus" | "haiku" | "fable" | "mythos"
    ) {
        return true;
    }
    if model
        .strip_prefix("mythos-")
        .is_some_and(|rest| !rest.is_empty())
    {
        return true;
    }
    let Some(tail) = model
        .strip_prefix("anthropic/claude-")
        .or_else(|| model.strip_prefix("claude-"))
    else {
        return false;
    };
    ["sonnet-", "opus-", "haiku-", "fable-", "mythos-"]
        .iter()
        .any(|prefix| {
            tail.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn provider() -> ProviderProfile {
        serde_json::from_value(json!({"id":"test", "name":"Test", "base_url":"https://example.com", "api_key":"test", "model":"main", "sonnet_model":"deepseek-chat", "opus_model":"kimi", "haiku_model":"glm"})).unwrap()
    }

    #[test]
    fn roles_resolve_exactly_and_match_the_picker() {
        let p = provider();
        for (id, target) in [(SONNET, "deepseek-chat"), (OPUS, "kimi"), (HAIKU, "glm")] {
            assert_eq!(resolve_model(&p, id).as_deref(), Some(target));
            assert_eq!(resolve_model(&p, target).as_deref(), Some(target));
        }
        assert_eq!(
            resolve_model(&p, "claude-haiku-4-5-20251001").as_deref(),
            Some("glm")
        );
        assert_eq!(resolve_model(&p, "claude-fable-5").as_deref(), Some("kimi"));
        assert_eq!(resolve_model(&p, "unknown"), None);
        assert_eq!(resolve_model(&p, ""), None);
        let models = inference_models(&p).unwrap();
        let list = model_list(&p);
        for i in 0..3 {
            assert_eq!(models[i]["name"], list["data"][i]["id"]);
            assert_eq!(models[i]["labelOverride"], list["data"][i]["display_name"]);
            // A tier without a `[1m]` suffix advertises no long-context variant.
            assert!(models[i].get("supports1m").is_none());
        }
    }

    /// The regression this feature exists for: every route id we write has to
    /// survive Desktop's "is that an Anthropic model?" check, and no entry may
    /// name an upstream vendor model.
    #[test]
    fn every_generated_route_id_is_desktop_safe() {
        let mut p = provider();
        p.models = vec![
            "deepseek-v4-pro[1m]".into(),
            "kimi-k3".into(),
            "MiniMax-M3".into(),
            "gpt-6.1-sol".into(),
            "glm-5.3".into(),
        ];
        let routes = routes(&p);
        for route in &routes {
            assert!(is_safe_model_id(&route.id), "unsafe route id {}", route.id);
        }
        let ids: Vec<&str> = routes.iter().map(|route| route.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                SONNET,
                OPUS,
                HAIKU,
                "claude-sonnet-5-r2",
                "claude-sonnet-5-r3",
                "claude-sonnet-5-r4",
                "claude-sonnet-5-r5",
                "claude-sonnet-5-r6"
            ]
        );
        // The picker shows the model name, and the upstream never reaches the
        // profile: `name` is always a route id.
        assert_eq!(routes[3].upstream, "deepseek-v4-pro");
        assert_eq!(routes[3].label, "deepseek-v4-pro");
        assert!(routes[3].supports_1m);
        let models = inference_models(&p).unwrap();
        assert_eq!(models[3]["labelOverride"], "deepseek-v4-pro");
        assert_eq!(models[3]["supports1m"], true);
        for entry in models.as_array().unwrap() {
            assert!(is_safe_model_id(entry["name"].as_str().unwrap()));
        }
        // …and every route resolves back to the upstream it advertises.
        for route in &routes {
            assert_eq!(
                resolve_model(&p, &route.id).as_deref(),
                Some(route.upstream.as_str())
            );
        }
    }

    #[test]
    fn catalog_models_matching_a_tier_are_not_duplicated() {
        let mut p = provider();
        p.models = vec!["deepseek-chat".into(), "kimi".into(), "glm".into()];
        assert_eq!(routes(&p).len(), 3);
    }

    /// Desktop rejects an `inferenceModels` array over 200 entries outright, so
    /// the tier routes have to leave room for the catalog ones.
    #[test]
    fn route_table_never_exceeds_desktops_limit() {
        let mut p = provider();
        p.models = (0..250).map(|i| format!("vendor-model-{i}")).collect();
        let routes = routes(&p);
        assert_eq!(routes.len(), MAX_ROUTES);
        assert_eq!(
            inference_models(&p).unwrap().as_array().unwrap().len(),
            MAX_ROUTES
        );
    }

    #[test]
    fn one_m_suffix_is_stripped_from_requests_and_upstreams() {
        let mut p = provider();
        p.model = "deepseek-flash[1m]".into();
        p.sonnet_model = None;
        p.opus_model = None;
        p.haiku_model = None;
        p.models = vec!["kimi-k3[1m]".into()];
        // The upstream provider only ever sees the bare id.
        assert_eq!(resolve_model(&p, SONNET).as_deref(), Some("deepseek-flash"));
        assert_eq!(resolve_model(&p, "kimi-k3").as_deref(), Some("kimi-k3"));
        // Desktop asks for the long-context variant with a suffix.
        assert_eq!(
            resolve_model(&p, "claude-sonnet-5-1m").as_deref(),
            Some("deepseek-flash")
        );
        assert_eq!(resolve_model(&p, "kimi-k3-1m").as_deref(), Some("kimi-k3"));
        let list = model_list(&p);
        assert_eq!(list["data"][0]["supports1m"], true);
        assert!(list["data"][0]["supports_1m"].as_bool().unwrap());
    }

    #[test]
    fn missing_tiers_keep_distinct_roles() {
        let mut p = provider();
        p.sonnet_model = None;
        p.opus_model = None;
        p.haiku_model = None;
        assert_eq!(routes(&p).len(), 3);
        for id in [SONNET, OPUS, HAIKU] {
            assert_eq!(resolve_model(&p, id).as_deref(), Some("main"));
        }
    }

    #[test]
    fn model_list_never_exposes_an_upstream_id() {
        let mut p = provider();
        p.models = vec!["deepseek-v4-pro".into()];
        let list = model_list(&p);
        let ids: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert!(!ids.contains(&"deepseek-v4-pro"));
        assert_eq!(list["first_id"], SONNET);
        assert_eq!(list["last_id"], "claude-sonnet-5-r2");
        assert_eq!(list["has_more"], false);
    }

    #[test]
    fn direct_ids_require_desktop_roles() {
        for id in [
            SONNET,
            OPUS,
            HAIKU,
            "claude-sonnet-5-r2",
            "anthropic/claude-sonnet-4-6",
            "claude-fable-5",
        ] {
            assert!(is_safe_model_id(id));
        }
        for id in [
            "deepseek-chat",
            "claude-test",
            "claude-3-5-sonnet",
            "claude-sonnet-",
            "claude-sonnet-5[1M]",
        ] {
            assert!(!is_safe_model_id(id));
        }
    }
}
