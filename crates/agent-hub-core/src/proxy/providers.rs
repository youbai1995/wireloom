use anyhow::Context;
use serde::{Deserialize, Serialize};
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
    let mut builder = reqwest::Client::builder();
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    if let Some(raw) = proxy_url {
        let normalized = normalize_proxy_url(raw)?;
        if !normalized.is_empty() {
            let proxy = reqwest::Proxy::all(&normalized)
                .with_context(|| format!("无法应用代理地址 {normalized}"))?;
            builder = builder.proxy(proxy);
        }
    }
    Ok(builder.build()?)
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
    let resp = models_endpoint_response(base_url, api_key, protocol, proxy_url).await?;
    let body: serde_json::Value = resp.json().await.context("模型列表响应不是合法 JSON")?;
    parse_models_value(&body)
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
            let fallback_url = if primary_url.ends_with("/v1/models") {
                format!("{trimmed}/models")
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

pub(crate) fn parse_models_value(body: &serde_json::Value) -> anyhow::Result<Vec<String>> {
    let entries = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| body.as_array())
        .context("模型列表响应缺少 data 数组")?;
    let models = entries
        .iter()
        .filter_map(advertised_model)
        .collect::<Vec<_>>();
    anyhow::ensure!(!models.is_empty(), "供应商没有返回任何模型");
    Ok(normalize_models(models))
}

/// `(id, supports_1m)` for one `/models` entry, or `None` when it carries no
/// usable id.
fn advertised_model(entry: &serde_json::Value) -> Option<String> {
    if let Some(id) = entry.as_str() {
        return advertised_id(id, false);
    }
    let id = ["id", "name", "model"]
        .iter()
        .find_map(|key| entry.get(key).and_then(serde_json::Value::as_str))?;
    let one_m = entry
        .get("supports_1m")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        || entry
            .get("context_length")
            .and_then(serde_json::Value::as_u64)
            >= Some(1_000_000)
        || entry
            .get("max_input_tokens")
            .and_then(serde_json::Value::as_u64)
            >= Some(1_000_000);
    advertised_id(id, one_m)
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

/// Shared request for both `test_connection` and `fetch_models` so the
/// timeout, bearer auth and error text live in one place. The body is left
/// unread — callers decide whether they need it.
async fn models_response(
    url: &str,
    api_key: &str,
    protocol: ProviderProtocol,
    proxy_url: Option<&str>,
) -> anyhow::Result<reqwest::Response> {
    let client = build_http_client(proxy_url, Some(std::time::Duration::from_secs(12)))?;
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
    let profile = ProviderProfile {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name: input.name,
        base_url: input.base_url,
        api_key: input.api_key,
        model: input.model,
        haiku_model: normalize_model(input.haiku_model),
        sonnet_model: normalize_model(input.sonnet_model),
        opus_model: normalize_model(input.opus_model),
        models: normalize_models(input.models),
        category: input.category,
        website_url: input.website_url,
        notes: input.notes,
        protocol: normalize_protocol(&input.protocol),
        proxy_url,
    };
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
    entry.name = input.name;
    entry.base_url = input.base_url;
    entry.api_key = input.api_key;
    entry.model = input.model;
    entry.haiku_model = normalize_model(input.haiku_model);
    entry.sonnet_model = normalize_model(input.sonnet_model);
    entry.opus_model = normalize_model(input.opus_model);
    entry.models = normalize_models(input.models);
    entry.category = input.category;
    entry.website_url = input.website_url;
    entry.notes = input.notes;
    entry.protocol = normalize_protocol(&input.protocol);
    entry.proxy_url = proxy_url;
    let updated = entry.clone();
    save_file_in(dir, &file)?;
    Ok(updated)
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
    let before = file.providers.len();
    file.providers.retain(|p| p.id != id);
    if file.providers.len() == before {
        anyhow::bail!("provider not found: {id}");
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
}
