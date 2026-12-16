//! Native client for the Anthropic Messages API (`POST /v1/messages`).
//!
//! [`AnthropicClient`] implements [`LlmClient`], so it works anywhere the
//! [`OpenAiClient`](crate::client::OpenAiClient) does, including behind a
//! [`BudgetGuard`](crate::budget::BudgetGuard).
//!
//! Written against the Claude Platform documentation as fetched on
//! 2026-12-12 (API version `2026-10-21`):
//!
//! * `https://platform.claude.com/docs/en/api/messages/create`
//! * `https://platform.claude.com/docs/en/build-with-claude/streaming`
//! * `https://platform.claude.com/docs/en/api/errors`
//! * `https://platform.claude.com/docs/en/api/versioning`
//! * `https://platform.claude.com/docs/en/about-claude/models/overview`
//!
//! # How the crate's types map to the Messages API
//!
//! | crate | Messages API |
//! |---|---|
//! | [`ChatRole::System`] messages | joined with a blank line into the top-level `system` field |
//! | [`ChatRole::User`] / [`ChatRole::Assistant`] | `messages[]` turns; neighbouring turns of one role are merged |
//! | [`ChatMessage::tool_calls`](crate::client::ChatMessage::tool_calls) on an assistant message | `tool_use` blocks, `arguments` parsed back into `input` |
//! | [`ChatRole::Tool`] with [`ChatMessage::tool_call_id`](crate::client::ChatMessage::tool_call_id) | a `tool_result` block (with `tool_use_id`) in a `user` turn, ahead of any text |
//! | [`ChatRole::Tool`] without an id | plain `user` text |
//! | [`ChatRequest::max_tokens`] | `max_tokens`; the client's default when `None`, because the API requires it |
//! | [`ChatRequest::tools`] | `tools[]` with `input_schema` (non-streaming calls only) |
//! | `text` content blocks | [`ChatResponse::content`], concatenated |
//! | `tool_use` content blocks | [`ChatResponse::tool_calls`], `input` re-serialised as a JSON string |
//! | `usage` | [`Usage`]: `prompt_tokens` = `input_tokens` + cache-creation + cache-read tokens, `completion_tokens` = `output_tokens` |
//!
//! # Limits
//!
//! * **`temperature` is not sent.** API version `2026-10-21` rejects
//!   `temperature`, `top_p` and `top_k` with a 400 on every model, so
//!   [`ChatRequest::temperature`] is ignored.
//! * **`response_format` is not sent.** The API's structured output needs a
//!   JSON schema, which [`ResponseFormat`](crate::client::ResponseFormat)
//!   does not carry. Ask for JSON in the prompt instead.
//! * **Tool results are text only.** A `tool_result` carries the message's
//!   text; images, documents and `is_error` are not sent.
//! * **The stop reason is not returned**, because [`ChatResponse`] has no
//!   field for it. A reply with no text and no tool call becomes an error
//!   that names the stop reason for `refusal`, `max_tokens` and
//!   `model_context_window_exceeded`.
//! * **Streams carry text only** and do not send tool definitions, like
//!   [`OpenAiClient`](crate::client::OpenAiClient).
//! * **No retries**, like [`OpenAiClient`](crate::client::OpenAiClient).
//!   A 429 (rate limit) or 529 (overloaded) comes back as
//!   [`LlmError::Provider`] with that status for the caller to act on.
//! * **Cache tokens are priced as ordinary input tokens** by
//!   [`BudgetGuard`](crate::budget::BudgetGuard), since [`Usage`] has one
//!   prompt count. Cache reads are cheaper than that, so the guard counts
//!   high, never low. One-hour cache writes cost more (2x), but this client
//!   never asks for caching.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};

use crate::client::{
    ChatRequest, ChatResponse, ChatRole, CompletionStream, LlmClient, MeteredStream, ToolCall,
    Usage, UsageHandle,
};
use crate::error::{LlmError, Result};

/// Model used when a [`ChatRequest`] leaves `model` empty.
///
/// `claude-sonnet-5-5` is the latest generally available Claude Sonnet per
/// the models overview page on 2026-12-12. Change it here, or per client with
/// [`AnthropicClientBuilder::default_model`].
pub const DEFAULT_MODEL: &str = "claude-sonnet-5-5";

/// Value of the `anthropic-version` header. `2026-10-21` is the latest
/// version listed on the API versions page on 2026-12-12.
pub const DEFAULT_API_VERSION: &str = "2026-10-21";

/// Base URL of the Claude API, without the `/v1/messages` suffix.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// `max_tokens` sent when a [`ChatRequest`] has none. The API requires the
/// field. Models that think before answering spend part of it on thinking.
pub const DEFAULT_MAX_TOKENS: u32 = 16_000;

/// Whole-request timeout, the same ten minutes the official SDKs use.
/// It also bounds how long a stream may run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// Environment variable read for the API key when none is given explicitly.
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Longest provider error text kept in [`LlmError::Provider`].
const MAX_ERROR_CHARS: usize = 4096;

/// The API key. Has no `Display`, and `Debug` prints a placeholder, so it
/// cannot reach logs or error text by accident.
#[derive(Clone)]
struct ApiKey(String);

impl ApiKey {
    /// Replace any copy of the key in `text`, in case a server or proxy
    /// echoes it back in an error body.
    fn scrub(&self, text: &str) -> String {
        text.replace(&self.0, "<redacted>")
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Builder for [`AnthropicClient`]. Start with [`AnthropicClient::builder`].
#[derive(Debug, Clone)]
pub struct AnthropicClientBuilder {
    api_key: Option<ApiKey>,
    base_url: String,
    api_version: String,
    default_model: String,
    default_max_tokens: u32,
    timeout: Duration,
}

impl Default for AnthropicClientBuilder {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            api_version: DEFAULT_API_VERSION.to_string(),
            default_model: DEFAULT_MODEL.to_string(),
            default_max_tokens: DEFAULT_MAX_TOKENS,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl AnthropicClientBuilder {
    /// Use this API key instead of the [`API_KEY_ENV`] environment variable.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(ApiKey(api_key.into()));
        self
    }

    /// Send requests to another host, such as a proxy or a test server.
    /// Give the URL without the `/v1/messages` suffix.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Override the `anthropic-version` header ([`DEFAULT_API_VERSION`]).
    #[must_use]
    pub fn api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = api_version.into();
        self
    }

    /// Model used when a request's `model` is empty ([`DEFAULT_MODEL`]).
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// `max_tokens` used when a request has none ([`DEFAULT_MAX_TOKENS`]).
    #[must_use]
    pub fn default_max_tokens(mut self, max_tokens: u32) -> Self {
        self.default_max_tokens = max_tokens;
        self
    }

    /// Whole-request timeout ([`DEFAULT_TIMEOUT`]). It covers a stream from
    /// the first byte to the last.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Build the client.
    ///
    /// Fails when no API key was given and [`API_KEY_ENV`] is unset or empty,
    /// or when the key or version cannot be sent as an HTTP header.
    pub fn build(self) -> Result<AnthropicClient> {
        self.build_with_env(|name| std::env::var(name).ok())
    }

    /// [`Self::build`] with the environment lookup passed in, so tests never
    /// read the real environment.
    fn build_with_env(self, env: impl Fn(&str) -> Option<String>) -> Result<AnthropicClient> {
        let key = self
            .api_key
            .map(|k| k.0)
            .or_else(|| env(API_KEY_ENV))
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                LlmError::Other(anyhow::anyhow!(
                    "anthropic: no API key; pass one to AnthropicClientBuilder::api_key or set \
                     the {API_KEY_ENV} environment variable"
                ))
            })?;

        // Neither error below may quote the key.
        let mut key_header = reqwest::header::HeaderValue::from_str(&key).map_err(|_| {
            LlmError::Other(anyhow::anyhow!(
                "anthropic: the API key has characters that cannot be sent in an HTTP header"
            ))
        })?;
        key_header.set_sensitive(true);
        let version_header =
            reqwest::header::HeaderValue::from_str(&self.api_version).map_err(|_| {
                LlmError::Other(anyhow::anyhow!(
                    "anthropic: the API version cannot be sent in an HTTP header"
                ))
            })?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-api-key", key_header);
        headers.insert("anthropic-version", version_header);
        let http = reqwest::Client::builder()
            .timeout(self.timeout)
            .default_headers(headers)
            .build()?;

        Ok(AnthropicClient {
            http,
            endpoint: format!("{}/v1/messages", self.base_url.trim_end_matches('/')),
            api_key: ApiKey(key),
            api_version: self.api_version,
            default_model: self.default_model,
            default_max_tokens: self.default_max_tokens,
        })
    }
}

/// Client for the Anthropic Messages API.
///
/// See the [module docs](self) for how requests and responses are mapped and
/// what is not supported.
///
/// ```no_run
/// # async fn demo() -> oxide_llm_orchestrator::Result<()> {
/// use oxide_llm_orchestrator::anthropic::DEFAULT_MODEL;
/// use oxide_llm_orchestrator::{AnthropicClient, ChatRequest, LlmClient};
///
/// // Reads the key from ANTHROPIC_API_KEY.
/// let client = AnthropicClient::builder().build()?;
/// let request = ChatRequest::simple(DEFAULT_MODEL, "Name one prime number.")
///     .with_system("Answer in one short sentence.");
/// let reply = client.complete(request).await?;
/// println!("{}", reply.content);
/// # Ok(())
/// # }
/// ```
pub struct AnthropicClient {
    http: reqwest::Client,
    endpoint: String,
    api_key: ApiKey,
    api_version: String,
    default_model: String,
    default_max_tokens: u32,
}

impl fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicClient")
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key)
            .field("api_version", &self.api_version)
            .field("default_model", &self.default_model)
            .field("default_max_tokens", &self.default_max_tokens)
            .finish()
    }
}

impl AnthropicClient {
    /// Start building a client.
    pub fn builder() -> AnthropicClientBuilder {
        AnthropicClientBuilder::default()
    }

    /// Model used when a request's `model` is empty.
    pub fn default_model(&self) -> &str {
        &self.default_model
    }

    /// The JSON body for `request`.
    fn wire_body(&self, request: &ChatRequest, stream: bool) -> Result<Value> {
        let mut system: Vec<&str> = Vec::new();
        // Each turn is a role and its content blocks; neighbouring messages
        // of one role are merged into one turn.
        let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
        for message in &request.messages {
            let (role, blocks) = match message.role {
                ChatRole::System => {
                    if !message.content.is_empty() {
                        system.push(&message.content);
                    }
                    continue;
                }
                ChatRole::Assistant => {
                    let mut blocks = text_block(&message.content);
                    for call in &message.tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": tool_input(&call.arguments)?,
                        }));
                    }
                    ("assistant", blocks)
                }
                ChatRole::Tool => match &message.tool_call_id {
                    Some(id) => {
                        let mut block = json!({"type": "tool_result", "tool_use_id": id});
                        if !message.content.is_empty() {
                            block["content"] = Value::String(message.content.clone());
                        }
                        ("user", vec![block])
                    }
                    // No call id: nothing to link a tool_result block to.
                    None => ("user", text_block(&message.content)),
                },
                ChatRole::User => ("user", text_block(&message.content)),
            };
            // The API rejects empty text, so a message with nothing to say
            // adds nothing.
            if blocks.is_empty() {
                continue;
            }
            match turns.last_mut() {
                Some((last_role, last)) if *last_role == role => last.extend(blocks),
                _ => turns.push((role, blocks)),
            }
        }
        if turns.is_empty() {
            return Err(LlmError::Other(anyhow::anyhow!(
                "anthropic: the request has no user or assistant message to send"
            )));
        }

        let model = if request.model.trim().is_empty() {
            self.default_model.as_str()
        } else {
            request.model.as_str()
        };
        let messages: Vec<Value> = turns
            .into_iter()
            .map(|(role, blocks)| json!({"role": role, "content": turn_content(blocks)}))
            .collect();
        let mut body = json!({
            "model": model,
            "max_tokens": request.max_tokens.unwrap_or(self.default_max_tokens),
            "messages": messages,
        });
        if !system.is_empty() {
            body["system"] = Value::String(system.join("\n\n"));
        }
        if stream {
            body["stream"] = Value::Bool(true);
        } else if !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect();
        }
        Ok(body)
    }

    /// POST `body` and turn a non-2xx reply into [`LlmError::Provider`].
    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let response = self.http.post(&self.endpoint).json(body).send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let raw = response.text().await.unwrap_or_default();
        Err(provider_error(status.as_u16(), &raw, &self.api_key))
    }

    async fn open_stream(
        &self,
        request: ChatRequest,
        usage: Option<UsageHandle>,
    ) -> Result<CompletionStream> {
        let body = self.wire_body(&request, true)?;
        let response = self.send(&body).await?;
        let state = StreamState {
            bytes: Box::pin(
                response
                    .bytes_stream()
                    .map(|chunk| chunk.map(|bytes| bytes.to_vec())),
            ),
            decoder: SseDecoder::default(),
            events: EventReader {
                counts: TokenCounts::default(),
                usage,
                api_key: self.api_key.clone(),
            },
            finished: false,
        };
        Ok(Box::pin(futures::stream::unfold(state, next_chunk)))
    }
}

#[async_trait]
impl LlmClient for AnthropicClient {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let body = self.wire_body(&request, false)?;
        let response = self.send(&body).await?;
        let message: Value = response.json().await.map_err(|e| {
            LlmError::InvalidResponse(format!("failed to decode messages response: {e}"))
        })?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let blocks = message.get("content").and_then(Value::as_array);
        // Other block types (thinking, server tool results, ...) are skipped.
        for block in blocks.into_iter().flatten() {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    content.push_str(block.get("text").and_then(Value::as_str).unwrap_or(""));
                }
                Some("tool_use") => tool_calls.push(ToolCall {
                    id: str_field(block, "id"),
                    name: str_field(block, "name"),
                    arguments: block.get("input").unwrap_or(&Value::Null).to_string(),
                }),
                _ => {}
            }
        }

        let stop_reason = message.get("stop_reason").and_then(Value::as_str);
        if content.is_empty() && tool_calls.is_empty() {
            return Err(match stop_reason {
                Some(reason @ ("refusal" | "max_tokens" | "model_context_window_exceeded")) => {
                    LlmError::InvalidResponse(format!(
                        "the model returned no text or tool call (stop_reason: {reason})"
                    ))
                }
                _ => LlmError::EmptyCompletion,
            });
        }
        warn_on_cut_short(stop_reason);

        let usage = message.get("usage").filter(|u| u.is_object()).map(|u| {
            let mut counts = TokenCounts::default();
            counts.merge(u);
            counts.usage()
        });
        Ok(ChatResponse {
            content,
            tool_calls,
            model: message.get("model").and_then(Value::as_str).map_or_else(
                || body["model"].as_str().unwrap_or("").to_string(),
                Into::into,
            ),
            usage,
        })
    }

    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        self.open_stream(request, None).await
    }

    /// Fills the handle from the `message_start` and `message_delta` events.
    async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
        let usage = UsageHandle::default();
        let stream = self.open_stream(request, Some(usage.clone())).await?;
        Ok(MeteredStream { stream, usage })
    }
}

fn str_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn warn_on_cut_short(stop_reason: Option<&str>) {
    if let Some(reason @ ("max_tokens" | "model_context_window_exceeded" | "refusal")) = stop_reason
    {
        tracing::warn!(
            target: "oxide_llm_orchestrator::anthropic",
            stop_reason = reason,
            "the reply was cut short"
        );
    }
}

/// Build [`LlmError::Provider`] from the API's error body
/// (`{"type":"error","error":{"type":..,"message":..},"request_id":..}`).
/// A body in any other shape is kept as it came.
fn provider_error(status: u16, raw: &str, api_key: &ApiKey) -> LlmError {
    let parsed: Option<Value> = serde_json::from_str(raw).ok();
    let described = parsed.as_ref().and_then(|body| {
        let error = body.get("error")?;
        let kind = error.get("type")?.as_str()?;
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        Some(match body.get("request_id").and_then(Value::as_str) {
            Some(id) => format!("{kind}: {message} (request_id: {id})"),
            None => format!("{kind}: {message}"),
        })
    });
    let text = described.unwrap_or_else(|| raw.to_string());
    LlmError::Provider {
        status,
        body: api_key.scrub(&text).chars().take(MAX_ERROR_CHARS).collect(),
    }
}

/// HTTP status that an `error` event inside a stream stands for. The stream
/// itself began with a 200; the errors page gives these pairs.
fn status_for_error_type(kind: &str) -> u16 {
    match kind {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "billing_error" => 402,
        "permission_error" => 403,
        "not_found_error" => 404,
        "request_too_large" => 413,
        "rate_limit_error" => 429,
        "timeout_error" => 504,
        "overloaded_error" => 529,
        _ => 500,
    }
}

/// Token counts of one message. In a stream the API reports them cumulatively
/// and may leave fields out or null, so each report overwrites only the
/// fields it carries.
#[derive(Debug, Clone, Copy, Default)]
struct TokenCounts {
    input: u64,
    cache_creation: u64,
    cache_read: u64,
    output: u64,
}

impl TokenCounts {
    fn merge(&mut self, usage: &Value) {
        let read = |key: &str, slot: &mut u64| {
            if let Some(n) = usage.get(key).and_then(Value::as_u64) {
                *slot = n;
            }
        };
        read("input_tokens", &mut self.input);
        read("cache_creation_input_tokens", &mut self.cache_creation);
        read("cache_read_input_tokens", &mut self.cache_read);
        read("output_tokens", &mut self.output);
    }

    /// Total input is the sum of the three input counts (API reference).
    fn usage(&self) -> Usage {
        let clamp = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let prompt_tokens = clamp(
            self.input
                .saturating_add(self.cache_creation)
                .saturating_add(self.cache_read),
        );
        let completion_tokens = clamp(self.output);
        Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
        }
    }
}

/// Splits a server-sent-event byte stream into the `data` payload of each
/// event. Works on bytes so a character split across two network chunks
/// survives.
#[derive(Debug, Default)]
pub(crate) struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// The `data` of the next complete event, if one is buffered. Events
    /// without data (comments, bare `event:` lines) are skipped.
    pub(crate) fn next_data(&mut self) -> Option<String> {
        loop {
            let (end, separator) = [&b"\n\n"[..], &b"\r\n\r\n"[..]]
                .iter()
                .filter_map(|sep| {
                    self.buffer
                        .windows(sep.len())
                        .position(|window| window == *sep)
                        .map(|at| (at, sep.len()))
                })
                .min()?;
            let event: Vec<u8> = self.buffer.drain(..end + separator).collect();
            let event = String::from_utf8_lossy(&event[..end]);
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
                .collect();
            if !data.is_empty() {
                return Some(data.join("\n"));
            }
        }
    }
}

/// What one stream event means for the caller.
#[derive(Debug)]
enum Step {
    /// A piece of the reply text.
    Text(String),
    /// The stream failed.
    Fail(LlmError),
    /// `message_stop`: the reply is complete.
    Done,
    /// Nothing to hand on (`ping`, block boundaries, unknown event types).
    Skip,
}

/// Interprets stream events and keeps the usage handle up to date.
struct EventReader {
    counts: TokenCounts,
    usage: Option<UsageHandle>,
    api_key: ApiKey,
}

impl EventReader {
    fn on_event(&mut self, event: &Value) -> Step {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = event.get("message").and_then(|m| m.get("usage")) {
                    self.record(usage);
                }
                Step::Skip
            }
            Some("content_block_delta") => {
                let delta = event.get("delta");
                let kind = delta.and_then(|d| d.get("type")).and_then(Value::as_str);
                let text = delta.and_then(|d| d.get("text")).and_then(Value::as_str);
                match (kind, text) {
                    (Some("text_delta"), Some(text)) if !text.is_empty() => {
                        Step::Text(text.to_string())
                    }
                    // thinking, signature and tool-input deltas
                    _ => Step::Skip,
                }
            }
            Some("message_delta") => {
                if let Some(usage) = event.get("usage") {
                    self.record(usage);
                }
                warn_on_cut_short(
                    event
                        .get("delta")
                        .and_then(|d| d.get("stop_reason"))
                        .and_then(Value::as_str),
                );
                Step::Skip
            }
            Some("message_stop") => Step::Done,
            Some("error") => {
                let kind = event
                    .get("error")
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                Step::Fail(provider_error(
                    status_for_error_type(kind),
                    &event.to_string(),
                    &self.api_key,
                ))
            }
            // The API may add event types; unknown ones are not an error.
            _ => Step::Skip,
        }
    }

    fn record(&mut self, usage: &Value) {
        self.counts.merge(usage);
        if let Some(handle) = &self.usage {
            handle.set(self.counts.usage());
        }
    }
}

type ByteStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = reqwest::Result<Vec<u8>>> + Send + 'static>>;

struct StreamState {
    bytes: ByteStream,
    decoder: SseDecoder,
    events: EventReader,
    finished: bool,
}

async fn next_chunk(mut state: StreamState) -> Option<(Result<String>, StreamState)> {
    if state.finished {
        return None;
    }
    loop {
        if let Some(data) = state.decoder.next_data() {
            // A payload that is not JSON is skipped, as OpenAiClient does.
            let Ok(event) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            match state.events.on_event(&event) {
                Step::Text(text) => return Some((Ok(text), state)),
                Step::Fail(error) => return Some((Err(error), finish(state))),
                Step::Done => return None,
                Step::Skip => continue,
            }
        }
        match state.bytes.next().await {
            Some(Ok(bytes)) => state.decoder.push(&bytes),
            Some(Err(error)) => return Some((Err(LlmError::Http(error)), finish(state))),
            // Closed without `message_stop`: the reply is incomplete.
            None => {
                let error = LlmError::InvalidResponse(
                    "the stream ended before the message_stop event".into(),
                );
                return Some((Err(error), finish(state)));
            }
        }
    }
}

fn finish(mut state: StreamState) -> StreamState {
    state.finished = true;
    state
}

/// A one-element text block list, or nothing for empty text (the API
/// rejects empty text blocks).
fn text_block(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({"type": "text", "text": text})]
    }
}

/// The `input` object of a `tool_use` block, from [`ToolCall::arguments`]
/// (a JSON string). Empty arguments mean `{}`.
fn tool_input(arguments: &str) -> Result<Value> {
    if arguments.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(LlmError::Other(anyhow::anyhow!(
            "anthropic: tool call arguments are not a JSON object"
        ))),
    }
}

/// The `content` of one turn. A turn of text only is sent as one string
/// (texts joined by a blank line), as before tool blocks existed. A turn with
/// tool blocks is sent as a block list with the `tool_result` blocks first,
/// since the API wants them ahead of any text in a user turn.
fn turn_content(blocks: Vec<Value>) -> Value {
    if blocks.iter().all(|b| b["type"] == "text") {
        let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
        return Value::String(texts.join("\n\n"));
    }
    let (mut results, rest): (Vec<Value>, Vec<Value>) =
        blocks.into_iter().partition(|b| b["type"] == "tool_result");
    results.extend(rest);
    Value::Array(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{BudgetCaps, BudgetGuard, Pricing};
    use crate::client::{ChatMessage, ToolSpec};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::task::JoinHandle;

    /// A made-up key. Tests never read the real environment.
    const TEST_KEY: &str = "sk-ant-test-0000-not-a-real-key";

    /// What the mock server saw: the raw request head and the JSON body.
    struct Seen {
        head: String,
        body: Value,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_string())
            })
        }
    }

    /// Local HTTP server that answers one request with the given reply and
    /// reports what it received. Returns its base URL.
    async fn serve_once(
        status: &'static str,
        content_type: &'static str,
        reply: String,
    ) -> (String, JoinHandle<Seen>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                if let Some(at) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending the request head");
                received.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&received[..head_end]).to_string();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while received.len() < head_end + length {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending the request body");
                received.extend_from_slice(&chunk[..n]);
            }
            let body = serde_json::from_slice(&received[head_end..head_end + length]).unwrap();
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
            Seen { head, body }
        });
        (base_url, server)
    }

    fn client_for(base_url: &str) -> AnthropicClient {
        AnthropicClient::builder()
            .api_key(TEST_KEY)
            .base_url(base_url)
            .build()
            .unwrap()
    }

    /// A client whose server is never contacted.
    fn offline_client() -> AnthropicClient {
        client_for("http://127.0.0.1:9")
    }

    fn message_json(content: Value, stop_reason: &str) -> String {
        json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": content,
            "stop_reason": stop_reason,
            "stop_sequence": null,
            "usage": {"input_tokens": 20, "output_tokens": 7}
        })
        .to_string()
    }

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    /// The event sequence of the streaming page's basic example.
    fn hello_stream() -> Vec<Value> {
        vec![
            json!({"type": "message_start", "message": {"id": "msg_1", "type": "message",
                "role": "assistant", "content": [], "model": "claude-sonnet-5-5",
                "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 25, "cache_read_input_tokens": 100, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "ping"}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "Hello"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "!"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": 15}}),
            json!({"type": "message_stop"}),
        ]
    }

    #[tokio::test]
    async fn request_has_headers_lifted_system_and_max_tokens() {
        let (base_url, server) = serve_once(
            "200 OK",
            "application/json",
            message_json(json!([{"type": "text", "text": "ok"}]), "end_turn"),
        )
        .await;
        let mut request = ChatRequest::simple("claude-opus-5-5", "first question")
            .with_system("Be brief.")
            .json();
        request
            .messages
            .push(ChatMessage::system("Answer in English."));
        request.messages.push(ChatMessage::assistant("an answer"));
        request.messages.push(ChatMessage::user("a follow-up"));

        client_for(&base_url).complete(request).await.unwrap();
        let seen = server.await.unwrap();

        assert!(seen.head.starts_with("POST /v1/messages HTTP/1.1"));
        assert_eq!(seen.header("x-api-key").as_deref(), Some(TEST_KEY));
        assert_eq!(
            seen.header("anthropic-version").as_deref(),
            Some(DEFAULT_API_VERSION)
        );
        assert_eq!(
            seen.header("content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            seen.body,
            json!({
                "model": "claude-opus-5-5",
                "max_tokens": DEFAULT_MAX_TOKENS,
                "system": "Be brief.\n\nAnswer in English.",
                "messages": [
                    {"role": "user", "content": "first question"},
                    {"role": "assistant", "content": "an answer"},
                    {"role": "user", "content": "a follow-up"},
                ],
            }),
            "no temperature, response_format, stream or system-role message"
        );
    }

    #[test]
    fn body_uses_request_max_tokens_default_model_and_merges_turns() {
        let client = AnthropicClient::builder()
            .api_key(TEST_KEY)
            .default_model("claude-haiku-5-5")
            .default_max_tokens(512)
            .build()
            .unwrap();
        assert_eq!(client.default_model(), "claude-haiku-5-5");

        let mut request = ChatRequest::simple("", "one");
        request.messages.push(ChatMessage::user("two"));
        request.messages.push(ChatMessage::assistant(""));
        let body = client.wire_body(&request, true).unwrap();
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": "one\n\ntwo"}])
        );
        assert!(body.get("system").is_none());

        request.max_tokens = Some(64);
        assert_eq!(client.wire_body(&request, false).unwrap()["max_tokens"], 64);

        // Only system text: nothing to send.
        let mut only_system = ChatRequest::simple("m", "");
        only_system.messages.push(ChatMessage::system("rules"));
        assert!(client.wire_body(&only_system, false).is_err());
    }

    #[tokio::test]
    async fn response_maps_text_usage_and_skips_other_blocks() {
        let reply = json!({
            "id": "msg_test", "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "text", "text": "Hello"},
                {"type": "text", "text": ", world"},
            ],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 200,
                "cache_read_input_tokens": 3000,
                "output_tokens": 42
            }
        });
        let (base_url, server) = serve_once("200 OK", "application/json", reply.to_string()).await;
        let response = client_for(&base_url)
            .complete(ChatRequest::simple(DEFAULT_MODEL, "hi"))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(response.content, "Hello, world");
        assert!(response.tool_calls.is_empty());
        assert_eq!(response.model, "claude-sonnet-5-5");
        let usage = response.usage.unwrap();
        assert_eq!(
            usage.prompt_tokens, 3210,
            "input + cache write + cache read"
        );
        assert_eq!(usage.completion_tokens, 42);
        assert_eq!(usage.total_tokens, 3252);
    }

    #[tokio::test]
    async fn tool_definitions_go_out_and_tool_calls_come_back() {
        let reply = message_json(
            json!([
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "toolu_01", "name": "get_weather",
                 "input": {"location": "Paris", "unit": "c"}},
            ]),
            "tool_use",
        );
        let (base_url, server) = serve_once("200 OK", "application/json", reply).await;
        let schema = json!({
            "type": "object",
            "properties": {"location": {"type": "string"}},
            "required": ["location"]
        });
        let request = ChatRequest::simple(DEFAULT_MODEL, "Weather in Paris?").with_tool(ToolSpec {
            name: "get_weather".into(),
            description: "Get current weather for a location".into(),
            parameters: schema.clone(),
        });
        let client = client_for(&base_url);
        let response = client.complete(request.clone()).await.unwrap();
        let seen = server.await.unwrap();

        assert_eq!(
            seen.body["tools"],
            json!([{
                "name": "get_weather",
                "description": "Get current weather for a location",
                "input_schema": schema,
            }])
        );
        assert_eq!(response.content, "Checking.");
        assert_eq!(response.tool_calls.len(), 1);
        let call = &response.tool_calls[0];
        assert_eq!(
            (call.id.as_str(), call.name.as_str()),
            ("toolu_01", "get_weather")
        );
        let arguments: Value = serde_json::from_str(&call.arguments).unwrap();
        assert_eq!(arguments, json!({"location": "Paris", "unit": "c"}));

        // A Tool message without a call id (older callers) still travels as
        // user text after the assistant turn; see
        // `tool_result_round_trip_uses_tool_use_and_tool_result_blocks` for
        // the linked form.
        let mut next = request;
        next.messages.push(ChatMessage::assistant("Checking."));
        let mut unlinked = ChatMessage::tool_result("unused", "18 C and sunny");
        unlinked.tool_call_id = None;
        next.messages.push(unlinked);
        let body = client.wire_body(&next, false).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": "Weather in Paris?"},
                {"role": "assistant", "content": "Checking."},
                {"role": "user", "content": "18 C and sunny"},
            ])
        );
        // Streams carry text only, so they send no tool definitions.
        assert!(client
            .wire_body(&next, true)
            .unwrap()
            .get("tools")
            .is_none());
    }

    #[tokio::test]
    async fn tool_result_round_trip_uses_tool_use_and_tool_result_blocks() {
        // Turn 1 asked for a tool; turn 2 sends the assistant's call and the
        // result back and gets the final answer.
        let call = ToolCall {
            id: "toolu_01".into(),
            name: "get_weather".into(),
            arguments: r#"{"location":"Paris"}"#.into(),
        };
        let mut request = ChatRequest::simple(DEFAULT_MODEL, "Weather in Paris?");
        request
            .messages
            .push(ChatMessage::assistant_with_tool_calls(
                "Checking.",
                vec![call],
            ));
        request
            .messages
            .push(ChatMessage::tool_result("toolu_01", "18 C and sunny"));
        request
            .messages
            .push(ChatMessage::user("Short answer please."));

        let reply = message_json(
            json!([{"type": "text", "text": "18 C, sunny."}]),
            "end_turn",
        );
        let (base_url, server) = serve_once("200 OK", "application/json", reply).await;
        let response = client_for(&base_url).complete(request).await.unwrap();
        let seen = server.await.unwrap();

        assert_eq!(response.content, "18 C, sunny.");
        assert_eq!(
            seen.body["messages"],
            json!([
                {"role": "user", "content": "Weather in Paris?"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "toolu_01", "name": "get_weather",
                     "input": {"location": "Paris"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01",
                     "content": "18 C and sunny"},
                    {"type": "text", "text": "Short answer please."},
                ]},
            ])
        );
    }

    #[test]
    fn tool_blocks_edge_cases() {
        let client = offline_client();
        let mut request = ChatRequest::simple(DEFAULT_MODEL, "go");
        // A call with no text and no arguments; results that arrive before
        // user text in the same turn still go first.
        request
            .messages
            .push(ChatMessage::assistant_with_tool_calls(
                "",
                vec![
                    ToolCall {
                        id: "a".into(),
                        name: "ping".into(),
                        arguments: String::new(),
                    },
                    ToolCall {
                        id: "b".into(),
                        name: "ping".into(),
                        arguments: "{}".into(),
                    },
                ],
            ));
        request.messages.push(ChatMessage::user("note"));
        request.messages.push(ChatMessage::tool_result("a", ""));
        request.messages.push(ChatMessage::tool_result("b", "pong"));
        let body = client.wire_body(&request, false).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type": "tool_use", "id": "a", "name": "ping", "input": {}},
                {"type": "tool_use", "id": "b", "name": "ping", "input": {}},
            ])
        );
        assert_eq!(
            body["messages"][2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "a"},
                {"type": "tool_result", "tool_use_id": "b", "content": "pong"},
                {"type": "text", "text": "note"},
            ])
        );
        // Arguments that are not a JSON object are refused, not guessed.
        let mut bad = ChatRequest::simple(DEFAULT_MODEL, "go");
        bad.messages.push(ChatMessage::assistant_with_tool_calls(
            "",
            vec![ToolCall {
                id: "c".into(),
                name: "ping".into(),
                arguments: "[1]".into(),
            }],
        ));
        assert!(client.wire_body(&bad, false).is_err());
    }

    #[tokio::test]
    async fn empty_reply_names_the_stop_reason() {
        for (stop_reason, named) in [("refusal", true), ("max_tokens", true), ("end_turn", false)] {
            let reply = message_json(json!([{"type": "thinking", "thinking": ""}]), stop_reason);
            let (base_url, server) = serve_once("200 OK", "application/json", reply).await;
            let error = client_for(&base_url)
                .complete(ChatRequest::simple(DEFAULT_MODEL, "hi"))
                .await
                .unwrap_err();
            server.await.unwrap();
            match error {
                LlmError::InvalidResponse(text) if named => assert!(text.contains(stop_reason)),
                LlmError::EmptyCompletion if !named => {}
                other => panic!("{stop_reason}: unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn stream_yields_text_and_reports_usage() {
        let (base_url, server) =
            serve_once("200 OK", "text/event-stream", sse(&hello_stream())).await;
        let MeteredStream { stream, usage } = client_for(&base_url)
            .complete_stream_metered(ChatRequest::simple(DEFAULT_MODEL, "Hello").with_system("s"))
            .await
            .unwrap();
        let chunks: Vec<String> = stream.map(|chunk| chunk.unwrap()).collect().await;
        let seen = server.await.unwrap();

        assert_eq!(chunks, ["Hello", "!"]);
        assert_eq!(seen.body["stream"], true);
        assert_eq!(seen.body["system"], "s");
        assert!(seen.body.get("temperature").is_none());
        let usage = usage.get().unwrap();
        assert_eq!(
            usage.prompt_tokens, 125,
            "input + cache read from message_start"
        );
        assert_eq!(
            usage.completion_tokens, 15,
            "cumulative count from message_delta"
        );
        assert_eq!(usage.total_tokens, 140);
    }

    #[tokio::test]
    async fn plain_stream_works_without_a_usage_handle() {
        let (base_url, server) =
            serve_once("200 OK", "text/event-stream", sse(&hello_stream())).await;
        let stream = client_for(&base_url)
            .complete_stream(ChatRequest::simple(DEFAULT_MODEL, "Hello"))
            .await
            .unwrap();
        let text: String = stream.map(|chunk| chunk.unwrap()).collect().await;
        server.await.unwrap();
        assert_eq!(text, "Hello!");
    }

    #[tokio::test]
    async fn stream_error_event_and_early_close_are_errors() {
        // An `error` event after some text.
        let mut events = hello_stream();
        events.truncate(4);
        events.push(json!({"type": "error",
            "error": {"type": "overloaded_error", "message": "Overloaded"}}));
        let (base_url, server) = serve_once("200 OK", "text/event-stream", sse(&events)).await;
        let stream = client_for(&base_url)
            .complete_stream(ChatRequest::simple(DEFAULT_MODEL, "Hello"))
            .await
            .unwrap();
        let items: Vec<Result<String>> = stream.collect().await;
        server.await.unwrap();
        assert_eq!(items.len(), 2, "one chunk, the error, then the end");
        assert_eq!(items[0].as_ref().unwrap(), "Hello");
        match &items[1] {
            Err(LlmError::Provider { status: 529, body }) => {
                assert_eq!(body, "overloaded_error: Overloaded");
            }
            other => panic!("unexpected {other:?}"),
        }

        // The connection closes before `message_stop`.
        let mut events = hello_stream();
        events.truncate(5);
        let (base_url, server) = serve_once("200 OK", "text/event-stream", sse(&events)).await;
        let stream = client_for(&base_url)
            .complete_stream(ChatRequest::simple(DEFAULT_MODEL, "Hello"))
            .await
            .unwrap();
        let items: Vec<Result<String>> = stream.collect().await;
        server.await.unwrap();
        assert_eq!(items.len(), 3);
        assert!(
            matches!(&items[2], Err(LlmError::InvalidResponse(text)) if text.contains("message_stop"))
        );
    }

    #[test]
    fn sse_decoder_handles_split_chunks_crlf_and_comments() {
        let mut decoder = SseDecoder::default();
        let event = "event: content_block_delta\ndata: {\"text\":\"h\u{e9}llo\"}\n\n";
        // Split inside the two-byte `é`.
        let split = event.find('\u{e9}').unwrap() + 1;
        decoder.push(&event.as_bytes()[..split]);
        assert!(decoder.next_data().is_none());
        decoder.push(&event.as_bytes()[split..]);
        assert_eq!(decoder.next_data().unwrap(), "{\"text\":\"h\u{e9}llo\"}");
        assert!(decoder.next_data().is_none());

        decoder.push(
            b": keep-alive comment\n\nevent: ping\r\ndata:{\"type\":\"ping\"}\r\n\r\ndata: tail",
        );
        assert_eq!(decoder.next_data().unwrap(), "{\"type\":\"ping\"}");
        assert!(
            decoder.next_data().is_none(),
            "incomplete event stays buffered"
        );
    }

    #[test]
    fn event_reader_handles_each_event_type() {
        let handle = UsageHandle::default();
        let mut reader = EventReader {
            counts: TokenCounts::default(),
            usage: Some(handle.clone()),
            api_key: ApiKey(TEST_KEY.into()),
        };
        let step = |reader: &mut EventReader, event: Value| reader.on_event(&event);

        assert!(matches!(
            step(
                &mut reader,
                json!({"type": "message_start",
                "message": {"usage": {"input_tokens": 9, "output_tokens": 1}}})
            ),
            Step::Skip
        ));
        assert_eq!(handle.get().unwrap().prompt_tokens, 9);
        for skipped in [
            json!({"type": "ping"}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "hm"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "abc"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "some_future_event", "text": "ignored"}),
        ] {
            assert!(matches!(step(&mut reader, skipped), Step::Skip));
        }
        assert!(matches!(
            step(&mut reader, json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "hi"}})),
            Step::Text(text) if text == "hi"
        ));
        // Cumulative counts; null fields keep the earlier value.
        step(
            &mut reader,
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"input_tokens": null, "output_tokens": 30}}),
        );
        let usage = handle.get().unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (9, 30));
        assert!(matches!(
            step(&mut reader, json!({"type": "message_stop"})),
            Step::Done
        ));
        assert!(matches!(
            step(
                &mut reader,
                json!({"type": "error",
                "error": {"type": "rate_limit_error", "message": "slow down"}})
            ),
            Step::Fail(LlmError::Provider { status: 429, .. })
        ));
    }

    #[tokio::test]
    async fn http_errors_keep_status_type_and_message() {
        let cases = [
            (
                "429 Too Many Requests",
                json!({"type": "error",
                    "error": {"type": "rate_limit_error", "message": "Too many requests"},
                    "request_id": "req_1"})
                .to_string(),
                429,
                "rate_limit_error: Too many requests (request_id: req_1)",
            ),
            (
                "529 Overloaded",
                json!({"type": "error",
                    "error": {"type": "overloaded_error", "message": "Overloaded"}})
                .to_string(),
                529,
                "overloaded_error: Overloaded",
            ),
            (
                "502 Bad Gateway",
                "<html>bad gateway</html>".to_string(),
                502,
                "<html>bad gateway</html>",
            ),
        ];
        for (status_line, reply, status, text) in cases {
            let (base_url, server) = serve_once(status_line, "application/json", reply).await;
            let client = client_for(&base_url);
            let error = client
                .complete(ChatRequest::simple(DEFAULT_MODEL, "hi"))
                .await
                .unwrap_err();
            server.await.unwrap();
            match error {
                LlmError::Provider { status: got, body } => {
                    assert_eq!((got, body.as_str()), (status, text));
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        // The streaming call maps a failed start the same way.
        let (base_url, server) = serve_once(
            "529 Overloaded",
            "application/json",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
                .to_string(),
        )
        .await;
        let error = client_for(&base_url)
            .complete_stream(ChatRequest::simple(DEFAULT_MODEL, "hi"))
            .await
            .err()
            .unwrap();
        server.await.unwrap();
        assert!(matches!(error, LlmError::Provider { status: 529, .. }));
    }

    #[test]
    fn missing_or_empty_key_is_an_error_that_names_the_variable() {
        for builder in [
            AnthropicClient::builder(),
            AnthropicClient::builder().api_key("  "),
        ] {
            let error = builder.build_with_env(|_| None).err().unwrap();
            assert!(error.to_string().contains(API_KEY_ENV), "{error}");
        }
        let error = AnthropicClient::builder()
            .build_with_env(|_| Some(String::new()))
            .err()
            .unwrap();
        assert!(error.to_string().contains(API_KEY_ENV));
    }

    #[test]
    fn key_comes_from_the_environment_unless_given() {
        let lookup = |name: &str| (name == API_KEY_ENV).then(|| "from-env\n".to_string());
        let from_env = AnthropicClient::builder().build_with_env(lookup).unwrap();
        assert_eq!(from_env.api_key.0, "from-env");
        let explicit = AnthropicClient::builder()
            .api_key(TEST_KEY)
            .build_with_env(lookup)
            .unwrap();
        assert_eq!(explicit.api_key.0, TEST_KEY);
    }

    #[tokio::test]
    async fn key_never_shows_in_debug_or_errors() {
        let builder = AnthropicClient::builder().api_key(TEST_KEY);
        assert!(!format!("{builder:?}").contains(TEST_KEY));
        let client = builder.build().unwrap();
        let debug = format!("{client:?}");
        assert!(!debug.contains(TEST_KEY), "{debug}");
        assert!(debug.contains("<redacted>"));

        // A key that cannot be a header value is not quoted in the error.
        let bad_key = "sk-ant-bad\u{7f}key";
        let error = AnthropicClient::builder()
            .api_key(bad_key)
            .build()
            .err()
            .unwrap();
        assert!(!format!("{error} {error:?}").contains("sk-ant-bad"));

        // A server that echoes the key in its error body.
        let (base_url, server) = serve_once(
            "401 Unauthorized",
            "application/json",
            json!({"type": "error", "error": {"type": "authentication_error",
                "message": format!("invalid x-api-key: {TEST_KEY}")}})
            .to_string(),
        )
        .await;
        let error = client_for(&base_url)
            .complete(ChatRequest::simple(DEFAULT_MODEL, "hi"))
            .await
            .unwrap_err();
        server.await.unwrap();
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(TEST_KEY), "{shown}");
        assert!(shown.contains("authentication_error"));

        // A connection failure does not quote it either.
        let error = offline_client()
            .complete(ChatRequest::simple(DEFAULT_MODEL, "hi"))
            .await
            .unwrap_err();
        assert!(!format!("{error} {error:?}").contains(TEST_KEY));
    }

    #[tokio::test]
    async fn budget_guard_prices_the_default_model() {
        let (base_url, server) =
            serve_once("200 OK", "text/event-stream", sse(&hello_stream())).await;
        let guard = BudgetGuard::new(
            Arc::new(client_for(&base_url)),
            BudgetCaps {
                max_dollars: Some(1.0),
                ..Default::default()
            },
            Pricing::new().with_claude_models(),
        );
        // Accepted under a dollar cap because the model has a price.
        let stream = guard
            .complete_stream(ChatRequest::simple(DEFAULT_MODEL, "Hello"))
            .await
            .unwrap();
        let _: Vec<_> = stream.collect().await;
        server.await.unwrap();
        let state = guard.state().await;
        assert_eq!(state.tokens_spent, 140);
        // 125 prompt tokens at $2 and 15 completion tokens at $10 per million.
        assert!((state.dollars_spent - (125.0 * 2.0 + 15.0 * 10.0) / 1e6).abs() < 1e-12);

        // A model without a price is still refused.
        assert!(guard
            .complete(ChatRequest::simple("claude-unpriced", "x"))
            .await
            .is_err());
    }
}
