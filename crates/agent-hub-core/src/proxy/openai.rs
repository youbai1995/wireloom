//! Wire types for the subset of OpenAI's Chat Completions API
//! (`POST /v1/chat/completions`) our target providers (GLM, DeepSeek, and
//! other OpenAI-compatible endpoints) speak. This is the *output* side of
//! the proxy: Anthropic requests get translated into this shape before
//! being sent upstream, and these responses get translated back.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionsRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ChatTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
}

/// Normalized thinking / reasoning intent extracted from Anthropic
/// (`thinking` / `output_config.effort`) or Responses (`reasoning.effort`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThinkingIntent {
    Disabled,
    Enabled {
        effort: Option<String>,
        budget_tokens: Option<u32>,
    },
}

fn normalize_effort_level(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some("none"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" | "xhigh" | "max" => Some("high"),
        _ => None,
    }
}

fn budget_to_effort(budget: u32) -> &'static str {
    if budget <= 2048 {
        "low"
    } else if budget <= 8192 {
        "medium"
    } else {
        "high"
    }
}

/// Maps a client's normalized thinking intent to the upstream model family's
/// expected OpenAI-compatible field (`reasoning_effort`, `enable_thinking` +
/// `thinking_budget`, or `thinking: {"type": ...}`).
pub(crate) fn apply_thinking_intent(
    req: &mut ChatCompletionsRequest,
    intent: Option<ThinkingIntent>,
) {
    let Some(intent) = intent else {
        return;
    };
    let has_namespace = req.model.contains('/');
    let tail = model_tail(&req.model);

    // Direct vendor endpoints that use custom thinking switches instead of
    // OpenAI's `reasoning_effort`. Aggregator-prefixed models (`vendor/model`,
    // e.g. OpenRouter / SiliconFlow) use standard `reasoning_effort`.
    if !has_namespace && tail.starts_with("qwen") {
        match intent {
            ThinkingIntent::Disabled => {
                req.enable_thinking = Some(false);
            }
            ThinkingIntent::Enabled { budget_tokens, .. } => {
                req.enable_thinking = Some(true);
                if let Some(budget) = budget_tokens.filter(|b| *b > 0) {
                    req.thinking_budget = Some(budget);
                }
            }
        }
        return;
    }

    let is_direct_thinking_toggle = !has_namespace
        && (tail.starts_with("glm-4.5")
            || tail.starts_with("glm-4.6")
            || tail.starts_with("glm-4.7")
            || tail.starts_with("glm-5")
            || tail.starts_with("doubao")
            || tail.starts_with("deepseek")
            || tail.starts_with("kimi"));

    if is_direct_thinking_toggle {
        match intent {
            ThinkingIntent::Disabled => {
                req.thinking = Some(serde_json::json!({ "type": "disabled" }));
            }
            ThinkingIntent::Enabled { .. } => {
                req.thinking = Some(serde_json::json!({ "type": "enabled" }));
            }
        }
        return;
    }

    // OpenAI reasoning models, Gemini OpenAI-compat, and aggregators (OpenRouter, etc.)
    let effort_str = match intent {
        ThinkingIntent::Disabled => Some("none"),
        ThinkingIntent::Enabled {
            effort,
            budget_tokens,
        } => effort
            .as_deref()
            .and_then(normalize_effort_level)
            .or_else(|| budget_tokens.map(budget_to_effort))
            .or(Some("medium")),
    };
    if let Some(level) = effort_str {
        // Older OpenAI o1/o3/o4 models reject `reasoning_effort: "none"`.
        if level == "none"
            && (matches_family(&tail, "o1")
                || matches_family(&tail, "o3")
                || matches_family(&tail, "o4"))
        {
            return;
        }
        req.reasoning_effort = Some(level.to_string());
    }
}

fn model_tail(model: &str) -> String {
    let trimmed = model.trim();
    trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

fn matches_family(tail: &str, prefix: &str) -> bool {
    tail == prefix
        || tail
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'))
}

fn uses_max_completion_tokens(tail: &str) -> bool {
    matches_family(tail, "o1")
        || matches_family(tail, "o3")
        || matches_family(tail, "o4")
        || matches_family(tail, "gpt-5")
}

fn strips_reasoning_sampling_params(tail: &str) -> bool {
    if matches_family(tail, "gpt-5-chat") {
        return false;
    }
    uses_max_completion_tokens(tail)
}

fn max_output_cap(tail: &str) -> Option<u32> {
    if matches_family(tail, "deepseek-chat") {
        Some(8_192)
    } else if matches_family(tail, "gpt-4o") {
        Some(16_384)
    } else if tail == "gpt-4"
        || tail.starts_with("gpt-4-turbo")
        || tail.starts_with("gpt-4-0")
        || tail == "moonshot-v1-8k"
    {
        Some(4_096)
    } else {
        None
    }
}

/// Models whose thinking mode requires `reasoning_content` to be present on
/// every assistant message carrying `tool_calls` within a turn.
pub(crate) fn requires_reasoning_on_tool_calls(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("deepseek") || lower.contains("kimi")
}

/// Normalizes a translated Chat Completions request for upstream model quirks:
/// - Clears `tool_choice` and `parallel_tool_calls` when `tools` is empty.
/// - Clamps `max_tokens` for models with well-known strict output ceilings so
///   high client defaults (e.g. Claude Code's 64000) do not trigger HTTP 400.
/// - Moves `max_tokens` to `max_completion_tokens` and strips unsupported
///   sampling parameters (`temperature`, `top_p`, `stop`) for OpenAI reasoning
///   families (`o1`, `o3`, `o4`, `gpt-5`).
pub(crate) fn normalize_chat_request_for_model(req: &mut ChatCompletionsRequest) {
    if req.tools.is_empty() {
        req.tool_choice = None;
        req.parallel_tool_calls = None;
    }

    let tail = model_tail(&req.model);

    if let Some(cap) = max_output_cap(&tail) {
        if let Some(max) = req.max_tokens.as_mut() {
            *max = (*max).min(cap);
        }
        if let Some(max) = req.max_completion_tokens.as_mut() {
            *max = (*max).min(cap);
        }
    }

    if uses_max_completion_tokens(&tail) {
        if let Some(max) = req.max_tokens.take() {
            req.max_completion_tokens.get_or_insert(max);
        }
    }

    if strips_reasoning_sampling_params(&tail) {
        req.temperature = None;
        req.top_p = None;
        req.stop = None;
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoogleExtraContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<GoogleThoughtMeta>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoogleThoughtMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

impl GoogleExtraContent {
    pub fn from_signature(sig: String) -> Self {
        Self {
            google: Some(GoogleThoughtMeta {
                thought_signature: Some(sig),
            }),
        }
    }

    pub fn signature(&self) -> Option<&str> {
        self.google
            .as_ref()
            .and_then(|g| g.thought_signature.as_deref())
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String, // "system" | "user" | "assistant" | "tool"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ChatContent>,
    #[serde(default, alias = "reasoning", skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Vec<Value>>,
    #[serde(
        default,
        alias = "thought_signature",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<GoogleExtraContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Chat Completions content is either a plain string or a list of parts
/// (used when sending images alongside text).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatContentPart {
    Text { text: String },
    ImageUrl { image_url: ChatImageUrl },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatImageUrl {
    pub url: String, // data:<mime>;base64,<data>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String, // "function"
    pub function: ChatFunctionCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<GoogleExtraContent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatFunctionCall {
    pub name: String,
    pub arguments: String, // JSON-encoded string, not a nested object
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatTool {
    #[serde(rename = "type")]
    pub kind: &'static str, // "function"
    pub function: ChatFunctionDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatFunctionDef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
}

// ---- Non-streaming response ----

#[derive(Debug, Clone, Deserialize)]
pub struct ChatCompletionsResponse {
    pub id: String,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    #[serde(default)]
    pub usage: Option<ChatUsage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatChoice {
    pub message: ChatMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ChatUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

// ---- Streaming chunks (SSE `data: {...}` lines, terminated by `data: [DONE]`) ----

#[derive(Debug, Clone, Deserialize)]
pub struct ChatCompletionChunk {
    #[serde(default)]
    pub choices: Vec<ChatChunkChoice>,
    #[serde(default)]
    pub usage: Option<ChatUsage>,
    #[serde(default)]
    pub error: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatChunkChoice {
    pub delta: ChatChunkDelta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatChunkDelta {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, alias = "reasoning")]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub reasoning_details: Option<Vec<Value>>,
    #[serde(default, alias = "thought_signature")]
    pub thinking_signature: Option<String>,
    #[serde(default)]
    pub extra_content: Option<GoogleExtraContent>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ChatToolCallDelta>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatToolCallDelta {
    pub index: u32,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub function: Option<ChatFunctionCallDelta>,
    #[serde(default, alias = "thought_signature")]
    pub thinking_signature: Option<String>,
    #[serde(default)]
    pub extra_content: Option<GoogleExtraContent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatFunctionCallDelta {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}
