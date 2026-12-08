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
    apply_thinking_intent, normalize_chat_request_for_model, requires_reasoning_on_tool_calls,
    ChatChunkDelta, ChatCompletionChunk, ChatCompletionsRequest, ChatCompletionsResponse,
    ChatContent, ChatContentPart, ChatFunctionCall, ChatFunctionDef, ChatImageUrl, ChatMessage,
    ChatTool, ChatToolCall, ChatToolCallDelta, ChatUsage, GoogleExtraContent, ThinkingIntent,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Google Gemini's documented sentinel for bypassing `thought_signature`
/// validation on replayed/synthetic tool calls (used by Magpie when a tool call
/// has no recorded signature, e.g. after a model switch or prior session).
pub const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";
pub(crate) const INTERRUPTED_TOOL_OUTPUT: &str =
    "[The result of this tool call is unavailable: the turn was interrupted.]";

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
/// `ge`, `$schema`, `additionalProperties`, union `type` arrays, unsupported
/// `format` values, unresolved `$ref`, etc.) while keeping property names
/// inside `properties` intact.
pub(crate) fn sanitize_gemini_schema(schema: Value) -> Value {
    let mut defs = Map::new();
    if let Value::Object(ref root) = schema {
        for key in ["$defs", "definitions"] {
            if let Some(Value::Object(map)) = root.get(key) {
                for (k, v) in map {
                    defs.insert(k.clone(), v.clone());
                }
            }
        }
    }
    let resolved = if defs.is_empty() {
        schema
    } else {
        inline_schema_refs(schema, &defs, 0)
    };
    sanitize_gemini_schema_node(resolved)
}

fn inline_schema_refs(schema: Value, defs: &Map<String, Value>, depth: usize) -> Value {
    if depth >= 16 {
        return schema;
    }
    match schema {
        Value::Object(mut map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str).map(str::to_string) {
                let def_name = ref_str
                    .strip_prefix("#/$defs/")
                    .or_else(|| ref_str.strip_prefix("#/definitions/"));
                if let Some(target) = def_name.and_then(|name| defs.get(name)).cloned() {
                    map.remove("$ref");
                    let mut inlined = inline_schema_refs(target, defs, depth + 1);
                    if let Value::Object(ref mut inlined_map) = inlined {
                        for (k, v) in map {
                            inlined_map
                                .entry(k)
                                .or_insert_with(|| inline_schema_refs(v, defs, depth + 1));
                        }
                    }
                    return inlined;
                }
            }
            for (_, v) in map.iter_mut() {
                let taken = std::mem::replace(v, Value::Null);
                *v = inline_schema_refs(taken, defs, depth + 1);
            }
            Value::Object(map)
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|item| inline_schema_refs(item, defs, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

fn is_null_type_schema(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.get("type").and_then(Value::as_str) == Some("null"))
}

fn is_allowed_gemini_format(schema_type: Option<&str>, format: &str) -> bool {
    match schema_type {
        Some("string") | None => matches!(format, "enum" | "date-time"),
        Some("number") => matches!(format, "float" | "double"),
        Some("integer") => matches!(format, "int32" | "int64"),
        _ => false,
    }
}

fn sanitize_gemini_schema_node(schema: Value) -> Value {
    let Value::Object(mut map) = schema else {
        return schema;
    };

    // Collapse nullable two-branch `anyOf` / `oneOf` (e.g. `[{"type":"string"},{"type":"null"}]`).
    for union_key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = map.get(union_key) {
            if arr.len() == 2 && arr.iter().any(is_null_type_schema) {
                let non_null = arr.iter().find(|v| !is_null_type_schema(v)).cloned();
                if let Some(Value::Object(inner)) = non_null {
                    map.remove(union_key);
                    for (k, v) in inner {
                        map.entry(k).or_insert(v);
                    }
                    map.insert("nullable".to_string(), Value::Bool(true));
                }
            }
        }
    }

    // Downgrade JSON Schema `type: ["string", "null"]` array to single type + `nullable: true`.
    if let Some(Value::Array(types)) = map.get("type").cloned() {
        let mut non_null: Vec<String> = Vec::new();
        let mut has_null = false;
        for t in types {
            if let Some(s) = t.as_str() {
                if s == "null" {
                    has_null = true;
                } else {
                    non_null.push(s.to_string());
                }
            }
        }
        if let Some(first) = non_null.into_iter().next() {
            map.insert("type".to_string(), Value::String(first));
        } else {
            map.insert("type".to_string(), Value::String("string".to_string()));
        }
        if has_null {
            map.insert("nullable".to_string(), Value::Bool(true));
        }
    }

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

    // Filter `format` to Gemini's allowed whitelist.
    let schema_type = map.get("type").and_then(Value::as_str).map(str::to_string);
    if let Some(fmt) = map.get("format").and_then(Value::as_str) {
        if !is_allowed_gemini_format(schema_type.as_deref(), fmt) {
            map.remove("format");
        }
    }

    // Gemini `Schema.enum` only accepts string values on `type: "string"`.
    if let Some(Value::Array(vals)) = map.remove("enum") {
        if schema_type.as_deref().is_none_or(|t| t == "string") {
            let str_vals: Vec<Value> = vals
                .into_iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(Value::String(s)),
                    Value::Number(n) => Some(Value::String(n.to_string())),
                    Value::Bool(b) => Some(Value::String(b.to_string())),
                    _ => None,
                })
                .collect();
            if !str_vals.is_empty() {
                map.entry("type".to_string())
                    .or_insert_with(|| Value::String("string".to_string()));
                map.insert("enum".to_string(), Value::Array(str_vals));
            }
        }
    }

    if let Some(Value::Object(props)) = map.get_mut("properties") {
        let cleaned = std::mem::take(props)
            .into_iter()
            .map(|(k, v)| (k, sanitize_gemini_schema_node(v)))
            .collect();
        *props = cleaned;
    }

    // Ensure `required` only references declared properties and drop empty `required`.
    if let Some(Value::Array(req)) = map.remove("required") {
        let prop_keys: Option<std::collections::HashSet<String>> = map
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect());
        let filtered: Vec<Value> = req
            .into_iter()
            .filter(|v| {
                v.as_str()
                    .is_some_and(|k| prop_keys.as_ref().is_none_or(|keys| keys.contains(k)))
            })
            .collect();
        if !filtered.is_empty() {
            map.insert("required".to_string(), Value::Array(filtered));
        }
    }

    if let Some(items) = map.remove("items") {
        let cleaned = match items {
            Value::Array(arr) => arr
                .into_iter()
                .next()
                .map(sanitize_gemini_schema_node)
                .unwrap_or_else(|| serde_json::json!({})),
            other => sanitize_gemini_schema_node(other),
        };
        map.insert("items".to_string(), cleaned);
    } else if map.get("type").and_then(Value::as_str) == Some("array") {
        map.insert("items".to_string(), serde_json::json!({}));
    }

    for union_key in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = map.get_mut(union_key) {
            let cleaned = std::mem::take(arr)
                .into_iter()
                .map(sanitize_gemini_schema_node)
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

/// Extracts reasoning text from OpenRouter's `reasoning_details` array.
pub(crate) fn extract_reasoning_details_text(details: Option<&[Value]>) -> Option<String> {
    let entries = details?;
    let mut parts = Vec::new();
    for entry in entries {
        let text = entry
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| entry.get("summary").and_then(Value::as_str));
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            parts.push(t);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(""))
    }
}

/// Extracts an encrypted thought signature from OpenRouter's `reasoning_details`
/// array and persists any call-scoped `id -> data` binding immediately.
pub(crate) fn extract_reasoning_details_signature(details: Option<&[Value]>) -> Option<String> {
    let entries = details?;
    let mut first_sig: Option<String> = None;
    for entry in entries {
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let sig = if kind == "reasoning.encrypted" {
            entry.get("data").and_then(Value::as_str)
        } else {
            None
        }
        .or_else(|| entry.get("thought_signature").and_then(Value::as_str))
        .or_else(|| entry.get("signature").and_then(Value::as_str))
        .and_then(|s| non_empty(Some(s)));

        if let Some(s) = sig {
            if let Some(id) = entry
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                keep_signature(id, &s);
            }
            if first_sig.is_none() {
                first_sig = Some(s);
            }
        }
    }
    first_sig
}

pub(crate) fn extract_delta_signature(delta: &ChatChunkDelta) -> Option<String> {
    non_empty(delta.thinking_signature.as_deref())
        .or_else(|| {
            delta
                .extra_content
                .as_ref()
                .and_then(GoogleExtraContent::signature)
                .map(str::to_string)
        })
        .or_else(|| extract_reasoning_details_signature(delta.reasoning_details.as_deref()))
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
    non_empty(msg.thinking_signature.as_deref())
        .or_else(|| {
            msg.extra_content
                .as_ref()
                .and_then(GoogleExtraContent::signature)
                .map(str::to_string)
        })
        .or_else(|| extract_reasoning_details_signature(msg.reasoning_details.as_deref()))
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

/// Streaming parser that splits leading `<think>...</think>` or
/// `<thought>...</thought>` tags emitted inside `content` by relays/models
/// (MiniMax, vLLM, SGLang, Ollama) into `(thinking_chunk, text_chunk)`.
/// Only activates when the assistant output begins with an opening tag so
/// later mentions of `<think>` inside code/prose are never misparsed.
#[derive(Debug, Clone)]
pub(crate) enum ThinkTagParser {
    Start { pending: String },
    Inside { close_tag: &'static str, pending: String },
    AfterClose,
    Plain,
}

impl Default for ThinkTagParser {
    fn default() -> Self {
        Self::Start {
            pending: String::new(),
        }
    }
}

fn longest_ascii_suffix_prefix(haystack: &str, needle: &str) -> usize {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let max_len = h.len().min(n.len().saturating_sub(1));
    for len in (1..=max_len).rev() {
        if &h[h.len() - len..] == &n[..len] {
            return len;
        }
    }
    0
}

impl ThinkTagParser {
    pub fn feed(&mut self, chunk: &str) -> (Option<String>, Option<String>) {
        if chunk.is_empty() {
            return (None, None);
        }
        match self {
            ThinkTagParser::Plain => (None, Some(chunk.to_string())),
            ThinkTagParser::AfterClose => {
                let trimmed = chunk.trim_start_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    (None, None)
                } else {
                    *self = ThinkTagParser::Plain;
                    (None, Some(trimmed.to_string()))
                }
            }
            ThinkTagParser::Start { pending } => {
                pending.push_str(chunk);
                let trimmed = pending.trim_start();
                if trimmed.is_empty() {
                    return (None, None);
                }
                const OPEN_TAGS: [(&str, &str); 2] = [
                    ("<think>", "</think>"),
                    ("<thought>", "</thought>"),
                ];
                for (open, close) in OPEN_TAGS {
                    if let Some(rest) = trimmed.strip_prefix(open) {
                        let rest = rest.to_string();
                        *self = ThinkTagParser::Inside {
                            close_tag: close,
                            pending: String::new(),
                        };
                        return self.feed(&rest);
                    }
                }
                if OPEN_TAGS.iter().any(|(open, _)| open.starts_with(trimmed)) {
                    return (None, None);
                }
                let out = std::mem::take(pending);
                *self = ThinkTagParser::Plain;
                (None, Some(out))
            }
            ThinkTagParser::Inside { close_tag, pending } => {
                pending.push_str(chunk);
                let close = *close_tag;
                if let Some(pos) = pending.find(close) {
                    let think_part = pending[..pos].to_string();
                    let after_raw = pending[pos + close.len()..].to_string();
                    let after_trimmed = after_raw.trim_start_matches(['\r', '\n']).to_string();
                    if after_trimmed.is_empty() {
                        *self = ThinkTagParser::AfterClose;
                        return (
                            (!think_part.is_empty()).then_some(think_part),
                            None,
                        );
                    }
                    *self = ThinkTagParser::Plain;
                    return (
                        (!think_part.is_empty()).then_some(think_part),
                        Some(after_trimmed),
                    );
                }
                let keep = longest_ascii_suffix_prefix(pending, close);
                let split_at = pending.len() - keep;
                if split_at == 0 {
                    return (None, None);
                }
                let emit = pending[..split_at].to_string();
                let tail = pending[split_at..].to_string();
                *pending = tail;
                (Some(emit), None)
            }
        }
    }

    pub fn flush(&mut self) -> (Option<String>, Option<String>) {
        match std::mem::replace(self, ThinkTagParser::Plain) {
            ThinkTagParser::Start { pending } => {
                (None, (!pending.is_empty()).then_some(pending))
            }
            ThinkTagParser::Inside { pending, .. } => {
                ((!pending.is_empty()).then_some(pending), None)
            }
            ThinkTagParser::AfterClose | ThinkTagParser::Plain => (None, None),
        }
    }
}

pub(crate) fn split_think_tags(text: &str) -> (Option<String>, String) {
    let mut parser = ThinkTagParser::default();
    let (mut think, mut plain) = parser.feed(text);
    let (ft, fp) = parser.flush();
    if let Some(t) = ft {
        think.get_or_insert_with(String::new).push_str(&t);
    }
    if let Some(p) = fp {
        plain.get_or_insert_with(String::new).push_str(&p);
    }
    (
        think.filter(|s| !s.is_empty()),
        plain.unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------
// Request: Anthropic -> OpenAI
// ---------------------------------------------------------------------

pub fn anthropic_request_to_chat_completions(
    req: MessagesRequest,
    target_model: &str,
) -> ChatCompletionsRequest {
    let mut system_prompt = req.system.map(super::anthropic::SystemPrompt::into_text).unwrap_or_default();
    let mut messages = Vec::new();
    let mut seen_non_system = false;

    for msg in req.messages {
        if msg.role == Role::System {
            let text = extract_system_message_text(msg.content);
            if text.is_empty() {
                continue;
            }
            if !seen_non_system {
                if !system_prompt.is_empty() {
                    system_prompt.push_str("\n\n");
                }
                system_prompt.push_str(&text);
            } else {
                let wrapped = if text.contains("<system-reminder>") {
                    text
                } else {
                    format!("<system-reminder>\n{text}\n</system-reminder>")
                };
                messages.push(ChatMessage {
                    role: "user".to_string(),
                    content: Some(ChatContent::Text(wrapped)),
                    reasoning_content: None,
                    reasoning_details: None,
                    thinking_signature: None,
                    extra_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                });
            }
            continue;
        }
        seen_non_system = true;
        messages.extend(convert_message(msg, target_model));
    }

    let mut messages = repair_chat_messages(messages);

    if !system_prompt.is_empty() {
        messages.insert(
            0,
            ChatMessage {
                role: "system".to_string(),
                content: Some(ChatContent::Text(system_prompt)),
                reasoning_content: None,
                reasoning_details: None,
                thinking_signature: None,
                extra_content: None,
                tool_calls: None,
                tool_call_id: None,
            },
        );
    }

    let is_gemini = is_gemini_model(target_model);
    let tools: Vec<ChatTool> = req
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

    let parallel_tool_calls = req
        .tool_choice
        .as_ref()
        .and_then(|tc| tc.get("disable_parallel_tool_calls"))
        .and_then(Value::as_bool)
        .and_then(|disabled| disabled.then_some(false));

    let thinking_intent = extract_anthropic_thinking_intent(
        req.thinking.as_ref(),
        req.output_config.as_ref(),
    );

    let mut chat_req = ChatCompletionsRequest {
        model: target_model.to_string(),
        messages,
        max_tokens: Some(req.max_tokens),
        max_completion_tokens: None,
        temperature: req.temperature,
        top_p: req.top_p,
        stop: req.stop_sequences.filter(|s| !s.is_empty()),
        stream: req.stream,
        tools,
        tool_choice: req.tool_choice.map(convert_tool_choice),
        parallel_tool_calls,
        reasoning_effort: None,
        enable_thinking: None,
        thinking_budget: None,
        thinking: None,
    };
    apply_thinking_intent(&mut chat_req, thinking_intent);
    normalize_chat_request_for_model(&mut chat_req);
    chat_req
}

fn extract_anthropic_thinking_intent(
    thinking: Option<&super::anthropic::ThinkingConfig>,
    output_config: Option<&super::anthropic::OutputConfig>,
) -> Option<ThinkingIntent> {
    let effort = output_config
        .and_then(|o| o.effort.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(t) = thinking {
        let kind = t.kind.trim().to_ascii_lowercase();
        if kind == "disabled" {
            return Some(ThinkingIntent::Disabled);
        }
        if matches!(effort.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(), Some("none" | "off")) {
            return Some(ThinkingIntent::Disabled);
        }
        if kind == "enabled" || kind == "adaptive" || t.budget_tokens.is_some() {
            return Some(ThinkingIntent::Enabled {
                effort,
                budget_tokens: t.budget_tokens,
            });
        }
    }

    if let Some(eff) = effort {
        if matches!(eff.to_ascii_lowercase().as_str(), "none" | "off") {
            return Some(ThinkingIntent::Disabled);
        }
        return Some(ThinkingIntent::Enabled {
            effort: Some(eff),
            budget_tokens: None,
        });
    }

    None
}

fn extract_system_message_text(content: MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text,
        MessageContent::Blocks(blocks) => blocks
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                ContentBlock::Unknown(val) => unknown_block_text(&val),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn convert_tool_choice(choice: Value) -> Value {
    match choice.get("type").and_then(|v| v.as_str()) {
        Some("auto") => Value::String("auto".to_string()),
        Some("none") => Value::String("none".to_string()),
        Some("any") => Value::String("required".to_string()),
        Some("tool") => {
            let name = choice.get("name").and_then(|v| v.as_str()).unwrap_or("");
            serde_json::json!({ "type": "function", "function": { "name": name } })
        }
        _ => Value::String("auto".to_string()),
    }
}

/// Repairs converted Chat Completions message sequences so strict upstreams
/// (OpenAI, DeepSeek, Qwen, GLM, etc.) do not reject interrupted or replayed
/// turns with HTTP 400:
/// - Every `assistant` message with `tool_calls` is immediately followed by
///   matching `role: "tool"` messages for all called IDs (synthesizing an
///   interrupted placeholder for any missing ID).
/// - Orphaned `role: "tool"` messages with no matching preceding tool call are
///   downgraded to `role: "user"`.
/// - Consecutive `role: "user"` messages are merged.
fn repair_chat_messages(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut iter = messages.into_iter().peekable();

    while let Some(msg) = iter.next() {
        if msg.role == "assistant"
            && msg
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
        {
            let expected_ids: Vec<String> = msg
                .tool_calls
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| c.id.clone())
                .collect();
            out.push(msg);

            let mut matched_tools: Vec<ChatMessage> = Vec::new();
            let mut deferred_orphans: Vec<ChatMessage> = Vec::new();
            let mut answered_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            while iter.peek().is_some_and(|next| next.role == "tool") {
                let tool_msg = iter.next().unwrap();
                let call_id = tool_msg
                    .tool_call_id
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("");
                if !call_id.is_empty()
                    && expected_ids.iter().any(|id| id == call_id)
                    && answered_ids.insert(call_id.to_string())
                {
                    matched_tools.push(tool_msg);
                } else {
                    deferred_orphans.push(orphan_tool_to_user(tool_msg));
                }
            }

            for id in expected_ids {
                if !answered_ids.contains(&id) {
                    matched_tools.push(ChatMessage {
                        role: "tool".to_string(),
                        content: Some(ChatContent::Text(INTERRUPTED_TOOL_OUTPUT.to_string())),
                        reasoning_content: None,
                        reasoning_details: None,
                        thinking_signature: None,
                        extra_content: None,
                        tool_calls: None,
                        tool_call_id: Some(id),
                    });
                }
            }

            out.extend(matched_tools);
            out.extend(deferred_orphans);
        } else if msg.role == "tool" {
            out.push(orphan_tool_to_user(msg));
        } else {
            out.push(msg);
        }
    }

    merge_consecutive_user_messages(out)
}

fn orphan_tool_to_user(msg: ChatMessage) -> ChatMessage {
    let text = msg
        .content
        .and_then(content_as_text)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Tool result received.".to_string());
    ChatMessage {
        role: "user".to_string(),
        content: Some(ChatContent::Text(text)),
        reasoning_content: None,
        reasoning_details: None,
        thinking_signature: None,
        extra_content: None,
        tool_calls: None,
        tool_call_id: None,
    }
}

pub(crate) fn merge_consecutive_user_messages(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for msg in messages {
        if msg.role == "user" {
            if let Some(prev) = out.last_mut() {
                if prev.role == "user" {
                    let prev_content = prev.content.take();
                    let next_content = msg.content;
                    prev.content = match (prev_content, next_content) {
                        (Some(ChatContent::Text(a)), Some(ChatContent::Text(b))) => {
                            if a.is_empty() {
                                Some(ChatContent::Text(b))
                            } else if b.is_empty() {
                                Some(ChatContent::Text(a))
                            } else {
                                Some(ChatContent::Text(format!("{a}\n\n{b}")))
                            }
                        }
                        (prev_c, next_c) => {
                            let mut combined = match prev_c {
                                Some(ChatContent::Text(t)) if !t.is_empty() => {
                                    vec![ChatContentPart::Text { text: t }]
                                }
                                Some(ChatContent::Parts(p)) => p,
                                _ => Vec::new(),
                            };
                            match next_c {
                                Some(ChatContent::Text(t)) if !t.is_empty() => {
                                    combined.push(ChatContentPart::Text { text: t });
                                }
                                Some(ChatContent::Parts(p)) => combined.extend(p),
                                _ => {}
                            }
                            if combined.is_empty() {
                                None
                            } else if combined.len() == 1 {
                                match combined.remove(0) {
                                    ChatContentPart::Text { text } => Some(ChatContent::Text(text)),
                                    other => Some(ChatContent::Parts(vec![other])),
                                }
                            } else {
                                Some(ChatContent::Parts(combined))
                            }
                        }
                    };
                    continue;
                }
            }
        }
        out.push(msg);
    }
    out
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
                reasoning_details: None,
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
            reasoning_details: None,
            thinking_signature: None,
            extra_content: None,
            tool_calls: None,
            tool_call_id: None,
        }];
    }

    let is_gemini = is_gemini_model(target_model);
    let needs_reasoning_on_tools = requires_reasoning_on_tool_calls(target_model);
    let mut out = Vec::new();
    let mut tool_results = Vec::new();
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
                let text = tool_result_text(content, is_error);
                let tool_msg = ChatMessage {
                    role: "tool".to_string(),
                    content: Some(ChatContent::Text(text)),
                    reasoning_content: None,
                    reasoning_details: None,
                    thinking_signature: None,
                    extra_content: None,
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id),
                };
                if msg.role == Role::User {
                    // Emit all `role: "tool"` results before any accompanying user
                    // text/image blocks so tool results always immediately follow
                    // the preceding assistant `tool_calls`.
                    tool_results.push(tool_msg);
                } else {
                    if !parts.is_empty() || !tool_calls.is_empty() || !reasoning_parts.is_empty() {
                        out.push(flush(
                            role,
                            is_gemini,
                            needs_reasoning_on_tools,
                            &mut parts,
                            &mut reasoning_parts,
                            &mut block_signature,
                            &mut tool_calls,
                        ));
                    }
                    out.push(tool_msg);
                }
            }
            ContentBlock::Unknown(val) => {
                if let Some(text) = unknown_block_text(&val) {
                    parts.push(ChatContentPart::Text { text });
                }
            }
        }
    }

    out.extend(tool_results);

    if !parts.is_empty() || !tool_calls.is_empty() || !reasoning_parts.is_empty() {
        out.push(flush(
            role,
            is_gemini,
            needs_reasoning_on_tools,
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
    needs_reasoning_on_tools: bool,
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
    let mut reasoning_content = if reasoning_parts.is_empty() {
        None
    } else {
        Some(std::mem::take(reasoning_parts).join("\n"))
    };
    if role == "assistant"
        && needs_reasoning_on_tools
        && !tool_calls.is_empty()
        && reasoning_content.is_none()
    {
        reasoning_content = Some(" ".to_string());
    }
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
        reasoning_details: None,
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
        let mut thinking_text = choice
            .message
            .reasoning_content
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| extract_reasoning_details_text(choice.message.reasoning_details.as_deref()));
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
                let id = if call.id.trim().is_empty() {
                    format!("call_{}", uuid::Uuid::new_v4().simple())
                } else {
                    call.id
                };
                tool_blocks.push(ContentBlock::ToolUse {
                    id,
                    name: call.function.name,
                    input,
                });
            }
        }
        let raw_text = choice.message.content.and_then(content_as_text);
        let final_text = if let Some(raw) = raw_text {
            let (tag_think, stripped) = split_think_tags(&raw);
            if thinking_text.is_none() {
                thinking_text = tag_think;
            }
            (!stripped.is_empty()).then_some(stripped)
        } else {
            None
        };
        if thinking_text.is_some() || turn_sig.is_some() {
            content.push(ContentBlock::Thinking {
                thinking: thinking_text.unwrap_or_default(),
                signature: turn_sig,
            });
        }
        if let Some(text) = final_text {
            content.push(ContentBlock::Text { text });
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

#[derive(Debug, Default, Clone)]
struct BufferedToolCall {
    id: String,
    name: String,
    args: String,
}

/// Chat Completions streams deltas keyed by a flat `tool_calls[].index`;
/// Anthropic streams explicitly-bracketed content blocks
/// (`content_block_start` ... `content_block_delta`* ... `content_block_stop`).
/// This turns the former into the latter, tracking which block is
/// currently "open" and buffering any concurrent/interleaved parallel tool
/// calls in `buffered_tool_calls` so strict sequential block framing is always
/// preserved.
pub struct StreamConverter {
    message_id: String,
    model: String,
    open_block: OpenBlock,
    block_index: u32,
    started: bool,
    /// Active streaming `tool_calls[].index` currently mapped to `self.block_index`.
    current_tool_call_index: Option<u32>,
    /// Concurrent/interleaved parallel tool calls whose `index` differs from
    /// `current_tool_call_index`, flushed in ascending index order once the
    /// active tool call finishes.
    buffered_tool_calls: BTreeMap<u32, BufferedToolCall>,
    /// Splits leading `<think>...</think>` / `<thought>...</thought>` tags out
    /// of `delta.content`.
    think_parser: ThinkTagParser,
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
            buffered_tool_calls: BTreeMap::new(),
            think_parser: ThinkTagParser::default(),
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
            events.extend(self.flush_think_parser());
            events.extend(self.close_and_flush_tools());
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
            events.extend(self.flush_think_parser());
            events.extend(self.close_and_flush_tools());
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
        let mut events = self.close_and_flush_tools();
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

    fn emit_thinking(&mut self, thinking: String, events: &mut Vec<StreamEvent>) {
        if thinking.is_empty() {
            return;
        }
        if self.open_block != OpenBlock::Thinking {
            events.extend(self.close_and_flush_tools());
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

    fn emit_text(&mut self, text: String, events: &mut Vec<StreamEvent>) {
        if text.is_empty() {
            return;
        }
        if self.open_block != OpenBlock::Text {
            events.extend(self.close_and_flush_tools());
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

    fn flush_think_parser(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let (think, text) = self.think_parser.flush();
        if let Some(t) = think {
            self.emit_thinking(t, &mut events);
        }
        if let Some(p) = text {
            self.emit_text(p, &mut events);
        }
        events
    }

    fn feed_delta(&mut self, delta: ChatChunkDelta) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if let Some(sig) = extract_delta_signature(&delta) {
            self.record_turn_signature(sig);
        }

        let explicit_thinking = delta
            .reasoning_content
            .filter(|s| !s.is_empty())
            .or_else(|| extract_reasoning_details_text(delta.reasoning_details.as_deref()));
        if let Some(thinking) = explicit_thinking {
            self.emit_thinking(thinking, &mut events);
        }

        if let Some(raw_text) = delta.content.filter(|s| !s.is_empty()) {
            let (tag_think, plain_text) = self.think_parser.feed(&raw_text);
            if let Some(t) = tag_think {
                self.emit_thinking(t, &mut events);
            }
            if let Some(p) = plain_text {
                self.emit_text(p, &mut events);
            }
        }

        if let Some(tool_calls) = delta.tool_calls {
            events.extend(self.flush_think_parser());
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
                let trimmed_id = call
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(id) = &trimmed_id {
                    if !self.tool_call_ids.iter().any(|existing| existing == id) {
                        self.tool_call_ids.push(id.clone());
                    }
                    if let Some(sig) = per_call_sig.as_deref().or(self.turn_signature.as_deref()) {
                        keep_signature(id, sig);
                    }
                }

                let call_name = call
                    .function
                    .as_ref()
                    .and_then(|f| f.name.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let call_args = call
                    .function
                    .and_then(|f| f.arguments)
                    .filter(|s| !s.is_empty());

                if self.open_block != OpenBlock::ToolUse {
                    events.extend(self.close_open_block());
                    let id = trimmed_id.unwrap_or_else(|| {
                        format!("call_{}", uuid::Uuid::new_v4().simple())
                    });
                    if !self.tool_call_ids.iter().any(|existing| existing == &id) {
                        self.tool_call_ids.push(id.clone());
                    }
                    events.push(StreamEvent::ContentBlockStart {
                        index: self.block_index,
                        content_block: ContentBlockStart::ToolUse {
                            id,
                            name: call_name.unwrap_or_default(),
                            input: Value::Object(Default::default()),
                        },
                    });
                    self.open_block = OpenBlock::ToolUse;
                    self.current_tool_call_index = Some(call.index);
                    if let Some(args) = call_args {
                        events.push(StreamEvent::ContentBlockDelta {
                            index: self.block_index,
                            delta: ContentBlockDelta::InputJsonDelta { partial_json: args },
                        });
                    }
                } else if self.current_tool_call_index == Some(call.index) {
                    if let Some(args) = call_args {
                        events.push(StreamEvent::ContentBlockDelta {
                            index: self.block_index,
                            delta: ContentBlockDelta::InputJsonDelta { partial_json: args },
                        });
                    }
                } else {
                    let entry = self.buffered_tool_calls.entry(call.index).or_default();
                    if entry.id.is_empty() {
                        if let Some(id) = trimmed_id {
                            entry.id = id;
                        }
                    }
                    if let Some(name) = call_name {
                        entry.name.push_str(&name);
                    }
                    if let Some(args) = call_args {
                        entry.args.push_str(&args);
                    }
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

    fn close_and_flush_tools(&mut self) -> Vec<StreamEvent> {
        let mut events = self.close_open_block();
        let buffered = std::mem::take(&mut self.buffered_tool_calls);
        for (_, call) in buffered {
            let id = if call.id.is_empty() {
                format!("call_{}", uuid::Uuid::new_v4().simple())
            } else {
                call.id
            };
            if let Some(sig) = &self.turn_signature {
                keep_signature(&id, sig);
            }
            let idx = self.block_index;
            self.block_index += 1;
            events.push(StreamEvent::ContentBlockStart {
                index: idx,
                content_block: ContentBlockStart::ToolUse {
                    id,
                    name: call.name,
                    input: Value::Object(Default::default()),
                },
            });
            if !call.args.is_empty() {
                events.push(StreamEvent::ContentBlockDelta {
                    index: idx,
                    delta: ContentBlockDelta::InputJsonDelta {
                        partial_json: call.args,
                    },
                });
            }
            events.push(StreamEvent::ContentBlockStop { index: idx });
        }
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
        events.extend(self.flush_think_parser());
        events.extend(self.close_and_flush_tools());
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
                        reasoning_details: None,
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

    #[test]
    fn mid_conversation_system_message_downgrades_to_user_and_merges() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "deepseek-chat",
            "max_tokens": 1024,
            "system": "Top system.",
            "messages": [
                {"role": "system", "content": "Early system."},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "system", "content": "Mode switched"},
                {"role": "system", "content": "<system-reminder>\nKeep this\n</system-reminder>"},
                {"role": "user", "content": "continue"}
            ]
        }))
        .unwrap();

        let chat_req = anthropic_request_to_chat_completions(req, "deepseek-chat");
        assert_eq!(chat_req.messages[0].role, "system");
        assert_eq!(
            chat_req.messages[0].content.clone().and_then(content_as_text).as_deref(),
            Some("Top system.\n\nEarly system.")
        );
        // No `role: "system"` may appear after index 0.
        assert!(chat_req.messages[1..].iter().all(|m| m.role != "system"));
        // Post-reply system reminders + trailing user message merge cleanly into one user message.
        let last = chat_req.messages.last().unwrap();
        assert_eq!(last.role, "user");
        let last_text = last.content.clone().and_then(content_as_text).unwrap();
        assert!(last_text.contains("<system-reminder>\nMode switched\n</system-reminder>"));
        assert!(last_text.contains("<system-reminder>\nKeep this\n</system-reminder>"));
        assert!(!last_text.contains("<system-reminder>\n<system-reminder>"));
        assert!(last_text.contains("continue"));
    }

    #[test]
    fn deepseek_and_kimi_tool_calls_receive_fallback_reasoning_content() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"path": "a.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}
                ]}
            ]
        }))
        .unwrap();

        for model in ["deepseek-reasoner", "kimi-k2.5"] {
            let chat_req = anthropic_request_to_chat_completions(req.clone(), model);
            assert_eq!(
                chat_req.messages[1].reasoning_content.as_deref(),
                Some(" "),
                "expected fallback reasoning_content for {model}"
            );
        }

        let other = anthropic_request_to_chat_completions(req, "qwen3-coder");
        assert!(other.messages[1].reasoning_content.is_none());
    }

    #[test]
    fn interrupted_and_orphaned_tool_calls_are_repaired_and_ordered() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "orphan_0", "content": "stale output"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {}},
                    {"type": "tool_use", "id": "t2", "name": "Grep", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "text", "text": "note before result"},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "file body"}
                ]}
            ]
        }))
        .unwrap();

        let chat_req = anthropic_request_to_chat_completions(req, "gpt-4o");
        // 0: orphaned tool_result downgraded to user
        assert_eq!(chat_req.messages[0].role, "user");
        // 1: assistant with 2 tool calls
        assert_eq!(chat_req.messages[1].role, "assistant");
        // 2: real tool result for t1 (moved ahead of user text!)
        assert_eq!(chat_req.messages[2].role, "tool");
        assert_eq!(chat_req.messages[2].tool_call_id.as_deref(), Some("t1"));
        // 3: synthetic tool result for missing t2
        assert_eq!(chat_req.messages[3].role, "tool");
        assert_eq!(chat_req.messages[3].tool_call_id.as_deref(), Some("t2"));
        assert_eq!(
            chat_req.messages[3].content.clone().and_then(content_as_text).as_deref(),
            Some(INTERRUPTED_TOOL_OUTPUT)
        );
        // 4: accompanying user text placed after tool results
        assert_eq!(chat_req.messages[4].role, "user");
        assert_eq!(
            chat_req.messages[4].content.clone().and_then(content_as_text).as_deref(),
            Some("note before result")
        );
    }

    #[test]
    fn tool_choice_none_disable_parallel_and_empty_tools_normalization() {
        let with_tools: MessagesRequest = serde_json::from_value(json!({
            "model": "glm-4.6",
            "max_tokens": 1024,
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "none", "disable_parallel_tool_calls": true},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let converted = anthropic_request_to_chat_completions(with_tools, "glm-4.6");
        assert_eq!(converted.tool_choice, Some(json!("none")));
        assert_eq!(converted.parallel_tool_calls, Some(false));

        let no_tools: MessagesRequest = serde_json::from_value(json!({
            "model": "glm-4.6",
            "max_tokens": 1024,
            "tool_choice": {"type": "auto", "disable_parallel_tool_calls": true},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let converted_empty = anthropic_request_to_chat_completions(no_tools, "glm-4.6");
        assert!(converted_empty.tool_choice.is_none());
        assert!(converted_empty.parallel_tool_calls.is_none());
    }

    #[test]
    fn openai_reasoning_and_output_cap_normalization() {
        let base_req: MessagesRequest = serde_json::from_value(json!({
            "model": "placeholder",
            "max_tokens": 64000,
            "temperature": 0.7,
            "top_p": 0.9,
            "stop_sequences": ["STOP"],
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let o3 = anthropic_request_to_chat_completions(base_req.clone(), "openai/o3-mini");
        assert!(o3.max_tokens.is_none());
        assert_eq!(o3.max_completion_tokens, Some(64000));
        assert!(o3.temperature.is_none());
        assert!(o3.top_p.is_none());
        assert!(o3.stop.is_none());

        let gpt5 = anthropic_request_to_chat_completions(base_req.clone(), "gpt-5.3-codex");
        assert!(gpt5.max_tokens.is_none());
        assert_eq!(gpt5.max_completion_tokens, Some(64000));
        assert!(gpt5.temperature.is_none());

        let gpt5_chat = anthropic_request_to_chat_completions(base_req.clone(), "gpt-5-chat-latest");
        assert!(gpt5_chat.max_tokens.is_none());
        assert_eq!(gpt5_chat.max_completion_tokens, Some(64000));
        assert_eq!(gpt5_chat.temperature, Some(0.7));

        let ds_chat = anthropic_request_to_chat_completions(base_req.clone(), "deepseek-chat");
        assert_eq!(ds_chat.max_tokens, Some(8192));
        assert!(ds_chat.max_completion_tokens.is_none());

        let ds_reasoner = anthropic_request_to_chat_completions(base_req.clone(), "deepseek-reasoner");
        assert_eq!(ds_reasoner.max_tokens, Some(64000));

        let gpt4o = anthropic_request_to_chat_completions(base_req, "gpt-4o");
        assert_eq!(gpt4o.max_tokens, Some(16384));
    }

    #[test]
    fn thinking_and_effort_mapping_per_model_family() {
        let enabled_req: MessagesRequest = serde_json::from_value(json!({
            "model": "placeholder",
            "max_tokens": 16000,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "xhigh"},
            "messages": [{"role": "user", "content": "solve"}]
        }))
        .unwrap();

        let qwen = anthropic_request_to_chat_completions(enabled_req.clone(), "qwen3-coder");
        assert_eq!(qwen.enable_thinking, Some(true));
        assert_eq!(qwen.thinking_budget, Some(4096));
        assert!(qwen.reasoning_effort.is_none());

        let glm = anthropic_request_to_chat_completions(enabled_req.clone(), "glm-5.3");
        assert_eq!(glm.thinking, Some(json!({"type": "enabled"})));
        assert!(glm.reasoning_effort.is_none());

        let openrouter = anthropic_request_to_chat_completions(
            enabled_req.clone(),
            "anthropic/claude-sonnet-4-5",
        );
        assert_eq!(openrouter.reasoning_effort.as_deref(), Some("high"));
        assert!(openrouter.thinking.is_none());

        let disabled_req: MessagesRequest = serde_json::from_value(json!({
            "model": "placeholder",
            "max_tokens": 1024,
            "thinking": {"type": "disabled"},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let qwen_off = anthropic_request_to_chat_completions(disabled_req.clone(), "qwen-plus");
        assert_eq!(qwen_off.enable_thinking, Some(false));

        let ds_off = anthropic_request_to_chat_completions(disabled_req.clone(), "deepseek-chat");
        assert_eq!(ds_off.thinking, Some(json!({"type": "disabled"})));

        let o3_off = anthropic_request_to_chat_completions(disabled_req, "o3-mini");
        assert!(o3_off.reasoning_effort.is_none());
    }

    #[test]
    fn think_tag_parser_splits_streaming_chunks_and_ignores_mid_body_tags() {
        let mut conv = StreamConverter::new("msg_think".into(), "MiniMax-M2.7".into());
        let mut events = conv.start();
        for piece in ["<thi", "nk>step 1 ", "你好</th", "ink>\n\nHello <think>literal</think>"] {
            let chunk: ChatCompletionChunk = serde_json::from_value(json!({
                "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]
            }))
            .unwrap();
            events.extend(conv.feed(chunk));
        }
        events.extend(conv.finish());

        let mut thinking = String::new();
        let mut text = String::new();
        for ev in events {
            if let StreamEvent::ContentBlockDelta { delta, .. } = ev {
                match delta {
                    ContentBlockDelta::ThinkingDelta { thinking: t } => thinking.push_str(&t),
                    ContentBlockDelta::TextDelta { text: t } => text.push_str(&t),
                    _ => {}
                }
            }
        }
        assert_eq!(thinking, "step 1 你好");
        assert_eq!(text, "Hello <think>literal</think>");
    }

    #[test]
    fn openrouter_reasoning_details_extracts_text_and_encrypted_signature() {
        let mut conv = StreamConverter::new("msg_or".into(), "google/gemini-2.5-pro".into());
        let mut events = conv.start();
        let chunk: ChatCompletionChunk = serde_json::from_value(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "reasoning_details": [
                        {"type": "reasoning.text", "text": "analyzing"},
                        {"type": "reasoning.encrypted", "id": "call_or_1", "data": "sig-openrouter-1"}
                    ],
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_or_1",
                        "type": "function",
                        "function": {"name": "Read", "arguments": "{\"path\":\"a.rs\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
        events.extend(conv.feed(chunk));
        events.extend(conv.finish());

        assert_eq!(kept_signature("call_or_1").as_deref(), Some("sig-openrouter-1"));
        let serialized = serde_json::to_string(&events).unwrap();
        assert!(serialized.contains("\"thinking_delta\""));
        assert!(serialized.contains("analyzing"));
        assert!(serialized.contains("sig-openrouter-1"));
    }

    #[test]
    fn interleaved_parallel_tool_calls_preserve_both_arguments_in_stream() {
        let mut conv = StreamConverter::new("msg_par".into(), "gpt-4o".into());
        let mut events = conv.start();
        let chunks = [
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c0", "type": "function", "function": {"name": "Read", "arguments": "{\"path\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "id": "c1", "type": "function", "function": {"name": "Grep", "arguments": "{\"q\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"a.rs\"}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "\"foo\"}"}}]}, "finish_reason": "tool_calls"}]}),
        ];
        for raw in chunks {
            let chunk: ChatCompletionChunk = serde_json::from_value(raw).unwrap();
            events.extend(conv.feed(chunk));
        }
        events.extend(conv.finish());

        let mut starts: Vec<(u32, String, String)> = Vec::new();
        let mut args_by_idx: BTreeMap<u32, String> = BTreeMap::new();
        for ev in events {
            match ev {
                StreamEvent::ContentBlockStart {
                    index,
                    content_block: ContentBlockStart::ToolUse { id, name, .. },
                } => starts.push((index, id, name)),
                StreamEvent::ContentBlockDelta {
                    index,
                    delta: ContentBlockDelta::InputJsonDelta { partial_json },
                } => args_by_idx.entry(index).or_default().push_str(&partial_json),
                _ => {}
            }
        }
        assert_eq!(
            starts,
            vec![
                (0, "c0".to_string(), "Read".to_string()),
                (1, "c1".to_string(), "Grep".to_string()),
            ]
        );
        assert_eq!(args_by_idx.get(&0).map(String::as_str), Some("{\"path\":\"a.rs\"}"));
        assert_eq!(args_by_idx.get(&1).map(String::as_str), Some("{\"q\":\"foo\"}"));
    }

    #[test]
    fn sanitize_gemini_schema_handles_refs_union_types_formats_and_enums() {
        let schema = json!({
            "$defs": {
                "Target": {
                    "type": "object",
                    "properties": {
                        "url": {"type": ["string", "null"], "format": "uri"},
                        "created_at": {"type": "string", "format": "date-time"}
                    },
                    "required": ["url", "missing_field"]
                }
            },
            "type": "object",
            "properties": {
                "target": {"$ref": "#/$defs/Target"},
                "count": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                "level": {"type": "string", "enum": ["low", 2, true]}
            }
        });

        let cleaned = sanitize_gemini_schema(schema);
        assert!(cleaned.get("$defs").is_none());
        let target = &cleaned["properties"]["target"];
        assert_eq!(target["type"], "object");
        assert_eq!(target["properties"]["url"]["type"], "string");
        assert_eq!(target["properties"]["url"]["nullable"], true);
        assert!(target["properties"]["url"].get("format").is_none());
        assert_eq!(target["properties"]["created_at"]["format"], "date-time");
        assert_eq!(target["required"], json!(["url"]));
        assert_eq!(cleaned["properties"]["count"]["type"], "integer");
        assert_eq!(cleaned["properties"]["count"]["nullable"], true);
        assert!(cleaned["properties"]["count"].get("anyOf").is_none());
        assert_eq!(cleaned["properties"]["level"]["enum"], json!(["low", "2", "true"]));
    }
}
