use super::anthropic::{MessagesRequest, StreamEvent};
use super::convert::{
    anthropic_request_to_chat_completions, chat_completions_response_to_messages, is_gemini_model,
    kept_signature, sanitize_gemini_schema, StreamConverter, SKIP_THOUGHT_SIGNATURE_VALIDATOR,
};
use super::openai::{
    requires_reasoning_on_tool_calls, ChatCompletionChunk, ChatCompletionsResponse,
    GoogleExtraContent,
};
use super::providers::{
    active_provider_for, build_http_client, deepseek_provider, desktop_provider, is_loopback_url,
    ProviderProtocol, PROXY_PORT_FILE_NAME,
};
use super::responses::{
    chat_completions_response_to_responses, responses_request_to_chat_completions,
    ResponsesSseEvent, ResponsesStreamConverter, ToolMetaMap,
};
use crate::config_inject::codex_model_catalog;
use crate::desktop_apps::claude_desktop_config::gateway_token;
use crate::desktop_apps::claude_desktop_models;
use crate::request_log::{self, RequestLogEntry};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use futures_util::stream::{self, Stream, StreamExt};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::net::TcpListener;

/// Response header attached to every response from WireLoom's own local proxy
/// so provider auto-discovery never mistakes WireLoom for an external upstream
/// proxy and creates a loopback routing loop.
pub const WIRELOOM_PROXY_HEADER: &str = "x-wireloom-proxy";

/// Label used in the request log when a tool has no provider configured.
const NO_PROVIDER_LABEL: &str = "<none>";

async fn attach_wireloom_header(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        axum::http::header::HeaderName::from_static(WIRELOOM_PROXY_HEADER),
        axum::http::header::HeaderValue::from_static("1"),
    );
    resp
}

/// Per-request bookkeeping for the request log.
///
/// `latency_ms` has exactly one meaning on every path: how long the proxy held
/// the request. That is what makes the latency column comparable across
/// providers, and it is why the streaming paths keep this alive until the body
/// is finished instead of recording at response-header time.
///
/// Exactly one of `done`/`fail` fires; `Drop` covers a handler's early returns
/// and a client that hangs up mid-response, which is logged as 499.
struct LogCtx {
    tool: &'static str,
    provider: String,
    model: String,
    stream: bool,
    started: std::time::Instant,
    settled: bool,
}

impl LogCtx {
    fn new(tool: &'static str, provider: &str, model: String, stream: bool) -> Self {
        Self {
            tool,
            provider: provider.to_string(),
            model,
            stream,
            started: std::time::Instant::now(),
            settled: false,
        }
    }

    fn settle(&mut self, status: u16, error_kind: Option<&str>, usage: Option<(u32, u32)>) {
        if self.settled {
            return;
        }
        self.settled = true;
        request_log::record(RequestLogEntry {
            ts_ms: request_log::now_ms(),
            tool: self.tool.to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            status,
            latency_ms: self.started.elapsed().as_millis() as u64,
            stream: self.stream,
            input_tokens: usage.map(|(input, _)| input),
            output_tokens: usage.map(|(_, output)| output),
            error_kind: error_kind.map(str::to_string),
        });
    }

    fn done(&mut self, status: u16, usage: Option<(u32, u32)>) {
        self.settle(status, None, usage);
    }

    fn fail(&mut self, status: u16, error_kind: &'static str) {
        self.settle(status, Some(error_kind), None);
    }
}

impl Drop for LogCtx {
    fn drop(&mut self) {
        self.settle(499, Some(request_log::ERROR_CANCELLED), None);
    }
}

/// Owns the converter and the log context for one streamed response.
///
/// Its `Drop` is the only place that sees every way a stream can end — a clean
/// finish, `[DONE]`, an upstream error, and a client disconnect — which is why
/// the record happens here rather than at a `return`.
struct StreamState {
    converter: StreamConverter,
    ctx: LogCtx,
    upstream_failed: bool,
}

impl Drop for StreamState {
    fn drop(&mut self) {
        if self.upstream_failed {
            self.ctx.fail(502, request_log::ERROR_TRANSPORT);
        } else if self.converter.had_error() {
            self.ctx.fail(502, request_log::ERROR_UPSTREAM_STATUS);
        } else {
            let usage = self
                .converter
                .usage()
                .map(|u| (u.prompt_tokens, u.completion_tokens));
            self.ctx.done(200, usage);
        }
    }
}

/// Owns the OpenAI Responses stream converter and log context for one streamed
/// `/v1/responses` turn.
struct ResponsesStreamState {
    converter: ResponsesStreamConverter,
    ctx: LogCtx,
    upstream_failed: bool,
}

impl Drop for ResponsesStreamState {
    fn drop(&mut self) {
        if self.upstream_failed {
            self.ctx.fail(502, request_log::ERROR_TRANSPORT);
        } else if self.converter.had_error() {
            self.ctx.fail(502, request_log::ERROR_UPSTREAM_STATUS);
        } else {
            let usage = self
                .converter
                .usage()
                .map(|u| (u.prompt_tokens, u.completion_tokens));
            self.ctx.done(200, usage);
        }
    }
}

/// Wraps a proxied body so the log context outlives the body being streamed.
///
/// Without this a passthrough would record at time-to-headers rather than at
/// end-of-body, and a client that hung up mid-body would never be recorded.
struct LoggedBody {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>,
    ctx: LogCtx,
}

impl Stream for LoggedBody {
    type Item = reqwest::Result<bytes::Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

impl Drop for LoggedBody {
    fn drop(&mut self) {
        // A no-op if an error status already settled the entry.
        self.ctx.done(200, None);
    }
}

#[derive(Clone)]
struct AppState {
    http: reqwest::Client,
    loopback_http: reqwest::Client,
    proxy_clients: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>>,
}

impl AppState {
    fn new() -> Self {
        let loopback_http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http: reqwest::Client::new(),
            loopback_http,
            proxy_clients: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
        }
    }

    fn client_for(&self, provider: &super::ProviderProfile) -> anyhow::Result<reqwest::Client> {
        let key = provider.proxy_url.trim();
        if key.is_empty() {
            if is_loopback_url(&provider.base_url) {
                return Ok(self.loopback_http.clone());
            }
            return Ok(self.http.clone());
        }
        let mut guard = self
            .proxy_clients
            .lock()
            .map_err(|_| anyhow::anyhow!("proxy client cache poisoned"))?;
        if let Some(client) = guard.get(key) {
            return Ok(client.clone());
        }
        let client = build_http_client(Some(key), None)?;
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(key.to_string(), client.clone());
        Ok(client)
    }
}

/// Byte-level SSE frame splitter that keeps incomplete multi-byte UTF-8
/// sequences intact across TCP chunk boundaries before decoding each frame.
#[derive(Default)]
struct SseFrameBuffer {
    buf: Vec<u8>,
}

impl SseFrameBuffer {
    fn push_chunk(&mut self, chunk: &[u8]) -> Vec<String> {
        for &b in chunk {
            if b != b'\r' {
                self.buf.push(b);
            }
        }
        let mut frames = Vec::new();
        while let Some(idx) = self.buf.windows(2).position(|w| w == b"\n\n") {
            let frame_bytes: Vec<u8> = self.buf.drain(..idx + 2).collect();
            let payload = &frame_bytes[..idx];
            frames.push(String::from_utf8_lossy(payload).into_owned());
        }
        frames
    }
}

fn extract_sse_data(frame: &str) -> Option<&str> {
    frame
        .lines()
        .find_map(|line| line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")))
        .map(str::trim)
}

pub struct ProxyHandle {
    pub port: u16,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl ProxyHandle {
    pub fn stop(self) {
        let _ = self.shutdown.send(());
    }
}

pub fn proxy_base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Starts the local proxy on a persistent loopback-only port, writes that
/// port to `~/.agent-hub/proxy.port` for local clients,
/// so any future tooling that wants to find "the running proxy" has one
/// well-known place to look), and returns a handle to stop it later.
pub async fn run_proxy() -> anyhow::Result<ProxyHandle> {
    // Start the process-wide request-log writer. Idempotent: a proxy restart
    // must not create a second writer competing for the same file.
    if let Ok(home) = crate::home_dir() {
        request_log::init(home, request_log::DEFAULT_CAP);
    }

    let state = AppState::new();

    let app = Router::new()
        .route("/v1/messages", post(handle_messages))
        .route("/v1/messages/count_tokens", post(handle_count_tokens))
        .route("/v1/models", get(handle_v1_models))
        .route("/v1/responses", post(handle_responses))
        .route("/responses", post(handle_responses))
        .route("/v1/codex/models", get(handle_codex_models))
        .route("/claude-desktop/v1/messages", post(handle_desktop_messages))
        .route(
            "/claude-desktop/v1/messages/count_tokens",
            post(handle_desktop_count_tokens),
        )
        .route("/claude-desktop/v1/models", get(handle_desktop_models))
        .route(
            "/v1/chat/completions",
            post(handle_chat_completions_passthrough),
        )
        .route(
            "/dsh/v1/chat/completions",
            post(handle_dsh_chat_completions),
        )
        .route("/dsh/v1/responses", post(handle_dsh_responses))
        .route("/dsh/v1/messages", post(handle_dsh_messages))
        .route("/dsh/v1/models", get(handle_dsh_models))
        .route(
            "/agy/v1/chat/completions",
            post(handle_agy_chat_completions),
        )
        .route("/agy/v1/models", get(handle_agy_models))
        .route("/agy/v1beta/models", get(handle_agy_models))
        .with_state(state)
        .layer(axum::middleware::from_fn(attach_wireloom_header));

    let port_file = crate::home_dir()?.join(PROXY_PORT_FILE_NAME);
    let preferred = std::fs::read_to_string(&port_file)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p > 0);
    let listener = match preferred {
        Some(port) => match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?,
        },
        None => TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?,
    };
    let port = listener.local_addr()?.port();
    std::fs::write(&port_file, port.to_string())?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    Ok(ProxyHandle { port, shutdown: tx })
}

fn provider_error() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "type": "error",
            "error": {
                "type": "overloaded_error",
                "message": "No upstream provider configured for this tool. Set one in WireLoom's settings."
            }
        })),
    )
        .into_response()
}

/// `POST /v1/messages` — what Claude Code sends. Passed through verbatim when
/// the active provider speaks native Anthropic Messages; otherwise translated to
/// Chat Completions, forwarded upstream, and translated back.
async fn handle_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let token = match gateway_token() {
        Ok(token) => token,
        Err(err) => return upstream_error(&format!("local gateway credential unavailable: {err}")),
    };
    let supplied_token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let is_desktop = desktop_auth(&headers, &token);
    if supplied_token
        .is_some_and(|header| header.starts_with("Bearer ") || header.starts_with("bearer "))
        && !is_desktop
        && supplied_token != Some("Bearer agent-hub-managed")
    {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({
            "type": "error", "error": {"type": "authentication_error", "message": "Invalid gateway credential"}
        }))).into_response();
    }
    messages_for_tool(state, headers, req, is_desktop).await
}

fn desktop_auth(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .is_some_and(|v| v.trim() == token)
}

fn authentication_error() -> Response {
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({
        "type": "error", "error": {"type": "authentication_error", "message": "Invalid Desktop gateway credential"}
    }))).into_response()
}

async fn handle_desktop_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let token = match gateway_token() {
        Ok(token) => token,
        Err(err) => return upstream_error(&err.to_string()),
    };
    if !desktop_auth(&headers, &token) {
        return authentication_error();
    }
    messages_for_tool(state, headers, req, true).await
}

async fn handle_desktop_models(headers: HeaderMap) -> Response {
    let token = match gateway_token() {
        Ok(token) => token,
        Err(err) => return upstream_error(&err.to_string()),
    };
    if !desktop_auth(&headers, &token) {
        return authentication_error();
    }
    match desktop_provider() {
        Ok(Some(provider)) => Json(claude_desktop_models::model_list(&provider)).into_response(),
        Ok(None) => provider_error(),
        Err(err) => upstream_error(&err.to_string()),
    }
}

/// `GET /v1/models` — serves Claude Desktop's discovery list when called with
/// the Desktop gateway token, or the active CLI provider's catalog when called
/// by local CLI tools (`claude-code` / `codex`), matching Magpie's unified
/// `/v1/models` endpoint.
async fn handle_v1_models(headers: HeaderMap) -> Response {
    let token = match gateway_token() {
        Ok(token) => token,
        Err(err) => return upstream_error(&err.to_string()),
    };
    if desktop_auth(&headers, &token) {
        if let Ok(Some(provider)) = desktop_provider() {
            return Json(claude_desktop_models::model_list(&provider)).into_response();
        }
    }
    let supplied_token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if supplied_token
        .is_some_and(|header| header.starts_with("Bearer ") || header.starts_with("bearer "))
        && !desktop_auth(&headers, &token)
        && supplied_token != Some("Bearer agent-hub-managed")
        && supplied_token != Some("bearer agent-hub-managed")
    {
        return authentication_error();
    }
    let provider = active_provider_for("claude-code")
        .ok()
        .flatten()
        .or_else(|| active_provider_for("codex").ok().flatten())
        .or_else(|| desktop_provider().ok().flatten());
    if let Some(provider) = provider {
        return Json(claude_desktop_models::model_list(&provider)).into_response();
    }
    provider_error()
}

/// `GET /v1/codex/models` — serves Codex's own `model_catalog_url` schema
/// (`{"models": [...]}`), matching Magpie's `GET /v1/codex/models` endpoint.
async fn handle_codex_models() -> Response {
    match active_provider_for("codex") {
        Ok(Some(provider)) => Json(codex_model_catalog(
            &provider.models,
            &provider.model,
            Some(&provider.name),
        ))
        .into_response(),
        Ok(None) => provider_error(),
        Err(err) => upstream_error(&err.to_string()),
    }
}

async fn handle_count_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let is_desktop = gateway_token()
        .ok()
        .is_some_and(|token| desktop_auth(&headers, &token));
    count_tokens_for_tool(state, &headers, body, is_desktop).await
}

async fn handle_desktop_count_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    count_tokens_for_tool(state, &headers, body, true).await
}

async fn count_tokens_for_tool(
    state: AppState,
    req_headers: &HeaderMap,
    body: Body,
    is_desktop: bool,
) -> Response {
    let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();

    let provider = if is_desktop {
        desktop_provider().ok().flatten()
    } else {
        active_provider_for("claude-code").ok().flatten()
    };

    if let Some(provider) = provider {
        if provider.protocol_kind() == ProviderProtocol::Anthropic {
            if let Ok(mut raw_req) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                let requested = raw_req
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let target_model = if is_desktop {
                    claude_desktop_models::resolve_model(&provider, requested)
                        .unwrap_or_else(|| provider.resolve_model(requested))
                } else {
                    provider.resolve_model(requested)
                };
                if let Some(obj) = raw_req.as_object_mut() {
                    obj.insert(
                        "model".to_string(),
                        serde_json::Value::String(target_model),
                    );
                }
                if let Ok(client) = state.client_for(&provider) {
                    let url = append_api_path(&provider.base_url, "/messages/count_tokens");
                    if let Ok(resp) =
                        build_anthropic_request(&client, &url, &provider.api_key, req_headers, false)
                            .json(&raw_req)
                            .send()
                            .await
                    {
                        if resp.status().is_success() {
                            if let Ok(json_val) = resp.json::<serde_json::Value>().await {
                                return Json(json_val).into_response();
                            }
                        }
                    }
                }
            }
        }
    }

    let estimated_tokens = estimate_input_tokens(&bytes);
    Json(serde_json::json!({ "input_tokens": estimated_tokens })).into_response()
}

/// Estimates token count for `/messages/count_tokens` fallback without letting
/// base64-encoded image payloads inflate the byte count by 100x.
fn estimate_input_tokens(bytes: &[u8]) -> u32 {
    fn walk(val: &serde_json::Value, text_bytes: &mut usize, images: &mut u32) {
        match val {
            serde_json::Value::String(s) => {
                if s.starts_with("data:image/") && s.contains(";base64,") {
                    *images += 1;
                } else {
                    *text_bytes += s.len();
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr {
                    walk(item, text_bytes, images);
                }
            }
            serde_json::Value::Object(map) => {
                if map.get("type").and_then(serde_json::Value::as_str) == Some("base64")
                    && map
                        .get("media_type")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|m| m.starts_with("image/"))
                {
                    *images += 1;
                    return;
                }
                for (k, v) in map {
                    *text_bytes += k.len();
                    walk(v, text_bytes, images);
                }
            }
            _ => {
                *text_bytes += 4;
            }
        }
    }

    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) {
        let mut text_bytes = 0usize;
        let mut images = 0u32;
        walk(&val, &mut text_bytes, &mut images);
        let text_tokens = (text_bytes / 4) as u32;
        return text_tokens.saturating_add(images.saturating_mul(1600)).max(1);
    }
    ((bytes.len() / 4) as u32).max(1)
}

fn build_anthropic_request(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    req_headers: &HeaderMap,
    use_bearer: bool,
) -> reqwest::RequestBuilder {
    let mut builder = client
        .post(url)
        .header("x-api-key", api_key)
        .header(
            "anthropic-version",
            req_headers
                .get("anthropic-version")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("2023-06-01"),
        );
    if use_bearer {
        builder = builder.bearer_auth(api_key);
    }
    if let Some(beta) = req_headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
    {
        builder = builder.header("anthropic-beta", beta);
    }
    if let Some(ua) = req_headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
    {
        builder = builder.header(reqwest::header::USER_AGENT, ua);
    }
    builder
}

fn should_rectify_anthropic_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let mentions_thinking = lower.contains("thinking")
        || lower.contains("redacted_thinking")
        || lower.contains("signature")
        || lower.contains("budget_tokens");
    let mentions_mismatch = lower.contains("invalid")
        || lower.contains("expected")
        || lower.contains("must start")
        || lower.contains("cannot be modified")
        || lower.contains("must be less than")
        || lower.contains("max_tokens")
        || lower.contains("corrupt");
    mentions_thinking && mentions_mismatch
}

/// Strips historical `thinking`/`redacted_thinking` blocks and clamps invalid
/// `thinking.budget_tokens` so multi-channel relays or resumed sessions recover
/// cleanly from Anthropic thinking-signature / budget HTTP 400 errors
/// (modeled after CC-Switch's thinking rectifier).
fn rectify_anthropic_thinking_request(req: &mut serde_json::Value) -> bool {
    let mut changed = false;
    let Some(obj) = req.as_object_mut() else {
        return false;
    };

    if let Some(messages) = obj
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    {
        for msg in messages {
            let is_assistant = msg
                .get("role")
                .and_then(serde_json::Value::as_str)
                == Some("assistant");
            if let Some(blocks) = msg
                .get_mut("content")
                .and_then(serde_json::Value::as_array_mut)
            {
                let before = blocks.len();
                blocks.retain(|b| {
                    !matches!(
                        b.get("type").and_then(serde_json::Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                });
                if blocks.len() != before {
                    changed = true;
                    if blocks.is_empty() && is_assistant {
                        blocks.push(serde_json::json!({ "type": "text", "text": " " }));
                    }
                }
            }
        }
    }

    let max_tokens = obj
        .get("max_tokens")
        .and_then(serde_json::Value::as_u64);
    if let Some(thinking_obj) = obj
        .get_mut("thinking")
        .and_then(serde_json::Value::as_object_mut)
    {
        if let (Some(budget), Some(max_tok)) = (
            thinking_obj
                .get("budget_tokens")
                .and_then(serde_json::Value::as_u64),
            max_tokens,
        ) {
            if budget >= max_tok {
                if max_tok > 1024 {
                    thinking_obj.insert(
                        "budget_tokens".to_string(),
                        serde_json::json!(max_tok - 1),
                    );
                } else {
                    obj.remove("thinking");
                }
                changed = true;
            }
        }
    }

    changed
}

fn rewrite_first_model_in_chunk(
    chunk: bytes::Bytes,
    target_model: &str,
    response_model: &str,
    rewritten: &mut bool,
) -> bytes::Bytes {
    if *rewritten {
        return chunk;
    }
    let Ok(text) = std::str::from_utf8(&chunk) else {
        return chunk;
    };
    for pattern in [
        format!("\"model\":\"{target_model}\""),
        format!("\"model\": \"{target_model}\""),
    ] {
        if let Some(pos) = text.find(&pattern) {
            let replacement = format!("\"model\":\"{response_model}\"");
            let mut out = String::with_capacity(text.len() + replacement.len());
            out.push_str(&text[..pos]);
            out.push_str(&replacement);
            out.push_str(&text[pos + pattern.len()..]);
            *rewritten = true;
            return bytes::Bytes::from(out);
        }
    }
    chunk
}

async fn messages_for_tool(
    state: AppState,
    req_headers: HeaderMap,
    req: serde_json::Value,
    is_desktop: bool,
) -> Response {
    let tool = if is_desktop {
        "claude-desktop"
    } else {
        "claude-code"
    };
    let requested_model = req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = req
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let provider = match if is_desktop {
        desktop_provider()
    } else {
        active_provider_for("claude-code")
    } {
        Ok(Some(p)) => p,
        Ok(None) => {
            // Record it rather than silently omitting the request: "the tool was
            // pointed at nothing" is exactly what the log tab exists to show.
            let mut ctx = LogCtx::new(tool, NO_PROVIDER_LABEL, requested_model, stream_requested);
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };

    messages_for_provider(state, &req_headers, req, is_desktop, provider).await
}

fn protocol_mismatch_error(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": message }
        })),
    )
        .into_response()
}

fn append_api_path(base_url: &str, suffix: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with(suffix) {
        return trimmed.to_string();
    }
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        if parsed.path().is_empty() || parsed.path() == "/" {
            return format!("{trimmed}/v1{suffix}");
        }
    }
    format!("{trimmed}{suffix}")
}

fn passthrough_response(
    upstream: reqwest::Response,
    mut ctx: LogCtx,
) -> Response {
    let upstream_status = upstream.status();
    let status = StatusCode::from_u16(upstream_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !upstream_status.is_success() {
        ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
    }
    let stream = LoggedBody {
        inner: Box::pin(upstream.bytes_stream()),
        ctx,
    };
    let body = Body::from_stream(stream);
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type {
        builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| upstream_error("failed to build response"))
}

async fn messages_for_provider(
    state: AppState,
    req_headers: &HeaderMap,
    mut raw_req: serde_json::Value,
    is_desktop: bool,
    provider: super::ProviderProfile,
) -> Response {
    let tool = if is_desktop {
        "claude-desktop"
    } else {
        "claude-code"
    };
    let requested_model = raw_req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = raw_req
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // Claude Code sends the tier's model id (whatever we injected as
    // `ANTHROPIC_DEFAULT_*_MODEL`) as the request's `model`; resolve it back to
    // a configured tier, or fall through to the provider's main model. This
    // must happen before `raw_req` is consumed.
    let target_model = if is_desktop {
        match claude_desktop_models::resolve_model(&provider, &requested_model) {
            Some(model) => model,
            None => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({
                "type": "error", "error": {"type": "invalid_request_error", "message": "Unknown Desktop model; reapply the Desktop gateway configuration and restart Desktop"}
            }))).into_response(),
        }
    } else {
        provider.resolve_model(&requested_model)
    };
    let response_model = if is_desktop {
        requested_model
    } else {
        target_model.clone()
    };

    match provider.protocol_kind() {
        ProviderProtocol::Anthropic => {
            if let Some(obj) = raw_req.as_object_mut() {
                obj.insert(
                    "model".to_string(),
                    serde_json::Value::String(target_model.clone()),
                );
            }
            let mut ctx = LogCtx::new(tool, &provider.name, target_model.clone(), stream_requested);
            let client = match state.client_for(&provider) {
                Ok(c) => c,
                Err(err) => {
                    ctx.fail(502, request_log::ERROR_TRANSPORT);
                    return upstream_error(&err.to_string());
                }
            };
            let url = append_api_path(&provider.base_url, "/messages");
            let mut use_bearer = false;
            let mut upstream = match build_anthropic_request(
                &client,
                &url,
                &provider.api_key,
                req_headers,
                false,
            )
            .json(&raw_req)
            .send()
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    ctx.fail(502, request_log::ERROR_TRANSPORT);
                    return upstream_error(&err.to_string());
                }
            };

            // Some third-party Anthropic relays require `Authorization: Bearer`
            // instead of `x-api-key`. Retry once with Bearer auth on 401.
            if upstream.status() == reqwest::StatusCode::UNAUTHORIZED && !provider.api_key.is_empty() {
                if let Ok(retried) = build_anthropic_request(
                    &client,
                    &url,
                    &provider.api_key,
                    req_headers,
                    true,
                )
                .json(&raw_req)
                .send()
                .await
                {
                    if retried.status() != reqwest::StatusCode::UNAUTHORIZED {
                        use_bearer = true;
                        upstream = retried;
                    } else {
                        upstream = retried;
                    }
                }
            }

            // Thinking signature / budget rectifier: if upstream rejects with 400
            // due to thinking signature or budget mismatch, strip invalid
            // historical thinking blocks / clamp budget and retry once.
            if upstream.status() == reqwest::StatusCode::BAD_REQUEST {
                let status = StatusCode::BAD_REQUEST;
                let content_type = upstream
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let err_body = upstream.text().await.unwrap_or_default();
                if should_rectify_anthropic_error(&err_body) {
                    let mut rectified = raw_req.clone();
                    if rectify_anthropic_thinking_request(&mut rectified) {
                        if let Ok(retried) = build_anthropic_request(
                            &client,
                            &url,
                            &provider.api_key,
                            req_headers,
                            use_bearer,
                        )
                        .json(&rectified)
                        .send()
                        .await
                        {
                            upstream = retried;
                        } else {
                            ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
                            let mut builder = Response::builder().status(status);
                            if let Some(ct) = content_type {
                                builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
                            }
                            return builder
                                .body(Body::from(err_body))
                                .unwrap_or_else(|_| upstream_error("failed to build response"));
                        }
                    } else {
                        ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
                        let mut builder = Response::builder().status(status);
                        if let Some(ct) = content_type {
                            builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
                        }
                        return builder
                            .body(Body::from(err_body))
                            .unwrap_or_else(|_| upstream_error("failed to build response"));
                    }
                } else {
                    ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
                    let mut builder = Response::builder().status(status);
                    if let Some(ct) = content_type {
                        builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
                    }
                    return builder
                        .body(Body::from(err_body))
                        .unwrap_or_else(|_| upstream_error("failed to build response"));
                }
            }

            if is_desktop && response_model != target_model && upstream.status().is_success() {
                if !stream_requested {
                    let status = StatusCode::from_u16(upstream.status().as_u16())
                        .unwrap_or(StatusCode::OK);
                    if let Ok(mut body_val) = upstream.json::<serde_json::Value>().await {
                        let usage = body_val.get("usage").and_then(|u| {
                            let input = u.get("input_tokens").and_then(|v| v.as_u64())? as u32;
                            let output = u.get("output_tokens").and_then(|v| v.as_u64())? as u32;
                            Some((input, output))
                        });
                        if let Some(obj) = body_val.as_object_mut() {
                            obj.insert(
                                "model".to_string(),
                                serde_json::Value::String(response_model),
                            );
                        }
                        ctx.done(status.as_u16(), usage);
                        return (status, Json(body_val)).into_response();
                    }
                    ctx.fail(502, request_log::ERROR_DECODE);
                    return upstream_error("failed to decode Anthropic upstream JSON");
                }
                let status =
                    StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
                let content_type = upstream
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let mut rewritten = false;
                let rewritten_stream = upstream.bytes_stream().map(move |item| {
                    item.map(|chunk| {
                        rewrite_first_model_in_chunk(
                            chunk,
                            &target_model,
                            &response_model,
                            &mut rewritten,
                        )
                    })
                });
                let stream = LoggedBody {
                    inner: Box::pin(rewritten_stream),
                    ctx,
                };
                let mut builder = Response::builder().status(status);
                if let Some(ct) = content_type {
                    builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
                }
                return builder
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| upstream_error("failed to build response"));
            }

            return passthrough_response(upstream, ctx);
        }
        ProviderProtocol::OpenAiResponses => {
            return protocol_mismatch_error(
                "当前供应商协议为 OpenAI Responses，不支持 Anthropic Messages 接口；请改用 OpenAI 兼容或 Anthropic 原生协议",
            );
        }
        ProviderProtocol::OpenAiChat => {}
    }

    let req: MessagesRequest = match serde_json::from_value(raw_req) {
        Ok(r) => r,
        Err(err) => {
            return protocol_mismatch_error(&format!("Invalid Anthropic Messages request: {err}"));
        }
    };

    let mut ctx = LogCtx::new(tool, &provider.name, target_model.clone(), stream_requested);
    let chat_req = anthropic_request_to_chat_completions(req, &target_model);

    let client = match state.client_for(&provider) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            return upstream_error(&err.to_string());
        }
    };
    let upstream = client
        .post(append_api_path(&provider.base_url, "/chat/completions"))
        .bearer_auth(&provider.api_key)
        .json(&chat_req)
        .send()
        .await;

    let upstream = match upstream {
        Ok(r) => r,
        Err(err) => {
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            return upstream_error(&err.to_string());
        }
    };

    if !upstream.status().is_success() {
        let reqwest_status = upstream.status();
        let status =
            StatusCode::from_u16(reqwest_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let body = upstream.text().await.unwrap_or_default();
        ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
        return anthropic_upstream_error(
            status,
            &format!("upstream returned {reqwest_status}: {body}"),
        );
    }

    if !stream_requested {
        let body = match upstream.json::<ChatCompletionsResponse>().await {
            Ok(b) => b,
            Err(err) => {
                ctx.fail(502, request_log::ERROR_DECODE);
                return upstream_error(&err.to_string());
            }
        };
        // `ChatUsage` is `Copy`, so this reads the usage before `body` is moved.
        let usage = body.usage.map(|u| (u.prompt_tokens, u.completion_tokens));
        ctx.done(200, usage);
        let mut anthropic_resp = chat_completions_response_to_messages(body, &response_model);
        if is_desktop {
            anthropic_resp.model = response_model;
        }
        return Json(anthropic_resp).into_response();
    }

    stream_messages_response(upstream, response_model, ctx).into_response()
}

fn anthropic_error_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

fn anthropic_upstream_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({
            "type": "error",
            "error": { "type": anthropic_error_type(status), "message": message }
        })),
    )
        .into_response()
}

fn openai_upstream_error(status: StatusCode, message: &str) -> Response {
    let error_type = match status.as_u16() {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "server_error",
    };
    (
        status,
        Json(serde_json::json!({
            "error": { "type": error_type, "message": message }
        })),
    )
        .into_response()
}

fn upstream_error(message: &str) -> Response {
    anthropic_upstream_error(StatusCode::BAD_GATEWAY, message)
}

/// Wraps the upstream SSE byte stream, re-encoding each OpenAI chunk into
/// one or more Anthropic SSE events via `StreamConverter` as it arrives —
/// no buffering the whole response, so latency matches the upstream's own
/// streaming pace.
fn stream_messages_response(
    upstream: reqwest::Response,
    model: String,
    ctx: LogCtx,
) -> impl IntoResponse {
    let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
    let state = StreamState {
        converter: StreamConverter::new(message_id, model),
        ctx,
        upstream_failed: false,
    };
    let frame_buf = SseFrameBuffer::default();
    let byte_stream = Box::pin(upstream.bytes_stream());

    let events = stream::unfold(
        (byte_stream, state, frame_buf, false, false),
        |(mut byte_stream, mut state, mut frame_buf, mut started, mut done)| async move {
            if done {
                return None;
            }
            loop {
                let mut out = Vec::new();
                match byte_stream.next().await {
                    Some(Ok(bytes)) => {
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        for frame in frame_buf.push_chunk(&bytes) {
                            let Some(data) = extract_sse_data(&frame) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                out.extend(state.converter.finish());
                                continue;
                            }
                            match serde_json::from_str::<ChatCompletionChunk>(data) {
                                Ok(parsed) => out.extend(state.converter.feed(parsed)),
                                Err(err) => {
                                    tracing::warn!(
                                        "failed to decode upstream ChatCompletionChunk: {err}; data={data}"
                                    );
                                }
                            }
                        }
                        if !out.is_empty() {
                            return Some((
                                stream::iter(out.into_iter().map(to_sse_event)),
                                (byte_stream, state, frame_buf, started, false),
                            ));
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!("upstream SSE stream read error: {err}");
                        state.upstream_failed = true;
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        out.extend(state.converter.finish());
                        done = true;
                        return Some((
                            stream::iter(out.into_iter().map(to_sse_event)),
                            (byte_stream, state, frame_buf, started, done),
                        ));
                    }
                    None => {
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        // Flush any trailing SSE frame that lacked a final blank line.
                        for frame in frame_buf.push_chunk(b"\n\n") {
                            let Some(data) = extract_sse_data(&frame) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                out.extend(state.converter.finish());
                                continue;
                            }
                            match serde_json::from_str::<ChatCompletionChunk>(data) {
                                Ok(parsed) => out.extend(state.converter.feed(parsed)),
                                Err(err) => {
                                    tracing::warn!(
                                        "failed to decode trailing ChatCompletionChunk: {err}; data={data}"
                                    );
                                }
                            }
                        }
                        out.extend(state.converter.finish());
                        done = true;
                        return Some((
                            stream::iter(out.into_iter().map(to_sse_event)),
                            (byte_stream, state, frame_buf, started, done),
                        ));
                    }
                }
            }
        },
    )
    .flatten();

    Sse::new(events)
}

fn to_sse_event(
    event: StreamEvent,
) -> Result<axum::response::sse::Event, std::convert::Infallible> {
    let name = event.event_name();
    let data = serde_json::to_string(&event).unwrap_or_default();
    Ok(axum::response::sse::Event::default().event(name).data(data))
}

fn to_responses_sse_event(
    event: ResponsesSseEvent,
) -> Result<axum::response::sse::Event, std::convert::Infallible> {
    Ok(axum::response::sse::Event::default()
        .event(event.event)
        .data(event.data))
}

/// `POST /v1/responses` and `POST /responses` — what Codex CLI and Codex
/// Desktop (`wire_api = "responses"`) send. Translated to OpenAI Chat
/// Completions, forwarded upstream, and translated back into Responses JSON or
/// Responses SSE events (modeled after Magpie's `internal/gateway/responses.go`).
async fn handle_responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Response {
    if let Ok(token) = gateway_token() {
        let supplied_token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if supplied_token
            .is_some_and(|header| header.starts_with("Bearer ") || header.starts_with("bearer "))
            && !desktop_auth(&headers, &token)
            && supplied_token != Some("Bearer agent-hub-managed")
            && supplied_token != Some("bearer agent-hub-managed")
        {
            return authentication_error();
        }
    }

    let requested_model = req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = req
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let provider = match active_provider_for("codex") {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new("codex", NO_PROVIDER_LABEL, requested_model, stream_requested);
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };

    responses_for_provider(state, "codex", req, provider).await
}

/// `POST /dsh/v1/responses` — for DeepSeek Harness routes configured with
/// `api: openai-responses`.
async fn handle_dsh_responses(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let requested_model = req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = req
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let provider = match deepseek_provider() {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new(
                "deepseek-harness",
                NO_PROVIDER_LABEL,
                requested_model,
                stream_requested,
            );
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };

    responses_for_provider(state, "deepseek-harness", req, provider).await
}

/// `POST /dsh/v1/messages` — for DeepSeek Harness routes configured with
/// `api: anthropic-messages`.
async fn handle_dsh_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let requested_model = req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = req
        .get("stream")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let provider = match deepseek_provider() {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new(
                "deepseek-harness",
                NO_PROVIDER_LABEL,
                requested_model,
                stream_requested,
            );
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };
    messages_for_provider(state, &headers, req, false, provider).await
}

async fn responses_for_provider(
    state: AppState,
    tool: &'static str,
    mut req: serde_json::Value,
    provider: super::ProviderProfile,
) -> Response {
    let requested_model = req
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    // Codex sends internal helper requests (e.g. `codex-auto-review`) by
    // OpenAI's built-in name regardless of the active provider. Stand in with
    // the active Codex model when the upstream catalog doesn't list it
    // (matching Magpie's `codexStandIn`).
    let effective_requested = if tool == "codex"
        && requested_model.eq_ignore_ascii_case("codex-auto-review")
        && !provider
            .available_models()
            .iter()
            .any(|m| claude_desktop_models::strip_one_m(m).0.eq_ignore_ascii_case(&requested_model))
    {
        provider.model.clone()
    } else {
        requested_model.clone()
    };
    let target_model = provider.resolve_model(&effective_requested);
    let response_model = if requested_model.trim().is_empty() {
        target_model.clone()
    } else {
        requested_model.clone()
    };

    match provider.protocol_kind() {
        ProviderProtocol::OpenAiResponses => {
            let stream_requested = req
                .get("stream")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(obj) = req.as_object_mut() {
                obj.insert(
                    "model".to_string(),
                    serde_json::Value::String(target_model.clone()),
                );
            }
            let mut ctx = LogCtx::new(tool, &provider.name, target_model, stream_requested);
            let client = match state.client_for(&provider) {
                Ok(c) => c,
                Err(err) => {
                    ctx.fail(502, request_log::ERROR_TRANSPORT);
                    return openai_upstream_error(StatusCode::BAD_GATEWAY, &err.to_string());
                }
            };
            let upstream = match client
                .post(append_api_path(&provider.base_url, "/responses"))
                .bearer_auth(&provider.api_key)
                .json(&req)
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    ctx.fail(502, request_log::ERROR_TRANSPORT);
                    return upstream_error(&err.to_string());
                }
            };
            return passthrough_response(upstream, ctx);
        }
        ProviderProtocol::Anthropic => {
            return protocol_mismatch_error(
                "当前供应商协议为 Anthropic，不支持 OpenAI Responses 接口；请改用 OpenAI 兼容或 OpenAI Responses 原生协议",
            );
        }
        ProviderProtocol::OpenAiChat => {}
    }

    let (chat_req, tool_meta, stream_requested) =
        match responses_request_to_chat_completions(req, &target_model) {
            Ok(parsed) => parsed,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": err.to_string()
                        }
                    })),
                )
                    .into_response()
            }
        };

    let mut ctx = LogCtx::new(tool, &provider.name, target_model.clone(), stream_requested);

    let client = match state.client_for(&provider) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            return openai_upstream_error(StatusCode::BAD_GATEWAY, &err.to_string());
        }
    };
    let upstream = client
        .post(append_api_path(&provider.base_url, "/chat/completions"))
        .bearer_auth(&provider.api_key)
        .json(&chat_req)
        .send()
        .await;

    let upstream = match upstream {
        Ok(r) => r,
        Err(err) => {
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            return openai_upstream_error(StatusCode::BAD_GATEWAY, &err.to_string());
        }
    };

    if !upstream.status().is_success() {
        let reqwest_status = upstream.status();
        let status =
            StatusCode::from_u16(reqwest_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let body = upstream.text().await.unwrap_or_default();
        ctx.fail(status.as_u16(), request_log::ERROR_UPSTREAM_STATUS);
        return openai_upstream_error(
            status,
            &format!("upstream returned {reqwest_status}: {body}"),
        );
    }

    if !stream_requested {
        let body = match upstream.json::<ChatCompletionsResponse>().await {
            Ok(b) => b,
            Err(err) => {
                ctx.fail(502, request_log::ERROR_DECODE);
                return upstream_error(&err.to_string());
            }
        };
        let usage = body.usage.map(|u| (u.prompt_tokens, u.completion_tokens));
        ctx.done(200, usage);
        let resp_json = chat_completions_response_to_responses(body, &response_model, &tool_meta);
        return Json(resp_json).into_response();
    }

    stream_responses_response(upstream, response_model, tool_meta, ctx).into_response()
}

fn stream_responses_response(
    upstream: reqwest::Response,
    model: String,
    tool_meta: ToolMetaMap,
    ctx: LogCtx,
) -> impl IntoResponse {
    let response_id = format!("resp_{}", uuid::Uuid::new_v4().simple());
    let state = ResponsesStreamState {
        converter: ResponsesStreamConverter::new(response_id, model, tool_meta),
        ctx,
        upstream_failed: false,
    };
    let frame_buf = SseFrameBuffer::default();
    let byte_stream = Box::pin(upstream.bytes_stream());

    let events = stream::unfold(
        (byte_stream, state, frame_buf, false, false),
        |(mut byte_stream, mut state, mut frame_buf, mut started, mut done)| async move {
            if done {
                return None;
            }
            loop {
                let mut out = Vec::new();
                match byte_stream.next().await {
                    Some(Ok(bytes)) => {
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        for frame in frame_buf.push_chunk(&bytes) {
                            let Some(data) = extract_sse_data(&frame) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                out.extend(state.converter.finish());
                                continue;
                            }
                            match serde_json::from_str::<ChatCompletionChunk>(data) {
                                Ok(parsed) => out.extend(state.converter.feed(parsed)),
                                Err(err) => {
                                    tracing::warn!(
                                        "failed to decode upstream Responses ChatCompletionChunk: {err}; data={data}"
                                    );
                                }
                            }
                        }
                        if !out.is_empty() {
                            return Some((
                                stream::iter(out.into_iter().map(to_responses_sse_event)),
                                (byte_stream, state, frame_buf, started, false),
                            ));
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!("upstream Responses SSE stream read error: {err}");
                        state.upstream_failed = true;
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        out.extend(state.converter.finish());
                        done = true;
                        return Some((
                            stream::iter(out.into_iter().map(to_responses_sse_event)),
                            (byte_stream, state, frame_buf, started, done),
                        ));
                    }
                    None => {
                        if !started {
                            out.extend(state.converter.start());
                            started = true;
                        }
                        // Flush any trailing SSE frame that lacked a final blank line
                        // and always emit `response.completed` / `response.incomplete`
                        // even when the upstream closes the stream without `[DONE]`.
                        for frame in frame_buf.push_chunk(b"\n\n") {
                            let Some(data) = extract_sse_data(&frame) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                out.extend(state.converter.finish());
                                continue;
                            }
                            match serde_json::from_str::<ChatCompletionChunk>(data) {
                                Ok(parsed) => out.extend(state.converter.feed(parsed)),
                                Err(err) => {
                                    tracing::warn!(
                                        "failed to decode trailing Responses ChatCompletionChunk: {err}; data={data}"
                                    );
                                }
                            }
                        }
                        out.extend(state.converter.finish());
                        done = true;
                        return Some((
                            stream::iter(out.into_iter().map(to_responses_sse_event)),
                            (byte_stream, state, frame_buf, started, done),
                        ));
                    }
                }
            }
        },
    )
    .flatten();

    Sse::new(events)
}

/// `POST /v1/chat/completions` — for Codex, which already speaks (a
/// superset of) this format. We still route through here so the same
/// provider-selection and (future) auth-injection logic applies, but the
/// request/response bodies pass through unmodified.
async fn handle_chat_completions_passthrough(
    State(state): State<AppState>,
    body: Body,
) -> Response {
    let provider = match active_provider_for("codex") {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new("codex", NO_PROVIDER_LABEL, String::new(), true);
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };
    forward_openai_chat_completions(state, "codex", provider, body).await
}

/// `POST /dsh/v1/chat/completions` — for DeepSeek Harness (`llm-pi-ai` with
/// `api: openai-completions`).
async fn handle_dsh_chat_completions(State(state): State<AppState>, body: Body) -> Response {
    let provider = match deepseek_provider() {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new("deepseek-harness", NO_PROVIDER_LABEL, String::new(), true);
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };
    forward_openai_chat_completions(state, "deepseek-harness", provider, body).await
}

async fn handle_dsh_models() -> Response {
    match deepseek_provider() {
        Ok(Some(provider)) => {
            let data: Vec<serde_json::Value> = provider
                .available_models()
                .into_iter()
                .map(|m| {
                    let (bare, is_one_m) = claude_desktop_models::strip_one_m(&m);
                    serde_json::json!({
                        "id": bare,
                        "name": bare,
                        "object": "model",
                        "context_length": if is_one_m { 1_000_000 } else { 262_144 },
                    })
                })
                .collect();
            Json(serde_json::json!({ "object": "list", "data": data })).into_response()
        }
        Ok(None) => provider_error(),
        Err(err) => upstream_error(&err.to_string()),
    }
}

/// `POST /agy/v1/chat/completions` — for Google Antigravity (`agy` CLI &
/// Antigravity Desktop configured with `wireProtocol: "openai"`).
async fn handle_agy_chat_completions(State(state): State<AppState>, body: Body) -> Response {
    let provider = match active_provider_for("antigravity") {
        Ok(Some(p)) => p,
        Ok(None) => {
            let mut ctx = LogCtx::new("antigravity", NO_PROVIDER_LABEL, String::new(), true);
            ctx.fail(503, request_log::ERROR_NO_PROVIDER);
            return provider_error();
        }
        Err(err) => return upstream_error(&err.to_string()),
    };
    forward_openai_chat_completions(state, "antigravity", provider, body).await
}

#[derive(serde::Deserialize, Default)]
struct AgyModelsQuery {
    #[serde(default)]
    format: Option<String>,
}

/// `GET /agy/v1/models` and `GET /agy/v1beta/models` — serves Antigravity's
/// gateway model discovery list when queried by `agy` or Antigravity Desktop.
/// When `?format=antigravity` is requested (from `models.listSource`), returns
/// Antigravity's native catalog schema (`maxTokens` / `maxOutputTokens` /
/// `supportsThinking`) so non-built-in models preserve their full 1M context
/// window instead of falling back to 200K.
async fn handle_agy_models(Query(query): Query<AgyModelsQuery>) -> Response {
    match active_provider_for("antigravity") {
        Ok(Some(provider)) => {
            if query
                .format
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case("antigravity"))
            {
                let models: Vec<serde_json::Value> = provider
                    .available_models()
                    .into_iter()
                    .map(|m| {
                        let (bare, is_one_m) = claude_desktop_models::strip_one_m(&m);
                        let max_tokens: u64 = if is_one_m { 1_000_000 } else { 262_144 };
                        serde_json::json!({
                            "modelId": bare,
                            "displayName": bare,
                            "maxTokens": max_tokens,
                            "maxOutputTokens": 64_000u64,
                            "supportsThinking": true,
                        })
                    })
                    .collect();
                return Json(serde_json::json!({ "models": models })).into_response();
            }
            let data: Vec<serde_json::Value> = provider
                .available_models()
                .into_iter()
                .map(|m| {
                    let (bare, is_one_m) = claude_desktop_models::strip_one_m(&m);
                    serde_json::json!({
                        "id": bare,
                        "name": format!("models/{bare}"),
                        "displayName": bare,
                        "object": "model",
                        "context_length": if is_one_m { 1_000_000 } else { 262_144 },
                        "inputTokenLimit": if is_one_m { 1_000_000 } else { 262_144 },
                        "outputTokenLimit": 64_000,
                        "thinking": true,
                    })
                })
                .collect();
            Json(serde_json::json!({ "object": "list", "data": data, "models": data }))
                .into_response()
        }
        Ok(None) => provider_error(),
        Err(err) => upstream_error(&err.to_string()),
    }
}

async fn forward_openai_chat_completions(
    state: AppState,
    tool: &'static str,
    provider: super::ProviderProfile,
    body: Body,
) -> Response {
    if provider.protocol_kind() != ProviderProtocol::OpenAiChat {
        return protocol_mismatch_error(
            "当前供应商未配置为 OpenAI Chat Completions 协议，无法直接转发 /v1/chat/completions 请求",
        );
    }
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(err) => return upstream_error(&err.to_string()),
    };

    let (logged_model, bytes) = normalize_passthrough_body(&bytes, &provider);

    let client = match state.client_for(&provider) {
        Ok(c) => c,
        Err(err) => {
            let mut ctx = LogCtx::new(tool, &provider.name, logged_model, true);
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            return upstream_error(&err.to_string());
        }
    };
    let upstream = client
        .post(append_api_path(&provider.base_url, "/chat/completions"))
        .bearer_auth(&provider.api_key)
        .header("content-type", "application/json")
        .body(bytes)
        .send()
        .await;

    match upstream {
        Ok(resp) => {
            let ctx = LogCtx::new(tool, &provider.name, logged_model, true);
            passthrough_response(resp, ctx)
        }
        Err(err) => {
            let mut ctx = LogCtx::new(tool, &provider.name, logged_model, true);
            ctx.fail(502, request_log::ERROR_TRANSPORT);
            upstream_error(&err.to_string())
        }
    }
}

/// Extracts the requested `model` from a passthrough JSON body for logging,
/// resolves it against `provider` (supporting catalog models and stripping any
/// `[1m]`/`-1m` suffix), rewrites `model` when needed, and applies model-specific
/// compatibility fixes (Gemini schema sanitization & `thought_signature`
/// backfill, DeepSeek/Kimi `reasoning_content` fallback).
fn normalize_passthrough_body(
    bytes: &[u8],
    provider: &super::ProviderProfile,
) -> (String, bytes::Bytes) {
    let (fallback_bare, _) = claude_desktop_models::strip_one_m(&provider.model);
    if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(bytes) {
        if let Some(m) = val.get("model").and_then(|v| v.as_str()).map(str::to_string) {
            let resolved = provider.resolve_model(&m);
            let mut modified = false;
            if resolved != m {
                val["model"] = serde_json::Value::String(resolved.clone());
                modified = true;
            }
            if is_gemini_model(&resolved) {
                if let Some(tools) = val
                    .get_mut("tools")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    for tool in tools {
                        if let Some(func) = tool
                            .get_mut("function")
                            .and_then(serde_json::Value::as_object_mut)
                        {
                            if let Some(params) = func.remove("parameters") {
                                func.insert("parameters".to_string(), sanitize_gemini_schema(params));
                                modified = true;
                            }
                        }
                    }
                }
                if let Some(messages) = val
                    .get_mut("messages")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    for msg in messages {
                        if msg.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                            continue;
                        }
                        if let Some(calls) = msg
                            .get_mut("tool_calls")
                            .and_then(serde_json::Value::as_array_mut)
                        {
                            for call in calls {
                                let Some(call_obj) = call.as_object_mut() else {
                                    continue;
                                };
                                let has_sig = call_obj
                                    .get("thought_signature")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|s| !s.is_empty())
                                    || call_obj
                                        .get("extra_content")
                                        .and_then(|v| v.pointer("/google/thought_signature"))
                                        .and_then(serde_json::Value::as_str)
                                        .is_some_and(|s| !s.is_empty());
                                if !has_sig {
                                    let id = call_obj
                                        .get("id")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("");
                                    let sig = kept_signature(id).unwrap_or_else(|| {
                                        SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_string()
                                    });
                                    call_obj.insert(
                                        "thought_signature".to_string(),
                                        serde_json::Value::String(sig.clone()),
                                    );
                                    if let Ok(extra) = serde_json::to_value(
                                        GoogleExtraContent::from_signature(sig),
                                    ) {
                                        call_obj.insert("extra_content".to_string(), extra);
                                    }
                                    modified = true;
                                }
                            }
                        }
                    }
                }
            }
            if requires_reasoning_on_tool_calls(&resolved) {
                if let Some(messages) = val
                    .get_mut("messages")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    for msg in messages {
                        let is_assistant =
                            msg.get("role").and_then(serde_json::Value::as_str) == Some("assistant");
                        let has_calls = msg
                            .get("tool_calls")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|c| !c.is_empty());
                        let missing_reasoning = msg
                            .get("reasoning_content")
                            .and_then(serde_json::Value::as_str)
                            .is_none_or(|s| s.is_empty());
                        if is_assistant && has_calls && missing_reasoning {
                            if let Some(obj) = msg.as_object_mut() {
                                obj.insert(
                                    "reasoning_content".to_string(),
                                    serde_json::Value::String(" ".to_string()),
                                );
                                modified = true;
                            }
                        }
                    }
                }
            }
            if modified {
                if let Ok(reencoded) = serde_json::to_vec(&val) {
                    return (resolved, bytes::Bytes::from(reencoded));
                }
            }
            return (resolved, bytes::Bytes::copy_from_slice(bytes));
        }
    }
    (
        fallback_bare.to_string(),
        bytes::Bytes::copy_from_slice(bytes),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn provider(url: String) -> super::super::ProviderProfile {
        serde_json::from_value(json!({"id":"test", "name":"Test", "base_url":url, "api_key":"test", "model":"main", "sonnet_model":"deepseek-chat", "opus_model":"kimi", "haiku_model":"glm"})).unwrap()
    }

    fn request(model: &str, stream: bool) -> Value {
        json!({"model":model, "max_tokens":100, "messages":[{"role":"user","content":"hello"}], "stream":stream})
    }

    #[test]
    fn desktop_auth_never_accepts_cli_or_missing_credentials() {
        let mut headers = HeaderMap::new();
        assert!(!desktop_auth(&headers, "test-token"));
        for value in [
            "Bearer agent-hub-managed",
            "Bearer wrong",
            "Basic test-token",
        ] {
            headers.insert("authorization", value.parse().unwrap());
            assert!(!desktop_auth(&headers, "test-token"));
        }
        headers.insert("authorization", "bearer test-token".parse().unwrap());
        assert!(desktop_auth(&headers, "test-token"));
        assert_eq!(authentication_error().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(provider_error().status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn mapped_requests_reach_upstream_and_preserve_response_aliases() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(16);
        let upstream=Router::new().route("/v1/chat/completions",post(move |Json(body): Json<Value>| {
            let tx=tx.clone();
            async move {
                tx.send(body["model"].as_str().unwrap().to_string()).await.unwrap();
                if body["stream"]==true {
                    let chunk=json!({"id":"chat-test","object":"chat.completion.chunk","created":0,"model":body["model"],"choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]});
                    let end=json!({"id":"chat-test","object":"chat.completion.chunk","created":0,"model":body["model"],"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                    ([("content-type","text/event-stream")], format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n")).into_response()
                } else {
                    Json(json!({"id":"chat-test","object":"chat.completion","created":0,"model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})).into_response()
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = provider(format!("http://{}", listener.local_addr().unwrap()));
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();
        for streaming in [false, true] {
            for (alias, target) in [
                (claude_desktop_models::SONNET, "deepseek-chat"),
                (claude_desktop_models::OPUS, "kimi"),
                (claude_desktop_models::HAIKU, "glm"),
            ] {
                let response = messages_for_provider(
                    state.clone(),
                    &HeaderMap::new(),
                    request(alias, streaming),
                    true,
                    p.clone(),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                assert_eq!(rx.recv().await.as_deref(), Some(target));
                if streaming {
                    let text = String::from_utf8(bytes.to_vec()).unwrap();
                    assert!(text.contains("event: message_start"));
                    assert!(text.contains(&format!("\"model\":\"{alias}\"")));
                } else {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["model"], alias);
                }
            }
        }
        let response = messages_for_provider(
            state.clone(),
            &HeaderMap::new(),
            request("unknown", false),
            true,
            p.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(rx.try_recv().is_err());
        // On the CLI path an official Claude id resolves to the configured
        // tier, same as Desktop's route ids: `claude-opus-5` → the opus model.
        let response = messages_for_provider(
            state,
            &HeaderMap::new(),
            request(claude_desktop_models::OPUS, false),
            false,
            p,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(rx.recv().await.as_deref(), Some("kimi"));
        task.abort();
    }

    /// A model the user ticked on the provider reaches Desktop under a
    /// generated Claude route id, and the gateway swaps in the upstream model
    /// — including when Desktop asks for the 1M variant.
    #[tokio::test]
    async fn picked_catalog_models_route_to_their_upstream() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(16);
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body["model"].as_str().unwrap().to_string())
                        .await
                        .unwrap();
                    Json(json!({"id":"chat-test","object":"chat.completion","created":0,"model":body["model"],"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})).into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.models = vec!["deepseek-v4-pro[1m]".into()];
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();
        for requested in ["claude-sonnet-5-r2", "claude-sonnet-5-r2-1m"] {
            let response = messages_for_provider(
                state.clone(),
                &HeaderMap::new(),
                request(requested, false),
                true,
                p.clone(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            // The 1M marker is a Desktop-side suffix; upstream sees the bare id.
            assert_eq!(rx.recv().await.as_deref(), Some("deepseek-v4-pro"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["model"], requested);
        }
        task.abort();
    }

    #[tokio::test]
    async fn desktop_accepts_disabled_thinking_and_standard_sampling_fields() {
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                Json(json!({
                    "id": "chat-test",
                    "object": "chat.completion",
                    "created": 0,
                    "model": body["model"],
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
                }))
                .into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = provider(format!("http://{}", listener.local_addr().unwrap()));
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let ok_req = json!({
            "model": claude_desktop_models::SONNET,
            "max_tokens": 100,
            "top_p": 0.9,
            "top_k": 40,
            "stop_sequences": ["STOP"],
            "thinking": {"type": "disabled"},
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "prior thought", "signature": "sig"},
                    {"type": "text", "text": "hi"}
                ]},
                {"role": "user", "content": "hello"}
            ]
        });
        let resp =
            messages_for_provider(state.clone(), &HeaderMap::new(), ok_req, true, p.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let adaptive_thinking_req = json!({
            "model": claude_desktop_models::SONNET,
            "max_tokens": 64000,
            "betas": ["claude-code-20250219", "interleaved-thinking-2025-05-14", "effort-2025-11-24"],
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hello"}]},
                {"role": "system", "content": "<system-reminder>\n# Environment\n</system-reminder>"}
            ]
        });
        let resp =
            messages_for_provider(state, &HeaderMap::new(), adaptive_thinking_req, true, p).await;
        assert_eq!(resp.status(), StatusCode::OK);

        task.abort();
    }

    #[tokio::test]
    async fn codex_responses_endpoint_translates_to_chat_completions_and_back() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(16);
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body.clone()).await.unwrap();
                    if body["stream"] == true {
                        let chunk = json!({
                            "id": "chat-resp-1",
                            "object": "chat.completion.chunk",
                            "created": 0,
                            "model": body["model"],
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": "Hello from Codex"},
                                "finish_reason": null
                            }]
                        });
                        let end = json!({
                            "id": "chat-resp-1",
                            "object": "chat.completion.chunk",
                            "created": 0,
                            "model": body["model"],
                            "choices": [{
                                "index": 0,
                                "delta": {},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
                        });
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    } else {
                        Json(json!({
                            "id": "chat-resp-1",
                            "object": "chat.completion",
                            "created": 0,
                            "model": body["model"],
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "Hello from Codex"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.models = vec!["deepseek-v4-pro[1m]".into()];
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        for streaming in [false, true] {
            let req = json!({
                "model": "deepseek-v4-pro",
                "instructions": "Be concise.",
                "input": [{"type": "message", "role": "user", "content": "hi"}],
                "stream": streaming
            });
            let response =
                responses_for_provider(state.clone(), "codex", req, p.clone()).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let sent = rx.recv().await.unwrap();
            assert_eq!(sent["model"], "deepseek-v4-pro");
            assert_eq!(sent["messages"][0]["role"], "system");
            assert_eq!(sent["messages"][1]["role"], "user");

            if streaming {
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                assert!(text.contains("event: response.created"));
                assert!(text.contains("event: response.output_text.delta"));
                assert!(text.contains("event: response.completed"));
            } else {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["object"], "response");
                assert_eq!(body["status"], "completed");
                assert_eq!(
                    body["output"][0]["content"][0]["text"],
                    "Hello from Codex"
                );
            }
        }

        task.abort();
    }

    #[tokio::test]
    async fn anthropic_protocol_passes_through_verbatim_with_native_headers() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, String, Value)>(4);
        let upstream = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let api_key = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let beta = headers
                        .get("anthropic-beta")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    tx.send((api_key, beta, body.clone())).await.unwrap();
                    Json(json!({
                        "id": "msg_native_1",
                        "type": "message",
                        "role": "assistant",
                        "model": body["model"],
                        "content": [{"type": "text", "text": "native-ok"}],
                        "stop_reason": "end_turn"
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.protocol = "anthropic".into();
        p.api_key = "sk-ant-native".into();
        p.sonnet_model = Some("claude-sonnet-4-5".into());
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let mut headers = HeaderMap::new();
        headers.insert("anthropic-beta", "prompt-caching-2024-07-31".parse().unwrap());
        let raw_req = json!({
            "model": claude_desktop_models::SONNET,
            "max_tokens": 1024,
            "metadata": {"user_id": "u-1"},
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": "hi"}]
        });

        let resp = messages_for_provider(state.clone(), &headers, raw_req, false, p.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let resp_json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp_json["content"][0]["text"], "native-ok");

        let (sent_key, sent_beta, sent_body) = rx.recv().await.unwrap();
        assert_eq!(sent_key, "sk-ant-native");
        assert_eq!(sent_beta, "prompt-caching-2024-07-31");
        assert_eq!(sent_body["model"], "claude-sonnet-4-5");
        assert_eq!(sent_body["metadata"]["user_id"], "u-1");
        assert_eq!(sent_body["system"][0]["cache_control"]["type"], "ephemeral");

        // Protocol mismatch: Anthropic provider cannot serve /v1/responses.
        let mismatch = responses_for_provider(
            state,
            "codex",
            json!({"model": "claude-sonnet-4-5", "input": "hi"}),
            p,
        )
        .await;
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);

        task.abort();
    }

    #[tokio::test]
    async fn openai_responses_protocol_passes_through_verbatim() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, Value)>(4);
        let upstream = Router::new().route(
            "/v1/responses",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    tx.send((auth, body.clone())).await.unwrap();
                    Json(json!({
                        "id": "resp_native_1",
                        "object": "response",
                        "status": "completed",
                        "model": body["model"],
                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "responses-native-ok"}]}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.protocol = "openai_responses".into();
        p.api_key = "sk-openai-native".into();
        p.model = "gpt-5.3-codex".into();
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let raw_req = json!({
            "model": "unknown-stale-model",
            "previous_response_id": "resp_prev_1",
            "reasoning": {"effort": "high"},
            "input": [{"type": "message", "role": "user", "content": "hi"}]
        });
        let resp = responses_for_provider(state.clone(), "codex", raw_req, p.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let resp_json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            resp_json["output"][0]["content"][0]["text"],
            "responses-native-ok"
        );

        let (sent_auth, sent_body) = rx.recv().await.unwrap();
        assert_eq!(sent_auth, "Bearer sk-openai-native");
        assert_eq!(sent_body["model"], "gpt-5.3-codex");
        assert_eq!(sent_body["previous_response_id"], "resp_prev_1");
        assert_eq!(sent_body["reasoning"]["effort"], "high");

        // Protocol mismatch: OpenAI Responses provider cannot serve /v1/messages.
        let mismatch = messages_for_provider(
            state,
            &HeaderMap::new(),
            request("gpt-5.3-codex", false),
            false,
            p,
        )
        .await;
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);

        task.abort();
    }

    #[test]
    fn sse_frame_buffer_preserves_multibyte_utf8_across_chunk_boundaries() {
        let mut buf = SseFrameBuffer::default();
        let payload = "data: {\"text\":\"你好世界🚀\"}\r\n\r\ndata: [DONE]\n\n".as_bytes();
        let mut frames = Vec::new();
        // Feed 1 byte at a time so every 3-byte Chinese char and 4-byte emoji
        // is split across multiple chunks.
        for b in payload {
            frames.extend(buf.push_chunk(&[*b]));
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(
            extract_sse_data(&frames[0]),
            Some("{\"text\":\"你好世界🚀\"}")
        );
        assert!(!frames[0].contains('\u{FFFD}'));
        assert_eq!(extract_sse_data(&frames[1]), Some("[DONE]"));
    }

    #[tokio::test]
    async fn converter_preserves_upstream_rate_limit_status_code() {
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error": {"message": "rate limit exceeded"}})),
                )
                    .into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = provider(format!("http://{}", listener.local_addr().unwrap()));
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let resp_msg = messages_for_provider(
            state.clone(),
            &HeaderMap::new(),
            request("main", false),
            false,
            p.clone(),
        )
        .await;
        assert_eq!(resp_msg.status(), StatusCode::TOO_MANY_REQUESTS);

        let resp_codex = responses_for_provider(
            state,
            "codex",
            json!({"model": "main", "input": "hi"}),
            p,
        )
        .await;
        assert_eq!(resp_codex.status(), StatusCode::TOO_MANY_REQUESTS);

        task.abort();
    }

    #[test]
    fn normalize_proxy_url_validates_schemes() {
        use super::super::providers::normalize_proxy_url;
        assert_eq!(normalize_proxy_url("   ").unwrap(), "");
        assert_eq!(
            normalize_proxy_url(" http://127.0.0.1:7890 ").unwrap(),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            normalize_proxy_url("socks5://127.0.0.1:1080").unwrap(),
            "socks5://127.0.0.1:1080"
        );
        assert!(normalize_proxy_url("ftp://127.0.0.1:21").is_err());
        assert!(normalize_proxy_url("not-a-url").is_err());
    }

    #[test]
    fn append_api_path_normalizes_root_v1_and_full_endpoint() {
        assert_eq!(
            append_api_path("https://relay.example.com", "/chat/completions"),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            append_api_path("https://relay.example.com/", "/chat/completions"),
            "https://relay.example.com/v1/chat/completions"
        );
        assert_eq!(
            append_api_path("https://open.bigmodel.cn/api/paas/v4", "/chat/completions"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            append_api_path(
                "https://relay.example.com/v1/chat/completions",
                "/chat/completions"
            ),
            "https://relay.example.com/v1/chat/completions"
        );
    }

    #[tokio::test]
    async fn codex_responses_stream_completes_cleanly_on_eof_without_done_marker() {
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let chunk = json!({
                    "id": "chat-eof-1",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": body["model"],
                    "choices": [{
                        "index": 0,
                        "delta": {"role": "assistant", "content": "trailing chunk without done"},
                        "finish_reason": "stop"
                    }]
                });
                // Deliberately omit trailing blank line and `data: [DONE]`
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {chunk}"),
                )
                    .into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = provider(format!("http://{}", listener.local_addr().unwrap()));
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let req = json!({
            "model": "main",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "stream": true
        });
        let response = responses_for_provider(state, "codex", req, p).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("event: response.created"), "got: {text}");
        assert!(text.contains("trailing chunk without done"), "got: {text}");
        assert!(text.contains("event: response.completed"), "got: {text}");

        task.abort();
    }

    #[tokio::test]
    async fn test_connection_falls_back_to_v1_models_for_root_base_url() {
        let upstream = Router::new().route(
            "/v1/models",
            get(|| async { Json(json!({"object": "list", "data": [{"id": "deepseek-chat"}]})) }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let latency = super::super::providers::test_connection(&base_url, "test-key").await;
        assert!(latency.is_ok(), "expected /v1/models check to succeed: {latency:?}");

        task.abort();
    }

    #[tokio::test]
    async fn native_anthropic_rectifies_thinking_signature_400_and_retries() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();
        let upstream = Router::new().route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| {
                let attempts = attempts_clone.clone();
                async move {
                    let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        assert!(body["messages"][0]["content"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|b| b["type"] == "thinking"));
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "type": "error",
                                "error": {
                                    "type": "invalid_request_error",
                                    "message": "Invalid signature in thinking block"
                                }
                            })),
                        )
                            .into_response();
                    }
                    // Rectified retry must have stripped historical thinking blocks.
                    assert!(body["messages"][0]["content"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|b| b["type"] != "thinking"));
                    Json(json!({
                        "id": "msg_rectified",
                        "type": "message",
                        "role": "assistant",
                        "model": body["model"],
                        "content": [{"type": "text", "text": "recovered"}],
                        "stop_reason": "end_turn"
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.protocol = "anthropic".into();
        p.sonnet_model = Some("claude-sonnet-4-5".into());
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        let raw_req = json!({
            "model": claude_desktop_models::SONNET,
            "max_tokens": 1024,
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "old thought", "signature": "stale-sig"},
                        {"type": "text", "text": "prior"}
                    ]
                },
                {"role": "user", "content": "continue"}
            ]
        });
        let resp = messages_for_provider(state, &HeaderMap::new(), raw_req, false, p).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["content"][0]["text"], "recovered");

        task.abort();
    }

    #[tokio::test]
    async fn native_anthropic_retries_with_bearer_and_rewrites_desktop_model_alias() {
        let upstream = Router::new().route(
            "/v1/messages",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != "Bearer sk-relay" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"type": "error", "error": {"type": "authentication_error", "message": "need bearer"}})),
                    )
                        .into_response();
                }
                if body["stream"] == true {
                    let start = json!({
                        "type": "message_start",
                        "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": body["model"], "content": []}
                    });
                    (
                        [("content-type", "text/event-stream")],
                        format!("event: message_start\ndata: {start}\n\n"),
                    )
                        .into_response()
                } else {
                    Json(json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": body["model"],
                        "content": [{"type": "text", "text": "ok"}],
                        "stop_reason": "end_turn"
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = provider(format!("http://{}", listener.local_addr().unwrap()));
        p.protocol = "anthropic".into();
        p.api_key = "sk-relay".into();
        p.models = vec!["claude-sonnet-4-5".into()];
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let state = AppState::new();

        // Non-streaming Desktop request should rewrite `claude-sonnet-4-5` back to `claude-sonnet-5-r2`.
        let resp = messages_for_provider(
            state.clone(),
            &HeaderMap::new(),
            request("claude-sonnet-5-r2", false),
            true,
            p.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "claude-sonnet-5-r2");

        // Streaming Desktop request should also rewrite `message_start` model alias.
        let resp = messages_for_provider(
            state,
            &HeaderMap::new(),
            request("claude-sonnet-5-r2", true),
            true,
            p,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("\"model\":\"claude-sonnet-5-r2\""), "got: {text}");

        task.abort();
    }

    #[test]
    fn estimate_input_tokens_ignores_base64_image_bloat() {
        let huge_base64 = "A".repeat(400_000);
        let payload = serde_json::to_vec(&json!({
            "model": "claude-sonnet-5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe this screenshot"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": huge_base64}}
                ]
            }]
        }))
        .unwrap();
        let tokens = estimate_input_tokens(&payload);
        assert!(tokens >= 1600 && tokens < 2500, "unexpected estimate: {tokens}");
    }

    #[test]
    fn normalize_passthrough_body_sanitizes_gemini_and_backfills_deepseek() {
        let mut p = provider("https://example.com".into());
        p.models = vec!["gemini-2.5-pro".into(), "deepseek-reasoner".into()];

        let gemini_body = serde_json::to_vec(&json!({
            "model": "gemini-2.5-pro",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "fetch",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "url": {"type": ["string", "null"], "format": "uri"}
                        }
                    }
                }
            }],
            "messages": [{
                "role": "assistant",
                "tool_calls": [{"id": "call_pass_1", "type": "function", "function": {"name": "fetch", "arguments": "{}"}}]
            }]
        }))
        .unwrap();

        let (resolved, out) = normalize_passthrough_body(&gemini_body, &p);
        assert_eq!(resolved, "gemini-2.5-pro");
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["tools"][0]["function"]["parameters"]["properties"]["url"]["type"], "string");
        assert!(parsed["tools"][0]["function"]["parameters"]["properties"]["url"].get("format").is_none());
        assert_eq!(
            parsed["messages"][0]["tool_calls"][0]["thought_signature"],
            SKIP_THOUGHT_SIGNATURE_VALIDATOR
        );

        let ds_body = serde_json::to_vec(&json!({
            "model": "deepseek-reasoner",
            "messages": [{
                "role": "assistant",
                "tool_calls": [{"id": "call_ds_1", "type": "function", "function": {"name": "Read", "arguments": "{}"}}]
            }]
        }))
        .unwrap();
        let (_, ds_out) = normalize_passthrough_body(&ds_body, &p);
        let ds_parsed: Value = serde_json::from_slice(&ds_out).unwrap();
        assert_eq!(ds_parsed["messages"][0]["reasoning_content"], " ");
    }
}
