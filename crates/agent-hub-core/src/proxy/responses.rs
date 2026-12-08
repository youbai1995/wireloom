//! OpenAI Responses API (`POST /v1/responses`) ⇄ OpenAI Chat Completions API
//! (`POST /v1/chat/completions`) translation, modeled after Magpie's
//! `internal/gateway/responses.go`.
//!
//! Modern Codex CLI and Codex Desktop (`wire_api = "responses"`) speak only the
//! OpenAI Responses API, while third-party OpenAI-compatible providers (DeepSeek,
//! GLM, Qwen, Moonshot, SiliconFlow, etc.) speak Chat Completions.

use super::convert::{
    content_as_text, extract_call_delta_signature, extract_call_signature, extract_delta_signature,
    extract_message_signature, extract_reasoning_details_text, is_gemini_model, keep_signature,
    kept_signature, merge_consecutive_user_messages, non_empty, sanitize_gemini_schema,
    split_think_tags, ThinkTagParser, INTERRUPTED_TOOL_OUTPUT, SKIP_THOUGHT_SIGNATURE_VALIDATOR,
};
use super::openai::{
    apply_thinking_intent, normalize_chat_request_for_model, requires_reasoning_on_tool_calls,
    ChatChunkDelta, ChatCompletionChunk, ChatCompletionsRequest, ChatCompletionsResponse,
    ChatContent, ChatContentPart, ChatFunctionCall, ChatFunctionDef, ChatImageUrl, ChatMessage,
    ChatTool, ChatToolCall, ChatUsage, GoogleExtraContent, ThinkingIntent,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

const TOOL_SEARCH_NAME: &str = "tool_search";

/// Metadata remembered for each offered tool so the response encoder can map a
/// flat function call back to Codex's `custom_tool_call`, `tool_search_call`,
/// or namespaced `function_call`.
#[derive(Debug, Clone, Default)]
pub struct ToolMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub custom: bool,
    pub search: bool,
}

pub type ToolMetaMap = HashMap<String, ToolMeta>;

fn new_short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn flat_name(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_string()
    } else {
        format!("{namespace}__{name}")
    }
}

fn custom_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "input": {
                "type": "string",
                "description": "The tool's free-form input, the whole of it, exactly as it is to be run."
            }
        },
        "required": ["input"],
        "additionalProperties": false
    })
}

fn custom_description(tool: &Value) -> String {
    let mut desc = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !desc.is_empty() {
        desc.push_str("\n\n");
    }
    desc.push_str(
        "Put the tool's whole free-form input, as it is to be run, in the `input` string; it is passed on as written, so it is not itself JSON.",
    );
    if let Some(format) = tool.get("format").and_then(Value::as_object) {
        if format.get("type").and_then(Value::as_str) == Some("grammar") {
            let def = format
                .get("definition")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !def.is_empty() {
                let syntax = format
                    .get("syntax")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("the");
                desc.push_str(&format!(
                    "\n\nThe input follows this {syntax} grammar:\n{def}"
                ));
            }
        }
    }
    desc
}

pub fn custom_input(args: &str) -> String {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(args) {
        if let Some(Value::String(input)) = map.get("input") {
            return input.clone();
        }
    }
    if let Ok(Value::String(s)) = serde_json::from_str::<Value>(args) {
        return s;
    }
    args.to_string()
}

fn strip_encrypted_marks(mut schema: Value) -> Value {
    fn visit(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if map.get("encrypted").and_then(Value::as_bool).is_some() {
                    map.remove("encrypted");
                }
                for child in map.values_mut() {
                    visit(child);
                }
            }
            Value::Array(items) => {
                for item in items {
                    visit(item);
                }
            }
            _ => {}
        }
    }
    visit(&mut schema);
    schema
}

fn search_found_text(tools: &[Value]) -> String {
    let mut names = Vec::new();
    for t in tools {
        match t.get("type").and_then(Value::as_str).unwrap_or("") {
            "function" => {
                if let Some(name) = t.get("name").and_then(Value::as_str) {
                    names.push(name.to_string());
                }
            }
            "namespace" => {
                let ns = t.get("name").and_then(Value::as_str).unwrap_or("");
                if let Some(sub) = t.get("tools").and_then(Value::as_array) {
                    for nt in sub {
                        if nt.get("type").and_then(Value::as_str) == Some("function") {
                            if let Some(name) = nt.get("name").and_then(Value::as_str) {
                                names.push(flat_name(ns, name));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if names.is_empty() {
        "No tools matched the search.".to_string()
    } else {
        format!("These tools are now available to call: {}", names.join(", "))
    }
}

fn parse_arguments_string(raw: Option<&Value>) -> String {
    match raw {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed == "null" {
                "{}".to_string()
            } else {
                s.clone()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn extract_content_parts(raw: Option<&Value>) -> Vec<ChatContentPart> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    match raw {
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![ChatContentPart::Text { text: s.clone() }]
            }
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for it in items {
                let kind = it.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "input_text" | "output_text" | "text" => {
                        if let Some(text) = it.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                out.push(ChatContentPart::Text {
                                    text: text.to_string(),
                                });
                            }
                        }
                    }
                    "input_image" => {
                        let url = it
                            .get("image_url")
                            .and_then(|v| {
                                v.as_str()
                                    .or_else(|| v.get("url").and_then(Value::as_str))
                            })
                            .unwrap_or("");
                        if !url.is_empty() {
                            out.push(ChatContentPart::ImageUrl {
                                image_url: ChatImageUrl {
                                    url: url.to_string(),
                                },
                            });
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn parts_to_plain_text(parts: &[ChatContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            ChatContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn parts_to_chat_content(mut parts: Vec<ChatContentPart>) -> Option<ChatContent> {
    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        match parts.remove(0) {
            ChatContentPart::Text { text } => Some(ChatContent::Text(text)),
            other => Some(ChatContent::Parts(vec![other])),
        }
    } else {
        Some(ChatContent::Parts(parts))
    }
}

fn extract_tool_output_text(output: Option<&Value>) -> String {
    let Some(output) = output else {
        return String::new();
    };
    match output {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut texts = Vec::new();
            for it in items {
                if let Some(t) = it.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        texts.push(t.to_string());
                    }
                }
            }
            texts.join("\n")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn extract_reasoning_text(item: &Value) -> String {
    let mut buf = String::new();
    if let Some(content) = item.get("content").and_then(Value::as_array) {
        for c in content {
            if c.get("type").and_then(Value::as_str) == Some("reasoning_text") {
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    buf.push_str(t);
                }
            }
        }
    }
    if buf.is_empty() {
        if let Some(summary) = item.get("summary").and_then(Value::as_array) {
            for s in summary {
                if let Some(t) = s.get("text").and_then(Value::as_str) {
                    buf.push_str(t);
                }
            }
        }
    }
    buf
}

/// Translates an OpenAI Responses API request (`POST /v1/responses`) into a
/// `ChatCompletionsRequest` suitable for an OpenAI-compatible upstream.
pub fn responses_request_to_chat_completions(
    req: Value,
    target_model: &str,
) -> anyhow::Result<(ChatCompletionsRequest, ToolMetaMap, bool)> {
    let obj = req
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Responses request body must be a JSON object"))?;

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let max_tokens = obj
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let temperature = obj
        .get("temperature")
        .and_then(Value::as_f64)
        .map(|v| v as f32);
    let top_p = obj.get("top_p").and_then(Value::as_f64).map(|v| v as f32);
    let parallel_tool_calls = obj.get("parallel_tool_calls").and_then(Value::as_bool);

    let mut system_prompt = obj
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let is_gemini = is_gemini_model(target_model);
    let needs_reasoning_on_tools = requires_reasoning_on_tool_calls(target_model);

    let mut messages: Vec<ChatMessage> = Vec::new();
    let mut found_tools: Vec<Value> = Vec::new();

    // Pending assistant turn state (since Responses splits an assistant turn into
    // separate `reasoning`, `message`, and `*_call` items).
    let mut assistant_parts: Vec<ChatContentPart> = Vec::new();
    let mut assistant_reasoning: Vec<String> = Vec::new();
    let mut assistant_calls: Vec<ChatToolCall> = Vec::new();
    let mut pending_tool_results: Vec<ChatMessage> = Vec::new();
    // User/system messages that arrived in the middle of an open tool-call batch
    // (e.g. Codex's `<image_resize_notice>`) are held until all tool results for
    // that batch have been emitted, matching Magpie's `joinToolRuns`.
    let mut deferred_user_messages: Vec<ChatMessage> = Vec::new();

    let flush_exchange = |messages: &mut Vec<ChatMessage>,
                          assistant_parts: &mut Vec<ChatContentPart>,
                          assistant_reasoning: &mut Vec<String>,
                          assistant_calls: &mut Vec<ChatToolCall>,
                          pending_tool_results: &mut Vec<ChatMessage>,
                          deferred_user_messages: &mut Vec<ChatMessage>| {
        if assistant_parts.is_empty()
            && assistant_reasoning.is_empty()
            && assistant_calls.is_empty()
            && pending_tool_results.is_empty()
        {
            messages.append(deferred_user_messages);
            return;
        }

        if !assistant_parts.is_empty()
            || !assistant_reasoning.is_empty()
            || !assistant_calls.is_empty()
        {
            let calls_vec = std::mem::take(assistant_calls);
            // Pair any tool calls that have no corresponding tool result in this
            // batch (`pairToolItems` in Magpie) so strict Chat Completions
            // upstreams never reject an interrupted turn with 400.
            for call in &calls_vec {
                let answered = pending_tool_results
                    .iter()
                    .any(|m| m.tool_call_id.as_deref() == Some(call.id.as_str()));
                if !answered {
                    pending_tool_results.push(ChatMessage {
                        role: "tool".to_string(),
                        content: Some(ChatContent::Text(INTERRUPTED_TOOL_OUTPUT.to_string())),
                        reasoning_content: None,
                        reasoning_details: None,
                        thinking_signature: None,
                        extra_content: None,
                        tool_calls: None,
                        tool_call_id: Some(call.id.clone()),
                    });
                }
            }

            let mut reasoning_content = if assistant_reasoning.is_empty() {
                None
            } else {
                Some(std::mem::take(assistant_reasoning).join("\n"))
            };
            // DeepSeek / Kimi thinking mode requires `reasoning_content` on every
            // assistant message that makes tool calls (`replaysReasoning`).
            if needs_reasoning_on_tools && !calls_vec.is_empty() && reasoning_content.is_none() {
                reasoning_content = Some(" ".to_string());
            }

            let msg_sig = if is_gemini {
                calls_vec
                    .iter()
                    .find_map(|tc| tc.thinking_signature.clone())
            } else {
                None
            };

            messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: parts_to_chat_content(std::mem::take(assistant_parts)),
                reasoning_content,
                reasoning_details: None,
                thinking_signature: msg_sig,
                extra_content: None,
                tool_calls: if calls_vec.is_empty() {
                    None
                } else {
                    Some(calls_vec)
                },
                tool_call_id: None,
            });
        }

        messages.append(pending_tool_results);
        messages.append(deferred_user_messages);
    };

    if let Some(input) = obj.get("input") {
        match input {
            Value::String(s) => {
                messages.push(ChatMessage {
                    role: "user".to_string(),
                    content: Some(ChatContent::Text(s.clone())),
                    reasoning_content: None,
                    reasoning_details: None,
                    thinking_signature: None,
                    extra_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                });
            }
            Value::Array(items) => {
                let mut replied = false;
                for item in items {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let role = item.get("role").and_then(Value::as_str).unwrap_or("");

                    if role == "assistant"
                        || item_type.starts_with("function_call")
                        || item_type.starts_with("custom_tool_call")
                        || item_type.starts_with("tool_search")
                        || item_type == "reasoning"
                    {
                        replied = true;
                    }

                    match item_type {
                        "message" | "" if !role.is_empty() => {
                            let parts = extract_content_parts(item.get("content"));
                            if role == "system" || role == "developer" {
                                let text = parts_to_plain_text(&parts);
                                if text.is_empty() {
                                    continue;
                                }
                                if !replied {
                                    if !system_prompt.is_empty() {
                                        system_prompt.push_str("\n\n");
                                    }
                                    system_prompt.push_str(&text);
                                } else {
                                    let reminder = ChatMessage {
                                        role: "user".to_string(),
                                        content: Some(ChatContent::Text(format!(
                                            "<system-reminder>\n{text}\n</system-reminder>"
                                        ))),
                                        reasoning_content: None,
                                        reasoning_details: None,
                                        thinking_signature: None,
                                        extra_content: None,
                                        tool_calls: None,
                                        tool_call_id: None,
                                    };
                                    if !assistant_calls.is_empty() {
                                        deferred_user_messages.push(reminder);
                                    } else {
                                        flush_exchange(
                                            &mut messages,
                                            &mut assistant_parts,
                                            &mut assistant_reasoning,
                                            &mut assistant_calls,
                                            &mut pending_tool_results,
                                            &mut deferred_user_messages,
                                        );
                                        messages.push(reminder);
                                    }
                                }
                                continue;
                            }

                            if role == "assistant" {
                                // If we already collected tool results for a prior
                                // assistant step, flush that step before starting
                                // the next assistant message.
                                if !pending_tool_results.is_empty() {
                                    flush_exchange(
                                        &mut messages,
                                        &mut assistant_parts,
                                        &mut assistant_reasoning,
                                        &mut assistant_calls,
                                        &mut pending_tool_results,
                                        &mut deferred_user_messages,
                                    );
                                }
                                assistant_parts.extend(parts);
                            } else {
                                let Some(content) = parts_to_chat_content(parts) else {
                                    continue;
                                };
                                let user_msg = ChatMessage {
                                    role: "user".to_string(),
                                    content: Some(content),
                                    reasoning_content: None,
                                    reasoning_details: None,
                                    thinking_signature: None,
                                    extra_content: None,
                                    tool_calls: None,
                                    tool_call_id: None,
                                };
                                // If a user item sits between parallel tool calls/results
                                // (e.g. `<image_resize_notice>`), defer it to the end of
                                // the tool exchange if more results are still pending.
                                if !assistant_calls.is_empty()
                                    && pending_tool_results.len() < assistant_calls.len()
                                {
                                    deferred_user_messages.push(user_msg);
                                } else {
                                    flush_exchange(
                                        &mut messages,
                                        &mut assistant_parts,
                                        &mut assistant_reasoning,
                                        &mut assistant_calls,
                                        &mut pending_tool_results,
                                        &mut deferred_user_messages,
                                    );
                                    messages.push(user_msg);
                                }
                            }
                        }
                        "agent_message" => {
                            let parts = extract_content_parts(item.get("content"));
                            if let Some(content) = parts_to_chat_content(parts) {
                                flush_exchange(
                                    &mut messages,
                                    &mut assistant_parts,
                                    &mut assistant_reasoning,
                                    &mut assistant_calls,
                                    &mut pending_tool_results,
                                    &mut deferred_user_messages,
                                );
                                messages.push(ChatMessage {
                                    role: "user".to_string(),
                                    content: Some(content),
                                    reasoning_content: None,
                                    reasoning_details: None,
                                    thinking_signature: None,
                                    extra_content: None,
                                    tool_calls: None,
                                    tool_call_id: None,
                                });
                            }
                        }
                        "reasoning" => {
                            if !pending_tool_results.is_empty() {
                                flush_exchange(
                                    &mut messages,
                                    &mut assistant_parts,
                                    &mut assistant_reasoning,
                                    &mut assistant_calls,
                                    &mut pending_tool_results,
                                    &mut deferred_user_messages,
                                );
                            }
                            let text = extract_reasoning_text(item);
                            if !text.is_empty() {
                                assistant_reasoning.push(text);
                            }
                        }
                        "function_call" | "custom_tool_call" | "tool_search_call" => {
                            if !pending_tool_results.is_empty() {
                                flush_exchange(
                                    &mut messages,
                                    &mut assistant_parts,
                                    &mut assistant_reasoning,
                                    &mut assistant_calls,
                                    &mut pending_tool_results,
                                    &mut deferred_user_messages,
                                );
                            }
                            let call_id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("call_{}", new_short_id()));
                            let ns = item.get("namespace").and_then(Value::as_str).unwrap_or("");
                            let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
                            let name = if item_type == "tool_search_call" {
                                TOOL_SEARCH_NAME.to_string()
                            } else {
                                flat_name(ns, raw_name)
                            };
                            let arguments = if item_type == "custom_tool_call" {
                                let input_str =
                                    item.get("input").and_then(Value::as_str).unwrap_or("");
                                json!({ "input": input_str }).to_string()
                            } else {
                                parse_arguments_string(item.get("arguments"))
                            };
                            let effective_sig = if is_gemini {
                                Some(
                                    kept_signature(&call_id).unwrap_or_else(|| {
                                        SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_string()
                                    }),
                                )
                            } else {
                                None
                            };
                            assistant_calls.push(ChatToolCall {
                                id: call_id,
                                kind: "function".to_string(),
                                function: ChatFunctionCall { name, arguments },
                                thinking_signature: effective_sig.clone(),
                                thought_signature: effective_sig.clone(),
                                extra_content: effective_sig.map(GoogleExtraContent::from_signature),
                            });
                        }
                        "tool_search_output" => {
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let discovered = item
                                .get("tools")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let text = search_found_text(&discovered);
                            found_tools.extend(discovered);
                            pending_tool_results.push(ChatMessage {
                                role: "tool".to_string(),
                                content: Some(ChatContent::Text(text)),
                                reasoning_content: None,
                                reasoning_details: None,
                                thinking_signature: None,
                                extra_content: None,
                                tool_calls: None,
                                tool_call_id: Some(call_id),
                            });
                        }
                        "function_call_output" | "custom_tool_call_output" => {
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let text = extract_tool_output_text(item.get("output"));
                            if call_id.is_empty() {
                                // Orphaned tool output (cross-thread notification):
                                // turn into a user message (`orphanedToolOutputs`).
                                let msg_text = if text.is_empty() {
                                    "Tool result received.".to_string()
                                } else {
                                    text
                                };
                                let user_msg = ChatMessage {
                                    role: "user".to_string(),
                                    content: Some(ChatContent::Text(msg_text)),
                                    reasoning_content: None,
                                    reasoning_details: None,
                                    thinking_signature: None,
                                    extra_content: None,
                                    tool_calls: None,
                                    tool_call_id: None,
                                };
                                if !assistant_calls.is_empty() {
                                    deferred_user_messages.push(user_msg);
                                } else {
                                    messages.push(user_msg);
                                }
                            } else {
                                pending_tool_results.push(ChatMessage {
                                    role: "tool".to_string(),
                                    content: Some(ChatContent::Text(text)),
                                    reasoning_content: None,
                                    reasoning_details: None,
                                    thinking_signature: None,
                                    extra_content: None,
                                    tool_calls: None,
                                    tool_call_id: Some(call_id),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    flush_exchange(
        &mut messages,
        &mut assistant_parts,
        &mut assistant_reasoning,
        &mut assistant_calls,
        &mut pending_tool_results,
        &mut deferred_user_messages,
    );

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

    // Merge consecutive user messages to keep the conversation clean.
    let messages = merge_consecutive_user_messages(messages);

    // Build tools & tool metadata map.
    let mut chat_tools: Vec<ChatTool> = Vec::new();
    let mut tool_meta: ToolMetaMap = HashMap::new();

    let mut offer_tool = |flat: String,
                          description: Option<String>,
                          parameters: Value,
                          meta: ToolMeta| {
        if chat_tools.iter().any(|t| t.function.name == flat) {
            return;
        }
        tool_meta.insert(flat.clone(), meta);
        chat_tools.push(ChatTool {
            kind: "function",
            function: ChatFunctionDef {
                name: flat,
                description,
                parameters: if is_gemini {
                    sanitize_gemini_schema(parameters)
                } else {
                    parameters
                },
            },
        });
    };

    let sent_tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for t in sent_tools.into_iter().chain(found_tools.into_iter()) {
        let kind = t.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "function" => {
                let Some(name) = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let desc = t
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let params = t
                    .get("parameters")
                    .cloned()
                    .map(strip_encrypted_marks)
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                offer_tool(
                    name.to_string(),
                    desc,
                    params,
                    ToolMeta {
                        name: name.to_string(),
                        namespace: None,
                        custom: false,
                        search: false,
                    },
                );
            }
            "custom" => {
                let Some(name) = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let desc = Some(custom_description(&t));
                offer_tool(
                    name.to_string(),
                    desc,
                    custom_schema(),
                    ToolMeta {
                        name: name.to_string(),
                        namespace: None,
                        custom: true,
                        search: false,
                    },
                );
            }
            "namespace" => {
                let ns = t.get("name").and_then(Value::as_str).unwrap_or("");
                if let Some(sub_tools) = t.get("tools").and_then(Value::as_array) {
                    for nt in sub_tools {
                        let sub_kind = nt.get("type").and_then(Value::as_str).unwrap_or("");
                        let Some(sub_name) =
                            nt.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let flat = flat_name(ns, sub_name);
                        match sub_kind {
                            "function" => {
                                let desc = nt
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                let params = nt
                                    .get("parameters")
                                    .cloned()
                                    .map(strip_encrypted_marks)
                                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                                offer_tool(
                                    flat,
                                    desc,
                                    params,
                                    ToolMeta {
                                        name: sub_name.to_string(),
                                        namespace: Some(ns.to_string()),
                                        custom: false,
                                        search: false,
                                    },
                                );
                            }
                            "custom" => {
                                let desc = Some(custom_description(nt));
                                offer_tool(
                                    flat,
                                    desc,
                                    custom_schema(),
                                    ToolMeta {
                                        name: sub_name.to_string(),
                                        namespace: Some(ns.to_string()),
                                        custom: true,
                                        search: false,
                                    },
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
            TOOL_SEARCH_NAME => {
                if t.get("execution").and_then(Value::as_str) == Some("client") {
                    let desc = t
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let params = t
                        .get("parameters")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                    offer_tool(
                        TOOL_SEARCH_NAME.to_string(),
                        desc,
                        params,
                        ToolMeta {
                            name: TOOL_SEARCH_NAME.to_string(),
                            namespace: None,
                            custom: false,
                            search: true,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    let tool_choice = obj.get("tool_choice").and_then(|tc| convert_responses_tool_choice(tc));

    let thinking_intent = obj
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|effort| {
            if matches!(effort.to_ascii_lowercase().as_str(), "none" | "off") {
                ThinkingIntent::Disabled
            } else {
                ThinkingIntent::Enabled {
                    effort: Some(effort.to_string()),
                    budget_tokens: None,
                }
            }
        });

    let mut chat_req = ChatCompletionsRequest {
        model: target_model.to_string(),
        messages,
        max_tokens,
        max_completion_tokens: None,
        temperature,
        top_p,
        stop: None,
        stream,
        tools: chat_tools,
        tool_choice,
        parallel_tool_calls: if tool_meta.is_empty() {
            None
        } else {
            parallel_tool_calls
        },
        reasoning_effort: None,
        enable_thinking: None,
        thinking_budget: None,
        thinking: None,
    };
    apply_thinking_intent(&mut chat_req, thinking_intent);
    normalize_chat_request_for_model(&mut chat_req);

    Ok((chat_req, tool_meta, stream))
}

fn convert_responses_tool_choice(tc: &Value) -> Option<Value> {
    match tc {
        Value::String(s) => match s.as_str() {
            "auto" | "none" | "required" => Some(Value::String(s.clone())),
            _ => None,
        },
        Value::Object(map) => match map.get("type").and_then(Value::as_str) {
            Some("allowed_tools") => {
                let mode = map.get("mode").and_then(Value::as_str).unwrap_or("auto");
                Some(Value::String(mode.to_string()))
            }
            Some("function") => {
                let name = map.get("name").and_then(Value::as_str)?;
                let ns = map.get("namespace").and_then(Value::as_str).unwrap_or("");
                let flat = flat_name(ns, name);
                Some(json!({ "type": "function", "function": { "name": flat } }))
            }
            _ => None,
        },
        _ => None,
    }
}

fn item_prefix_for(meta: Option<&ToolMeta>) -> &'static str {
    match meta {
        Some(m) if m.search => "tsc_",
        Some(m) if m.custom => "ctc_",
        _ => "fc_",
    }
}

fn build_tool_call_item(
    item_id: &str,
    call_id: &str,
    flat_tool_name: &str,
    raw_args: &str,
    status: &str,
    tool_meta: &ToolMetaMap,
) -> Value {
    let normalized_args = if raw_args.trim().is_empty() || raw_args.trim() == "null" {
        "{}".to_string()
    } else {
        raw_args.to_string()
    };

    if let Some(meta) = tool_meta.get(flat_tool_name) {
        if meta.search {
            let parsed_args = serde_json::from_str::<Value>(&normalized_args)
                .unwrap_or_else(|_| json!({}));
            return json!({
                "id": item_id,
                "type": "tool_search_call",
                "status": status,
                "call_id": call_id,
                "execution": "client",
                "arguments": parsed_args,
            });
        }
        if meta.custom {
            let input_val = if status == "in_progress" && raw_args.is_empty() {
                String::new()
            } else {
                custom_input(&normalized_args)
            };
            let mut item = json!({
                "id": item_id,
                "type": "custom_tool_call",
                "status": status,
                "call_id": call_id,
                "name": meta.name,
                "input": input_val,
            });
            if let Some(ns) = &meta.namespace {
                if !ns.is_empty() {
                    item["namespace"] = json!(ns);
                }
            }
            return item;
        }
        if let Some(ns) = &meta.namespace {
            if !ns.is_empty() {
                return json!({
                    "id": item_id,
                    "type": "function_call",
                    "status": status,
                    "call_id": call_id,
                    "name": meta.name,
                    "namespace": ns,
                    "arguments": if status == "in_progress" { "" } else { &normalized_args },
                    "encrypted_function_args": [],
                });
            }
        }
    }

    json!({
        "id": item_id,
        "type": "function_call",
        "status": status,
        "call_id": call_id,
        "name": flat_tool_name,
        "arguments": if status == "in_progress" { "" } else { &normalized_args },
    })
}

fn usage_to_responses_json(usage: Option<ChatUsage>) -> Value {
    let (input, output) = usage
        .map(|u| (u.prompt_tokens, u.completion_tokens))
        .unwrap_or((0, 0));
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": input + output,
        "input_tokens_details": {
            "cached_tokens": 0,
            "cache_write_tokens": 0
        },
        "output_tokens_details": {
            "reasoning_tokens": 0
        }
    })
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Converts a non-streaming `ChatCompletionsResponse` into an OpenAI Responses
/// API response object (`object: "response"`).
pub fn chat_completions_response_to_responses(
    resp: ChatCompletionsResponse,
    requested_model: &str,
    tool_meta: &ToolMetaMap,
) -> Value {
    let choice = resp.choices.into_iter().next();
    let mut output: Vec<Value> = Vec::new();
    let mut finish_reason: Option<String> = None;

    if let Some(choice) = choice {
        let mut turn_sig = extract_message_signature(&choice.message);
        let mut reasoning_text = choice
            .message
            .reasoning_content
            .as_deref()
            .and_then(|s| non_empty(Some(s)))
            .or_else(|| extract_reasoning_details_text(choice.message.reasoning_details.as_deref()));

        let has_tool_calls = choice
            .message
            .tool_calls
            .as_ref()
            .is_some_and(|c| !c.is_empty());

        let raw_text = choice.message.content.and_then(content_as_text);
        let final_text = if let Some(raw) = raw_text {
            let (tag_think, stripped) = split_think_tags(&raw);
            if reasoning_text.is_none() {
                reasoning_text = tag_think;
            }
            (!stripped.is_empty()).then_some(stripped)
        } else {
            None
        };

        if let Some(reasoning) = reasoning_text {
            output.push(json!({
                "id": format!("rs_{}", new_short_id()),
                "type": "reasoning",
                "status": "completed",
                "summary": [{
                    "type": "summary_text",
                    "text": reasoning
                }]
            }));
        }

        if let Some(text) = final_text {
            let phase = if has_tool_calls {
                "commentary"
            } else {
                "final_answer"
            };
            output.push(json!({
                "id": format!("msg_{}", new_short_id()),
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "phase": phase,
                "content": [{
                    "type": "output_text",
                    "text": text,
                    "annotations": [],
                    "logprobs": []
                }]
            }));
        }

        if let Some(calls) = choice.message.tool_calls {
            for call in calls {
                let call_sig = extract_call_signature(&call).or_else(|| turn_sig.clone());
                if let Some(sig) = &call_sig {
                    keep_signature(&call.id, sig);
                    if turn_sig.is_none() {
                        turn_sig = Some(sig.clone());
                    }
                }
                let prefix = item_prefix_for(tool_meta.get(&call.function.name));
                let item_id = format!("{prefix}{}", new_short_id());
                let call_id = if call.id.is_empty() {
                    format!("call_{}", new_short_id())
                } else {
                    call.id
                };
                output.push(build_tool_call_item(
                    &item_id,
                    &call_id,
                    &call.function.name,
                    &call.function.arguments,
                    "completed",
                    tool_meta,
                ));
            }
        }

        finish_reason = choice.finish_reason;
    }

    let (status, incomplete_details) = match finish_reason.as_deref() {
        Some("length") => ("incomplete", json!({ "reason": "max_output_tokens" })),
        Some("content_filter") => ("incomplete", json!({ "reason": "content_filter" })),
        _ => ("completed", Value::Null),
    };

    let resp_id = if resp.id.is_empty() {
        format!("resp_{}", new_short_id())
    } else if resp.id.starts_with("resp_") {
        resp.id
    } else {
        format!("resp_{}", resp.id)
    };

    let model = if resp.model.is_empty() {
        requested_model.to_string()
    } else {
        resp.model
    };

    json!({
        "id": resp_id,
        "object": "response",
        "created_at": now_unix_secs(),
        "status": status,
        "model": model,
        "output": output,
        "usage": usage_to_responses_json(resp.usage),
        "incomplete_details": incomplete_details,
        "parallel_tool_calls": true,
        "tool_choice": "auto",
        "tools": [],
        "error": null
    })
}

// ---------------------------------------------------------------------
// Streaming converter: ChatCompletionChunk -> OpenAI Responses SSE events
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ResponsesSseEvent {
    pub event: &'static str,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenItem {
    None,
    Reasoning {
        item_id: String,
        output_index: usize,
        text: String,
    },
    Message {
        item_id: String,
        output_index: usize,
        text: String,
    },
    ToolCall {
        chunk_index: u32,
        item_id: String,
        output_index: usize,
        call_id: String,
        name: String,
        args: String,
    },
}

#[derive(Debug, Default, Clone)]
struct BufferedResponsesToolCall {
    call_id: String,
    name: String,
    args: String,
}

pub struct ResponsesStreamConverter {
    response_id: String,
    model: String,
    created_at: u64,
    seq: u64,
    started: bool,
    open_item: OpenItem,
    buffered_tool_calls: BTreeMap<u32, BufferedResponsesToolCall>,
    think_parser: ThinkTagParser,
    next_output_index: usize,
    completed_output: Vec<Value>,
    tool_meta: ToolMetaMap,
    usage: Option<ChatUsage>,
    finish_reason: Option<String>,
    turn_signature: Option<String>,
    tool_call_ids: Vec<String>,
    had_error: bool,
    finished: bool,
}

impl ResponsesStreamConverter {
    pub fn new(response_id: String, model: String, tool_meta: ToolMetaMap) -> Self {
        let response_id = if response_id.starts_with("resp_") {
            response_id
        } else {
            format!("resp_{response_id}")
        };
        Self {
            response_id,
            model,
            created_at: now_unix_secs(),
            seq: 0,
            started: false,
            open_item: OpenItem::None,
            buffered_tool_calls: BTreeMap::new(),
            think_parser: ThinkTagParser::default(),
            next_output_index: 0,
            completed_output: Vec::new(),
            tool_meta,
            usage: None,
            finish_reason: None,
            turn_signature: None,
            tool_call_ids: Vec::new(),
            had_error: false,
            finished: false,
        }
    }

    pub fn had_error(&self) -> bool {
        self.had_error
    }

    pub fn usage(&self) -> Option<ChatUsage> {
        self.usage
    }

    fn emit(&mut self, event: &'static str, mut payload: Map<String, Value>) -> ResponsesSseEvent {
        let seq = self.seq;
        self.seq += 1;
        payload.insert("type".to_string(), Value::String(event.to_string()));
        payload.insert("sequence_number".to_string(), json!(seq));
        ResponsesSseEvent {
            event,
            data: Value::Object(payload).to_string(),
        }
    }

    fn response_envelope(&self, status: &str, extra: Option<Map<String, Value>>) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), json!(self.response_id));
        map.insert("object".into(), json!("response"));
        map.insert("created_at".into(), json!(self.created_at));
        map.insert("status".into(), json!(status));
        map.insert("model".into(), json!(self.model));
        map.insert("output".into(), Value::Array(self.completed_output.clone()));
        map.insert("parallel_tool_calls".into(), json!(true));
        map.insert("tool_choice".into(), json!("auto"));
        map.insert("tools".into(), json!([]));
        if let Some(extra) = extra {
            for (k, v) in extra {
                map.insert(k, v);
            }
        }
        Value::Object(map)
    }

    pub fn start(&mut self) -> Vec<ResponsesSseEvent> {
        if self.started {
            return Vec::new();
        }
        self.started = true;
        let created_env = self.response_envelope("in_progress", None);
        let in_prog_env = self.response_envelope("in_progress", None);
        let mut p1 = Map::new();
        p1.insert("response".into(), created_env);
        let mut p2 = Map::new();
        p2.insert("response".into(), in_prog_env);
        vec![
            self.emit("response.created", p1),
            self.emit("response.in_progress", p2),
        ]
    }

    fn record_turn_signature(&mut self, sig: String) {
        for id in &self.tool_call_ids {
            keep_signature(id, &sig);
        }
        self.turn_signature = Some(sig);
    }

    pub fn feed(&mut self, chunk: ChatCompletionChunk) -> Vec<ResponsesSseEvent> {
        if chunk.usage.is_some() {
            self.usage = chunk.usage;
        }

        let mut out = Vec::new();
        if !self.started {
            out.extend(self.start());
        }

        if let Some(err) = chunk.error {
            self.had_error = true;
            out.extend(self.flush_think_parser());
            out.extend(self.close_and_flush_tools());
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            let mut extra = Map::new();
            extra.insert(
                "error".into(),
                json!({
                    "code": "server_error",
                    "message": message,
                }),
            );
            let failed_env = self.response_envelope("failed", Some(extra));
            let mut p = Map::new();
            p.insert("response".into(), failed_env);
            out.push(self.emit("response.failed", p));
            self.finished = true;
            return out;
        }

        let Some(choice) = chunk.choices.into_iter().next() else {
            return out;
        };

        out.extend(self.feed_delta(choice.delta));

        if let Some(reason) = choice.finish_reason {
            self.finish_reason = Some(reason);
        }

        out
    }

    fn emit_reasoning_text(&mut self, thinking: String, out: &mut Vec<ResponsesSseEvent>) {
        if thinking.is_empty() {
            return;
        }
        let need_open = !matches!(self.open_item, OpenItem::Reasoning { .. });
        if need_open {
            out.extend(self.close_and_flush_tools());
            let item_id = format!("rs_{}", new_short_id());
            let output_index = self.next_output_index;
            self.next_output_index += 1;

            let mut added = Map::new();
            added.insert("output_index".into(), json!(output_index));
            added.insert(
                "item".into(),
                json!({
                    "id": item_id,
                    "type": "reasoning",
                    "status": "in_progress",
                    "summary": []
                }),
            );
            out.push(self.emit("response.output_item.added", added));

            let mut part_added = Map::new();
            part_added.insert("item_id".into(), json!(item_id));
            part_added.insert("output_index".into(), json!(output_index));
            part_added.insert("summary_index".into(), json!(0));
            part_added.insert(
                "part".into(),
                json!({
                    "type": "summary_text",
                    "text": ""
                }),
            );
            out.push(self.emit("response.reasoning_summary_part.added", part_added));

            self.open_item = OpenItem::Reasoning {
                item_id,
                output_index,
                text: String::new(),
            };
        }

        if let OpenItem::Reasoning {
            item_id,
            output_index,
            text,
        } = &mut self.open_item
        {
            text.push_str(&thinking);
            let item_id = item_id.clone();
            let output_index = *output_index;
            let mut d = Map::new();
            d.insert("item_id".into(), json!(item_id));
            d.insert("output_index".into(), json!(output_index));
            d.insert("summary_index".into(), json!(0));
            d.insert("delta".into(), json!(thinking));
            out.push(self.emit("response.reasoning_summary_text.delta", d));
        }
    }

    fn emit_message_text(&mut self, content: String, out: &mut Vec<ResponsesSseEvent>) {
        if content.is_empty() {
            return;
        }
        let need_open = !matches!(self.open_item, OpenItem::Message { .. });
        if need_open {
            out.extend(self.close_and_flush_tools());
            let item_id = format!("msg_{}", new_short_id());
            let output_index = self.next_output_index;
            self.next_output_index += 1;

            let mut added = Map::new();
            added.insert("output_index".into(), json!(output_index));
            added.insert(
                "item".into(),
                json!({
                    "id": item_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": []
                }),
            );
            out.push(self.emit("response.output_item.added", added));

            let mut part_added = Map::new();
            part_added.insert("item_id".into(), json!(item_id));
            part_added.insert("output_index".into(), json!(output_index));
            part_added.insert("content_index".into(), json!(0));
            part_added.insert(
                "part".into(),
                json!({
                    "type": "output_text",
                    "text": "",
                    "annotations": [],
                    "logprobs": []
                }),
            );
            out.push(self.emit("response.content_part.added", part_added));

            self.open_item = OpenItem::Message {
                item_id,
                output_index,
                text: String::new(),
            };
        }

        if let OpenItem::Message {
            item_id,
            output_index,
            text,
        } = &mut self.open_item
        {
            text.push_str(&content);
            let item_id = item_id.clone();
            let output_index = *output_index;
            let mut d = Map::new();
            d.insert("item_id".into(), json!(item_id));
            d.insert("output_index".into(), json!(output_index));
            d.insert("content_index".into(), json!(0));
            d.insert("delta".into(), json!(content));
            d.insert("logprobs".into(), json!([]));
            out.push(self.emit("response.output_text.delta", d));
        }
    }

    fn flush_think_parser(&mut self) -> Vec<ResponsesSseEvent> {
        let mut out = Vec::new();
        let (think, text) = self.think_parser.flush();
        if let Some(t) = think {
            self.emit_reasoning_text(t, &mut out);
        }
        if let Some(p) = text {
            self.emit_message_text(p, &mut out);
        }
        out
    }

    fn feed_delta(&mut self, delta: ChatChunkDelta) -> Vec<ResponsesSseEvent> {
        let mut out = Vec::new();

        if let Some(sig) = extract_delta_signature(&delta) {
            self.record_turn_signature(sig);
        }

        let explicit_thinking = delta
            .reasoning_content
            .filter(|s| !s.is_empty())
            .or_else(|| extract_reasoning_details_text(delta.reasoning_details.as_deref()));
        if let Some(thinking) = explicit_thinking {
            self.emit_reasoning_text(thinking, &mut out);
        }

        if let Some(raw_content) = delta.content.filter(|s| !s.is_empty()) {
            let (tag_think, plain_text) = self.think_parser.feed(&raw_content);
            if let Some(t) = tag_think {
                self.emit_reasoning_text(t, &mut out);
            }
            if let Some(p) = plain_text {
                self.emit_message_text(p, &mut out);
            }
        }

        if let Some(tool_calls) = delta.tool_calls {
            out.extend(self.flush_think_parser());
            for call in tool_calls {
                let per_call_sig = extract_call_delta_signature(&call);
                if let Some(sig) = &per_call_sig {
                    if self.turn_signature.is_none() {
                        self.record_turn_signature(sig.clone());
                    }
                }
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
                let arg_delta = call
                    .function
                    .and_then(|f| f.arguments)
                    .filter(|s| !s.is_empty());

                let active_matches = matches!(
                    &self.open_item,
                    OpenItem::ToolCall { chunk_index, .. } if *chunk_index == call.index
                );
                let is_tool_open = matches!(&self.open_item, OpenItem::ToolCall { .. });

                if !is_tool_open {
                    out.extend(self.close_open_item());
                    let name = call_name.unwrap_or_default();
                    let call_id = trimmed_id
                        .unwrap_or_else(|| format!("call_{}", new_short_id()));
                    if !self.tool_call_ids.iter().any(|existing| existing == &call_id) {
                        self.tool_call_ids.push(call_id.clone());
                    }
                    let prefix = item_prefix_for(self.tool_meta.get(&name));
                    let item_id = format!("{prefix}{}", new_short_id());
                    let output_index = self.next_output_index;
                    self.next_output_index += 1;

                    let initial_item = build_tool_call_item(
                        &item_id,
                        &call_id,
                        &name,
                        "",
                        "in_progress",
                        &self.tool_meta,
                    );
                    let mut added = Map::new();
                    added.insert("output_index".into(), json!(output_index));
                    added.insert("item".into(), initial_item);
                    out.push(self.emit("response.output_item.added", added));

                    self.open_item = OpenItem::ToolCall {
                        chunk_index: call.index,
                        item_id,
                        output_index,
                        call_id,
                        name,
                        args: String::new(),
                    };
                    if let Some(arg_delta) = arg_delta {
                        if let OpenItem::ToolCall {
                            item_id,
                            output_index,
                            name,
                            args,
                            ..
                        } = &mut self.open_item
                        {
                            args.push_str(&arg_delta);
                            let is_custom_or_search = self
                                .tool_meta
                                .get(name)
                                .is_some_and(|m| m.custom || m.search);
                            if !is_custom_or_search {
                                let item_id = item_id.clone();
                                let output_index = *output_index;
                                let mut d = Map::new();
                                d.insert("item_id".into(), json!(item_id));
                                d.insert("output_index".into(), json!(output_index));
                                d.insert("delta".into(), json!(arg_delta));
                                out.push(self.emit("response.function_call_arguments.delta", d));
                            }
                        }
                    }
                } else if active_matches {
                    if let Some(arg_delta) = arg_delta {
                        if let OpenItem::ToolCall {
                            item_id,
                            output_index,
                            name,
                            args,
                            ..
                        } = &mut self.open_item
                        {
                            args.push_str(&arg_delta);
                            let is_custom_or_search = self
                                .tool_meta
                                .get(name)
                                .is_some_and(|m| m.custom || m.search);
                            if !is_custom_or_search {
                                let item_id = item_id.clone();
                                let output_index = *output_index;
                                let mut d = Map::new();
                                d.insert("item_id".into(), json!(item_id));
                                d.insert("output_index".into(), json!(output_index));
                                d.insert("delta".into(), json!(arg_delta));
                                out.push(self.emit("response.function_call_arguments.delta", d));
                            }
                        }
                    }
                } else {
                    let entry = self.buffered_tool_calls.entry(call.index).or_default();
                    if entry.call_id.is_empty() {
                        if let Some(id) = trimmed_id {
                            entry.call_id = id;
                        }
                    }
                    if let Some(name) = call_name {
                        entry.name.push_str(&name);
                    }
                    if let Some(arg_delta) = arg_delta {
                        entry.args.push_str(&arg_delta);
                    }
                }
            }
        }

        out
    }

    fn close_and_flush_tools(&mut self) -> Vec<ResponsesSseEvent> {
        let mut out = self.close_open_item();
        let buffered = std::mem::take(&mut self.buffered_tool_calls);
        for (chunk_index, call) in buffered {
            let call_id = if call.call_id.is_empty() {
                format!("call_{}", new_short_id())
            } else {
                call.call_id
            };
            if let Some(sig) = &self.turn_signature {
                keep_signature(&call_id, sig);
            }
            let prefix = item_prefix_for(self.tool_meta.get(&call.name));
            let item_id = format!("{prefix}{}", new_short_id());
            let output_index = self.next_output_index;
            self.next_output_index += 1;

            let initial_item = build_tool_call_item(
                &item_id,
                &call_id,
                &call.name,
                "",
                "in_progress",
                &self.tool_meta,
            );
            let mut added = Map::new();
            added.insert("output_index".into(), json!(output_index));
            added.insert("item".into(), initial_item);
            out.push(self.emit("response.output_item.added", added));

            let is_custom_or_search = self
                .tool_meta
                .get(&call.name)
                .is_some_and(|m| m.custom || m.search);
            if !is_custom_or_search && !call.args.is_empty() {
                let mut d = Map::new();
                d.insert("item_id".into(), json!(item_id));
                d.insert("output_index".into(), json!(output_index));
                d.insert("delta".into(), json!(call.args));
                out.push(self.emit("response.function_call_arguments.delta", d));
            }

            self.open_item = OpenItem::ToolCall {
                chunk_index,
                item_id,
                output_index,
                call_id,
                name: call.name,
                args: call.args,
            };
            out.extend(self.close_open_item());
        }
        out
    }

    fn close_open_item(&mut self) -> Vec<ResponsesSseEvent> {
        let prev = std::mem::replace(&mut self.open_item, OpenItem::None);
        let mut out = Vec::new();
        match prev {
            OpenItem::None => {}
            OpenItem::Reasoning {
                item_id,
                output_index,
                text,
            } => {
                let mut text_done = Map::new();
                text_done.insert("item_id".into(), json!(item_id));
                text_done.insert("output_index".into(), json!(output_index));
                text_done.insert("summary_index".into(), json!(0));
                text_done.insert("text".into(), json!(text));
                out.push(self.emit("response.reasoning_summary_text.done", text_done));

                let summary_part = json!({
                    "type": "summary_text",
                    "text": text
                });
                let mut part_done = Map::new();
                part_done.insert("item_id".into(), json!(item_id));
                part_done.insert("output_index".into(), json!(output_index));
                part_done.insert("summary_index".into(), json!(0));
                part_done.insert("part".into(), summary_part.clone());
                out.push(self.emit("response.reasoning_summary_part.done", part_done));

                let item = json!({
                    "id": item_id,
                    "type": "reasoning",
                    "status": "completed",
                    "summary": [summary_part]
                });
                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(output_index));
                item_done.insert("item".into(), item.clone());
                out.push(self.emit("response.output_item.done", item_done));
                self.completed_output.push(item);
            }
            OpenItem::Message {
                item_id,
                output_index,
                text,
            } => {
                let mut text_done = Map::new();
                text_done.insert("item_id".into(), json!(item_id));
                text_done.insert("output_index".into(), json!(output_index));
                text_done.insert("content_index".into(), json!(0));
                text_done.insert("text".into(), json!(text));
                text_done.insert("logprobs".into(), json!([]));
                out.push(self.emit("response.output_text.done", text_done));

                let part = json!({
                    "type": "output_text",
                    "text": text,
                    "annotations": [],
                    "logprobs": []
                });
                let mut part_done = Map::new();
                part_done.insert("item_id".into(), json!(item_id));
                part_done.insert("output_index".into(), json!(output_index));
                part_done.insert("content_index".into(), json!(0));
                part_done.insert("part".into(), part.clone());
                out.push(self.emit("response.content_part.done", part_done));

                let item = json!({
                    "id": item_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [part]
                });
                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(output_index));
                item_done.insert("item".into(), item.clone());
                out.push(self.emit("response.output_item.done", item_done));
                self.completed_output.push(item);
            }
            OpenItem::ToolCall {
                item_id,
                output_index,
                call_id,
                name,
                args,
                ..
            } => {
                let normalized_args = if args.trim().is_empty() || args.trim() == "null" {
                    "{}".to_string()
                } else {
                    args
                };
                let meta = self.tool_meta.get(&name).cloned();
                let item = build_tool_call_item(
                    &item_id,
                    &call_id,
                    &name,
                    &normalized_args,
                    "completed",
                    &self.tool_meta,
                );

                match meta {
                    Some(m) if m.custom => {
                        let input_val = item
                            .get("input")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !input_val.is_empty() {
                            let mut delta_ev = Map::new();
                            delta_ev.insert("item_id".into(), json!(item_id));
                            delta_ev.insert("output_index".into(), json!(output_index));
                            delta_ev.insert("delta".into(), json!(input_val));
                            out.push(self.emit("response.custom_tool_call_input.delta", delta_ev));
                        }
                        let mut done_ev = Map::new();
                        done_ev.insert("item_id".into(), json!(item_id));
                        done_ev.insert("output_index".into(), json!(output_index));
                        done_ev.insert("input".into(), json!(input_val));
                        out.push(self.emit("response.custom_tool_call_input.done", done_ev));
                    }
                    Some(m) if m.search => {}
                    _ => {
                        let mut args_done = Map::new();
                        args_done.insert("item_id".into(), json!(item_id));
                        args_done.insert("output_index".into(), json!(output_index));
                        args_done.insert("call_id".into(), json!(call_id));
                        args_done.insert("arguments".into(), json!(normalized_args));
                        out.push(self.emit("response.function_call_arguments.done", args_done));
                    }
                }

                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(output_index));
                item_done.insert("item".into(), item.clone());
                out.push(self.emit("response.output_item.done", item_done));
                self.completed_output.push(item);
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ResponsesSseEvent> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if let Some(sig) = &self.turn_signature {
            for id in &self.tool_call_ids {
                keep_signature(id, sig);
            }
        }

        let mut out = Vec::new();
        if !self.started {
            out.extend(self.start());
        }
        out.extend(self.flush_think_parser());
        out.extend(self.close_and_flush_tools());

        let (status, event_name, incomplete_details) = match self.finish_reason.as_deref() {
            Some("length") => (
                "incomplete",
                "response.incomplete",
                json!({ "reason": "max_output_tokens" }),
            ),
            Some("content_filter") => (
                "incomplete",
                "response.incomplete",
                json!({ "reason": "content_filter" }),
            ),
            _ => ("completed", "response.completed", Value::Null),
        };

        let mut extra = Map::new();
        extra.insert("usage".into(), usage_to_responses_json(self.usage));
        extra.insert("incomplete_details".into(), incomplete_details);
        let env = self.response_envelope(status, Some(extra));
        let mut p = Map::new();
        p.insert("response".into(), env);
        out.push(self.emit(event_name, p));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::openai::ChatChoice;

    #[test]
    fn converts_responses_request_with_instructions_custom_tools_and_unanswered_calls() {
        let req = json!({
            "model": "deepseek-chat",
            "instructions": "You are a helpful coding assistant.",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "Workspace is /repo"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Fix main.rs"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_interrupted",
                    "name": "exec_command",
                    "arguments": "{\"cmd\":\"cargo test\"}"
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "Mode changed"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue please"
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "description": "Run a shell command",
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string", "encrypted": true}}}
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a patch",
                    "format": {"type": "grammar", "syntax": "lark", "definition": "start: PATCH"}
                }
            ]
        });

        let (chat_req, meta, stream) =
            responses_request_to_chat_completions(req, "deepseek-chat").unwrap();
        assert!(stream);
        assert_eq!(chat_req.model, "deepseek-chat");
        assert_eq!(chat_req.tools.len(), 2);
        // `encrypted` mark stripped from function parameters
        assert!(chat_req.tools[0].function.parameters["properties"]["cmd"]
            .get("encrypted")
            .is_none());
        // Custom tool mapped to `input` object schema and recorded in tool_meta
        assert!(meta.get("apply_patch").unwrap().custom);

        // System prompt combined initial instructions + pre-reply developer message
        assert_eq!(chat_req.messages[0].role, "system");
        // Assistant tool call got a synthetic interrupted tool result (`pairToolItems`)
        // and DeepSeek got `reasoning_content` populated
        assert_eq!(chat_req.messages[2].role, "assistant");
        assert!(chat_req.messages[2].reasoning_content.is_some());
        assert_eq!(chat_req.messages[3].role, "tool");
        assert_eq!(
            chat_req.messages[3].tool_call_id.as_deref(),
            Some("call_interrupted")
        );
        // Post-reply developer message became a <system-reminder> merged into the user turn
        assert_eq!(chat_req.messages[4].role, "user");
    }

    #[test]
    fn converts_chat_completions_stream_and_non_stream_to_responses_events() {
        let mut meta = ToolMetaMap::new();
        meta.insert(
            "apply_patch".to_string(),
            ToolMeta {
                name: "apply_patch".to_string(),
                namespace: None,
                custom: true,
                search: false,
            },
        );

        let resp = ChatCompletionsResponse {
            id: "chatcmpl-123".into(),
            model: "deepseek-chat".into(),
            choices: vec![ChatChoice {
                message: ChatMessage {
                    role: "assistant".into(),
                    content: Some(ChatContent::Text("Applying patch now.".into())),
                    reasoning_content: Some("Need to patch file.".into()),
                    reasoning_details: None,
                    thinking_signature: None,
                    extra_content: None,
                    tool_calls: Some(vec![ChatToolCall {
                        id: "call_patch_1".into(),
                        kind: "function".into(),
                        function: ChatFunctionCall {
                            name: "apply_patch".into(),
                            arguments: "{\"input\":\"*** Begin Patch\\n*** End Patch\"}".into(),
                        },
                        thinking_signature: None,
                        thought_signature: None,
                        extra_content: None,
                    }]),
                    tool_call_id: None,
                },
                finish_reason: Some("tool_calls".into()),
            }],
            usage: Some(ChatUsage {
                prompt_tokens: 120,
                completion_tokens: 30,
            }),
        };

        let non_stream = chat_completions_response_to_responses(resp, "deepseek-chat", &meta);
        assert_eq!(non_stream["object"], "response");
        assert_eq!(non_stream["status"], "completed");
        let output = non_stream["output"].as_array().unwrap();
        assert_eq!(output.len(), 3);
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[1]["type"], "message");
        assert_eq!(output[2]["type"], "custom_tool_call");
        assert_eq!(output[2]["input"], "*** Begin Patch\n*** End Patch");

        // Now test streaming conversion
        let mut conv = ResponsesStreamConverter::new("resp_test".into(), "deepseek-chat".into(), meta);
        let mut events = conv.start();
        let chunk1: ChatCompletionChunk = serde_json::from_value(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "reasoning_content": "Thinking...",
                    "content": "Hello",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_patch_1",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        }))
        .unwrap();
        events.extend(conv.feed(chunk1));
        events.extend(conv.finish());

        let event_names: Vec<&str> = events.iter().map(|e| e.event).collect();
        assert!(event_names.contains(&"response.created"));
        assert!(event_names.contains(&"response.reasoning_summary_text.delta"));
        assert!(event_names.contains(&"response.output_text.delta"));
        assert!(event_names.contains(&"response.custom_tool_call_input.done"));
        assert_eq!(event_names.last().copied(), Some("response.completed"));
    }

    #[test]
    fn responses_interleaved_parallel_tool_calls_and_reasoning_effort() {
        let req = json!({
            "model": "gpt-5.3-codex",
            "reasoning": {"effort": "xhigh"},
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "stream": true
        });
        let (gpt_chat, _, _) =
            responses_request_to_chat_completions(req.clone(), "gpt-5.3-codex").unwrap();
        assert_eq!(gpt_chat.reasoning_effort.as_deref(), Some("high"));

        let (qwen_chat, _, _) =
            responses_request_to_chat_completions(req, "qwen3-coder").unwrap();
        assert_eq!(qwen_chat.enable_thinking, Some(true));

        let mut conv =
            ResponsesStreamConverter::new("resp_par".into(), "MiniMax-M2.7".into(), ToolMetaMap::new());
        let mut events = conv.start();
        let chunks = [
            json!({"choices": [{"index": 0, "delta": {"content": "<think>plan</think>ok"}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c0", "type": "function", "function": {"name": "exec", "arguments": "{\"cmd\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"p\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"ls\"}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "\"a\"}"}}]}, "finish_reason": "tool_calls"}]}),
        ];
        for raw in chunks {
            let chunk: ChatCompletionChunk = serde_json::from_value(raw).unwrap();
            events.extend(conv.feed(chunk));
        }
        events.extend(conv.finish());

        let completed = events.last().unwrap();
        assert_eq!(completed.event, "response.completed");
        let payload: Value = serde_json::from_str(&completed.data).unwrap();
        let output = payload["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 4);
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[0]["summary"][0]["text"], "plan");
        assert_eq!(output[1]["type"], "message");
        assert_eq!(output[1]["content"][0]["text"], "ok");
        assert_eq!(output[2]["call_id"], "c0");
        assert_eq!(output[2]["arguments"], "{\"cmd\":\"ls\"}");
        assert_eq!(output[3]["call_id"], "c1");
        assert_eq!(output[3]["arguments"], "{\"p\":\"a\"}");
    }
}
