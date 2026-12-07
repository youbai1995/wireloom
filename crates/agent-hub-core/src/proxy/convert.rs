//! Anthropic Messages API ⇄ OpenAI Chat Completions API translation.
//!
//! Claude Code talks the Anthropic wire format; our target providers (GLM,
//! DeepSeek, and most other "OpenAI-compatible" endpoints) speak Chat
//! Completions. This module is the only place that understands both, so
//! adding a new *input* protocol later (e.g. Gemini CLI) means adding a
//! sibling converter, not touching this one.

use super::anthropic::{
    ContentBlock, ContentBlockDelta, ContentBlockStart, Message, MessageContent,
    MessageDeltaPayload, MessageStartPayload, MessagesRequest, MessagesResponse, Role,
    StreamErrorPayload, StreamEvent, ToolResultContent, Usage as AnthropicUsage,
};
use super::openai::{
    ChatChunkDelta, ChatCompletionChunk, ChatCompletionsRequest, ChatCompletionsResponse,
    ChatContent, ChatContentPart, ChatFunctionCall, ChatFunctionDef, ChatImageUrl, ChatMessage,
    ChatTool, ChatToolCall, ChatToolCallDelta, ChatUsage, GoogleExtraContent,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Google Gemini's documented sentinel for bypassing `thought_signature`
/// validation on replayed/synthetic tool calls (used by Magpie when a tool call
/// has no recorded signature, e.g. after a model switch or prior session).
pub const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

const MAX_SIGNATURES: usize = 4000;
const SIGNATURES_FILE_NAME: &str = "gemini-signatures.json";

struct SignatureStore {
    entries: VecDeque<(String, String)>,
    path: Option<PathBuf>,
}

impl SignatureStore {
    fn load() -> Self {
        let path = crate::home_dir().ok().map(|dir| dir.join(SIGNATURES_FILE_NAME));
        let entries = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<Vec<(String, String)>>(&bytes).ok())
            .map(VecDeque::from)
            .unwrap_or_default();
        Self { entries, path }
    }

    fn get(&self, id: &str) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.clone())
    }

    fn put(&mut self, id: &str, sig: &str) {
        let id = id.trim();
        let sig = sig.trim();
        if id.is_empty() || sig.is_empty() || sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR {
            return;
        }
        if self
            .entries
            .back()
            .is_some_and(|(last_id, last_sig)| last_id == id && last_sig == sig)
        {
            return;
        }
        self.entries.retain(|(k, _)| k != id);
        self.entries.push_back((id.to_string(), sig.to_string()));
        while self.entries.len() > MAX_SIGNATURES {
            self.entries.pop_front();
        }
        if let Some(path) = &self.path {
            if let Ok(bytes) = serde_json::to_vec(&self.entries) {
                let tmp = path.with_extension("json.tmp");
                if std::fs::write(&tmp, &bytes).is_ok() {
                    if std::fs::rename(&tmp, path).is_err() {
                        let _ = std::fs::write(path, &bytes);
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
        }
    }
}

static SIGNATURES: OnceLock<Mutex<SignatureStore>> = OnceLock::new();

fn signature_store() -> &'static Mutex<SignatureStore> {
    SIGNATURES.get_or_init(|| Mutex::new(SignatureStore::load()))
}

pub fn keep_signature(call_id: &str, signature: &str) {
    if let Ok(mut store) = signature_store().lock() {
        store.put(call_id, signature);
    }
}

pub fn kept_signature(call_id: &str) -> Option<String> {
    signature_store()
        .lock()
        .ok()
        .and_then(|store| store.get(call_id))
}

pub(crate) fn is_gemini_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("gemini")
}

/// Strips or downgrades JSON Schema keywords that Google's Gemini / Vertex AI
/// `Schema` protobuf rejects (`exclusiveMinimum`, `exclusiveMaximum`, `gt`,
/// `ge`, `$schema`, `additionalProperties`, etc.) while keeping property names
/// inside `properties` intact.
pub(crate) fn sanitize_gemini_schema(schema: Value) -> Value {
    let Value::Object(mut map) = schema else {
        return schema;
    };

    if !map.contains_key("minimum") {
        if let Some(v) = map.get("exclusiveMinimum").filter(|v| v.is_number()).cloned() {
            map.insert("minimum".to_string(), v);
        } else if let Some(v) = map.get("ge").filter(|v| v.is_number()).cloned() {
            map.insert("minimum".to_string(), v);
        }
    }
    if !map.contains_key("maximum") {
        if let Some(v) = map.get("exclusiveMaximum").filter(|v| v.is_number()).cloned() {
            map.insert("maximum".to_string(), v);
        } else if let Some(v) = map.get("le").filter(|v| v.is_number()).cloned() {
            map.insert("maximum".to_string(), v);
        }
    }

    const UNSUPPORTED_KEYS: &[&str] = &[
        "$schema",
        "$id",
        "$defs",
        "definitions",
        "$comment",
        "$ref",
        "additionalProperties",
        "unevaluatedProperties",
        "propertyNames",
        "patternProperties",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "gt",
        "ge",
        "lt",
        "le",
        "multipleOf",
        "minProperties",
        "maxProperties",
        "const",
        "examples",
        "default",
        "title",
        "readOnly",
        "writeOnly",
        "deprecated",
        "contentEncoding",
        "contentMediaType",
        "prefixItems",
        "contains",
        "minContains",
        "maxContains",
        "dependentRequired",
        "dependentSchemas",
        "dependencies",
        "if",
        "then",
        "else",
        "not",
    ];
    for key in UNSUPPORTED_KEYS {
        map.remove(*key);
    }

    if let Some(Value::Object(props)) = map.get_mut("properties") {
        let cleaned = std::mem::take(props)
            .into_iter()
            .map(|(k, v)| (k, sanitize_gemini_schema(v)))
            .collect();
        *props = cleaned;
    }

    if let Some(items) = map.remove("items") {
        let cleaned = match items {
            Value::Array(arr) => arr
                .into_iter()
                .next()
                .map(sanitize_gemini_schema)
                .unwrap_or_else(|| serde_json::json!({})),
            other => sanitize_gemini_schema(other),
        };
        map.insert("items".to_string(), cleaned);
    } else if map.get("type").and_then(Value::as_str) == Some("array") {
        map.insert("items".to_string(), serde_json::json!({}));
    }

    for union_key in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = map.get_mut(union_key) {
            let cleaned = std::mem::take(arr)
                .into_iter()
                .map(sanitize_gemini_schema)
                .collect();
            *arr = cleaned;
        }
    }

    Value::Object(map)
}

pub(crate) fn non_empty(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn extract_delta_signature(delta: &ChatChunkDelta) -> Option<String> {
    non_empty(delta.thinking_signature.as_deref()).or_else(|| {
        delta
            .extra_content
            .as_ref()
            .and_then(GoogleExtraContent::signature)
            .map(str::to_string)
    })
}

pub(crate) fn extract_call_delta_signature(call: &ChatToolCallDelta) -> Option<String> {
    non_empty(call.thinking_signature.as_deref()).or_else(|| {
        call.extra_content
            .as_ref()
            .and_then(GoogleExtraContent::signature)
            .map(str::to_string)
    })
}

pub(crate) fn extract_message_signature(msg: &ChatMessage) -> Option<String> {
    non_empty(msg.thinking_signature.as_deref()).or_else(|| {
        msg.extra_content
            .as_ref()
            .and_then(GoogleExtraContent::signature)
            .map(str::to_string)
    })
}

pub(crate) fn extract_call_signature(call: &ChatToolCall) -> Option<String> {
    non_empty(call.thinking_signature.as_deref())
        .or_else(|| non_empty(call.thought_signature.as_deref()))
        .or_else(|| {
            call.extra_content
                .as_ref()
                .and_then(GoogleExtraContent::signature)
                .map(str::to_string)
        })
}

// ---------------------------------------------------------------------
// Request: Anthropic -> OpenAI
// ---------------------------------------------------------------------

pub fn anthropic_request_to_chat_completions(
    req: MessagesRequest,
    target_model: &str,
) -> ChatCompletionsRequest {
    let mut messages = Vec::new();

    if let Some(system) = req.system {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(ChatContent::Text(system.into_text())),
            reasoning_content: None,
            thinking_signature: None,
            extra_content: None,
            tool_calls: None,
            tool_call_id: None,
        });
    }

    for msg in req.messages {
        messages.extend(convert_message(msg, target_model));
    }

    let is_gemini = is_gemini_model(target_model);
    let tools = req
        .tools
        .into_iter()
        .map(|t| ChatTool {
            kind: "function",
            function: ChatFunctionDef {
                name: t.name,
                description: t.description,
                parameters: if is_gemini {
                    sanitize_gemini_schema(t.input_schema)
                } else {
                    t.input_schema
                },
            },
        })
        .collect();

    ChatCompletionsRequest {
        model: target_model.to_string(),
        messages,
        max_tokens: Some(req.max_tokens),
        temperature: req.temperature,
        top_p: req.top_p,
        stop: req.stop_sequences.filter(|s| !s.is_empty()),
        stream: req.stream,
        tools,
        tool_choice: req.tool_choice.map(convert_tool_choice),
        parallel_tool_calls: None,
    }
}

fn convert_tool_choice(choice: Value) -> Value {
    match choice.get("type").and_then(|v| v.as_str()) {
        Some("auto") => Value::String("auto".to_string()),
        Some("any") => Value::String("required".to_string()),
        Some("tool") => {
            let name = choice.get("name").and_then(|v| v.as_str()).unwrap_or("");
            serde_json::json!({ "type": "function", "function": { "name": name } })
        }
        _ => Value::String("auto".to_string()),
    }
}

/// One Anthropic message can expand into several Chat Completions messages
/// (a `tool_result` block becomes its own `role: "tool"` message).
fn convert_message(msg: Message, target_model: &str) -> Vec<ChatMessage> {
    let role = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
    };

    let blocks = match msg.content {
        MessageContent::Text(text) => {
            return vec![ChatMessage {
                role: role.to_string(),
                content: Some(ChatContent::Text(text)),
                reasoning_content: None,
                thinking_signature: None,
                extra_content: None,
                tool_calls: None,
                tool_call_id: None,
            }];
        }
        MessageContent::Blocks(blocks) => blocks,
    };

    if msg.role == Role::System {
        let text = blocks
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        return vec![ChatMessage {
            role: "system".to_string(),
            content: Some(ChatContent::Text(text)),
            reasoning_content: None,
            thinking_signature: None,
            extra_content: None,
            tool_calls: None,
            tool_call_id: None,
        }];
    }

    let is_gemini = is_gemini_model(target_model);
    let mut out = Vec::new();
    let mut parts = Vec::new();
    let mut reasoning_parts = Vec::new();
    let mut block_signature: Option<String> = None;
    let mut tool_calls = Vec::new();

    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(ChatContentPart::Text { text }),
            ContentBlock::Thinking {
                thinking,
                signature,
            } => {
                if !thinking.is_empty() {
                    reasoning_parts.push(thinking);
                }
                if let Some(sig) = non_empty(signature.as_deref()) {
                    block_signature = Some(sig);
                }
            }
            ContentBlock::RedactedThinking { data } => {
                if block_signature.is_none() {
                    block_signature = non_empty(Some(data.as_str()));
                }
            }
            ContentBlock::Image { source } => parts.push(ChatContentPart::ImageUrl {
                image_url: ChatImageUrl {
                    url: format!("data:{};base64,{}", source.media_type, source.data),
                },
            }),
            ContentBlock::ToolUse { id, name, input } => {
                let recorded = kept_signature(&id).or_else(|| block_signature.clone());
                if let (Some(sig), false) = (&recorded, id.is_empty()) {
                    keep_signature(&id, sig);
                }
                let effective_sig = if is_gemini {
                    Some(recorded.unwrap_or_else(|| SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_string()))
                } else {
                    None
                };
                tool_calls.push(ChatToolCall {
                    id,
                    kind: "function".to_string(),
                    function: ChatFunctionCall {
                        name,
                        arguments: input.to_string(),
                    },
                    thinking_signature: effective_sig.clone(),
                    thought_signature: effective_sig.clone(),
                    extra_content: effective_sig.map(GoogleExtraContent::from_signature),
                });
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                // tool_result blocks stand on their own as separate "tool"
                // messages; flush anything accumulated so far first to
                // keep message order intact.
                if !parts.is_empty() || !tool_calls.is_empty() || !reasoning_parts.is_empty() {
                    out.push(flush(
                        role,
                        is_gemini,
                        &mut parts,
                        &mut reasoning_parts,
                        &mut block_signature,
                        &mut tool_calls,
                    ));
                }
                let text = tool_result_text(content, is_error);
                out.push(ChatMessage {
                    role: "tool".to_string(),
                    content: Some(ChatContent::Text(text)),
                    reasoning_content: None,
                    thinking_signature: None,
                    extra_content: None,
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id),
                });
            }
            ContentBlock::Unknown(val) => {
                if let Some(text) = unknown_block_text(&val) {
                    parts.push(ChatContentPart::Text { text });
                }
            }
        }
    }

    if !parts.is_empty() || !tool_calls.is_empty() || !reasoning_parts.is_empty() {
        out.push(flush(
            role,
            is_gemini,
            &mut parts,
            &mut reasoning_parts,
            &mut block_signature,
            &mut tool_calls,
        ));
    }
    out
}

fn flush(
    role: &str,
    is_gemini: bool,
    parts: &mut Vec<ChatContentPart>,
    reasoning_parts: &mut Vec<String>,
    block_signature: &mut Option<String>,
    tool_calls: &mut Vec<ChatToolCall>,
) -> ChatMessage {
    let content = if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        match parts.remove(0) {
            ChatContentPart::Text { text } => Some(ChatContent::Text(text)),
            other => Some(ChatContent::Parts(vec![other])),
        }
    } else {
        Some(ChatContent::Parts(std::mem::take(parts)))
    };
    let reasoning_content = if reasoning_parts.is_empty() {
        None
    } else {
        Some(std::mem::take(reasoning_parts).join("\n"))
    };
    let prev_sig = block_signature.take();
    let msg_sig = if is_gemini {
        tool_calls
            .iter()
            .find_map(|tc| tc.thinking_signature.clone())
            .or(prev_sig)
    } else {
        None
    };
    ChatMessage {
        role: role.to_string(),
        content,
        reasoning_content,
        thinking_signature: msg_sig,
        extra_content: None,
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(std::mem::take(tool_calls))
        },
        tool_call_id: None,
    }
}

fn unknown_block_text(val: &Value) -> Option<String> {
    if val.get("type").and_then(Value::as_str) == Some("tool_reference") {
        if let Some(name) = val.get("tool_name").and_then(Value::as_str) {
            return Some(format!("[tool_reference: {name}]"));
        }
    }
    if let Some(text) = val.get("text").and_then(Value::as_str) {
        if !text.is_empty() {
            return Some(text.to_string());
        }
    }
    if let Some(content) = val.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            return Some(content.to_string());
        }
    }
    None
}

fn tool_result_text(content: Option<ToolResultContent>, is_error: bool) -> String {
    let text = match content {
        None => String::new(),
        Some(ToolResultContent::Text(t)) => t,
        Some(ToolResultContent::Blocks(blocks)) => blocks
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                ContentBlock::Unknown(val) => unknown_block_text(&val),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    if is_error {
        format!("Error: {text}")
    } else {
        text
    }
}

// ---------------------------------------------------------------------
// Non-streaming response: OpenAI -> Anthropic
// ---------------------------------------------------------------------

pub fn chat_completions_response_to_messages(
    resp: ChatCompletionsResponse,
    requested_model: &str,
) -> MessagesResponse {
    let choice = resp.choices.into_iter().next();
    let mut content = Vec::new();
    let mut stop_reason = None;

    if let Some(choice) = choice {
        let mut turn_sig = extract_message_signature(&choice.message);
        let thinking_text = choice
            .message
            .reasoning_content
            .clone()
            .filter(|s| !s.is_empty());
        let mut tool_blocks = Vec::new();
        if let Some(calls) = choice.message.tool_calls {
            for call in calls {
                let call_sig = extract_call_signature(&call).or_else(|| turn_sig.clone());
                if let Some(sig) = &call_sig {
                    keep_signature(&call.id, sig);
                    if turn_sig.is_none() {
                        turn_sig = Some(sig.clone());
                    }
                }
                // Anthropic's schema requires `tool_use.input` to be a JSON
                // object. Providers that emit `""` or `"null"` for a
                // parameterless tool call must map to `{}` rather than `null`.
                let input = match serde_json::from_str::<Value>(&call.function.arguments) {
                    Ok(Value::Object(map)) => Value::Object(map),
                    _ => Value::Object(Default::default()),
                };
                tool_blocks.push(ContentBlock::ToolUse {
                    id: call.id,
                    name: call.function.name,
                    input,
                });
            }
        }
        if thinking_text.is_some() || turn_sig.is_some() {
            content.push(ContentBlock::Thinking {
                thinking: thinking_text.unwrap_or_default(),
                signature: turn_sig,
            });
        }
        if let Some(text) = choice.message.content.and_then(content_as_text) {
            if !text.is_empty() {
                content.push(ContentBlock::Text { text });
            }
        }
        content.extend(tool_blocks);
        stop_reason = choice.finish_reason.as_deref().map(map_finish_reason);
    }

    let usage = resp
        .usage
        .map(|u| AnthropicUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
        })
        .unwrap_or(AnthropicUsage {
            input_tokens: 0,
            output_tokens: 0,
        });

    MessagesResponse {
        id: resp.id,
        kind: "message",
        role: "assistant",
        model: if resp.model.is_empty() {
            requested_model.to_string()
        } else {
            resp.model
        },
        content,
        stop_reason,
        usage,
    }
}

pub(crate) fn content_as_text(content: ChatContent) -> Option<String> {
    match content {
        ChatContent::Text(t) => Some(t),
        ChatContent::Parts(parts) => {
            let joined = parts
                .into_iter()
                .filter_map(|p| match p {
                    ChatContentPart::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            Some(joined)
        }
    }
}

fn map_finish_reason(reason: &str) -> String {
    match reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        "content_filter" => "end_turn",
        other => other,
    }
    .to_string()
}

// ---------------------------------------------------------------------
// Streaming response: OpenAI SSE chunks -> Anthropic SSE events
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    None,
    Thinking,
    Text,
    ToolUse,
}

/// Chat Completions streams deltas keyed by a flat `tool_calls[].index`;
/// Anthropic streams explicitly-bracketed content blocks
/// (`content_block_start` ... `content_block_delta`* ... `content_block_stop`).
/// This turns the former into the latter, tracking which block is
/// currently "open" so we emit start/stop transitions at the right time.
pub struct StreamConverter {
    message_id: String,
    model: String,
    open_block: OpenBlock,
    block_index: u32,
    started: bool,
    /// tool_call index (from the OpenAI delta) -> our Anthropic block index,
    /// since a tool call can be the first content emitted (no text block
    /// before it).
    current_tool_call_index: Option<u32>,
    /// Latest usage seen on any chunk. Providers that report usage do it either
    /// on the `finish_reason` chunk or on a final chunk whose `choices` is
    /// empty — and `feed` returns early on the latter, so this is captured
    /// before that early return rather than inside the `finish_reason` branch.
    /// Used only for the request log; it never changes what we emit.
    usage: Option<ChatUsage>,
    /// Gemini `thought_signature` / `thinking_signature` captured from any
    /// chunk in this stream and associated with all tool calls in the turn.
    turn_signature: Option<String>,
    /// Whether `signature_delta` has already been emitted on a `thinking` block
    /// during this stream so the client stores the signature in its transcript.
    signature_emitted: bool,
    /// All tool call IDs seen during this stream.
    tool_call_ids: Vec<String>,
    /// True if the upstream emitted an in-stream error payload.
    had_error: bool,
    /// True once `MessageDelta` has been emitted.
    message_delta_emitted: bool,
    /// True once `finish()` has emitted `MessageStop`.
    finished: bool,
}

impl StreamConverter {
    pub fn new(message_id: String, model: String) -> Self {
        Self {
            message_id,
            model,
            open_block: OpenBlock::None,
            block_index: 0,
            started: false,
            current_tool_call_index: None,
            usage: None,
            turn_signature: None,
            signature_emitted: false,
            tool_call_ids: Vec::new(),
            had_error: false,
            message_delta_emitted: false,
            finished: false,
        }
    }

    pub fn had_error(&self) -> bool {
        self.had_error
    }

    /// Token usage for this stream, if the upstream reported any.
    ///
    /// `None` means the provider never told us — which is the common case,
    /// since the proxy deliberately does not ask for it via `stream_options`.
    /// Callers must keep that distinct from `Some(0, 0)`.
    pub fn usage(&self) -> Option<ChatUsage> {
        self.usage
    }

    pub fn start(&mut self) -> Vec<StreamEvent> {
        self.started = true;
        vec![StreamEvent::MessageStart {
            message: MessageStartPayload {
                id: self.message_id.clone(),
                kind: "message",
                role: "assistant",
                model: self.model.clone(),
                content: Vec::new(),
                usage: AnthropicUsage {
                    input_tokens: 0,
                    output_tokens: 0,
                },
            },
        }]
    }

    pub fn feed(&mut self, chunk: ChatCompletionChunk) -> Vec<StreamEvent> {
        // Capture usage before the early return below: a usage-only final chunk
        // has an empty `choices` and would otherwise be discarded unread.
        if chunk.usage.is_some() {
            self.usage = chunk.usage;
        }

        let mut events = Vec::new();
        if let Some(err) = chunk.error {
            self.had_error = true;
            events.extend(self.close_open_block());
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            events.push(StreamEvent::Error {
                error: StreamErrorPayload {
                    kind: "api_error",
                    message,
                },
            });
            return events;
        }

        let Some(choice) = chunk.choices.into_iter().next() else {
            return events;
        };
        events.extend(self.feed_delta(choice.delta));

        if let Some(reason) = choice.finish_reason {
            events.extend(self.close_open_block());
            self.message_delta_emitted = true;
            events.push(StreamEvent::MessageDelta {
                delta: MessageDeltaPayload {
                    stop_reason: Some(map_finish_reason(&reason)),
                },
                usage: chunk
                    .usage
                    .or(self.usage)
                    .map(|u| AnthropicUsage {
                        input_tokens: u.prompt_tokens,
                        output_tokens: u.completion_tokens,
                    })
                    .unwrap_or(AnthropicUsage {
                        input_tokens: 0,
                        output_tokens: 0,
                    }),
            });
        }
        events
    }

    fn record_turn_signature(&mut self, sig: String) {
        for id in &self.tool_call_ids {
            keep_signature(id, &sig);
        }
        self.turn_signature = Some(sig);
    }

    fn emit_synthetic_signature_block(&mut self, sig: String) -> Vec<StreamEvent> {
        let mut events = self.close_open_block();
        let idx = self.block_index;
        self.signature_emitted = true;
        self.block_index += 1;
        events.push(StreamEvent::ContentBlockStart {
            index: idx,
            content_block: ContentBlockStart::Thinking {
                thinking: String::new(),
            },
        });
        events.push(StreamEvent::ContentBlockDelta {
            index: idx,
            delta: ContentBlockDelta::SignatureDelta { signature: sig },
        });
        events.push(StreamEvent::ContentBlockStop { index: idx });
        events
    }

    fn feed_delta(&mut self, delta: ChatChunkDelta) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if let Some(sig) = extract_delta_signature(&delta) {
            self.record_turn_signature(sig);
        }

        if let Some(thinking) = delta.reasoning_content.filter(|s| !s.is_empty()) {
            if self.open_block != OpenBlock::Thinking {
                events.extend(self.close_open_block());
                events.push(StreamEvent::ContentBlockStart {
                    index: self.block_index,
                    content_block: ContentBlockStart::Thinking {
                        thinking: String::new(),
                    },
                });
                self.open_block = OpenBlock::Thinking;
            }
            events.push(StreamEvent::ContentBlockDelta {
                index: self.block_index,
                delta: ContentBlockDelta::ThinkingDelta { thinking },
            });
        }

        if let Some(text) = delta.content.filter(|s| !s.is_empty()) {
            if self.open_block != OpenBlock::Text {
                events.extend(self.close_open_block());
                events.push(StreamEvent::ContentBlockStart {
                    index: self.block_index,
                    content_block: ContentBlockStart::Text {
                        text: String::new(),
                    },
                });
                self.open_block = OpenBlock::Text;
            }
            events.push(StreamEvent::ContentBlockDelta {
                index: self.block_index,
                delta: ContentBlockDelta::TextDelta { text },
            });
        }

        if let Some(tool_calls) = delta.tool_calls {
            for call in &tool_calls {
                if let Some(call_sig) = extract_call_delta_signature(call) {
                    if self.turn_signature.is_none() {
                        self.record_turn_signature(call_sig);
                    }
                }
            }
            if !self.signature_emitted {
                if let Some(sig) = self.turn_signature.clone() {
                    if self.open_block == OpenBlock::Thinking {
                        events.extend(self.close_open_block());
                    } else {
                        events.extend(self.emit_synthetic_signature_block(sig));
                    }
                }
            }
            for call in tool_calls {
                let per_call_sig = extract_call_delta_signature(&call);
                if let Some(id) = call.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !self.tool_call_ids.iter().any(|existing| existing == id) {
                        self.tool_call_ids.push(id.to_string());
                    }
                    if let Some(sig) = per_call_sig.as_deref().or(self.turn_signature.as_deref()) {
                        keep_signature(id, sig);
                    }
                }
                let is_new_call = self.current_tool_call_index != Some(call.index);
                if self.open_block != OpenBlock::ToolUse || is_new_call {
                    events.extend(self.close_open_block());
                    let name = call
                        .function
                        .as_ref()
                        .and_then(|f| f.name.clone())
                        .unwrap_or_default();
                    events.push(StreamEvent::ContentBlockStart {
                        index: self.block_index,
                        content_block: ContentBlockStart::ToolUse {
                            id: call.id.clone().unwrap_or_default(),
                            name,
                            input: Value::Object(Default::default()),
                        },
                    });
                    self.open_block = OpenBlock::ToolUse;
                    self.current_tool_call_index = Some(call.index);
                }
                if let Some(args) = call.function.and_then(|f| f.arguments) {
                    events.push(StreamEvent::ContentBlockDelta {
                        index: self.block_index,
                        delta: ContentBlockDelta::InputJsonDelta { partial_json: args },
                    });
                }
            }
        }

        events
    }

    fn close_open_block(&mut self) -> Vec<StreamEvent> {
        if self.open_block == OpenBlock::None {
            return Vec::new();
        }
        let mut events = Vec::new();
        if self.open_block == OpenBlock::Thinking && !self.signature_emitted {
            if let Some(sig) = self.turn_signature.clone() {
                self.signature_emitted = true;
                events.push(StreamEvent::ContentBlockDelta {
                    index: self.block_index,
                    delta: ContentBlockDelta::SignatureDelta { signature: sig },
                });
            }
        }
        events.push(StreamEvent::ContentBlockStop {
            index: self.block_index,
        });
        self.open_block = OpenBlock::None;
        self.current_tool_call_index = None;
        self.block_index += 1;
        events
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut events = Vec::new();
        if !self.started {
            events.extend(self.start());
        }
        if let Some(sig) = &self.turn_signature {
            for id in &self.tool_call_ids {
                keep_signature(id, sig);
            }
        }
        events.extend(self.close_open_block());
        if !self.message_delta_emitted {
            self.message_delta_emitted = true;
            events.push(StreamEvent::MessageDelta {
                delta: MessageDeltaPayload {
                    stop_reason: Some("end_turn".to_string()),
                },
                usage: self
                    .usage
                    .map(|u| AnthropicUsage {
                        input_tokens: u.prompt_tokens,
                        output_tokens: u.completion_tokens,
                    })
                    .unwrap_or(AnthropicUsage {
                        input_tokens: 0,
                        output_tokens: 0,
                    }),
            });
        }
        events.push(StreamEvent::MessageStop);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::openai::ChatChoice;
    use serde_json::json;

    #[test]
    fn parameterless_tool_call_normalizes_empty_or_null_arguments_to_empty_object() {
        for raw_args in ["", "   ", "null", "{}"] {
            let resp = ChatCompletionsResponse {
                id: "chatcmpl-1".into(),
                model: "glm-4.6".into(),
                choices: vec![ChatChoice {
                    message: ChatMessage {
                        role: "assistant".into(),
                        content: None,
                        reasoning_content: None,
                        thinking_signature: None,
                        extra_content: None,
                        tool_calls: Some(vec![ChatToolCall {
                            id: "call_1".into(),
                            kind: "function".into(),
                            function: ChatFunctionCall {
                                name: "list_files".into(),
                                arguments: raw_args.into(),
                            },
                            thinking_signature: None,
                            thought_signature: None,
                            extra_content: None,
                        }]),
                        tool_call_id: None,
                    },
                    finish_reason: Some("tool_calls".into()),
                }],
                usage: None,
            };
            let converted = chat_completions_response_to_messages(resp, "glm-4.6");
            assert_eq!(converted.content.len(), 1);
            match &converted.content[0] {
                ContentBlock::ToolUse { input, .. } => {
                    assert_eq!(input, &json!({}), "failed for raw_args={raw_args:?}");
                }
                other => panic!("expected ToolUse, got {other:?}"),
            }
        }
    }

    #[test]
    fn gemini_streaming_signature_records_for_all_turn_tool_calls_and_replays() {
        let mut conv = StreamConverter::new("msg_1".into(), "claude-sonnet-5-r2".into());
        let mut events = conv.start();

        // First tool call chunk carries the turn's thinking_signature on delta.
        let chunk1: ChatCompletionChunk = serde_json::from_value(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "",
                    "tool_calls": [{"index": 0, "id": "call_sig_a", "type": "function", "function": {"name": "Read"}}],
                    "thinking_signature": "sig-gemini-turn-1"
                },
                "finish_reason": null
            }]
        }))
        .unwrap();
        events.extend(conv.feed(chunk1));

        // Second parallel tool call in the same turn has no signature on its chunk,
        // but must inherit the turn's signature.
        let chunk2: ChatCompletionChunk = serde_json::from_value(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "",
                    "tool_calls": [{"index": 1, "id": "call_sig_b", "type": "function", "function": {"name": "Grep"}}]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
        events.extend(conv.feed(chunk2));
        events.extend(conv.finish());

        assert_eq!(kept_signature("call_sig_a").as_deref(), Some("sig-gemini-turn-1"));
        assert_eq!(kept_signature("call_sig_b").as_deref(), Some("sig-gemini-turn-1"));

        // Verify signature_delta was emitted into the Anthropic SSE stream.
        let serialized = serde_json::to_string(&events).unwrap();
        assert!(serialized.contains("\"signature_delta\""));
        assert!(serialized.contains("sig-gemini-turn-1"));

        // Next turn: client sends back tool_use blocks without thinking blocks.
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-5-r2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "check files"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_sig_a", "name": "Read", "input": {"file_path": "a.rs"}},
                    {"type": "tool_use", "id": "call_sig_b", "name": "Grep", "input": {"pattern": "foo"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_sig_a", "content": "fn main() {}"},
                    {"type": "tool_result", "tool_use_id": "call_sig_b", "content": "a.rs:1"}
                ]}
            ]
        }))
        .unwrap();

        let chat_req = anthropic_request_to_chat_completions(req, "gemini-4-argon");
        let assistant_msg = &chat_req.messages[1];
        assert_eq!(
            assistant_msg.thinking_signature.as_deref(),
            Some("sig-gemini-turn-1")
        );
        let calls = assistant_msg.tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(
                call.thinking_signature.as_deref(),
                Some("sig-gemini-turn-1")
            );
            assert_eq!(call.thought_signature.as_deref(), Some("sig-gemini-turn-1"));
            assert_eq!(
                call.extra_content.as_ref().and_then(|e| e.signature()),
                Some("sig-gemini-turn-1")
            );
        }
    }

    #[test]
    fn gemini_unrecorded_tool_call_falls_back_to_skip_validator_sentinel() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-5-r2",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "read file"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "let me read"},
                    {"type": "tool_use", "id": "call_never_seen_before", "name": "Read", "input": {"file_path": "x.txt"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_never_seen_before", "content": "ok"}
                ]}
            ]
        }))
        .unwrap();

        // For Gemini: injects skip_thought_signature_validator and preserves reasoning_content.
        let gemini_req = anthropic_request_to_chat_completions(req.clone(), "gemini-4-argon");
        let msg = &gemini_req.messages[1];
        assert_eq!(msg.reasoning_content.as_deref(), Some("let me read"));
        assert_eq!(
            msg.thinking_signature.as_deref(),
            Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        );
        let tc = &msg.tool_calls.as_ref().unwrap()[0];
        assert_eq!(
            tc.thought_signature.as_deref(),
            Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        );
        assert_eq!(
            tc.extra_content.as_ref().and_then(|e| e.signature()),
            Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        );

        // For non-Gemini: preserves reasoning_content without injecting Gemini signature fields.
        let ds_req = anthropic_request_to_chat_completions(req, "deepseek-v4-pro");
        let ds_msg = &ds_req.messages[1];
        assert_eq!(ds_msg.reasoning_content.as_deref(), Some("let me read"));
        assert!(ds_msg.thinking_signature.is_none());
        let ds_tc = &ds_msg.tool_calls.as_ref().unwrap()[0];
        assert!(ds_tc.thinking_signature.is_none());
        assert!(ds_tc.thought_signature.is_none());
        assert!(ds_tc.extra_content.is_none());
    }

    #[test]
    fn gemini_tool_schema_sanitizes_unsupported_keywords_and_preserves_property_names() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-5-r2",
            "max_tokens": 1024,
            "tools": [{
                "name": "mcp_tool",
                "description": "test",
                "input_schema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "limit": {
                            "type": "integer",
                            "exclusiveMinimum": 0,
                            "exclusiveMaximum": 100
                        },
                        "default": {
                            "type": "string",
                            "default": "fallback"
                        },
                        "tags": {
                            "type": "array"
                        }
                    },
                    "required": ["limit"]
                }
            }],
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let gemini_req = anthropic_request_to_chat_completions(req.clone(), "gemini-3.8-flash");
        let params = &gemini_req.tools[0].function.parameters;
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
        assert_eq!(params["properties"]["limit"]["minimum"], 0);
        assert_eq!(params["properties"]["limit"]["maximum"], 100);
        assert!(params["properties"]["limit"].get("exclusiveMinimum").is_none());
        assert!(params["properties"]["limit"].get("exclusiveMaximum").is_none());
        // Property literally named "default" is kept, while schema keyword "default" inside it is stripped.
        assert_eq!(params["properties"]["default"]["type"], "string");
        assert!(params["properties"]["default"].get("default").is_none());
        // Missing items on array is filled with {}.
        assert_eq!(params["properties"]["tags"]["items"], json!({}));

        // Non-Gemini keeps schema untouched.
        let ds_req = anthropic_request_to_chat_completions(req, "deepseek-v4-pro");
        assert_eq!(
            ds_req.tools[0].function.parameters["properties"]["limit"]["exclusiveMinimum"],
            0
        );
    }

    #[test]
    fn unknown_content_blocks_and_null_content_do_not_fail_request_conversion() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-5-r2",
            "max_tokens": 1024,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "hello" },
                        { "type": "document", "source": { "type": "text", "data": "doc" } }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "id": "toolu_1", "name": "ToolSearch", "input": { "query": "web" } }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "is_error": null,
                            "content": [
                                { "type": "tool_reference", "tool_name": "WebSearch" },
                                { "type": "text", "text": "loaded" }
                            ]
                        }
                    ]
                },
                {
                    "role": "assistant",
                    "content": null
                }
            ]
        }))
        .expect("request with tool_reference/document/null content should deserialize");

        let chat_req = anthropic_request_to_chat_completions(req, "deepseek-v4-pro");
        assert_eq!(chat_req.messages.len(), 4);
        assert_eq!(chat_req.messages[2].role, "tool");
        match chat_req.messages[2].content.as_ref() {
            Some(ChatContent::Text(t)) => {
                assert!(t.contains("[tool_reference: WebSearch]"));
                assert!(t.contains("loaded"));
            }
            other => panic!("expected tool text, got {other:?}"),
        }
    }

    #[test]
    fn stream_converter_finish_is_idempotent_and_emits_message_delta_on_early_eof() {
        let mut conv = StreamConverter::new("msg_eof".into(), "deepseek-v4-pro".into());
        let first = conv.finish();
        assert!(matches!(first.first(), Some(StreamEvent::MessageStart { .. })));
        assert!(first
            .iter()
            .any(|e| matches!(e, StreamEvent::MessageDelta { .. })));
        assert!(matches!(first.last(), Some(StreamEvent::MessageStop)));

        // Calling finish() a second time emits nothing.
        assert!(conv.finish().is_empty());
    }
}
