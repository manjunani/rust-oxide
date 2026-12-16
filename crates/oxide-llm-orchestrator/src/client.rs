//! Chat-completion client trait + concrete implementations.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::anthropic::SseDecoder;
use crate::error::{LlmError, Result};

/// The role of a [`ChatMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    /// System / instruction message.
    System,
    /// End-user message.
    User,
    /// Prior assistant turn.
    Assistant,
    /// Tool / function-call message.
    Tool,
}

/// A single chat message.
///
/// Tool use takes two extra fields, both optional so older JSON (with only
/// `role` and `content`) still deserializes:
///
/// * an [`Assistant`](ChatRole::Assistant) message that asked for tools
///   carries them in [`tool_calls`](Self::tool_calls), copied from
///   [`ChatResponse::tool_calls`] (build it with
///   [`ChatMessage::assistant_with_tool_calls`]);
/// * the result goes back as a [`Tool`](ChatRole::Tool) message whose
///   [`tool_call_id`](Self::tool_call_id) is the [`ToolCall::id`] it answers
///   (build it with [`ChatMessage::tool_result`]).
///
/// [`OpenAiClient`] sends these as `tool_calls` on the assistant message and
/// a `role: "tool"` message with `tool_call_id`;
/// [`AnthropicClient`](crate::anthropic::AnthropicClient) sends them as
/// `tool_use` and `tool_result` content blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Role of the speaker.
    pub role: ChatRole,
    /// Message body. May be empty for an assistant message that only calls
    /// tools.
    pub content: String,
    /// Tool calls an assistant message made. Empty for every other message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// For a [`ChatRole::Tool`] message: the [`ToolCall::id`] this result
    /// answers. A tool message without it is sent as plain user text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    fn plain(role: ChatRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
    /// Convenience: build a `system` message.
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::System, content)
    }
    /// Convenience: build a `user` message.
    pub fn user(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::User, content)
    }
    /// Convenience: build an `assistant` message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::plain(ChatRole::Assistant, content)
    }
    /// Build the `assistant` turn that asked for `tool_calls` (usually
    /// [`ChatResponse::content`] and [`ChatResponse::tool_calls`]), to put
    /// back in the conversation before the tool results.
    pub fn assistant_with_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        Self {
            tool_calls,
            ..Self::plain(ChatRole::Assistant, content)
        }
    }
    /// Build the result of the tool call with id `tool_call_id`.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            ..Self::plain(ChatRole::Tool, content)
        }
    }
}

/// Per-provider response-format hint. Matches OpenAI's `response_format`
/// shape: `{"type": "text"}` or `{"type": "json_object"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// Plain text completion.
    Text,
    /// Provider should constrain output to a JSON object.
    JsonObject,
}

/// One function definition the model may choose to invoke. Mirrors the
/// OpenAI `tools[].function` shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Function name (must match `^[a-zA-Z0-9_-]+$`).
    pub name: String,
    /// Short, single-sentence description shown to the model.
    pub description: String,
    /// JSON Schema for the function's `arguments` object.
    pub parameters: serde_json::Value,
}

/// One tool invocation returned by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned call id (used when sending the tool result back).
    pub id: String,
    /// Function name the model wants to call.
    pub name: String,
    /// JSON-encoded arguments (the model serialises the args object as a
    /// string, even when it conceptually matches the schema in
    /// [`ToolSpec::parameters`]).
    pub arguments: String,
}

/// Request shape sent to the provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Model identifier (e.g. `gpt-4o-mini`, `claude-3-5-sonnet`).
    pub model: String,
    /// Conversation so far.
    pub messages: Vec<ChatMessage>,
    /// Sampling temperature (`0.0` ‒ `2.0`).
    pub temperature: f32,
    /// Hard cap on output tokens. `None` = provider default.
    pub max_tokens: Option<u32>,
    /// Optional response format constraint.
    pub response_format: Option<ResponseFormat>,
    /// Tool definitions the model may invoke. Empty = no tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
}

impl ChatRequest {
    /// Build a minimal request with a single user message.
    pub fn simple(model: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            messages: vec![ChatMessage::user(user)],
            temperature: 0.2,
            max_tokens: None,
            response_format: None,
            tools: Vec::new(),
        }
    }

    /// Builder helper: attach a tool definition.
    #[must_use]
    pub fn with_tool(mut self, tool: ToolSpec) -> Self {
        self.tools.push(tool);
        self
    }

    /// Builder helper: prepend a system message.
    #[must_use]
    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.messages.insert(0, ChatMessage::system(system));
        self
    }

    /// Builder helper: enable JSON-object response format.
    #[must_use]
    pub fn json(mut self) -> Self {
        self.response_format = Some(ResponseFormat::JsonObject);
        self
    }

    /// Builder helper: override the temperature.
    #[must_use]
    pub fn temperature(mut self, t: f32) -> Self {
        self.temperature = t;
        self
    }
}

/// Provider response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    /// Completion content from the first choice. Empty when the model
    /// returned only tool calls.
    pub content: String,
    /// Tool calls the model wants to issue. Empty when the model returned
    /// only text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Model identifier the provider used (sometimes differs from the
    /// requested one, e.g. when a router substitutes).
    pub model: String,
    /// Approximate token usage, if the provider reported it.
    pub usage: Option<Usage>,
}

/// Token-usage breakdown.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens.
    pub prompt_tokens: u32,
    /// Completion tokens.
    pub completion_tokens: u32,
    /// Total tokens.
    pub total_tokens: u32,
}

/// A pinned, boxed stream of completion chunks. Each item is one piece of
/// the assistant message as it streams in (typically a few tokens).
pub type CompletionStream = std::pin::Pin<Box<dyn futures::Stream<Item = Result<String>> + Send>>;

/// Shared slot a streaming client fills with the provider-reported
/// [`Usage`] once the stream has delivered it (normally in the last chunk).
/// Stays empty when the provider does not report usage for streams.
#[derive(Debug, Clone, Default)]
pub struct UsageHandle(Arc<Mutex<Option<Usage>>>);

impl UsageHandle {
    /// The reported usage, if it has arrived.
    pub fn get(&self) -> Option<Usage> {
        *self.0.lock().unwrap()
    }

    /// Record the provider-reported usage.
    pub fn set(&self, usage: Usage) {
        *self.0.lock().unwrap() = Some(usage);
    }
}

/// A [`CompletionStream`] plus the [`UsageHandle`] that receives its usage.
pub struct MeteredStream {
    /// The content chunks.
    pub stream: CompletionStream,
    /// Filled by the client when the provider reports usage for the stream.
    pub usage: UsageHandle,
}

/// LLM client abstraction.
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Send a [`ChatRequest`] and await the full [`ChatResponse`].
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse>;

    /// Stream a [`ChatRequest`] response chunk-by-chunk.
    ///
    /// The default implementation calls [`Self::complete`] and yields the
    /// whole content as a single item — backends that don't natively
    /// stream still satisfy the trait. Real streaming implementations
    /// (see [`OpenAiClient`]) decode Server-Sent Events from the provider.
    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        let response = self.complete(request).await?;
        let stream = futures::stream::once(async move { Ok(response.content) });
        Ok(Box::pin(stream))
    }

    /// Like [`Self::complete_stream`], and also hands back a [`UsageHandle`]
    /// so callers such as [`BudgetGuard`](crate::budget::BudgetGuard) can
    /// count what the stream cost.
    ///
    /// The default implementation wraps [`Self::complete_stream`] and leaves
    /// the handle empty; callers must then estimate usage themselves.
    /// Clients that can get usage from the provider override this.
    async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
        Ok(MeteredStream {
            stream: self.complete_stream(request).await?,
            usage: UsageHandle::default(),
        })
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible HTTP client
// ---------------------------------------------------------------------------

/// HTTP client for any OpenAI-compatible `/v1/chat/completions` endpoint.
///
/// Tested only against the wire shape — has no allegiance to a particular
/// provider. Use it with OpenAI itself, an OpenRouter proxy, a self-hosted
/// vLLM / Ollama instance, or any other shim that speaks the same JSON.
pub struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    default_model: String,
}

impl OpenAiClient {
    /// Build a client pointing at `base_url` (which should *not* include the
    /// `/v1/chat/completions` suffix) and authenticated with `api_key`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        default_model: impl Into<String>,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            default_model: default_model.into(),
        })
    }

    /// Default model identifier baked in at construction time.
    pub fn default_model(&self) -> &str {
        &self.default_model
    }
}

#[async_trait]
impl LlmClient for OpenAiClient {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let tools_payload: Option<serde_json::Value> = if request.tools.is_empty() {
            None
        } else {
            Some(serde_json::Value::Array(
                request
                    .tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect(),
            ))
        };
        let mut builder = self.http.post(&url).json(&serde_json::json!({
            "model": request.model,
            "messages": openai_messages(&request.messages),
            "temperature": request.temperature,
            "max_tokens": request.max_tokens,
            "response_format": request.response_format.map(|f| match f {
                ResponseFormat::Text => serde_json::json!({"type": "text"}),
                ResponseFormat::JsonObject => serde_json::json!({"type": "json_object"}),
            }),
            "tools": tools_payload,
        }));
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }

        let resp = builder.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::Provider {
                status: status.as_u16(),
                body: body.chars().take(4096).collect(),
            });
        }

        #[derive(Deserialize)]
        struct WireResponse {
            model: Option<String>,
            choices: Vec<WireChoice>,
            usage: Option<WireUsage>,
        }
        #[derive(Deserialize)]
        struct WireChoice {
            message: WireMessage,
        }
        #[derive(Deserialize)]
        struct WireMessage {
            content: Option<String>,
            #[serde(default)]
            tool_calls: Vec<WireToolCall>,
        }
        #[derive(Deserialize)]
        struct WireToolCall {
            id: String,
            function: WireToolFunction,
        }
        #[derive(Deserialize)]
        struct WireToolFunction {
            name: String,
            arguments: String,
        }
        #[derive(Deserialize)]
        struct WireUsage {
            prompt_tokens: u32,
            completion_tokens: u32,
            total_tokens: u32,
        }

        let wire: WireResponse = resp.json().await.map_err(|e| {
            LlmError::InvalidResponse(format!("failed to decode chat response: {e}"))
        })?;

        let choice = wire
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyCompletion)?;

        let content = choice.message.content.unwrap_or_default();
        let tool_calls: Vec<ToolCall> = choice
            .message
            .tool_calls
            .into_iter()
            .map(|tc| ToolCall {
                id: tc.id,
                name: tc.function.name,
                arguments: tc.function.arguments,
            })
            .collect();

        if content.is_empty() && tool_calls.is_empty() {
            return Err(LlmError::EmptyCompletion);
        }

        Ok(ChatResponse {
            content,
            tool_calls,
            model: wire.model.unwrap_or_else(|| request.model.clone()),
            usage: wire.usage.map(|u| Usage {
                prompt_tokens: u.prompt_tokens,
                completion_tokens: u.completion_tokens,
                total_tokens: u.total_tokens,
            }),
        })
    }

    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        self.open_stream(request, None).await
    }

    /// Asks the provider for usage in the final chunk
    /// (`stream_options.include_usage`) and stores it in the handle.
    async fn complete_stream_metered(&self, request: ChatRequest) -> Result<MeteredStream> {
        let usage = UsageHandle::default();
        let stream = self.open_stream(request, Some(usage.clone())).await?;
        Ok(MeteredStream { stream, usage })
    }
}

impl OpenAiClient {
    /// Open an SSE stream. With `usage` set, request a final usage chunk and
    /// record it there.
    async fn open_stream(
        &self,
        request: ChatRequest,
        usage: Option<UsageHandle>,
    ) -> Result<CompletionStream> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let mut body = serde_json::json!({
            "model": request.model,
            "messages": openai_messages(&request.messages),
            "temperature": request.temperature,
            "max_tokens": request.max_tokens,
            "stream": true,
        });
        if usage.is_some() {
            body["stream_options"] = serde_json::json!({"include_usage": true});
        }
        let mut builder = self.http.post(&url).json(&body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }
        let resp = builder.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::Provider {
                status: status.as_u16(),
                body: body.chars().take(4096).collect(),
            });
        }

        // OpenAI SSE format: `data: {…}\n\n` (or `\r\n\r\n`), terminated by
        // `data: [DONE]`. Bytes are buffered across network chunks and only
        // complete events are decoded, so a multi-byte character split
        // between two chunks survives. One `delta.content` string is yielded
        // per emit. Malformed events are silently skipped — provider quirks
        // shouldn't tear down the stream.
        let state = (resp.bytes_stream(), SseDecoder::default(), usage);
        let stream = futures::stream::unfold(state, |(mut bytes, mut decoder, usage)| async move {
            loop {
                if let Some(payload) = decoder.next_data() {
                    let payload = payload.trim();
                    if payload == "[DONE]" || payload.is_empty() {
                        continue;
                    }
                    let value: serde_json::Value = match serde_json::from_str(payload) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if let (Some(slot), Some(reported)) = (&usage, usage_from_chunk(&value)) {
                        slot.set(reported);
                    }
                    if let Some(content) = value
                        .get("choices")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("delta"))
                        .and_then(|d| d.get("content"))
                        .and_then(|c| c.as_str())
                    {
                        if !content.is_empty() {
                            return Some((Ok(content.to_string()), (bytes, decoder, usage)));
                        }
                    }
                    continue;
                }
                use futures::StreamExt;
                match bytes.next().await {
                    Some(Ok(b)) => decoder.push(b.as_ref()),
                    Some(Err(e)) => {
                        return Some((Err(LlmError::Http(e)), (bytes, decoder, usage)));
                    }
                    None => return None,
                }
            }
        });
        Ok(Box::pin(stream))
    }
}

/// `messages[]` in the OpenAI chat-completions shape: assistant tool calls as
/// `tool_calls: [{id, type: "function", function: {name, arguments}}]` (with
/// `content: null` when there is no text), tool results as
/// `{role: "tool", tool_call_id, content}`. A tool message without an id is
/// sent as a `user` message, since the API rejects a `tool` message that
/// answers no call.
fn openai_messages(messages: &[ChatMessage]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|m| match m.role {
            ChatRole::Assistant if !m.tool_calls.is_empty() => serde_json::json!({
                "role": "assistant",
                "content": if m.content.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(m.content.clone())
                },
                "tool_calls": m
                    .tool_calls
                    .iter()
                    .map(|tc| serde_json::json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {"name": tc.name, "arguments": tc.arguments},
                    }))
                    .collect::<Vec<_>>(),
            }),
            ChatRole::Tool => match &m.tool_call_id {
                Some(id) => serde_json::json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": m.content,
                }),
                None => serde_json::json!({"role": "user", "content": m.content}),
            },
            role => serde_json::json!({"role": role, "content": m.content}),
        })
        .collect()
}

/// Read the `usage` object of a streaming chunk, if it has one.
fn usage_from_chunk(chunk: &serde_json::Value) -> Option<Usage> {
    let usage = chunk.get("usage")?;
    let count = |key: &str| {
        usage
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    let prompt_tokens = count("prompt_tokens")?;
    let completion_tokens = count("completion_tokens")?;
    Some(Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: count("total_tokens")
            .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens)),
    })
}

// ---------------------------------------------------------------------------
// Mock client (tests)
// ---------------------------------------------------------------------------

/// Pre-baked test client. Pops the next response from an internal queue on
/// every call; returns an error once exhausted.
pub struct MockLlmClient {
    responses: Mutex<Vec<ChatResponse>>,
    calls: Mutex<Vec<ChatRequest>>,
}

impl MockLlmClient {
    /// Build a mock with the given response queue.
    pub fn new(responses: Vec<ChatResponse>) -> Self {
        Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Build a mock that returns `content` exactly once, then errors.
    pub fn single(content: impl Into<String>) -> Self {
        Self::new(vec![ChatResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            model: "mock".into(),
            usage: None,
        }])
    }

    /// Snapshot of every request the mock observed, in order.
    pub fn calls(&self) -> Vec<ChatRequest> {
        self.calls.lock().unwrap().clone()
    }

    /// Push another canned response onto the queue.
    pub fn push(&self, response: ChatResponse) {
        self.responses.lock().unwrap().push(response);
    }
}

#[async_trait]
impl LlmClient for MockLlmClient {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.calls.lock().unwrap().push(request);
        let mut q = self.responses.lock().unwrap();
        if q.is_empty() {
            return Err(LlmError::EmptyCompletion);
        }
        Ok(q.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_returns_queued_responses() {
        let mock = MockLlmClient::new(vec![
            ChatResponse {
                content: "first".into(),
                tool_calls: Vec::new(),
                model: "m".into(),
                usage: None,
            },
            ChatResponse {
                content: "second".into(),
                tool_calls: Vec::new(),
                model: "m".into(),
                usage: None,
            },
        ]);
        let r1 = mock.complete(ChatRequest::simple("m", "a")).await.unwrap();
        assert_eq!(r1.content, "first");
        let r2 = mock.complete(ChatRequest::simple("m", "b")).await.unwrap();
        assert_eq!(r2.content, "second");

        // Exhausted.
        assert!(mock.complete(ChatRequest::simple("m", "c")).await.is_err());

        let calls = mock.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].messages[0].content, "a");
    }

    #[tokio::test]
    async fn mock_default_complete_stream_yields_full_content_once() {
        use futures::StreamExt;
        let mock = MockLlmClient::single("hello world");
        let stream = mock
            .complete_stream(ChatRequest::simple("m", "hi"))
            .await
            .unwrap();
        let chunks: Vec<_> = stream.collect().await;
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].as_ref().unwrap(), "hello world");
    }

    #[test]
    fn sse_decoder_splits_on_lf_and_crlf_blank_lines() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: a\n\ndata: b\r\n\r\ndata: caf\xc3");
        assert_eq!(decoder.next_data().as_deref(), Some("a"));
        assert_eq!(decoder.next_data().as_deref(), Some("b"));
        assert!(decoder.next_data().is_none());
        decoder.push(b"\xa9\n\n");
        assert_eq!(decoder.next_data().as_deref(), Some("café"));
    }

    #[test]
    fn reads_usage_from_final_stream_chunk() {
        let last = serde_json::json!({
            "choices": [],
            "usage": {"prompt_tokens": 12, "completion_tokens": 30, "total_tokens": 42}
        });
        let usage = super::usage_from_chunk(&last).unwrap();
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens
            ),
            (12, 30, 42)
        );
        // Ordinary chunks carry `usage: null` or no usage at all.
        let delta = serde_json::json!({"choices": [{"delta": {"content": "hi"}}], "usage": null});
        assert!(super::usage_from_chunk(&delta).is_none());
        assert!(super::usage_from_chunk(&serde_json::json!({"choices": []})).is_none());
    }

    /// Local HTTP server that answers one request with `reply` (JSON) and
    /// returns the JSON body it received.
    async fn serve_json_once(
        reply: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
                assert!(n > 0);
                received.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse().unwrap());
            while received.len() < head_end + length {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&chunk[..n]);
            }
            let body = reply.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
            serde_json::from_slice(&received[head_end..head_end + length]).unwrap()
        });
        (base_url, server)
    }

    /// Local HTTP server that answers one request with an SSE body written
    /// as the given separate network chunks (with a pause between them, so
    /// the client sees them as separate reads).
    async fn serve_sse_chunks(chunks: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                if let Some(at) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&buf[..n]);
            };
            let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse().unwrap());
            while received.len() < head_end + length {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&buf[..n]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      connection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in chunks {
                socket.write_all(&chunk).await.unwrap();
                socket.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            socket.shutdown().await.ok();
        });
        base_url
    }

    async fn collect_openai_stream(base_url: String) -> String {
        use futures::StreamExt;
        let client = OpenAiClient::new(base_url, None, "m").unwrap();
        let stream = client
            .complete_stream(ChatRequest::simple("m", "hi"))
            .await
            .unwrap();
        let parts: Vec<_> = stream.collect().await;
        parts.into_iter().map(|p| p.unwrap()).collect()
    }

    #[tokio::test]
    async fn openai_stream_keeps_multibyte_chars_split_across_chunks() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"café \"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"🎉 ₹\"}}]}\n\n\
                    data: [DONE]\n\n"
            .as_bytes();
        // Cut inside the two bytes of 'é', then inside the four of '🎉'.
        let e_at = body.windows(2).position(|w| w == "é".as_bytes()).unwrap() + 1;
        let party = "🎉".as_bytes();
        let p_at = body.windows(4).position(|w| w == party).unwrap() + 2;
        let chunks = vec![
            body[..e_at].to_vec(),
            body[e_at..p_at].to_vec(),
            body[p_at..].to_vec(),
        ];
        let text = collect_openai_stream(serve_sse_chunks(chunks).await).await;
        assert_eq!(text, "café 🎉 ₹");
    }

    #[tokio::test]
    async fn openai_stream_accepts_crlf_framed_events() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\r\n\r\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\", world\"}}]}\r\n\r\n\
                    data: [DONE]\r\n\r\n"
            .as_bytes();
        // Cut between the `\r\n` and `\r\n` of the first separator too.
        let mid = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 2;
        let chunks = vec![body[..mid].to_vec(), body[mid..].to_vec()];
        let text = collect_openai_stream(serve_sse_chunks(chunks).await).await;
        assert_eq!(text, "Hello, world");
    }

    #[tokio::test]
    async fn openai_tool_result_round_trip() {
        use serde_json::json;
        // Turn 1: the model asks for a tool.
        let (base_url, server) = serve_json_once(json!({
            "model": "m",
            "choices": [{"message": {"content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"location\":\"Paris\"}"}
            }]}}]
        }))
        .await;
        let client = OpenAiClient::new(base_url, None, "m").unwrap();
        let mut request = ChatRequest::simple("m", "Weather in Paris?");
        let first = client.complete(request.clone()).await.unwrap();
        server.await.unwrap();
        assert_eq!(first.tool_calls[0].id, "call_1");

        // Turn 2: send the call and its result back.
        request
            .messages
            .push(ChatMessage::assistant_with_tool_calls(
                first.content.clone(),
                first.tool_calls.clone(),
            ));
        request
            .messages
            .push(ChatMessage::tool_result("call_1", "18 C and sunny"));
        let (base_url, server) = serve_json_once(json!({
            "model": "m",
            "choices": [{"message": {"content": "18 C, sunny."}}]
        }))
        .await;
        let client = OpenAiClient::new(base_url, None, "m").unwrap();
        let second = client.complete(request).await.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(second.content, "18 C, sunny.");
        assert_eq!(
            seen["messages"],
            json!([
                {"role": "user", "content": "Weather in Paris?"},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"location\":\"Paris\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "18 C and sunny"},
            ])
        );
    }

    #[test]
    fn chat_message_json_stays_backward_compatible() {
        // Old JSON without the tool fields still parses, and plain messages
        // serialize without them.
        let old: ChatMessage =
            serde_json::from_str(r#"{"role": "user", "content": "hi"}"#).unwrap();
        assert!(old.tool_calls.is_empty() && old.tool_call_id.is_none());
        assert_eq!(
            serde_json::to_value(ChatMessage::user("hi")).unwrap(),
            serde_json::json!({"role": "user", "content": "hi"})
        );
        let result = ChatMessage::tool_result("call_1", "ok");
        let back: ChatMessage =
            serde_json::from_value(serde_json::to_value(&result).unwrap()).unwrap();
        assert_eq!(back.role, ChatRole::Tool);
        assert_eq!(back.tool_call_id.as_deref(), Some("call_1"));
        // A tool message without an id goes out as user text.
        let mut unlinked = ChatMessage::tool_result("x", "ok");
        unlinked.tool_call_id = None;
        assert_eq!(
            super::openai_messages(&[unlinked]),
            vec![serde_json::json!({"role": "user", "content": "ok"})]
        );
    }

    #[tokio::test]
    async fn chat_request_builder_helpers() {
        let req = ChatRequest::simple("m", "hi")
            .with_system("you are short")
            .json()
            .temperature(0.0);
        assert_eq!(req.messages.len(), 2);
        assert_eq!(req.messages[0].role, ChatRole::System);
        assert_eq!(req.messages[1].role, ChatRole::User);
        assert!(matches!(
            req.response_format,
            Some(ResponseFormat::JsonObject)
        ));
        assert_eq!(req.temperature, 0.0);
    }
}
