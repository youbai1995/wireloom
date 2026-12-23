use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const PROXY_PORT_FILE_NAME: &str = "proxy.port";

/// Upstream wire protocol spoken by a saved provider.
///
/// Defaults to [`ProviderProtocol::OpenAiChat`] so existing `providers.json`
/// files without a `protocol` field continue working unchanged. When a tool
/// speaks the same protocol as its active provider (`claude-code` → `Anthropic`,
/// `codex` → `OpenAiResponses`), the local proxy forwards requests verbatim
/// instead of translating through Chat Completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderProtocol {
    #[default]
    OpenAiChat,
    Anthropic,
    OpenAiResponses,
}

impl ProviderProtocol {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "anthropic_messages" => Self::Anthropic,
            "openai_responses" | "responses" => Self::OpenAiResponses,
            _ => Self::OpenAiChat,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::Anthropic => "anthropic",
            Self::OpenAiResponses => "openai_responses",
        }
    }
}

fn normalize_protocol(raw: &str) -> String {
    match ProviderProtocol::parse(raw) {
        ProviderProtocol::OpenAiChat => String::new(),
        other => other.as_str().to_string(),
    }
}

pub fn normalize_proxy_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .with_context(|| format!("代理地址不是合法 URL: {trimmed}"))?;
    let scheme = parsed.scheme();
    anyhow::ensure!(
        matches!(scheme, "http" | "https" | "socks5" | "socks5h"),
        "代理协议仅支持 http / https / socks5 / socks5h: {scheme}"
    );
    anyhow::ensure!(parsed.host_str().is_some(), "代理地址缺少主机名");
    Ok(trimmed.to_string())
}

pub fn build_http_client(
    proxy_url: Option<&str>,
    timeout: Option<std::time::Duration>,
) -> anyhow::Result<reqwest::Client> {
    build_http_client_inner(proxy_url, timeout, false)
}

/// Like [`build_http_client`], but automatically disables OS/environment HTTP
/// proxy routing (`.no_proxy()`) when `target_url` points to a local loopback
/// interface (`127.0.0.1` / `localhost` / `[::1]`) and no explicit per-provider
/// `proxy_url` was configured — preventing Clash/VPN system proxies from
/// intercepting local upstream proxies like CodeMaker Hub or Ollama.
pub fn build_http_client_for_url(
    target_url: &str,
    proxy_url: Option<&str>,
    timeout: Option<std::time::Duration>,
) -> anyhow::Result<reqwest::Client> {
    let has_explicit_proxy = proxy_url.is_some_and(|p| !p.trim().is_empty());
    let bypass_sys_proxy = !has_explicit_proxy && is_loopback_url(target_url);
    build_http_client_inner(proxy_url, timeout, bypass_sys_proxy)
}

fn build_http_client_inner(
    proxy_url: Option<&str>,
    timeout: Option<std::time::Duration>,
    no_proxy: bool,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    if no_proxy {
        builder = builder.no_proxy();
    } else if let Some(raw) = proxy_url {
        let normalized = normalize_proxy_url(raw)?;
        if !normalized.is_empty() {
            let proxy = reqwest::Proxy::all(&normalized)
                .with_context(|| format!("无法应用代理地址 {normalized}"))?;
            builder = builder.proxy(proxy);
        }
    }
    Ok(builder.build()?)
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_true(v: &bool) -> bool {
    *v
}

/// Rich presentation & billing metadata parsed from upstream `GET /models`
/// entries and cached per-provider in `providers.json`.
///
/// Every field is optional and omitted when empty/false. Billing fields are
/// populated strictly when the upstream `/models` payload reports them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_vision: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl ModelMetadata {
    pub fn is_empty(&self) -> bool {
        self.display_name.is_none()
            && self.vendor.is_none()
            && self.group.is_none()
            && self.context_length.is_none()
            && self.max_output_tokens.is_none()
            && !self.supports_vision
            && !self.supports_reasoning
            && self.billing_label.is_none()
            && self.billing_detail.is_none()
            && self.discount_label.is_none()
            && self.description.is_none()
            && self.tags.is_empty()
    }
}

/// One model returned by `GET {base_url}/models`, pairing its normalized id
/// with any metadata the upstream endpoint advertised.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchedModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "ModelMetadata::is_empty")]
    pub meta: ModelMetadata,
}

/// One configured upstream model provider (an OpenAI-compatible Chat
/// Completions endpoint). Users can save any number of these and pick
/// which one is active per CLI tool.
///
/// The trailing `category`/`website_url`/`notes` fields are presentation
/// metadata modeled after cc-switch's provider cards (category badge, a
/// "get an API key" link, and a free-text note). They're all optional and
/// `skip_serializing_if`-empty, so `providers.json` files written before
/// they existed round-trip unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    /// e.g. "https://open.bigmodel.cn/api/paas/v4" — an OpenAI-compatible
    /// Chat Completions base URL.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Claude Code's three model tiers. Claude Code resolves e.g. a haiku-tier
    /// request to whatever string sits in `ANTHROPIC_DEFAULT_HAIKU_MODEL` and
    /// sends that as the request's `model`; the proxy maps it back through
    /// [`ProviderProfile::resolve_model`]. `None` means the tier is not
    /// overridden. Codex ignores these entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub haiku_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sonnet_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opus_model: Option<String>,
    /// Upstream models the user picked out of `GET {base_url}/models`, in the
    /// order they should be numbered. Claude Desktop's model picker only
    /// accepts Claude role names, so each of these becomes a generated route
    /// (`claude-sonnet-5-r2`, …) whose label is the model id itself — see
    /// [`crate::desktop_apps::claude_desktop_models`]. A trailing `[1m]` marks
    /// a model that advertises a 1M-token context window; the same convention
    /// Claude Code's own settings use, so the flag survives a round-trip
    /// through `providers.json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Cached per-model metadata fetched from upstream `/models` (vendor,
    /// capabilities, upstream-reported billing). Keyed by model id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_meta: BTreeMap<String, ModelMetadata>,
    /// Whether background / on-open refreshes should automatically add newly
    /// advertised upstream models and prune retired ones. Defaults to `true`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub auto_sync_models: bool,
    /// One of `official` / `aggregator` / `third_party` / `custom`. Free-form
    /// (unknown values just render as a neutral badge), so adding a category
    /// never needs a migration.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    /// Where to sign up / grab an API key, surfaced as a link on the card.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub website_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Upstream protocol (`""`/`"openai_chat"`, `"anthropic"`,
    /// `"openai_responses"`). Empty means `openai_chat` for backward
    /// compatibility with older `providers.json` files.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    /// Optional per-provider HTTP/HTTPS/SOCKS5 proxy URL (e.g.
    /// `http://127.0.0.1:7890` or `socks5://127.0.0.1:1080`). Empty means
    /// direct / system default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proxy_url: String,
}

/// The mutable fields of a provider (everything but its assigned `id`).
/// Used by both add and update so the two share one shape, mirroring the
/// MCP module's `McpServerInput`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProviderInput {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub website_url: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub haiku_model: Option<String>,
    #[serde(default)]
    pub sonnet_model: Option<String>,
    #[serde(default)]
    pub opus_model: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub model_meta: BTreeMap<String, ModelMetadata>,
    #[serde(default)]
    pub auto_sync_models: Option<bool>,
}

/// `None`, `Some("")` and `Some("  ")` all mean "this tier is not overridden".
/// The UI sends `null` for an empty box, but a hand-edited `providers.json`
/// could carry `""`, which would otherwise reach `settings.json` as an empty
/// model id.
fn normalize_model(raw: Option<String>) -> Option<String> {
    raw.map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
}

/// Claude Desktop caps its own `inferenceModels` array at 200 entries; the same
/// bound keeps a sync's generated route table finite.
const MAX_MODELS: usize = 200;

/// Trims, drops blanks, de-dupes keeping the first occurrence, strips redundant
/// `anthropic/<id>` duplicates when `<id>` is already present, and caps the
/// list. Order is preserved on purpose: Desktop routes are numbered by
/// position, so a stable order keeps an already-picked route id pointing at the
/// same upstream model after an edit.
fn normalize_model_meta(
    raw: BTreeMap<String, ModelMetadata>,
    main_model: &str,
    haiku: &Option<String>,
    sonnet: &Option<String>,
    opus: &Option<String>,
    models: &[String],
) -> BTreeMap<String, ModelMetadata> {
    let mut allowed: HashSet<String> = HashSet::new();
    let mut allow_id = |id: &str| {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            allowed.insert(trimmed.to_string());
            let (bare, _) = crate::desktop_apps::claude_desktop_models::strip_one_m(trimmed);
            if !bare.is_empty() {
                allowed.insert(bare.to_string());
            }
        }
    };
    allow_id(main_model);
    for tier in [haiku, sonnet, opus].into_iter().flatten() {
        allow_id(tier);
    }
    for m in models {
        allow_id(m);
    }
    let mut out = BTreeMap::new();
    for (k, meta) in raw {
        let key = k.trim();
        if key.is_empty() || meta.is_empty() {
            continue;
        }
        let (bare, _) = crate::desktop_apps::claude_desktop_models::strip_one_m(key);
        if allowed.contains(key) || allowed.contains(bare) {
            out.insert(key.to_string(), meta);
        }
    }
    out
}

fn normalize_models(raw: Vec<String>) -> Vec<String> {
    let bare_set: std::collections::HashSet<String> = raw
        .iter()
        .map(|m| crate::desktop_apps::claude_desktop_models::strip_one_m(m.trim()).0.to_string())
        .filter(|m| !m.is_empty() && !m.starts_with("anthropic/"))
        .collect();
    let mut models: Vec<String> = Vec::new();
    for model in raw {
        let model = model.trim();
        if model.is_empty() || models.iter().any(|kept| kept == model) {
            continue;
        }
        let (bare, _) = crate::desktop_apps::claude_desktop_models::strip_one_m(model);
        if let Some(unprefixed) = bare.strip_prefix("anthropic/") {
            if bare_set.contains(unprefixed) {
                continue;
            }
        }
        if models.len() == MAX_MODELS {
            break;
        }
        models.push(model.to_string());
    }
    models
}

impl ProviderProfile {
    pub fn protocol_kind(&self) -> ProviderProtocol {
        ProviderProtocol::parse(&self.protocol)
    }

    /// The upstream model id to use for a request that asked for `requested`.
    ///
    /// Honors `requested` when it matches one of the configured tier overrides,
    /// one of the provider's catalog `models`, or a Claude family role name
    /// (`haiku`/`sonnet`/`opus`) when that tier is configured (ignoring
    /// `[1m]`/`-1m` long-context suffixes and `:effort` suffixes); anything
    /// else — including an empty string or a stale model id from another
    /// provider — falls back to `model`.
    pub fn resolve_model(&self, requested: &str) -> String {
        let req_no_effort = strip_effort_suffix(requested.trim());
        let (req_bare, _) =
            crate::desktop_apps::claude_desktop_models::strip_one_m(req_no_effort);
        if !req_bare.is_empty() {
            let tiers = [&self.haiku_model, &self.sonnet_model, &self.opus_model];
            for tier in tiers.into_iter().flatten() {
                let (tier_bare, _) = crate::desktop_apps::claude_desktop_models::strip_one_m(tier);
                if tier_bare == req_bare {
                    return tier_bare.to_string();
                }
            }
            for model in &self.models {
                let (model_bare, _) =
                    crate::desktop_apps::claude_desktop_models::strip_one_m(model);
                if model_bare == req_bare {
                    return model_bare.to_string();
                }
            }
            let lower = req_bare.to_ascii_lowercase();
            if lower == "haiku" || lower.starts_with("claude-haiku") || lower.contains("-haiku") {
                if let Some(h) = &self.haiku_model {
                    return crate::desktop_apps::claude_desktop_models::strip_one_m(h)
                        .0
                        .to_string();
                }
            } else if lower == "opus" || lower.starts_with("claude-opus") || lower.contains("-opus")
            {
                if let Some(o) = &self.opus_model {
                    return crate::desktop_apps::claude_desktop_models::strip_one_m(o)
                        .0
                        .to_string();
                }
            } else if lower == "sonnet"
                || lower == "fable"
                || lower.starts_with("claude-sonnet")
                || lower.contains("-sonnet")
            {
                if let Some(s) = &self.sonnet_model {
                    return crate::desktop_apps::claude_desktop_models::strip_one_m(s)
                        .0
                        .to_string();
                }
            }
        }
        crate::desktop_apps::claude_desktop_models::strip_one_m(&self.model)
            .0
            .to_string()
    }

    /// All selectable model ids for this provider: `model` first (if non-empty),
    /// followed by `models` in order without duplicates.
    pub fn available_models(&self) -> Vec<String> {
        let mut out = Vec::new();
        let main = self.model.trim();
        if !main.is_empty() {
            out.push(main.to_string());
        }
        for m in &self.models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }
}

fn strip_effort_suffix(model: &str) -> &str {
    if let Some((base, suffix)) = model.rsplit_once(':') {
        if matches!(
            suffix.to_ascii_lowercase().as_str(),
            "none" | "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "auto"
        ) && !base.is_empty()
        {
            return base;
        }
    }
    model
}

/// A fillable template for a well-known provider, so the UI can offer a
/// quick pick instead of the user hand-typing `base_url`/model every time.
/// Intentionally small and hardcoded rather than a fetched provider
/// marketplace. `category`/`website_url` seed the same-named
/// `ProviderProfile` fields when a preset is chosen.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub base_url: &'static str,
    pub model_hint: &'static str,
    pub category: &'static str,
    pub website_url: &'static str,
    pub protocol: &'static str,
}

pub fn presets() -> Vec<ProviderPreset> {
    vec![
        ProviderPreset {
            name: "智谱 GLM",
            base_url: "https://open.bigmodel.cn/api/paas/v4",
            model_hint: "glm-4.6",
            category: "official",
            website_url: "https://open.bigmodel.cn/usercenter/apikeys",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "DeepSeek",
            base_url: "https://api.deepseek.com",
            model_hint: "deepseek-chat",
            category: "official",
            website_url: "https://platform.deepseek.com/api_keys",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "月之暗面 Kimi",
            base_url: "https://api.moonshot.cn/v1",
            model_hint: "moonshot-v1-8k",
            category: "official",
            website_url: "https://platform.moonshot.cn/console/api-keys",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "阿里云 Qwen (兼容模式)",
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
            model_hint: "qwen-plus",
            category: "official",
            website_url: "https://bailian.console.aliyun.com/?apiKey=1",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "火山方舟 (豆包)",
            base_url: "https://ark.cn-beijing.volces.com/api/v3",
            model_hint: "doubao-seed-1-6-250615",
            category: "official",
            website_url: "https://console.volcengine.com/ark/region:ark+cn-beijing/apiKey",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "硅基流动 SiliconFlow",
            base_url: "https://api.siliconflow.cn/v1",
            model_hint: "deepseek-ai/DeepSeek-V3",
            category: "aggregator",
            website_url: "https://cloud.siliconflow.cn/account/ak",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "OpenRouter",
            base_url: "https://openrouter.ai/api/v1",
            model_hint: "anthropic/claude-sonnet-4",
            category: "aggregator",
            website_url: "https://openrouter.ai/keys",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "Anthropic 官方 (原生透传)",
            base_url: "https://api.anthropic.com/v1",
            model_hint: "claude-sonnet-4-5",
            category: "official",
            website_url: "https://console.anthropic.com/settings/keys",
            protocol: "anthropic",
        },
        ProviderPreset {
            name: "OpenAI 官方 (Chat)",
            base_url: "https://api.openai.com/v1",
            model_hint: "gpt-4o",
            category: "official",
            website_url: "https://platform.openai.com/api-keys",
            protocol: "openai_chat",
        },
        ProviderPreset {
            name: "OpenAI 官方 (Responses 透传)",
            base_url: "https://api.openai.com/v1",
            model_hint: "gpt-5.3-codex",
            category: "official",
            website_url: "https://platform.openai.com/api-keys",
            protocol: "openai_responses",
        },
    ]
}

/// Which provider each CLI tool is currently pointed at. Absent/`None`
/// means that tool's config hasn't been assigned a provider yet. The
/// provider id is remembered even while `enabled` is off, so flipping the
/// switch back on doesn't require re-picking from the dropdown.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActiveSelection {
    #[serde(rename = "claude-code")]
    pub claude_code: Option<String>,
    pub codex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<String>,
    #[serde(default)]
    pub claude_desktop: DesktopSelection,
    #[serde(default)]
    pub deepseek_desktop: DesktopSelection,
    #[serde(default, skip_serializing_if = "ToolModelSelection::is_empty")]
    pub models: ToolModelSelection,
    #[serde(default)]
    pub enabled: EnabledFlags,
    /// When false (default, matching Magpie's `Always magpie` / gateway mode),
    /// Codex runs strictly on WireLoom's gateway without binding the user's
    /// personal ChatGPT account (`requires_openai_auth = false`). When true,
    /// WireLoom sets `requires_openai_auth = true` if `~/.codex/auth.json` has
    /// a ChatGPT sign-in so Codex Desktop keeps cloud chats/projects.
    #[serde(default, skip_serializing_if = "is_false")]
    pub codex_keep_chatgpt_auth: bool,
}

/// Per-tool model override chosen on the CLI / Desktop Management card
/// (magpie-style per-agent model dropdown). When absent/`None`, the tool falls
/// back to its active provider's default `model`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolModelSelection {
    #[serde(
        rename = "claude-code",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub claude_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<String>,
    #[serde(
        rename = "claude-desktop",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub claude_desktop: Option<String>,
    #[serde(
        rename = "deepseek-desktop",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub deepseek_desktop: Option<String>,
}

impl ToolModelSelection {
    pub fn is_empty(&self) -> bool {
        self.claude_code.is_none()
            && self.codex.is_none()
            && self.antigravity.is_none()
            && self.claude_desktop.is_none()
            && self.deepseek_desktop.is_none()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesktopSelection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub provider_id: Option<String>,
}

/// Whether the local proxy is actually wired into each tool's config right
/// now. Defaults to `true` for both — old `providers.json` files written
/// before this flag existed never had a way to be "disabled", so they
/// deserialize as fully enabled, matching their previous real behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnabledFlags {
    #[serde(rename = "claude-code", default = "default_true")]
    pub claude_code: bool,
    #[serde(default = "default_true")]
    pub codex: bool,
    #[serde(default = "default_true")]
    pub antigravity: bool,
}

impl Default for EnabledFlags {
    fn default() -> Self {
        Self {
            claude_code: true,
            codex: true,
            antigravity: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProvidersFile {
    #[serde(default)]
    providers: Vec<ProviderProfile>,
    #[serde(default)]
    active: ActiveSelection,
    /// Normalized `base_url` fingerprints of auto-discovered sources the user
    /// explicitly dismissed or deleted, so startup discovery never silently
    /// re-adds them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dismissed_discovery: Vec<String>,
}

/// Canonical deduplication key for a provider `base_url`.
///
/// Unifies `localhost` / `[::1]` / `0.0.0.0` to `127.0.0.1`, lowercases scheme
/// and host, trims trailing slashes, and collapses a bare `/v1` suffix so
/// `http://localhost:11434` and `http://127.0.0.1:11434/v1/` resolve to the
/// same fingerprint.
pub fn normalize_base_url_key(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_ascii_lowercase();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host_raw = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let host = match host_raw.as_str() {
        "localhost" | "::1" | "[::1]" | "0.0.0.0" => "127.0.0.1",
        other => other,
    };
    let port_part = match (scheme.as_str(), parsed.port()) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
        (_, Some(p)) => format!(":{p}"),
    };
    let mut path = parsed.path().trim_end_matches('/').to_string();
    if path.eq_ignore_ascii_case("/v1") {
        path.clear();
    }
    format!("{scheme}://{host}{port_part}{path}")
}

/// Returns `true` when `raw` points at a local loopback interface.
pub fn is_loopback_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    matches!(
        parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]" | "0.0.0.0")
    )
}

pub(crate) fn existing_provider_fingerprints_in(dir: &Path) -> anyhow::Result<HashSet<String>> {
    let file = load_file_in(dir)?;
    Ok(file
        .providers
        .iter()
        .map(|p| normalize_base_url_key(&p.base_url))
        .filter(|k| !k.is_empty())
        .collect())
}

pub(crate) fn dismissed_discovery_set_in(dir: &Path) -> anyhow::Result<HashSet<String>> {
    let file = load_file_in(dir)?;
    Ok(file.dismissed_discovery.into_iter().collect())
}

pub fn dismiss_discovered_source(fingerprint: &str) -> anyhow::Result<()> {
    dismiss_discovered_source_in(&crate::home_dir()?, fingerprint)
}

pub(crate) fn dismiss_discovered_source_in(dir: &Path, fingerprint: &str) -> anyhow::Result<()> {
    let key = normalize_base_url_key(fingerprint);
    if key.is_empty() {
        return Ok(());
    }
    let mut file = load_file_in(dir)?;
    if !file.dismissed_discovery.iter().any(|existing| existing == &key) {
        file.dismissed_discovery.push(key);
        save_file_in(dir, &file)?;
    }
    Ok(())
}

pub fn clear_dismissed_discovery() -> anyhow::Result<usize> {
    clear_dismissed_discovery_in(&crate::home_dir()?, None)
}

pub(crate) fn clear_dismissed_discovery_in(
    dir: &Path,
    only_fingerprint: Option<&str>,
) -> anyhow::Result<usize> {
    let mut file = load_file_in(dir)?;
    let before = file.dismissed_discovery.len();
    match only_fingerprint {
        Some(fp) => {
            let key = normalize_base_url_key(fp);
            file.dismissed_discovery.retain(|x| x != &key);
        }
        None => file.dismissed_discovery.clear(),
    }
    let removed = before.saturating_sub(file.dismissed_discovery.len());
    if removed > 0 {
        save_file_in(dir, &file)?;
    }
    Ok(removed)
}

/// Atomically imports one or more discovered providers, skipping any whose
/// normalized `base_url` already exists in `providers.json` (unless
/// `overwrite_existing` is true, in which case matching providers are upgraded
/// in place while preserving their `id` and active tool bindings).
pub fn import_discovered_providers(
    inputs: Vec<ProviderInput>,
) -> anyhow::Result<Vec<ProviderProfile>> {
    import_discovered_providers_in(&crate::home_dir()?, inputs, false)
}

pub fn upsert_discovered_providers(
    inputs: Vec<ProviderInput>,
) -> anyhow::Result<Vec<ProviderProfile>> {
    import_discovered_providers_in(&crate::home_dir()?, inputs, true)
}

pub(crate) fn import_discovered_providers_in(
    dir: &Path,
    inputs: Vec<ProviderInput>,
    overwrite_existing: bool,
) -> anyhow::Result<Vec<ProviderProfile>> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let mut file = load_file_in(dir)?;
    let mut existing: HashSet<String> = file
        .providers
        .iter()
        .map(|p| normalize_base_url_key(&p.base_url))
        .filter(|k| !k.is_empty())
        .collect();
    let mut affected = Vec::new();

    for input in inputs {
        let base_url = input.base_url.trim().to_string();
        let key = normalize_base_url_key(&base_url);
        if key.is_empty() {
            continue;
        }
        let proxy_url = normalize_proxy_url(&input.proxy_url)?;
        let haiku_model = normalize_model(input.haiku_model);
        let sonnet_model = normalize_model(input.sonnet_model);
        let opus_model = normalize_model(input.opus_model);
        let models = normalize_models(input.models);
        let main_model = if input.model.trim().is_empty() {
            models.first().cloned().unwrap_or_default()
        } else {
            input.model.trim().to_string()
        };

        if existing.contains(&key) {
            if !overwrite_existing {
                continue;
            }
            if let Some(entry) = file
                .providers
                .iter_mut()
                .find(|p| normalize_base_url_key(&p.base_url) == key)
            {
                if !input.name.trim().is_empty() {
                    entry.name = input.name.trim().to_string();
                }
                entry.base_url = base_url;
                let incoming_key = input.api_key.trim();
                if !incoming_key.is_empty()
                    && (entry.api_key.trim().is_empty()
                        || entry.api_key == "local-managed"
                        || incoming_key != "local-managed")
                {
                    entry.api_key = incoming_key.to_string();
                }
                if !main_model.is_empty() {
                    entry.model = main_model.clone();
                }
                if haiku_model.is_some() {
                    entry.haiku_model = haiku_model.clone();
                }
                if sonnet_model.is_some() {
                    entry.sonnet_model = sonnet_model.clone();
                }
                if opus_model.is_some() {
                    entry.opus_model = opus_model.clone();
                }
                if !models.is_empty() {
                    let mut merged_models = models.clone();
                    for old in &entry.models {
                        let (bare, _) =
                            crate::desktop_apps::claude_desktop_models::strip_one_m(old);
                        if !merged_models.iter().any(|m| {
                            crate::desktop_apps::claude_desktop_models::strip_one_m(m).0 == bare
                        }) {
                            merged_models.push(old.clone());
                        }
                    }
                    entry.models = normalize_models(merged_models);
                }
                let mut merged_meta = entry.model_meta.clone();
                for (k, v) in input.model_meta {
                    if !v.is_empty() {
                        merged_meta.insert(k, v);
                    }
                }
                entry.model_meta = normalize_model_meta(
                    merged_meta,
                    &entry.model,
                    &entry.haiku_model,
                    &entry.sonnet_model,
                    &entry.opus_model,
                    &entry.models,
                );
                if !input.category.trim().is_empty() {
                    entry.category = input.category;
                }
                if !input.website_url.trim().is_empty() {
                    entry.website_url = input.website_url;
                }
                if !input.notes.trim().is_empty() {
                    entry.notes = input.notes;
                }
                entry.protocol = normalize_protocol(&input.protocol);
                if !proxy_url.is_empty() {
                    entry.proxy_url = proxy_url;
                }
                file.dismissed_discovery.retain(|x| x != &key);
                affected.push(entry.clone());
            }
            continue;
        }

        existing.insert(key.clone());
        let model_meta = normalize_model_meta(
            input.model_meta,
            &main_model,
            &haiku_model,
            &sonnet_model,
            &opus_model,
            &models,
        );
        let profile = ProviderProfile {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: if input.name.trim().is_empty() {
                base_url.clone()
            } else {
                input.name.trim().to_string()
            },
            base_url,
            api_key: if input.api_key.trim().is_empty() {
                "local-managed".to_string()
            } else {
                input.api_key.trim().to_string()
            },
            model: main_model,
            haiku_model,
            sonnet_model,
            opus_model,
            models,
            model_meta,
            auto_sync_models: input.auto_sync_models.unwrap_or(true),
            category: input.category,
            website_url: input.website_url,
            notes: input.notes,
            protocol: normalize_protocol(&input.protocol),
            proxy_url,
        };
        file.dismissed_discovery.retain(|x| x != &key);
        file.providers.push(profile.clone());
        affected.push(profile);
    }

    if !affected.is_empty() {
        save_file_in(dir, &file)?;
    }
    Ok(affected)
}

fn providers_file_path_in(dir: &Path) -> PathBuf {
    dir.join("providers.json")
}

fn load_file_in(dir: &Path) -> anyhow::Result<ProvidersFile> {
    let path = providers_file_path_in(dir);
    if !path.exists() {
        return Ok(ProvidersFile::default());
    }
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// Writes via a temp-file-then-rename so a crash or power loss mid-write
/// can never leave `providers.json` truncated/corrupted — the rename is
/// atomic on both Windows and POSIX filesystems.
fn save_file_in(dir: &Path, file: &ProvidersFile) -> anyhow::Result<()> {
    let path = providers_file_path_in(dir);
    let mut tmp_path = path.clone();
    tmp_path.set_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(file)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

fn load_file() -> anyhow::Result<ProvidersFile> {
    load_file_in(&crate::home_dir()?)
}

pub fn list_providers() -> anyhow::Result<Vec<ProviderProfile>> {
    Ok(load_file()?.providers)
}

/// Reachability check for a provider's endpoint, modeled after cc-switch's
/// "stream check": issues a cheap `GET {base_url}/models` (the standard
/// OpenAI-compatible listing route — free, unlike a chat completion) with
/// the key, and returns the round-trip latency in milliseconds. Any non-2xx
/// or transport failure surfaces as an error string the UI shows verbatim.
pub async fn test_connection(base_url: &str, api_key: &str) -> anyhow::Result<u128> {
    test_connection_with_protocol(base_url, api_key, ProviderProtocol::OpenAiChat).await
}

pub async fn test_connection_with_protocol(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
) -> anyhow::Result<u128> {
    test_connection_with_options(base_url, api_key, protocol, None).await
}

pub async fn test_connection_with_options(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<u128> {
    let start = std::time::Instant::now();
    models_endpoint_response(base_url, api_key, protocol, proxy_url).await?;
    Ok(start.elapsed().as_millis())
}

/// The model ids `GET {base_url}/models` advertises, ready to be saved on a
/// provider. Tolerant about the response shape (some gateways return bare
/// strings, some use `name`/`model` instead of `id`, some report the context
/// window as `max_input_tokens` and others as `context_length`), because this
/// list is what the user then ticks for Claude Desktop.
///
/// A model that declares a 1M-token context window keeps the `[1m]` suffix
/// Claude Code's settings already use; the Desktop route table reads that
/// suffix back as `supports1m`.
pub async fn fetch_models(base_url: &str, api_key: &str) -> anyhow::Result<Vec<String>> {
    fetch_models_with_protocol(base_url, api_key, ProviderProtocol::OpenAiChat).await
}

pub async fn fetch_models_with_protocol(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
) -> anyhow::Result<Vec<String>> {
    fetch_models_with_options(base_url, api_key, protocol, None).await
}

pub async fn fetch_models_with_options(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let catalog = fetch_models_catalog_with_options(base_url, api_key, protocol, proxy_url).await?;
    Ok(catalog.into_iter().map(|m| m.id).collect())
}

pub async fn fetch_models_catalog_with_options(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<Vec<FetchedModel>> {
    let resp = models_endpoint_response(base_url, api_key, protocol, proxy_url).await?;
    let body: serde_json::Value = resp.json().await.context("模型列表响应不是合法 JSON")?;
    parse_models_catalog_value(&body)
}

async fn models_endpoint_response(
    base_url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<reqwest::Response> {
    let trimmed = base_url.trim_end_matches('/');
    let primary_url = if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else if reqwest::Url::parse(trimmed)
        .ok()
        .is_some_and(|u| u.path().is_empty() || u.path() == "/")
    {
        format!("{trimmed}/v1/models")
    } else {
        format!("{trimmed}/models")
    };
    match models_response(&primary_url, api_key, protocol, proxy_url).await {
        Ok(r) => Ok(r),
        Err(first_err) if !trimmed.ends_with("/models") => {
            let fallback_url = if let Some(root) = primary_url.strip_suffix("/v1/models") {
                format!("{root}/models")
            } else if !trimmed.ends_with("/v1") {
                format!("{trimmed}/v1/models")
            } else {
                return Err(first_err);
            };
            models_response(&fallback_url, api_key, protocol, proxy_url)
                .await
                .map_err(|_| first_err)
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn parse_models_catalog_value(
    body: &serde_json::Value,
) -> anyhow::Result<Vec<FetchedModel>> {
    let entries = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| body.as_array())
        .context("模型列表响应缺少 data 数组")?;
    let raw_items: Vec<FetchedModel> = entries
        .iter()
        .filter_map(advertised_model_entry)
        .collect();
    anyhow::ensure!(!raw_items.is_empty(), "供应商没有返回任何模型");

    let bare_set: HashSet<String> = raw_items
        .iter()
        .map(|m| {
            crate::desktop_apps::claude_desktop_models::strip_one_m(m.id.trim())
                .0
                .to_string()
        })
        .filter(|m| !m.is_empty() && !m.starts_with("anthropic/"))
        .collect();

    let mut out: Vec<FetchedModel> = Vec::new();
    for item in raw_items {
        let model = item.id.trim();
        if model.is_empty() || out.iter().any(|kept| kept.id == model) {
            continue;
        }
        let (bare, _) = crate::desktop_apps::claude_desktop_models::strip_one_m(model);
        if let Some(unprefixed) = bare.strip_prefix("anthropic/") {
            if bare_set.contains(unprefixed) {
                continue;
            }
        }
        if out.len() == MAX_MODELS {
            break;
        }
        out.push(FetchedModel {
            id: model.to_string(),
            meta: item.meta,
        });
    }
    Ok(out)
}

/// `(id, supports_1m)` for one `/models` entry, or `None` when it carries no
/// usable id.
#[cfg(test)]
fn advertised_model(entry: &serde_json::Value) -> Option<String> {
    advertised_model_entry(entry).map(|item| item.id)
}

fn advertised_model_entry(entry: &serde_json::Value) -> Option<FetchedModel> {
    if let Some(id) = entry.as_str() {
        return advertised_id(id, false).map(|id| FetchedModel {
            id,
            meta: ModelMetadata::default(),
        });
    }
    let raw_id = ["id", "name", "model"]
        .iter()
        .find_map(|key| entry.get(key).and_then(serde_json::Value::as_str))?;
    let context_length = extract_context_length(entry);
    let one_m = entry
        .get("supports_1m")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || entry
            .get("supports1m")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        || context_length >= Some(1_000_000);
    let id = advertised_id(raw_id, one_m)?;
    let meta = extract_model_metadata(entry, raw_id.trim(), &id, context_length);
    Some(FetchedModel { id, meta })
}

fn advertised_id(id: &str, supports_1m: bool) -> Option<String> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let (base, already_marked) = crate::desktop_apps::claude_desktop_models::strip_one_m(id);
    Some(match supports_1m || already_marked {
        true => format!("{base}[1m]"),
        false => base.to_string(),
    })
}

fn json_non_empty_str<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn json_u64(val: &serde_json::Value, key: &str) -> Option<u64> {
    let v = val.get(key)?;
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn json_f64(val: &serde_json::Value, key: &str) -> Option<f64> {
    let v = val.get(key)?;
    value_to_f64(v)
}

fn value_to_f64(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_u64().map(|n| n as f64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|f| f.is_finite())
}

fn extract_context_length(entry: &serde_json::Value) -> Option<u64> {
    for key in [
        "context_length",
        "max_input_tokens",
        "context_window",
        "max_context_tokens",
    ] {
        if let Some(n) = json_u64(entry, key).filter(|n| *n > 0) {
            return Some(n);
        }
    }
    entry
        .get("top_provider")
        .and_then(|tp| json_u64(tp, "context_length"))
        .filter(|n| *n > 0)
}

fn extract_max_output_tokens(entry: &serde_json::Value) -> Option<u64> {
    for key in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
        if let Some(n) = json_u64(entry, key).filter(|n| *n > 0) {
            return Some(n);
        }
    }
    entry
        .get("top_provider")
        .and_then(|tp| json_u64(tp, "max_completion_tokens"))
        .filter(|n| *n > 0)
}

fn cap_supported(caps: &serde_json::Value, key: &str) -> bool {
    let Some(v) = caps.get(key) else {
        return false;
    };
    v.as_bool() == Some(true)
        || v.get("supported").and_then(serde_json::Value::as_bool) == Some(true)
}

fn array_contains_any(val: Option<&serde_json::Value>, needles: &[&str]) -> bool {
    let Some(arr) = val.and_then(serde_json::Value::as_array) else {
        return false;
    };
    arr.iter().any(|item| {
        item.as_str().is_some_and(|s| {
            let low = s.trim().to_ascii_lowercase();
            needles.iter().any(|needle| low.contains(needle))
        })
    })
}

fn extract_supports_vision(entry: &serde_json::Value) -> bool {
    for key in [
        "supports_vision",
        "vision",
        "supports_image",
        "supports_images",
        "image_input",
        "multimodal",
    ] {
        if entry.get(key).and_then(serde_json::Value::as_bool) == Some(true) {
            return true;
        }
    }
    if let Some(caps) = entry.get("capabilities") {
        if cap_supported(caps, "vision")
            || cap_supported(caps, "image")
            || cap_supported(caps, "images")
            || cap_supported(caps, "image_input")
            || array_contains_any(Some(caps), &["image", "vision", "multimodal"])
        {
            return true;
        }
    }
    if array_contains_any(entry.get("input_modalities"), &["image", "vision"])
        || array_contains_any(entry.get("modalities"), &["image", "vision"])
        || array_contains_any(entry.get("supported_modalities"), &["image", "vision"])
    {
        return true;
    }
    if let Some(arch) = entry.get("architecture") {
        if array_contains_any(arch.get("input_modalities"), &["image", "vision"]) {
            return true;
        }
        if arch
            .get("modality")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|m| m.to_ascii_lowercase().contains("image"))
        {
            return true;
        }
    }
    false
}

fn extract_supports_reasoning(entry: &serde_json::Value) -> bool {
    for key in [
        "reasoning",
        "supports_reasoning",
        "thinking",
        "supports_thinking",
    ] {
        if entry.get(key).and_then(serde_json::Value::as_bool) == Some(true) {
            return true;
        }
    }
    if let Some(caps) = entry.get("capabilities") {
        if cap_supported(caps, "reasoning")
            || cap_supported(caps, "thinking")
            || array_contains_any(Some(caps), &["reasoning", "thinking"])
        {
            return true;
        }
    }
    if entry
        .get("supported_reasoning_levels")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    array_contains_any(entry.get("supported_parameters"), &["reasoning"])
}

fn format_compact_number(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    let rounded = if v.abs() >= 100.0 {
        (v * 10.0).round() / 10.0
    } else if v.abs() >= 1.0 {
        (v * 100.0).round() / 100.0
    } else {
        (v * 1000.0).round() / 1000.0
    };
    let s = if rounded.fract().abs() < 1e-9 {
        format!("{rounded:.0}")
    } else {
        let formatted = format!("{rounded:.3}");
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    };
    if s == "-0" {
        "0".to_string()
    } else {
        s
    }
}

fn format_discount_value(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(num) = trimmed.parse::<f64>() {
            return format_discount_num(num);
        }
        if let Some(pct_str) = trimmed.strip_suffix('%') {
            if let Ok(pct) = pct_str.trim().parse::<f64>() {
                if pct > 0.0 && pct < 100.0 {
                    return format_discount_num(pct / 10.0);
                }
            }
        }
        return Some(trimmed.to_string());
    }
    value_to_f64(v).and_then(format_discount_num)
}

fn format_discount_num(num: f64) -> Option<String> {
    if !num.is_finite() || num <= 0.0 {
        return None;
    }
    let zhe = if num < 1.0 {
        num * 10.0
    } else if num < 10.0 {
        num
    } else if num < 100.0 {
        num / 10.0
    } else {
        return None;
    };
    if (zhe - 10.0).abs() < 1e-6 || zhe <= 0.0 || zhe >= 10.0 {
        return None;
    }
    Some(format!("{}折", format_compact_number(zhe)))
}

fn extract_discount_label(entry: &serde_json::Value) -> Option<String> {
    for key in ["discount_label", "discount_text", "promo_label"] {
        if let Some(s) = json_non_empty_str(entry, key) {
            return Some(s.to_string());
        }
    }
    for container in [
        Some(entry),
        entry.get("pricing"),
        entry.get("billing"),
        entry.get("price"),
    ]
    .into_iter()
    .flatten()
    {
        for key in ["discount", "discount_rate"] {
            if let Some(val) = container.get(key) {
                if let Some(label) = format_discount_value(val) {
                    return Some(label);
                }
            }
        }
    }
    None
}

fn detect_currency_symbol(entry: &serde_json::Value, pricing_obj: Option<&serde_json::Value>) -> &'static str {
    for container in [pricing_obj, Some(entry)].into_iter().flatten() {
        if let Some(cur) = json_non_empty_str(container, "currency") {
            let up = cur.to_ascii_uppercase();
            if up == "CNY" || up == "RMB" || cur.contains('¥') || cur.contains('￥') {
                return "¥";
            }
            if up == "EUR" || cur.contains('€') {
                return "€";
            }
            if up == "USD" || cur.contains('$') {
                return "$";
            }
        }
    }
    "$"
}

fn normalize_price_to_per_million(val: f64, key: &str, unit_hint: Option<&str>) -> Option<f64> {
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    if val == 0.0 {
        return Some(0.0);
    }
    let key_low = key.to_ascii_lowercase();
    if key_low.contains("per_million") || key_low.contains("per_1m") || key_low.contains("_1m") {
        return Some(val);
    }
    if key_low.contains("per_1k") || key_low.contains("_1k") || key_low.contains("per_thousand") {
        return Some(val * 1000.0);
    }
    if key_low.contains("per_token") {
        return Some(val * 1_000_000.0);
    }
    if let Some(u) = unit_hint.map(|s| s.to_ascii_lowercase()) {
        if u.contains("1m") || u.contains("million") {
            return Some(val);
        }
        if u.contains("1k") || u.contains("thousand") {
            return Some(val * 1000.0);
        }
        if u.contains("token") {
            return Some(val * 1_000_000.0);
        }
    }
    // OpenRouter / LiteLLM report USD per single token (e.g. 0.000003 = $3 / 1M).
    // Even $1000 / 1M is 0.001 per token, whereas per-1M prices are >= 0.01.
    if val < 0.005 {
        Some(val * 1_000_000.0)
    } else {
        Some(val)
    }
}

fn find_price_per_million(
    container: &serde_json::Value,
    keys: &[&str],
    unit_hint: Option<&str>,
) -> Option<f64> {
    for key in keys {
        if let Some(raw) = json_f64(container, key) {
            if let Some(norm) = normalize_price_to_per_million(raw, key, unit_hint) {
                return Some(norm);
            }
        }
    }
    None
}

fn extract_billing(entry: &serde_json::Value) -> (Option<String>, Option<String>) {
    // 1. Explicit pre-formatted billing label from upstream.
    for key in ["billing_label", "price_label", "cost_label", "rate_label"] {
        if let Some(label) = json_non_empty_str(entry, key) {
            let detail = json_non_empty_str(entry, "billing_detail")
                .or_else(|| json_non_empty_str(entry, "price_detail"))
                .map(str::to_string);
            return (Some(label.to_string()), detail);
        }
    }

    // 2. OneAPI / NewAPI pay-per-call (`quota_type == 1` + `model_price`).
    if json_u64(entry, "quota_type") == Some(1) {
        if let Some(price) = json_f64(entry, "model_price").filter(|p| *p >= 0.0) {
            if price == 0.0 {
                return (Some("免费".to_string()), Some("按次计费 · 免费".to_string()));
            }
            let sym = detect_currency_symbol(entry, None);
            let label = format!("{sym}{}/次", format_compact_number(price));
            return (Some(label.clone()), Some(format!("按次计费 {label}")));
        }
    }

    // 3. Multiplier / ratio fields (OneAPI, NewAPI, enterprise gateways).
    let containers = [
        Some(entry),
        entry.get("billing"),
        entry.get("pricing"),
        entry.get("price"),
        entry.get("cost"),
    ];
    for container in containers.into_iter().flatten() {
        for key in [
            "multiplier",
            "billing_multiplier",
            "credit_multiplier",
            "cost_multiplier",
            "model_ratio",
            "price_ratio",
            "ratio",
            "rate",
        ] {
            let Some(val) = container.get(key) else {
                continue;
            };
            if let Some(s) = val.as_str() {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(num) = trimmed.trim_end_matches(['x', 'X', '倍']).trim().parse::<f64>() {
                    if num.is_finite() && num >= 0.0 {
                        return format_multiplier_billing(num, container, entry);
                    }
                }
                return (Some(trimmed.to_string()), Some(format!("计费倍率 {trimmed}")));
            }
            if let Some(num) = value_to_f64(val).filter(|n| *n >= 0.0) {
                return format_multiplier_billing(num, container, entry);
            }
        }
    }

    // 4. Token pricing objects (OpenRouter, LiteLLM, SiliconFlow, etc.).
    let pricing_obj = entry
        .get("pricing")
        .or_else(|| entry.get("price"))
        .or_else(|| entry.get("billing"))
        .or_else(|| entry.get("cost"))
        .filter(|v| v.is_object());
    let price_source = pricing_obj.unwrap_or(entry);
    let unit_hint = json_non_empty_str(price_source, "unit")
        .or_else(|| json_non_empty_str(entry, "price_unit"));
    let input_price = find_price_per_million(
        price_source,
        &[
            "prompt",
            "input",
            "input_price",
            "prompt_price",
            "input_per_million",
            "prompt_per_million",
            "input_per_1m",
            "input_per_1k",
            "input_cost_per_token",
        ],
        unit_hint,
    );
    let output_price = find_price_per_million(
        price_source,
        &[
            "completion",
            "output",
            "output_price",
            "completion_price",
            "output_per_million",
            "completion_per_million",
            "output_per_1m",
            "output_per_1k",
            "output_cost_per_token",
        ],
        unit_hint,
    );
    let cache_read_price = find_price_per_million(
        price_source,
        &[
            "input_cache_read",
            "cache_read",
            "cached_input",
            "cache_read_per_million",
        ],
        unit_hint,
    );

    if input_price.is_some() || output_price.is_some() {
        let sym = detect_currency_symbol(entry, pricing_obj);
        let in_zero = input_price.is_none_or(|v| v == 0.0);
        let out_zero = output_price.is_none_or(|v| v == 0.0);
        if in_zero && out_zero {
            return (Some("免费".to_string()), Some("上游标注免费".to_string()));
        }
        let label = match (input_price, output_price) {
            (Some(i), Some(o)) => {
                format!(
                    "{sym}{} / {sym}{}",
                    format_compact_number(i),
                    format_compact_number(o)
                )
            }
            (Some(i), None) => format!("{sym}{}/1M", format_compact_number(i)),
            (None, Some(o)) => format!("{sym}{}/1M", format_compact_number(o)),
            (None, None) => unreachable!(),
        };
        let mut parts = Vec::new();
        if let Some(i) = input_price {
            parts.push(format!("输入 {sym}{}/1M", format_compact_number(i)));
        }
        if let Some(o) = output_price {
            parts.push(format!("输出 {sym}{}/1M", format_compact_number(o)));
        }
        if let Some(c) = cache_read_price.filter(|v| *v > 0.0) {
            parts.push(format!("缓存读取 {sym}{}/1M", format_compact_number(c)));
        }
        return (Some(label), Some(parts.join(" · ")));
    }

    (None, None)
}

fn format_multiplier_billing(
    multiplier: f64,
    container: &serde_json::Value,
    entry: &serde_json::Value,
) -> (Option<String>, Option<String>) {
    if multiplier == 0.0 {
        return (Some("免费".to_string()), Some("计费倍率 0x（免费）".to_string()));
    }
    let label = format!("{}x", format_compact_number(multiplier));
    let completion_ratio = json_f64(container, "completion_ratio")
        .or_else(|| json_f64(entry, "completion_ratio"))
        .filter(|r| *r > 0.0);
    let detail = match completion_ratio {
        Some(cr) => format!("计费倍率 {label} · 补全倍率 {}x", format_compact_number(cr)),
        None => format!("计费倍率 {label}"),
    };
    (Some(label), Some(detail))
}

fn extract_model_metadata(
    entry: &serde_json::Value,
    raw_id: &str,
    normalized_id: &str,
    context_length: Option<u64>,
) -> ModelMetadata {
    let display_name = ["display_name", "label", "title", "name"]
        .iter()
        .find_map(|key| json_non_empty_str(entry, key))
        .filter(|name| *name != raw_id && *name != normalized_id)
        .map(str::to_string);

    let vendor = [
        "vendor",
        "provider",
        "manufacturer",
        "brand",
        "owned_by",
        "company",
        "organization",
        "author",
    ]
    .iter()
    .find_map(|key| json_non_empty_str(entry, key))
    .filter(|v| {
        !matches!(
            v.to_ascii_lowercase().as_str(),
            "system"
                | "organization-owner"
                | "default"
                | "unknown"
                | "custom"
                | "user"
                | "proxy"
                | "gateway"
                | "model"
                | "llm"
                | "api"
                | "one-api"
                | "new-api"
        )
    })
    .map(str::to_string);

    let group = ["group", "category", "model_type", "tier"]
        .iter()
        .find_map(|key| json_non_empty_str(entry, key))
        .map(str::to_string);

    let max_output_tokens = extract_max_output_tokens(entry);
    let supports_vision = extract_supports_vision(entry);
    let supports_reasoning = extract_supports_reasoning(entry);
    let (billing_label, billing_detail) = extract_billing(entry);
    let discount_label = extract_discount_label(entry);
    let description = json_non_empty_str(entry, "description").map(|d| {
        let mut s: String = d.chars().take(180).collect();
        if d.chars().count() > 180 {
            s.push('…');
        }
        s
    });

    let mut tags: Vec<String> = Vec::new();
    for key in ["tags", "badges"] {
        if let Some(arr) = entry.get(key).and_then(serde_json::Value::as_array) {
            for item in arr {
                if let Some(t) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if tags.len() < 6 && !tags.iter().any(|existing| existing == t) {
                        tags.push(t.to_string());
                    }
                }
            }
        }
    }
    if (entry.get("is_private").and_then(serde_json::Value::as_bool) == Some(true)
        || entry.get("private").and_then(serde_json::Value::as_bool) == Some(true))
        && !tags.iter().any(|t| t == "私有")
    {
        tags.push("私有".to_string());
    }
    if entry.get("is_official").and_then(serde_json::Value::as_bool) == Some(true)
        && !tags.iter().any(|t| t == "官方")
    {
        tags.push("官方".to_string());
    }

    ModelMetadata {
        display_name,
        vendor,
        group,
        context_length,
        max_output_tokens,
        supports_vision,
        supports_reasoning,
        billing_label,
        billing_detail,
        discount_label,
        description,
        tags,
    }
}

/// Shared request for both `test_connection` and `fetch_models` so the
/// timeout, bearer auth and error text live in one place. The body is left
/// unread — callers decide whether they need it.
async fn models_response(
    url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<reqwest::Response> {
    let client = build_http_client_for_url(url, proxy_url, Some(std::time::Duration::from_secs(12)))?;
    let mut req = client.get(url);
    if !api_key.is_empty() {
        match protocol {
            ProviderProtocol::Anthropic => {
                req = req
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01");
            }
            ProviderProtocol::OpenAiChat | ProviderProtocol::OpenAiResponses => {
                req = req.bearer_auth(api_key);
            }
        }
    }
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(200).collect();
        let lower = body.to_ascii_lowercase();
        if status == reqwest::StatusCode::NOT_FOUND
            && (lower.contains("models endpoint is not available")
                || lower.contains("\"not_available\""))
        {
            anyhow::bail!(
                "上游代理未开启模型列表接口（HTTP 404: Models endpoint is not available）。\
                若使用 CodeMaker Hub，请在其设置中关闭模型接口过滤（modelsEndpointFilterEnabled）或升级至新版；\
                也可在「供应商配置 → 编辑」中手动添加模型名。"
            );
        }
        anyhow::bail!("HTTP {} {}", status.as_u16(), snippet.trim());
    }
    Ok(resp)
}

pub fn active_selection() -> anyhow::Result<ActiveSelection> {
    Ok(load_file()?.active)
}

pub fn desktop_provider() -> anyhow::Result<Option<ProviderProfile>> {
    let file = load_file()?;
    if !file.active.claude_desktop.enabled {
        return Ok(None);
    }
    Ok(selected_desktop_provider(file))
}

fn selected_desktop_provider(file: ProvidersFile) -> Option<ProviderProfile> {
    let id = file.active.claude_desktop.provider_id.as_deref()?;
    let chosen = file.active.models.claude_desktop.clone();
    file.providers
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| apply_tool_model(p, "claude-desktop", chosen))
}

pub fn desktop_selected_provider() -> anyhow::Result<Option<ProviderProfile>> {
    Ok(selected_desktop_provider(load_file()?))
}

pub fn preview_desktop_provider(provider_id: Option<&str>) -> anyhow::Result<ProviderProfile> {
    let file = load_file()?;
    let id = provider_id
        .or(file.active.claude_desktop.provider_id.as_deref())
        .ok_or_else(|| anyhow::anyhow!("请先为 Claude Desktop 选择一个供应商"))?;
    let chosen = file.active.models.claude_desktop.clone();
    file.providers
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| apply_tool_model(p, "claude-desktop", chosen))
        .ok_or_else(|| anyhow::anyhow!("未找到所选供应商"))
}

pub fn set_desktop_provider(provider_id: &str, enabled: bool) -> anyhow::Result<ProviderProfile> {
    let mut file = load_file()?;
    let provider = file
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("未找到所选供应商"))?
        .clone();
    let changed_provider = file.active.claude_desktop.provider_id.as_deref() != Some(provider_id);
    file.active.claude_desktop = DesktopSelection {
        enabled,
        provider_id: Some(provider_id.to_owned()),
    };
    let available = provider.available_models();
    if changed_provider
        && file
            .active
            .models
            .claude_desktop
            .as_ref()
            .is_some_and(|m| !available.iter().any(|a| a == m))
    {
        file.active.models.claude_desktop = None;
    }
    let chosen = file.active.models.claude_desktop.clone();
    save_file_in(&crate::home_dir()?, &file)?;
    Ok(apply_tool_model(provider, "claude-desktop", chosen))
}

pub fn disable_desktop() -> anyhow::Result<()> {
    let mut file = load_file()?;
    file.active.claude_desktop.enabled = false;
    save_file_in(&crate::home_dir()?, &file)
}

pub fn deepseek_provider() -> anyhow::Result<Option<ProviderProfile>> {
    let file = load_file()?;
    if !file.active.deepseek_desktop.enabled {
        return Ok(None);
    }
    let Some(id) = file.active.deepseek_desktop.provider_id.as_deref() else {
        return Ok(None);
    };
    let chosen = file.active.models.deepseek_desktop.clone();
    Ok(file
        .providers
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| apply_tool_model(p, "deepseek-desktop", chosen)))
}

pub fn preview_deepseek_provider(provider_id: Option<&str>) -> anyhow::Result<ProviderProfile> {
    let file = load_file()?;
    let id = provider_id
        .or(file.active.deepseek_desktop.provider_id.as_deref())
        .ok_or_else(|| anyhow::anyhow!("请先为 DeepSeek Harness 选择一个供应商"))?;
    let chosen = file.active.models.deepseek_desktop.clone();
    file.providers
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| apply_tool_model(p, "deepseek-desktop", chosen))
        .ok_or_else(|| anyhow::anyhow!("未找到所选供应商"))
}

pub fn set_deepseek_provider(provider_id: &str, enabled: bool) -> anyhow::Result<ProviderProfile> {
    let mut file = load_file()?;
    let provider = file
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("未找到所选供应商"))?
        .clone();
    let changed_provider =
        file.active.deepseek_desktop.provider_id.as_deref() != Some(provider_id);
    file.active.deepseek_desktop = DesktopSelection {
        enabled,
        provider_id: Some(provider_id.to_owned()),
    };
    let available = provider.available_models();
    if changed_provider
        && file
            .active
            .models
            .deepseek_desktop
            .as_ref()
            .is_some_and(|m| !available.iter().any(|a| a == m))
    {
        file.active.models.deepseek_desktop = None;
    }
    let chosen = file.active.models.deepseek_desktop.clone();
    save_file_in(&crate::home_dir()?, &file)?;
    Ok(apply_tool_model(provider, "deepseek-desktop", chosen))
}

pub fn disable_deepseek() -> anyhow::Result<()> {
    let mut file = load_file()?;
    file.active.deepseek_desktop.enabled = false;
    save_file_in(&crate::home_dir()?, &file)
}

fn active_id_for(active: &ActiveSelection, tool_id: &str) -> Option<String> {
    match tool_id {
        "claude-code" => active.claude_code.clone(),
        "codex" => active.codex.clone(),
        "antigravity" => active.antigravity.clone(),
        "claude-desktop" => active.claude_desktop.provider_id.clone(),
        "deepseek-desktop" => active.deepseek_desktop.provider_id.clone(),
        _ => None,
    }
}

fn tool_model_for(active: &ActiveSelection, tool_id: &str) -> Option<String> {
    match tool_id {
        "claude-code" => active.models.claude_code.clone(),
        "codex" => active.models.codex.clone(),
        "antigravity" => active.models.antigravity.clone(),
        "claude-desktop" => active.models.claude_desktop.clone(),
        "deepseek-desktop" => active.models.deepseek_desktop.clone(),
        _ => None,
    }
}

fn apply_tool_model(
    mut profile: ProviderProfile,
    tool_id: &str,
    chosen: Option<String>,
) -> ProviderProfile {
    let available = profile.available_models();
    let effective = chosen
        .filter(|m| {
            !m.trim().is_empty() && (available.is_empty() || available.iter().any(|a| a == m.trim()))
        })
        .unwrap_or_else(|| profile.model.clone());
    let orig_main = profile.model.trim().to_string();
    profile.model = effective.clone();
    if !orig_main.is_empty() && !profile.models.iter().any(|m| m.trim() == orig_main) {
        profile.models.insert(0, orig_main);
    }
    if tool_id == "claude-code"
        && profile.haiku_model.is_none()
        && profile.sonnet_model.is_none()
        && profile.opus_model.is_none()
    {
        profile.haiku_model = Some(effective.clone());
        profile.sonnet_model = Some(effective.clone());
        profile.opus_model = Some(effective);
    }
    profile
}

fn enabled_for(active: &ActiveSelection, tool_id: &str) -> bool {
    match tool_id {
        "claude-code" => active.enabled.claude_code,
        "codex" => active.enabled.codex,
        "antigravity" => active.enabled.antigravity,
        "claude-desktop" => active.claude_desktop.enabled,
        "deepseek-desktop" => active.deepseek_desktop.enabled,
        _ => false,
    }
}

/// Resolves the provider a given tool (`"claude-code"` | `"codex"`) is
/// currently active for, if any. Returns `None` while the tool's switch is
/// turned off, even if a provider is still remembered for it.
pub fn active_provider_for(tool_id: &str) -> anyhow::Result<Option<ProviderProfile>> {
    active_provider_for_in(&crate::home_dir()?, tool_id)
}

fn active_provider_for_in(dir: &Path, tool_id: &str) -> anyhow::Result<Option<ProviderProfile>> {
    let file = load_file_in(dir)?;
    if !enabled_for(&file.active, tool_id) {
        return Ok(None);
    }
    let Some(id) = active_id_for(&file.active, tool_id) else {
        return Ok(None);
    };
    let chosen = tool_model_for(&file.active, tool_id);
    Ok(file
        .providers
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| apply_tool_model(p, tool_id, chosen)))
}

pub fn add_provider(input: ProviderInput) -> anyhow::Result<ProviderProfile> {
    add_provider_in(&crate::home_dir()?, input)
}

fn add_provider_in(dir: &Path, input: ProviderInput) -> anyhow::Result<ProviderProfile> {
    let proxy_url = normalize_proxy_url(&input.proxy_url)?;
    let mut file = load_file_in(dir)?;
    let haiku_model = normalize_model(input.haiku_model);
    let sonnet_model = normalize_model(input.sonnet_model);
    let opus_model = normalize_model(input.opus_model);
    let models = normalize_models(input.models);
    let model_meta = normalize_model_meta(
        input.model_meta,
        &input.model,
        &haiku_model,
        &sonnet_model,
        &opus_model,
        &models,
    );
    let profile = ProviderProfile {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name: input.name,
        base_url: input.base_url,
        api_key: input.api_key,
        model: input.model,
        haiku_model,
        sonnet_model,
        opus_model,
        models,
        model_meta,
        auto_sync_models: input.auto_sync_models.unwrap_or(true),
        category: input.category,
        website_url: input.website_url,
        notes: input.notes,
        protocol: normalize_protocol(&input.protocol),
        proxy_url,
    };
    let fp = normalize_base_url_key(&profile.base_url);
    if !fp.is_empty() {
        file.dismissed_discovery.retain(|x| x != &fp);
    }
    file.providers.push(profile.clone());
    save_file_in(dir, &file)?;
    Ok(profile)
}

pub fn update_provider(id: &str, input: ProviderInput) -> anyhow::Result<ProviderProfile> {
    update_provider_in(&crate::home_dir()?, id, input)
}

fn update_provider_in(
    dir: &Path,
    id: &str,
    input: ProviderInput,
) -> anyhow::Result<ProviderProfile> {
    let proxy_url = normalize_proxy_url(&input.proxy_url)?;
    let mut file = load_file_in(dir)?;
    let entry = file
        .providers
        .iter_mut()
        .find(|p| p.id == id)
        .ok_or_else(|| anyhow::anyhow!("provider not found: {id}"))?;
    let haiku_model = normalize_model(input.haiku_model);
    let sonnet_model = normalize_model(input.sonnet_model);
    let opus_model = normalize_model(input.opus_model);
    let models = normalize_models(input.models);
    let model_meta = normalize_model_meta(
        input.model_meta,
        &input.model,
        &haiku_model,
        &sonnet_model,
        &opus_model,
        &models,
    );
    entry.name = input.name;
    entry.base_url = input.base_url;
    entry.api_key = input.api_key;
    entry.model = input.model;
    entry.haiku_model = haiku_model;
    entry.sonnet_model = sonnet_model;
    entry.opus_model = opus_model;
    entry.models = models;
    entry.model_meta = model_meta;
    if let Some(auto_sync) = input.auto_sync_models {
        entry.auto_sync_models = auto_sync;
    }
    entry.category = input.category;
    entry.website_url = input.website_url;
    entry.notes = input.notes;
    entry.protocol = normalize_protocol(&input.protocol);
    entry.proxy_url = proxy_url;
    let updated = entry.clone();
    save_file_in(dir, &file)?;
    Ok(updated)
}

/// Summary of syncing one saved provider against its live upstream `/models`
/// catalog.
#[derive(Debug, Clone, Serialize)]
pub struct SyncProviderModelsResult {
    pub provider_id: String,
    pub changed: bool,
    pub total: usize,
    pub added: usize,
    pub removed: usize,
    pub provider: ProviderProfile,
}

fn merge_synced_catalog(
    entry: &mut ProviderProfile,
    fetched: Vec<FetchedModel>,
) -> (bool, usize, usize) {
    let strip = crate::desktop_apps::claude_desktop_models::strip_one_m;
    let mut fetched_by_bare: std::collections::HashMap<String, &FetchedModel> =
        std::collections::HashMap::new();
    for item in &fetched {
        let (bare, _) = strip(&item.id);
        if !bare.is_empty() {
            fetched_by_bare.entry(bare.to_string()).or_insert(item);
        }
    }

    let (next_models, added, removed) = if entry.auto_sync_models {
        let mut old_bares: HashSet<String> = HashSet::new();
        let mut kept_bares: HashSet<String> = HashSet::new();
        let mut merged: Vec<String> = Vec::new();

        for existing in &entry.models {
            let (bare, _) = strip(existing);
            if bare.is_empty() {
                continue;
            }
            old_bares.insert(bare.to_string());
            if let Some(fresh) = fetched_by_bare.get(bare) {
                if kept_bares.insert(bare.to_string()) {
                    merged.push(fresh.id.clone());
                }
            }
        }
        for item in &fetched {
            let (bare, _) = strip(&item.id);
            if !bare.is_empty() && kept_bares.insert(bare.to_string()) {
                merged.push(item.id.clone());
            }
        }
        let normalized = normalize_models(merged);
        let next_bares: HashSet<String> = normalized
            .iter()
            .map(|m| strip(m).0.to_string())
            .filter(|b| !b.is_empty())
            .collect();
        let added = next_bares.difference(&old_bares).count();
        let removed = old_bares.difference(&next_bares).count();
        (normalized, added, removed)
    } else {
        (entry.models.clone(), 0, 0)
    };

    let mut merged_meta = entry.model_meta.clone();
    for item in &fetched {
        if !item.meta.is_empty() {
            merged_meta.insert(item.id.clone(), item.meta.clone());
        }
    }
    let next_meta = normalize_model_meta(
        merged_meta,
        &entry.model,
        &entry.haiku_model,
        &entry.sonnet_model,
        &entry.opus_model,
        &next_models,
    );

    let changed = next_models != entry.models || next_meta != entry.model_meta;
    entry.models = next_models;
    entry.model_meta = next_meta;
    (changed, added, removed)
}

/// Applies freshly fetched `/models` results for one or more providers in a
/// single atomic `providers.json` read-modify-write.
pub fn apply_synced_catalogs(
    updates: Vec<(String, Vec<FetchedModel>)>,
) -> anyhow::Result<Vec<SyncProviderModelsResult>> {
    apply_synced_catalogs_in(&crate::home_dir()?, updates)
}

fn apply_synced_catalogs_in(
    dir: &Path,
    updates: Vec<(String, Vec<FetchedModel>)>,
) -> anyhow::Result<Vec<SyncProviderModelsResult>> {
    if updates.is_empty() {
        return Ok(Vec::new());
    }
    let mut file = load_file_in(dir)?;
    let mut results = Vec::new();
    let mut any_changed = false;

    for (provider_id, fetched) in updates {
        let Some(entry) = file.providers.iter_mut().find(|p| p.id == provider_id) else {
            continue;
        };
        let (changed, added, removed) = merge_synced_catalog(entry, fetched);
        if changed {
            any_changed = true;
        }
        results.push(SyncProviderModelsResult {
            provider_id,
            changed,
            total: entry.available_models().len(),
            added,
            removed,
            provider: entry.clone(),
        });
    }

    if any_changed {
        save_file_in(dir, &file)?;
    }
    Ok(results)
}

/// Removes a provider. Refuses if it is the active provider for any tool —
/// mirrors cc-switch's "can't delete the active config" rule, since that
/// would silently leave a tool pointed at a provider that no longer exists.
pub fn delete_provider(id: &str) -> anyhow::Result<()> {
    delete_provider_in(&crate::home_dir()?, id)
}

fn delete_provider_in(dir: &Path, id: &str) -> anyhow::Result<()> {
    let mut file = load_file_in(dir)?;
    if (file.active.enabled.claude_code && file.active.claude_code.as_deref() == Some(id))
        || (file.active.enabled.codex && file.active.codex.as_deref() == Some(id))
        || (file.active.enabled.antigravity && file.active.antigravity.as_deref() == Some(id))
        || (file.active.claude_desktop.enabled
            && file.active.claude_desktop.provider_id.as_deref() == Some(id))
        || (file.active.deepseek_desktop.enabled
            && file.active.deepseek_desktop.provider_id.as_deref() == Some(id))
    {
        anyhow::bail!("cannot delete a provider that is currently active for a tool; switch away from it first");
    }
    let removed_base_url = file
        .providers
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.base_url.clone());
    let before = file.providers.len();
    file.providers.retain(|p| p.id != id);
    if file.providers.len() == before {
        anyhow::bail!("provider not found: {id}");
    }
    if let Some(url) = removed_base_url {
        let fp = normalize_base_url_key(&url);
        if !fp.is_empty() && !file.dismissed_discovery.iter().any(|x| x == &fp) {
            file.dismissed_discovery.push(fp);
        }
    }
    if file.active.claude_code.as_deref() == Some(id) {
        file.active.claude_code = None;
    }
    if file.active.codex.as_deref() == Some(id) {
        file.active.codex = None;
    }
    if file.active.antigravity.as_deref() == Some(id) {
        file.active.antigravity = None;
    }
    if file.active.claude_desktop.provider_id.as_deref() == Some(id) {
        file.active.claude_desktop = DesktopSelection::default();
    }
    if file.active.deepseek_desktop.provider_id.as_deref() == Some(id) {
        file.active.deepseek_desktop = DesktopSelection::default();
    }
    save_file_in(dir, &file)?;
    Ok(())
}

/// Sets which provider a tool (`"claude-code"` | `"codex"` | `"antigravity"`)
/// should use, and turns that tool's switch on (picking a provider from the UI
/// always means "use it now").
pub fn set_active(tool_id: &str, provider_id: &str) -> anyhow::Result<ProviderProfile> {
    set_active_in(&crate::home_dir()?, tool_id, provider_id)
}

fn set_active_in(dir: &Path, tool_id: &str, provider_id: &str) -> anyhow::Result<ProviderProfile> {
    let mut file = load_file_in(dir)?;
    let profile = file
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("provider not found: {provider_id}"))?
        .clone();
    let available = profile.available_models();
    match tool_id {
        "claude-code" => {
            let changed_provider = file.active.claude_code.as_deref() != Some(provider_id);
            file.active.claude_code = Some(provider_id.to_string());
            file.active.enabled.claude_code = true;
            if changed_provider
                && file
                    .active
                    .models
                    .claude_code
                    .as_ref()
                    .is_some_and(|m| !available.iter().any(|a| a == m))
            {
                file.active.models.claude_code = None;
            }
        }
        "codex" => {
            let changed_provider = file.active.codex.as_deref() != Some(provider_id);
            file.active.codex = Some(provider_id.to_string());
            file.active.enabled.codex = true;
            if changed_provider
                && file
                    .active
                    .models
                    .codex
                    .as_ref()
                    .is_some_and(|m| !available.iter().any(|a| a == m))
            {
                file.active.models.codex = None;
            }
        }
        "antigravity" => {
            let changed_provider = file.active.antigravity.as_deref() != Some(provider_id);
            file.active.antigravity = Some(provider_id.to_string());
            file.active.enabled.antigravity = true;
            if changed_provider
                && file
                    .active
                    .models
                    .antigravity
                    .as_ref()
                    .is_some_and(|m| !available.iter().any(|a| a == m))
            {
                file.active.models.antigravity = None;
            }
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
    let chosen = tool_model_for(&file.active, tool_id);
    save_file_in(dir, &file)?;
    Ok(apply_tool_model(profile, tool_id, chosen))
}

/// Sets the model override for a CLI or Desktop tool (`"claude-code"` |
/// `"codex"` | `"antigravity"` | `"claude-desktop"` | `"deepseek-desktop"`),
/// returning the effective [`ProviderProfile`] with that model applied.
pub fn set_tool_model(tool_id: &str, model: &str) -> anyhow::Result<ProviderProfile> {
    set_tool_model_in(&crate::home_dir()?, tool_id, model)
}

fn set_tool_model_in(dir: &Path, tool_id: &str, model: &str) -> anyhow::Result<ProviderProfile> {
    let mut file = load_file_in(dir)?;
    let trimmed = model.trim();
    anyhow::ensure!(!trimmed.is_empty(), "模型名称不能为空");
    let provider_id = active_id_for(&file.active, tool_id)
        .ok_or_else(|| anyhow::anyhow!("请先为该工具选择一个供应商"))?;
    let profile = file
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("provider not found: {provider_id}"))?
        .clone();
    match tool_id {
        "claude-code" => {
            file.active.models.claude_code = Some(trimmed.to_string());
        }
        "codex" => {
            file.active.models.codex = Some(trimmed.to_string());
        }
        "antigravity" => {
            file.active.models.antigravity = Some(trimmed.to_string());
        }
        "claude-desktop" => {
            file.active.models.claude_desktop = Some(trimmed.to_string());
        }
        "deepseek-desktop" => {
            file.active.models.deepseek_desktop = Some(trimmed.to_string());
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
    let chosen = tool_model_for(&file.active, tool_id);
    save_file_in(dir, &file)?;
    Ok(apply_tool_model(profile, tool_id, chosen))
}

/// Flips a tool's switch on/off without forgetting which provider it's
/// pointed at, so turning it back on doesn't require re-picking. The
/// caller is responsible for actually adding/removing the injected
/// config keys to match — this only updates the bookkeeping.
pub fn set_enabled(tool_id: &str, enabled: bool) -> anyhow::Result<()> {
    set_enabled_in(&crate::home_dir()?, tool_id, enabled)
}

pub fn codex_keep_chatgpt_auth() -> bool {
    active_selection()
        .map(|s| s.codex_keep_chatgpt_auth)
        .unwrap_or(false)
}

pub fn set_codex_keep_chatgpt_auth(keep: bool) -> anyhow::Result<bool> {
    let dir = crate::home_dir()?;
    let mut file = load_file_in(&dir)?;
    file.active.codex_keep_chatgpt_auth = keep;
    save_file_in(&dir, &file)?;
    Ok(keep)
}

fn set_enabled_in(dir: &Path, tool_id: &str, enabled: bool) -> anyhow::Result<()> {
    let mut file = load_file_in(dir)?;
    match tool_id {
        "claude-code" => file.active.enabled.claude_code = enabled,
        "codex" => file.active.enabled.codex = enabled,
        "antigravity" => file.active.enabled.antigravity = enabled,
        other => anyhow::bail!("unknown tool: {other}"),
    }
    save_file_in(dir, &file)?;
    Ok(())
}

/// Clears which provider a tool is pointed at. Called when the user
/// restores that tool's config file back to its official/default state —
/// keeps `providers.json` in sync with what's actually on disk, so the UI
/// doesn't keep claiming a third-party provider is active after its
/// injected config has already been removed.
pub fn clear_active(tool_id: &str) -> anyhow::Result<()> {
    clear_active_in(&crate::home_dir()?, tool_id)
}

fn clear_active_in(dir: &Path, tool_id: &str) -> anyhow::Result<()> {
    let mut file = load_file_in(dir)?;
    match tool_id {
        "claude-code" => {
            file.active.claude_code = None;
            file.active.enabled.claude_code = true;
        }
        "codex" => {
            file.active.codex = None;
            file.active.enabled.codex = true;
        }
        "antigravity" => {
            file.active.antigravity = None;
            file.active.enabled.antigravity = true;
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
    save_file_in(dir, &file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("agent-hub-test-providers-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn prov(name: &str, base_url: &str, api_key: &str, model: &str) -> ProviderInput {
        ProviderInput {
            name: name.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    #[test]
    fn add_list_and_activate_roundtrip() {
        let dir = TempDir::new();
        let p1 = add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        let p2 = add_provider_in(
            &dir.0,
            prov("DeepSeek", "https://b", "key2", "deepseek-chat"),
        )
        .unwrap();

        let listed = load_file_in(&dir.0).unwrap().providers;
        assert_eq!(listed.len(), 2);

        set_active_in(&dir.0, "claude-code", &p1.id).unwrap();
        set_active_in(&dir.0, "codex", &p2.id).unwrap();

        assert_eq!(
            active_provider_for_in(&dir.0, "claude-code")
                .unwrap()
                .unwrap()
                .id,
            p1.id
        );
        assert_eq!(
            active_provider_for_in(&dir.0, "codex").unwrap().unwrap().id,
            p2.id
        );
    }

    #[test]
    fn cannot_delete_active_provider() {
        let dir = TempDir::new();
        let p1 = add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        set_active_in(&dir.0, "claude-code", &p1.id).unwrap();
        let err = delete_provider_in(&dir.0, &p1.id).unwrap_err();
        assert!(err.to_string().contains("active"));
    }

    #[test]
    fn desktop_defaults_off_and_selected_provider_prevents_deletion() {
        let dir = TempDir::new();
        let p = add_provider_in(&dir.0, prov("GLM", "https://a", "key", "glm")).unwrap();
        let file = load_file_in(&dir.0).unwrap();
        assert!(!file.active.claude_desktop.enabled);
        assert!(file.active.claude_desktop.provider_id.is_none());
        let mut file = load_file_in(&dir.0).unwrap();
        file.active.claude_desktop = DesktopSelection {
            enabled: true,
            provider_id: Some(p.id.clone()),
        };
        save_file_in(&dir.0, &file).unwrap();
        assert!(delete_provider_in(&dir.0, &p.id).is_err());
        assert_eq!(
            selected_desktop_provider(load_file_in(&dir.0).unwrap())
                .unwrap()
                .id,
            p.id
        );
    }

    #[test]
    fn can_delete_inactive_provider() {
        let dir = TempDir::new();
        let p1 = add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        delete_provider_in(&dir.0, &p1.id).unwrap();
        assert!(load_file_in(&dir.0).unwrap().providers.is_empty());
    }

    #[test]
    fn clear_active_lets_the_slot_be_reactivated_or_deleted() {
        let dir = TempDir::new();
        let p1 = add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        set_active_in(&dir.0, "claude-code", &p1.id).unwrap();
        assert!(active_provider_for_in(&dir.0, "claude-code")
            .unwrap()
            .is_some());

        clear_active_in(&dir.0, "claude-code").unwrap();

        assert!(active_provider_for_in(&dir.0, "claude-code")
            .unwrap()
            .is_none());
        // now deletable, since it's no longer active for anything
        delete_provider_in(&dir.0, &p1.id).unwrap();
    }

    #[test]
    fn disabling_hides_the_active_provider_without_forgetting_it() {
        let dir = TempDir::new();
        let p1 = add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        set_active_in(&dir.0, "claude-code", &p1.id).unwrap();

        set_enabled_in(&dir.0, "claude-code", false).unwrap();
        assert!(active_provider_for_in(&dir.0, "claude-code")
            .unwrap()
            .is_none());
        // still remembered on disk, just hidden while disabled
        assert_eq!(
            load_file_in(&dir.0).unwrap().active.claude_code,
            Some(p1.id.clone())
        );

        set_enabled_in(&dir.0, "claude-code", true).unwrap();
        assert_eq!(
            active_provider_for_in(&dir.0, "claude-code")
                .unwrap()
                .unwrap()
                .id,
            p1.id
        );
    }

    #[test]
    fn save_then_load_survives_roundtrip_via_atomic_write() {
        let dir = TempDir::new();
        add_provider_in(&dir.0, prov("GLM", "https://a", "key1", "glm-4.6")).unwrap();
        // no leftover .tmp file after a successful save
        assert!(!providers_file_path_in(&dir.0)
            .with_extension("json.tmp.tmp")
            .exists());
        let reloaded = load_file_in(&dir.0).unwrap();
        assert_eq!(reloaded.providers.len(), 1);
    }

    fn with_tiers(
        mut input: ProviderInput,
        haiku: &str,
        sonnet: &str,
        opus: &str,
    ) -> ProviderInput {
        input.haiku_model = Some(haiku.into());
        input.sonnet_model = Some(sonnet.into());
        input.opus_model = Some(opus.into());
        input
    }

    #[test]
    fn tier_models_roundtrip_through_add_and_update() {
        let dir = TempDir::new();
        let added = add_provider_in(
            &dir.0,
            with_tiers(
                prov("GLM", "https://a", "k", "glm-4.6"),
                "glm-4.5-air",
                "glm-4.6",
                "glm-4.6-plus",
            ),
        )
        .unwrap();
        assert_eq!(added.haiku_model.as_deref(), Some("glm-4.5-air"));

        let mut edit = with_tiers(
            prov("GLM", "https://a", "k", "glm-4.6"),
            "glm-air-2",
            "",
            "",
        );
        edit.notes = "edited".into();
        let updated = update_provider_in(&dir.0, &added.id, edit).unwrap();
        assert_eq!(updated.haiku_model.as_deref(), Some("glm-air-2"));
        // blank boxes clear the tier rather than storing ""
        assert_eq!(updated.sonnet_model, None);
        assert_eq!(updated.opus_model, None);

        let reloaded = load_file_in(&dir.0).unwrap();
        assert_eq!(
            reloaded.providers[0].haiku_model.as_deref(),
            Some("glm-air-2")
        );
    }

    #[test]
    fn blank_or_whitespace_tier_normalizes_to_none() {
        assert_eq!(normalize_model(None), None);
        assert_eq!(normalize_model(Some(String::new())), None);
        assert_eq!(normalize_model(Some("   ".into())), None);
        assert_eq!(
            normalize_model(Some("  glm-4.6  ".into())).as_deref(),
            Some("glm-4.6")
        );
    }

    /// A `providers.json` written before the tier fields existed must load and
    /// re-save unchanged — no spurious `null` keys appearing in the file.
    #[test]
    fn legacy_file_without_tier_keys_round_trips_unchanged() {
        let dir = TempDir::new();
        let legacy = r#"{"providers":[{"id":"abc","name":"GLM","base_url":"https://a",
            "api_key":"k","model":"glm-4.6"}],"active":{"enabled":{"claude-code":true,"codex":true}}}"#;
        std::fs::write(providers_file_path_in(&dir.0), legacy).unwrap();

        let loaded = load_file_in(&dir.0).unwrap();
        assert_eq!(loaded.providers[0].haiku_model, None);
        save_file_in(&dir.0, &loaded).unwrap();

        let rewritten = std::fs::read_to_string(providers_file_path_in(&dir.0)).unwrap();
        assert!(!rewritten.contains("haiku_model"), "got: {rewritten}");
        assert!(!rewritten.contains("sonnet_model"));
        assert!(!rewritten.contains("opus_model"));
    }

    #[test]
    fn resolve_model_honors_configured_tiers_and_falls_back_otherwise() {
        let dir = TempDir::new();
        let profile = add_provider_in(
            &dir.0,
            with_tiers(
                prov("GLM", "https://a", "k", "glm-4.6"),
                "glm-4.5-air",
                "glm-4.6",
                "",
            ),
        )
        .unwrap();

        // a request naming a configured tier keeps that tier
        assert_eq!(profile.resolve_model("glm-4.5-air"), "glm-4.5-air");
        assert_eq!(profile.resolve_model("glm-4.6"), "glm-4.6");
        // anything else falls back to the provider's main model — including a
        // stale id left behind in someone's settings.json
        assert_eq!(profile.resolve_model("opus-4-6"), "glm-4.6");
        assert_eq!(profile.resolve_model(""), "glm-4.6");
    }

    #[test]
    fn resolve_model_returns_main_model_when_no_tiers_configured() {
        let dir = TempDir::new();
        let profile = add_provider_in(&dir.0, prov("GLM", "https://a", "k", "glm-4.6")).unwrap();
        assert_eq!(profile.resolve_model("glm-4.5-air"), "glm-4.6");
        assert_eq!(profile.resolve_model("glm-4.6"), "glm-4.6");
    }

    #[test]
    fn selected_models_round_trip_through_add_and_update() {
        let dir = TempDir::new();
        let mut input = prov("GLM", "https://a", "k", "glm-4.6");
        // Duplicates and blank entries never reach providers.json.
        input.models = vec![
            " glm-4.6 ".into(),
            "glm-4.6".into(),
            "".into(),
            "deepseek-v4-pro[1m]".into(),
        ];
        let added = add_provider_in(&dir.0, input).unwrap();
        assert_eq!(added.models, ["glm-4.6", "deepseek-v4-pro[1m]"]);

        let mut edit = prov("GLM", "https://a", "k", "glm-4.6");
        edit.models = vec!["kimi-k3".into()];
        let updated = update_provider_in(&dir.0, &added.id, edit).unwrap();
        assert_eq!(updated.models, ["kimi-k3"]);

        // Clearing the picker writes nothing back at all.
        let cleared =
            update_provider_in(&dir.0, &added.id, prov("GLM", "https://a", "k", "glm-4.6"))
                .unwrap();
        assert!(cleared.models.is_empty());
        let rewritten = std::fs::read_to_string(providers_file_path_in(&dir.0)).unwrap();
        assert!(!rewritten.contains("\"models\""), "got: {rewritten}");
    }

    #[test]
    fn normalize_models_trims_dedupes_and_caps() {
        assert_eq!(
            normalize_models(vec!["a".into(), " a ".into(), "b".into()]),
            ["a", "b"]
        );
        let many = (0..(MAX_MODELS + 20))
            .map(|i| format!("model-{i}"))
            .collect();
        assert_eq!(normalize_models(many).len(), MAX_MODELS);
    }

    /// The picker needs ids, not the gateway's own metadata, and a 1M context
    /// window has to survive as the `[1m]` marker the CLI settings already use.
    #[test]
    fn advertised_models_are_shaped_for_the_picker() {
        let entry = |value: serde_json::Value| advertised_model(&value).unwrap();
        assert_eq!(entry(json!("kimi-k3")), "kimi-k3");
        assert_eq!(entry(json!({"id": "deepseek-chat"})), "deepseek-chat");
        assert_eq!(entry(json!({"name": "glm-4.6"})), "glm-4.6");
        assert_eq!(
            entry(json!({"id": "deepseek-v4-pro", "max_input_tokens": 1_000_000})),
            "deepseek-v4-pro[1m]"
        );
        assert_eq!(
            entry(json!({"id": "qwen3.8-max", "context_length": 1_000_000})),
            "qwen3.8-max[1m]"
        );
        assert_eq!(
            entry(json!({"id": "kimi-k3", "supports_1m": true})),
            "kimi-k3[1m]"
        );
        // Already-marked ids do not get a second suffix.
        assert_eq!(entry(json!({"id": "glm-5.3[1m]"})), "glm-5.3[1m]");
        assert_eq!(
            entry(json!({"id": "MiniMax-M3", "max_input_tokens": 300_000})),
            "MiniMax-M3"
        );
        assert!(advertised_model(&json!({"object": "model"})).is_none());
        assert!(advertised_model(&json!({"id": "   "})).is_none());
    }

    #[test]
    fn per_tool_model_selection_unifies_claude_tiers_and_resets_on_provider_switch() {
        let dir = TempDir::new();
        let mut p1_in = prov("OpenRouter", "https://a", "k1", "glm-4.6");
        p1_in.models = vec!["glm-4.6".into(), "deepseek-v4-pro[1m]".into()];
        let p1 = add_provider_in(&dir.0, p1_in).unwrap();

        let p2 = add_provider_in(&dir.0, prov("DeepSeek", "https://b", "k2", "deepseek-chat")).unwrap();

        set_active_in(&dir.0, "claude-code", &p1.id).unwrap();
        let updated = set_tool_model_in(&dir.0, "claude-code", "deepseek-v4-pro[1m]").unwrap();
        assert_eq!(updated.model, "deepseek-v4-pro[1m]");
        assert_eq!(updated.haiku_model.as_deref(), Some("deepseek-v4-pro[1m]"));
        assert_eq!(updated.sonnet_model.as_deref(), Some("deepseek-v4-pro[1m]"));
        assert_eq!(updated.opus_model.as_deref(), Some("deepseek-v4-pro[1m]"));
        // And resolve_model strips `[1m]` before forwarding upstream:
        assert_eq!(updated.resolve_model("deepseek-v4-pro[1m]"), "deepseek-v4-pro");

        // Switching to a provider whose catalog does not contain that model resets to the new provider's default.
        let switched = set_active_in(&dir.0, "claude-code", &p2.id).unwrap();
        assert_eq!(switched.model, "deepseek-chat");
        assert_eq!(switched.haiku_model.as_deref(), Some("deepseek-chat"));
    }

    #[test]
    fn catalog_parser_extracts_openrouter_pricing_and_capabilities() {
        let payload = json!({
            "data": [
                {
                    "id": "anthropic/claude-sonnet-4",
                    "name": "Anthropic: Claude Sonnet 4",
                    "owned_by": "anthropic",
                    "context_length": 200000,
                    "architecture": {
                        "modality": "text+image->text",
                        "input_modalities": ["text", "image"]
                    },
                    "top_provider": { "max_completion_tokens": 64000 },
                    "pricing": {
                        "prompt": "0.000003",
                        "completion": "0.000015",
                        "input_cache_read": "0.0000003"
                    }
                },
                {
                    "id": "openrouter/auto",
                    "pricing": { "prompt": "-1", "completion": "-1" }
                },
                {
                    "id": "google/gemini-2.5-flash:free",
                    "pricing": { "prompt": "0", "completion": "0" }
                }
            ]
        });
        let items = parse_models_catalog_value(&payload).unwrap();
        assert_eq!(items.len(), 3);

        let claude = &items[0];
        assert_eq!(claude.id, "anthropic/claude-sonnet-4");
        assert_eq!(claude.meta.vendor.as_deref(), Some("anthropic"));
        assert_eq!(claude.meta.context_length, Some(200_000));
        assert_eq!(claude.meta.max_output_tokens, Some(64_000));
        assert!(claude.meta.supports_vision);
        assert_eq!(claude.meta.billing_label.as_deref(), Some("$3 / $15"));
        assert!(claude
            .meta
            .billing_detail
            .as_deref()
            .unwrap()
            .contains("缓存读取 $0.3/1M"));

        // Negative dynamic sentinel yields no billing label.
        assert_eq!(items[1].meta.billing_label, None);
        // Zero pricing renders as 免费.
        assert_eq!(items[2].meta.billing_label.as_deref(), Some("免费"));
    }

    #[test]
    fn catalog_parser_extracts_multiplier_discount_and_omits_missing_billing() {
        let payload = json!({
            "data": [
                {
                    "id": "gpt-6.3-astra",
                    "owned_by": "openai",
                    "multiplier": 24.9,
                    "discount": 0.75,
                    "supports_vision": true
                },
                {
                    "id": "deepseek-flash",
                    "owned_by": "system",
                    "model_ratio": 0.9,
                    "completion_ratio": 2.0,
                    "is_private": true
                },
                {
                    "id": "glm-5.4",
                    "owned_by": "zhipu"
                }
            ]
        });
        let items = parse_models_catalog_value(&payload).unwrap();
        assert_eq!(items.len(), 3);

        assert_eq!(items[0].meta.billing_label.as_deref(), Some("24.9x"));
        assert_eq!(items[0].meta.discount_label.as_deref(), Some("7.5折"));
        assert!(items[0].meta.supports_vision);

        // Generic owned_by ("system") is ignored so UI can infer DeepSeek from id.
        assert_eq!(items[1].meta.vendor, None);
        assert_eq!(items[1].meta.billing_label.as_deref(), Some("0.9x"));
        assert_eq!(
            items[1].meta.billing_detail.as_deref(),
            Some("计费倍率 0.9x · 补全倍率 2x")
        );
        assert!(items[1].meta.tags.iter().any(|t| t == "私有"));

        // No upstream pricing -> strictly None.
        assert_eq!(items[2].meta.vendor.as_deref(), Some("zhipu"));
        assert_eq!(items[2].meta.billing_label, None);
        assert_eq!(items[2].meta.billing_detail, None);
    }

    #[test]
    fn model_meta_prunes_unselected_models_and_persists_selected() {
        let dir = TempDir::new();
        let mut input = prov("Relay", "https://a", "k", "gpt-5.3-codex");
        input.models = vec!["gpt-5.3-codex".into(), "claude-sonnet-4-5".into()];
        input.haiku_model = Some("glm-4.5-air".into());
        input.model_meta.insert(
            "gpt-5.3-codex".into(),
            ModelMetadata {
                vendor: Some("openai".into()),
                billing_label: Some("4.5x".into()),
                ..Default::default()
            },
        );
        input.model_meta.insert(
            "glm-4.5-air".into(),
            ModelMetadata {
                vendor: Some("zhipu".into()),
                billing_label: Some("0.2x".into()),
                ..Default::default()
            },
        );
        input.model_meta.insert(
            "unused-model".into(),
            ModelMetadata {
                billing_label: Some("99x".into()),
                ..Default::default()
            },
        );

        let saved = add_provider_in(&dir.0, input).unwrap();
        assert!(saved.model_meta.contains_key("gpt-5.3-codex"));
        assert!(saved.model_meta.contains_key("glm-4.5-air"));
        assert!(!saved.model_meta.contains_key("unused-model"));

        let reloaded = load_file_in(&dir.0).unwrap();
        assert_eq!(
            reloaded.providers[0]
                .model_meta
                .get("gpt-5.3-codex")
                .and_then(|m| m.billing_label.as_deref()),
            Some("4.5x")
        );
    }

    #[test]
    fn catalog_parser_extracts_anthropic_nested_capabilities_and_max_tokens() {
        let payload = json!({
            "data": [
                {
                    "id": "gemini-4-hydrogen",
                    "type": "model",
                    "display_name": "gemini-4-hydrogen",
                    "max_input_tokens": 1_000_000,
                    "max_tokens": 65536,
                    "capabilities": {
                        "image_input": { "supported": true },
                        "thinking": { "supported": true, "types": { "enabled": { "supported": true } } }
                    }
                }
            ]
        });
        let items = parse_models_catalog_value(&payload).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "gemini-4-hydrogen[1m]");
        assert_eq!(items[0].meta.context_length, Some(1_000_000));
        assert_eq!(items[0].meta.max_output_tokens, Some(65_536));
        assert!(items[0].meta.supports_vision);
        assert!(items[0].meta.supports_reasoning);
        assert_eq!(items[0].meta.billing_label, None);
    }

    #[test]
    fn synced_catalog_preserves_order_adds_new_and_respects_auto_sync_flag() {
        let dir = TempDir::new();
        let mut p1_in = prov("CodeMaker", "http://127.0.0.1:15721/v1", "k", "gemini-4-argon[1m]");
        p1_in.models = vec![
            "gemini-4-argon[1m]".into(),
            "gemini-3.1-pro".into(),
            "gemini-3.8-flash[1m]".into(),
        ];
        let p1 = add_provider_in(&dir.0, p1_in).unwrap();

        let mut p2_in = prov("Manual", "https://example.com/v1", "k", "gemini-4-argon[1m]");
        p2_in.models = vec!["gemini-4-argon[1m]".into()];
        p2_in.auto_sync_models = Some(false);
        let p2 = add_provider_in(&dir.0, p2_in).unwrap();

        let fetched = vec![
            FetchedModel {
                id: "gemini-3.8-flash[1m]".into(),
                meta: ModelMetadata {
                    supports_vision: true,
                    ..Default::default()
                },
            },
            FetchedModel {
                id: "gemini-4-argon[1m]".into(),
                meta: ModelMetadata {
                    supports_vision: true,
                    supports_reasoning: true,
                    ..Default::default()
                },
            },
            FetchedModel {
                id: "gemini-4-hydrogen[1m]".into(),
                meta: ModelMetadata {
                    supports_reasoning: true,
                    ..Default::default()
                },
            },
        ];

        let results = apply_synced_catalogs_in(
            &dir.0,
            vec![(p1.id.clone(), fetched.clone()), (p2.id.clone(), fetched)],
        )
        .unwrap();

        let r1 = results.iter().find(|r| r.provider_id == p1.id).unwrap();
        assert!(r1.changed);
        assert_eq!(r1.added, 1);
        assert_eq!(r1.removed, 1);
        // Existing kept models stay in original order, retired removed, new appended:
        assert_eq!(
            r1.provider.models,
            vec![
                "gemini-4-argon[1m]",
                "gemini-3.8-flash[1m]",
                "gemini-4-hydrogen[1m]"
            ]
        );
        assert!(r1.provider.model_meta["gemini-4-hydrogen[1m]"].supports_reasoning);

        let r2 = results.iter().find(|r| r.provider_id == p2.id).unwrap();
        assert!(r2.changed); // meta updated
        assert_eq!(r2.added, 0);
        assert_eq!(r2.removed, 0);
        // Hand-picked model list is untouched when auto_sync_models is false:
        assert_eq!(r2.provider.models, vec!["gemini-4-argon[1m]"]);
        assert!(r2.provider.model_meta["gemini-4-argon[1m]"].supports_vision);
    }
}
