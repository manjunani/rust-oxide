//! [`McpServer`] — JSON-RPC method dispatcher that drives the
//! [`ToolRegistry`].
//!
//! # Protocol revisions
//!
//! The server speaks two eras of the Model Context Protocol on the same
//! channel (see `docs/mcp-conformance.md` in the repository):
//!
//! * **Handshake revisions** (`2025-11-25`, `2025-06-18`, `2025-03-26`,
//!   `2024-11-05`): the client opens with `initialize`. The server answers
//!   with the requested revision when it is in that list, otherwise with
//!   [`ServerInfo::protocol_version`].
//! * **Per-request revision** (`2026-07-28`): there is no handshake. A
//!   request that carries `io.modelcontextprotocol/protocolVersion` in
//!   `params._meta` is served under that revision: results gain
//!   `resultType` and the server identity in `_meta`, `server/discover` is
//!   available and `ping` is not.
//!
//! # Cancellation and progress
//!
//! `tools/call` requests are tracked in a [`Session`]. A
//! `notifications/cancelled` with the request's `requestId` drops the tool
//! call and **no response** is sent for it; a request cancelled while still
//! queued (not yet started) is skipped, also with no response. A request with
//! `params._meta.progressToken` lets the tool send `notifications/progress`
//! through [`crate::ToolContext::progress`]. Both work on the stdio loop
//! ([`McpServer::run_io`]) and the Streamable HTTP transport; plain
//! [`McpServer::handle_line`] has no session and no notification channel.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::rpc::{codes, JsonRpcError, JsonRpcResponse, RpcId};
use crate::session::{wait_cancelled, Begin, Notifier, Session, ToolContext};
use crate::tool::ToolRegistry;

/// Newest revision served through the `initialize` handshake.
pub const LATEST_HANDSHAKE_PROTOCOL_VERSION: &str = "2025-11-25";

/// Revisions served through the `initialize` handshake, newest first.
pub const HANDSHAKE_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Revisions served without a handshake (version sent in each request's
/// `_meta`), newest first.
pub const PER_REQUEST_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];

/// Every revision the server accepts, newest first. Returned by
/// `server/discover` and in "unsupported protocol version" errors.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// Server identity returned by `initialize` and `server/discover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Human-readable name.
    pub name: String,
    /// Semantic version.
    pub version: String,
    /// Revision offered in the `initialize` answer when the client asks for
    /// one that is not in [`HANDSHAKE_PROTOCOL_VERSIONS`]. A client that
    /// asks for a listed revision gets that revision back.
    pub protocol_version: String,
}

impl Default for ServerInfo {
    fn default() -> Self {
        Self {
            name: "oxide-mcp-server".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: LATEST_HANDSHAKE_PROTOCOL_VERSION.into(),
        }
    }
}

/// Which set of rules a request is served under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Era {
    /// `initialize`-based revisions (2025-11-25 and earlier).
    Handshake,
    /// Per-request metadata (2026-07-28).
    PerRequest,
}

/// A JSON-RPC error on its way to the wire.
struct Failure {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Failure {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn into_response(self, id: RpcId) -> Value {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code: self.code,
                message: self.message,
                data: self.data,
            }),
        };
        serde_json::to_value(response).unwrap_or(Value::Null)
    }
}

/// What a request produces: a response, (for `subscriptions/listen`) a
/// notification with the response left open, or nothing because the client
/// cancelled it.
enum Outcome {
    Result(Value),
    Notification(Value),
    Cancelled,
}

/// The connection a message arrived on.
#[derive(Clone, Copy)]
struct Link<'a> {
    session: &'a Session,
    notifier: Option<&'a Notifier>,
}

/// Whether `line` is a single `notifications/cancelled` message.
fn is_cancel_notification(line: &str) -> bool {
    serde_json::from_str::<Value>(line.trim()).is_ok_and(|v| {
        v.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
            && v.get("id").is_none()
    })
}

/// MCP server core. Holds the [`ToolRegistry`] and translates JSON-RPC
/// requests into tool invocations.
#[derive(Clone)]
pub struct McpServer {
    info: ServerInfo,
    registry: ToolRegistry,
}

impl McpServer {
    /// Build a server with the given registry and default [`ServerInfo`].
    pub fn new(registry: ToolRegistry) -> Self {
        Self {
            info: ServerInfo::default(),
            registry,
        }
    }

    /// Build a server with a custom [`ServerInfo`].
    pub fn with_info(info: ServerInfo, registry: ToolRegistry) -> Self {
        Self { info, registry }
    }

    /// Access the underlying registry — handy for tests and dynamic
    /// registration after construction.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Mutable access to the registry.
    pub fn registry_mut(&mut self) -> &mut ToolRegistry {
        &mut self.registry
    }

    /// Handle one line from the client and return the line to send back,
    /// if any.
    ///
    /// Returns `None` for notifications, for responses (the server never
    /// sends requests, so it expects none) and for a batch made only of
    /// those. The returned text is one JSON value with no line breaks.
    ///
    /// * Text that is not JSON gets a `-32700` error with a `null` id.
    /// * JSON that is not a request (wrong `jsonrpc`, no `method`, an id
    ///   that is not a string or an integer, an empty batch) gets `-32600`.
    /// * A JSON array is answered as a JSON-RPC batch. Only revision
    ///   `2025-03-26` has batches; the server answers them whatever the
    ///   revision.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        self.handle_line_in(line, &Session::new(), None).await
    }

    /// Like [`McpServer::handle_line`], on a connection: `tools/call`
    /// requests are registered in `session` so a later
    /// `notifications/cancelled` (handled by this method too, possibly on
    /// another task) can stop them, and progress notifications for requests
    /// with a `progressToken` are sent to `notifier`.
    ///
    /// A cancelled request returns `None` (no response is sent).
    pub async fn handle_line_in(
        &self,
        line: &str,
        session: &Session,
        notifier: Option<&Notifier>,
    ) -> Option<String> {
        let link = Link { session, notifier };
        let message: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let failure = Failure::new(codes::PARSE_ERROR, format!("invalid JSON: {e}"));
                return Some(failure.into_response(RpcId::Null).to_string());
            }
        };

        let reply = match message {
            Value::Array(items) if items.is_empty() => {
                Some(Failure::new(codes::INVALID_REQUEST, "empty batch").into_response(RpcId::Null))
            }
            Value::Array(items) => {
                let mut replies = Vec::new();
                for item in items {
                    if let Some(reply) = self.handle_message(item, link).await {
                        replies.push(reply);
                    }
                }
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            single => self.handle_message(single, link).await,
        };
        reply.map(|v| v.to_string())
    }

    /// Handle one JSON-RPC message (request, notification or response).
    async fn handle_message(&self, message: Value, link: Link<'_>) -> Option<Value> {
        let invalid =
            |why: &str| Some(Failure::new(codes::INVALID_REQUEST, why).into_response(RpcId::Null));

        let Value::Object(mut message) = message else {
            return invalid("a message must be a JSON object");
        };
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return invalid("`jsonrpc` must be \"2.0\"");
        }
        let method = match message.remove("method") {
            Some(Value::String(m)) => m,
            Some(_) => return invalid("`method` must be a string"),
            // A response to a request we never sent: nothing to answer.
            None if message.contains_key("result") || message.contains_key("error") => {
                tracing::debug!("ignoring an unexpected JSON-RPC response");
                return None;
            }
            None => return invalid("`method` is missing"),
        };
        let id = match message.remove("id") {
            None => None,
            Some(Value::String(s)) => Some(RpcId::Str(s)),
            Some(Value::Number(n)) if n.is_i64() => n.as_i64().map(RpcId::Number),
            Some(_) => return invalid("`id` must be a string or an integer"),
        };

        // Notifications never get a response and never run a request method.
        let Some(id) = id else {
            tracing::debug!(%method, "notification received");
            if method == "notifications/cancelled" {
                self.cancel(message.get("params"), link.session);
            }
            return None;
        };

        // Cancelled while still queued: skip it, with no response. The
        // specification forbids cancelling `initialize`, so it always runs.
        // (`tools/call` checks again, atomically, when it registers.)
        if method != "initialize" && link.session.take_cancelled(&id) {
            tracing::debug!(%method, ?id, "request cancelled before it started");
            return None;
        }

        let params = match message.remove("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(p)) => p,
            Some(_) => {
                let failure = Failure::new(codes::INVALID_PARAMS, "`params` must be an object");
                return Some(failure.into_response(id));
            }
        };

        match self.dispatch(&method, &params, &id, link).await {
            Ok(Outcome::Result(result)) => {
                serde_json::to_value(JsonRpcResponse::ok(id, result)).ok()
            }
            Ok(Outcome::Notification(notification)) => Some(notification),
            Ok(Outcome::Cancelled) => None,
            Err(failure) => Some(failure.into_response(id)),
        }
    }

    /// Apply a `notifications/cancelled`. Malformed ones, unknown and
    /// finished request ids are ignored, as the specification asks.
    fn cancel(&self, params: Option<&Value>, session: &Session) {
        let request_id = match params.and_then(|p| p.get("requestId")) {
            Some(Value::String(s)) => RpcId::Str(s.clone()),
            Some(Value::Number(n)) if n.is_i64() => match n.as_i64() {
                Some(n) => RpcId::Number(n),
                None => return,
            },
            _ => {
                tracing::debug!("ignoring a malformed notifications/cancelled");
                return;
            }
        };
        let reason = params
            .and_then(|p| p.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let found = session.cancel(&request_id);
        tracing::debug!(?request_id, reason, found, "cancellation received");
    }

    /// Decide which rules a request is served under, and check the
    /// per-request metadata when it is a 2026-07-28 request.
    fn era(&self, method: &str, params: &Map<String, Value>) -> std::result::Result<Era, Failure> {
        if method == "initialize" {
            return Ok(Era::Handshake);
        }
        let meta = params.get("_meta").and_then(Value::as_object);
        let version = meta.and_then(|m| m.get(META_PROTOCOL_VERSION));
        if version.is_none() && method != "server/discover" {
            return Ok(Era::Handshake);
        }
        let Some(version) = version.and_then(Value::as_str) else {
            return Err(Failure::new(
                codes::INVALID_PARAMS,
                format!("`_meta` must carry the string `{META_PROTOCOL_VERSION}`"),
            ));
        };
        if !PER_REQUEST_PROTOCOL_VERSIONS.contains(&version) {
            return Err(Failure {
                code: codes::UNSUPPORTED_PROTOCOL_VERSION,
                message: "Unsupported protocol version".into(),
                data: Some(json!({
                    "supported": SUPPORTED_PROTOCOL_VERSIONS,
                    "requested": version,
                })),
            });
        }
        let capabilities = meta.and_then(|m| m.get(META_CLIENT_CAPABILITIES));
        if !capabilities.is_some_and(Value::is_object) {
            return Err(Failure::new(
                codes::INVALID_PARAMS,
                format!("`_meta` must carry the object `{META_CLIENT_CAPABILITIES}`"),
            ));
        }
        Ok(Era::PerRequest)
    }

    fn capabilities(&self) -> Value {
        json!({ "tools": { "listChanged": false } })
    }

    fn identity(&self) -> Value {
        json!({ "name": self.info.name, "version": self.info.version })
    }

    /// Finish a result object: 2026-07-28 results carry `resultType` and the
    /// server identity.
    fn finish(&self, era: Era, mut result: Map<String, Value>) -> Outcome {
        if era == Era::PerRequest {
            result.insert("resultType".into(), json!("complete"));
            result.insert("_meta".into(), json!({ META_SERVER_INFO: self.identity() }));
        }
        Outcome::Result(Value::Object(result))
    }

    async fn dispatch(
        &self,
        method: &str,
        params: &Map<String, Value>,
        id: &RpcId,
        link: Link<'_>,
    ) -> std::result::Result<Outcome, Failure> {
        let era = self.era(method, params)?;
        let object = |value: Value| match value {
            Value::Object(map) => map,
            _ => Map::new(),
        };

        match (method, era) {
            ("initialize", _) => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                let version = match requested {
                    Some(v) if HANDSHAKE_PROTOCOL_VERSIONS.contains(&v) => v,
                    _ => self.info.protocol_version.as_str(),
                };
                Ok(self.finish(
                    era,
                    object(json!({
                        "protocolVersion": version,
                        "capabilities": self.capabilities(),
                        "serverInfo": self.identity(),
                    })),
                ))
            }

            ("server/discover", Era::PerRequest) => Ok(self.finish(
                era,
                object(json!({
                    "supportedVersions": SUPPORTED_PROTOCOL_VERSIONS,
                    "capabilities": self.capabilities(),
                    "ttlMs": 0,
                    "cacheScope": "public",
                })),
            )),

            // Removed from the protocol in 2026-07-28.
            ("ping", Era::Handshake) => Ok(self.finish(era, Map::new())),

            ("tools/list", _) => {
                // The whole list is one page, so the server never hands out
                // a cursor and any cursor it is given is unknown.
                if params.get("cursor").is_some_and(|c| !c.is_null()) {
                    return Err(Failure::new(codes::INVALID_PARAMS, "Invalid cursor"));
                }
                let mut result = object(json!({ "tools": self.registry.descriptors() }));
                if era == Era::PerRequest {
                    result.insert("ttlMs".into(), json!(0));
                    result.insert("cacheScope".into(), json!("public"));
                }
                Ok(self.finish(era, result))
            }

            ("tools/call", _) => self.call_tool(era, params, id, link).await,

            // The server has no change notifications to offer
            // (`listChanged` is false), so it acknowledges an empty set and
            // leaves the request open until the connection closes.
            ("subscriptions/listen", Era::PerRequest) => Ok(Outcome::Notification(json!({
                "jsonrpc": "2.0",
                "method": "notifications/subscriptions/acknowledged",
                "params": {
                    "_meta": { META_SUBSCRIPTION_ID: id },
                    "notifications": {},
                },
            }))),

            (other, _) => Err(Failure::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown method `{other}`"),
            )),
        }
    }

    async fn call_tool(
        &self,
        era: Era,
        params: &Map<String, Value>,
        id: &RpcId,
        link: Link<'_>,
    ) -> std::result::Result<Outcome, Failure> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(Failure::new(
                codes::INVALID_PARAMS,
                "tools/call requires a string `name`",
            ));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(args @ Value::Object(_)) => args.clone(),
            Some(_) => {
                return Err(Failure::new(
                    codes::INVALID_PARAMS,
                    "tools/call `arguments` must be an object",
                ));
            }
        };
        // Unknown tool is a protocol error (-32602) in every revision.
        let Some(tool) = self.registry.get(name) else {
            return Err(Failure::new(
                codes::INVALID_PARAMS,
                format!("Unknown tool: {name}"),
            ));
        };

        let token = params
            .get("_meta")
            .and_then(|m| m.get("progressToken"))
            .cloned();
        let in_flight = match link.session.begin(id) {
            Begin::Running(f) => Some(f),
            Begin::Duplicate => None,
            Begin::Cancelled => {
                tracing::debug!(tool = %name, ?id, "tool call cancelled before it started");
                return Ok(Outcome::Cancelled);
            }
        };
        let cancelled = in_flight.as_ref().map(|f| f.receiver());
        let context = ToolContext::new(token, link.notifier.cloned(), cancelled.clone());
        let call = tool.invoke_with(arguments, &context);
        let outcome = match cancelled {
            Some(rx) => tokio::select! {
                outcome = call => outcome,
                () = wait_cancelled(rx) => {
                    tracing::debug!(tool = %name, ?id, "tool call cancelled");
                    return Ok(Outcome::Cancelled);
                }
            },
            None => call.await,
        };
        drop(context);
        drop(in_flight);

        let mut result = Map::new();
        match outcome {
            Ok(value) => {
                let text = serde_json::to_string(&value).unwrap_or_default();
                result.insert("content".into(), json!([{ "type": "text", "text": text }]));
                // Before 2026-07-28 `structuredContent` must be an object.
                if value.is_object() || era == Era::PerRequest {
                    result.insert("structuredContent".into(), value);
                }
                result.insert("isError".into(), json!(false));
            }
            // A tool that ran and failed is a result the model can read,
            // not a JSON-RPC error.
            Err(e) => {
                tracing::debug!(tool = %name, error = %e, "tool call failed");
                result.insert(
                    "content".into(),
                    json!([{ "type": "text", "text": e.to_string() }]),
                );
                result.insert("isError".into(), json!(true));
            }
        }
        Ok(self.finish(era, result))
    }

    /// Serve over HTTP / Server-Sent Events. Requires the `sse` feature.
    ///
    /// `addr` must be a loopback address, e.g. `"127.0.0.1:3001"`; requests
    /// with a non-loopback `Origin` header are refused. Use
    /// [`McpServer::run_sse_with`] to change either rule or to require a
    /// bearer token.
    #[cfg(feature = "sse")]
    pub async fn run_sse(self: std::sync::Arc<Self>, addr: &str) -> Result<()> {
        crate::transports::run_sse(self, addr).await
    }

    /// Serve over HTTP / Server-Sent Events with explicit access rules
    /// (allowed origins, bearer token, non-loopback bind). Requires the
    /// `sse` feature.
    #[cfg(feature = "sse")]
    pub async fn run_sse_with(
        self: std::sync::Arc<Self>,
        addr: &str,
        options: crate::transports::TransportOptions,
    ) -> Result<()> {
        crate::transports::run_sse_with(self, addr, options).await
    }

    /// Serve over WebSocket. Requires the `websocket` feature.
    ///
    /// `addr` must be a loopback address, e.g. `"127.0.0.1:3002"`; requests
    /// with a non-loopback `Origin` header are refused. Use
    /// [`McpServer::run_websocket_with`] to change either rule or to require
    /// a bearer token.
    #[cfg(feature = "websocket")]
    pub async fn run_websocket(self: std::sync::Arc<Self>, addr: &str) -> Result<()> {
        crate::transports::run_websocket(self, addr).await
    }

    /// Serve over WebSocket with explicit access rules (allowed origins,
    /// bearer token, non-loopback bind). Requires the `websocket` feature.
    #[cfg(feature = "websocket")]
    pub async fn run_websocket_with(
        self: std::sync::Arc<Self>,
        addr: &str,
        options: crate::transports::TransportOptions,
    ) -> Result<()> {
        crate::transports::run_websocket_with(self, addr, options).await
    }

    /// Serve MCP over Streamable HTTP (the transport of revisions
    /// `2025-03-26` and later). Requires the `streamable-http` feature. See
    /// [`crate::transports::run_streamable_http_with`].
    #[cfg(feature = "streamable-http")]
    pub async fn run_streamable_http(self: std::sync::Arc<Self>, addr: &str) -> Result<()> {
        crate::transports::run_streamable_http(self, addr).await
    }

    /// Serve MCP over Streamable HTTP with explicit access rules (allowed
    /// hosts and origins, bearer token, non-loopback bind, TLS). Requires
    /// the `streamable-http` feature.
    #[cfg(feature = "streamable-http")]
    pub async fn run_streamable_http_with(
        self: std::sync::Arc<Self>,
        addr: &str,
        options: crate::transports::TransportOptions,
    ) -> Result<()> {
        crate::transports::run_streamable_http_with(self, addr, options).await
    }

    /// The stdio loop used by `main.rs`: one JSON-RPC message per line in,
    /// one per line out.
    ///
    /// Requests are answered one at a time, in order. While a request runs,
    /// the loop keeps reading: a `notifications/cancelled` is applied at once
    /// (so a running tool call can be stopped, and a queued request is
    /// skipped with no response when its turn comes), other lines wait their
    /// turn.
    /// Progress notifications are written as they are reported, before the
    /// response of their request.
    pub async fn run_io<R, W>(&self, reader: R, mut writer: W) -> Result<()>
    where
        R: tokio::io::AsyncBufRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::sync::mpsc;

        /// Lines read ahead of the running request.
        const QUEUE: usize = 256;

        let session = Session::new();
        let session = &session;
        let (work_tx, mut work_rx) = mpsc::channel::<String>(QUEUE);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

        let read = async move {
            let mut lines = reader.lines();
            while let Some(line) = lines.next_line().await? {
                if line.trim().is_empty() {
                    continue;
                }
                if is_cancel_notification(&line) {
                    self.handle_line_in(&line, session, None).await;
                } else if work_tx.send(line).await.is_err() {
                    break;
                }
            }
            Ok::<(), crate::error::McpError>(())
        };
        let work = async move {
            while let Some(line) = work_rx.recv().await {
                if let Some(response) = self.handle_line_in(&line, session, Some(&out_tx)).await {
                    let _ = out_tx.send(response);
                }
            }
        };
        let write = async move {
            while let Some(message) = out_rx.recv().await {
                writer.write_all(message.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
            Ok::<(), crate::error::McpError>(())
        };
        let (read, (), write) = tokio::join!(read, work, write);
        read?;
        write
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{Tool, ToolDescriptor, ToolInputSchema, ToolRegistry};
    use async_trait::async_trait;
    use std::sync::Arc;

    struct EchoTool;
    #[async_trait]
    impl Tool for EchoTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "echo".into(),
                description: "Echoes its arguments".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(&self, args: serde_json::Value) -> Result<serde_json::Value> {
            Ok(serde_json::json!({"echoed": args}))
        }
    }

    fn server_with_echo() -> McpServer {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        McpServer::new(reg)
    }

    #[tokio::test]
    async fn initialize_returns_server_info() {
        let server = server_with_echo();
        let req = r#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
        let resp = server.handle_line(req).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["id"], serde_json::json!(1));
        assert_eq!(v["result"]["serverInfo"]["name"], "oxide-mcp-server");
        assert_eq!(
            v["result"]["capabilities"]["tools"]["listChanged"],
            serde_json::json!(false)
        );
    }

    #[tokio::test]
    async fn tools_list_returns_registered_tools() {
        let server = server_with_echo();
        let req = r#"{"jsonrpc":"2.0","method":"tools/list","id":"x"}"#;
        let resp = server.handle_line(req).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["id"], serde_json::json!("x"));
        let tools = v["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");
    }

    #[tokio::test]
    async fn tools_call_dispatches_and_wraps_content() {
        let server = server_with_echo();
        let req = r#"{
            "jsonrpc":"2.0","method":"tools/call","id":2,
            "params":{"name":"echo","arguments":{"hi":"there"}}
        }"#;
        let resp = server.handle_line(req).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["id"], serde_json::json!(2));
        assert_eq!(
            v["result"]["structuredContent"]["echoed"]["hi"],
            serde_json::json!("there")
        );
        assert_eq!(v["result"]["isError"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn tools_call_unknown_tool_returns_error() {
        let server = server_with_echo();
        let req = r#"{
            "jsonrpc":"2.0","method":"tools/call","id":3,
            "params":{"name":"missing","arguments":{}}
        }"#;
        let resp = server.handle_line(req).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], serde_json::json!(codes::INVALID_PARAMS));
    }

    #[tokio::test]
    async fn invalid_json_returns_parse_error() {
        let server = server_with_echo();
        let resp = server.handle_line("not json at all").await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], serde_json::json!(codes::PARSE_ERROR));
    }

    #[tokio::test]
    async fn notifications_get_no_response() {
        let server = server_with_echo();
        let req = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(server.handle_line(req).await.is_none());
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found() {
        let server = server_with_echo();
        let req = r#"{"jsonrpc":"2.0","method":"bogus","id":7}"#;
        let resp = server.handle_line(req).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(
            v["error"]["code"],
            serde_json::json!(codes::METHOD_NOT_FOUND)
        );
    }

    // ---- G-03: cancellation and progress on the stdio loop ---------------

    struct Slow {
        done: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait]
    impl Tool for Slow {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "slow".into(),
                description: "Sleeps 30 s".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(&self, _args: serde_json::Value) -> Result<serde_json::Value> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            self.done.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({ "slept": true }))
        }
    }

    struct Steps;
    #[async_trait]
    impl Tool for Steps {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "steps".into(),
                description: "Reports progress".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(&self, _args: serde_json::Value) -> Result<serde_json::Value> {
            Ok(serde_json::json!({ "steps": 3 }))
        }
        async fn invoke_with(
            &self,
            args: serde_json::Value,
            ctx: &ToolContext,
        ) -> Result<serde_json::Value> {
            ctx.progress(1.0, Some(3.0), Some("one"));
            ctx.progress(2.0, Some(3.0), None);
            ctx.progress(2.0, Some(3.0), None); // not increasing: dropped
            ctx.progress(3.0, Some(3.0), Some("done"));
            self.invoke(args).await
        }
    }

    type ClientWrite = tokio::io::WriteHalf<tokio::io::DuplexStream>;
    type ClientLines =
        tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;

    /// Start `run_io` on an in-memory pipe; returns the client side.
    fn stdio(
        done: Arc<std::sync::atomic::AtomicBool>,
    ) -> (
        ClientWrite,
        ClientLines,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        use tokio::io::AsyncBufReadExt;
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        reg.register(Arc::new(Slow { done }));
        reg.register(Arc::new(Steps));
        let server = McpServer::new(reg);
        let (client, server_end) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_end);
        let task = tokio::spawn(async move {
            server
                .run_io(tokio::io::BufReader::new(server_read), server_write)
                .await
        });
        let (client_read, client_write) = tokio::io::split(client);
        (
            client_write,
            tokio::io::BufReader::new(client_read).lines(),
            task,
        )
    }

    async fn send(w: &mut ClientWrite, line: &str) {
        use tokio::io::AsyncWriteExt;
        w.write_all(line.as_bytes()).await.unwrap();
        w.write_all(b"\n").await.unwrap();
    }

    async fn next_json(lines: &mut ClientLines) -> serde_json::Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("a line within 5 s")
            .unwrap()
            .expect("output open");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn stdio_cancellation_stops_a_running_tool_call() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut w, mut lines, task) = stdio(Arc::clone(&done));
        let started = std::time::Instant::now();
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"slow"}}"#,
        )
        .await;
        // Queued behind the slow call: answered only once it is cancelled.
        send(&mut w, r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7,"reason":"user"}}"#,
        )
        .await;
        // The next line is the ping: no response is sent for request 7.
        let reply = next_json(&mut lines).await;
        assert_eq!(reply["id"], 8, "{reply}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "tool must not finish"
        );

        // A cancellation for an unknown id is ignored.
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
        )
        .await;
        send(&mut w, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#).await;
        assert_eq!(next_json(&mut lines).await["id"], 9);
        tokio::io::AsyncWriteExt::shutdown(&mut w).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("run_io ends at EOF")
            .unwrap()
            .unwrap();
    }

    /// A request cancelled while queued behind another is skipped with no
    /// response when its turn comes.
    #[tokio::test]
    async fn stdio_cancellation_skips_a_queued_request() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut w, mut lines, task) = stdio(Arc::clone(&done));
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"slow"}}"#,
        )
        .await;
        // Queued behind the slow call.
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"steps"}}"#,
        )
        .await;
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":"q","method":"tools/list"}"#,
        )
        .await;
        send(&mut w, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        for id in ["8", "\"q\"", "7"] {
            send(
                &mut w,
                &format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{id}}}}}"#
                ),
            )
            .await;
        }
        // Neither 7 (running), 8 nor "q" (queued) gets a response.
        let reply = next_json(&mut lines).await;
        assert_eq!(reply["id"], 9, "{reply}");

        // The cancellation was consumed: a later request with id 8 runs.
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"steps"}}"#,
        )
        .await;
        assert_eq!(next_json(&mut lines).await["id"], 8);
        tokio::io::AsyncWriteExt::shutdown(&mut w).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("run_io ends at EOF")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_progress_notifications_precede_the_response() {
        let (mut w, mut lines, task) = stdio(Arc::default());
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"steps","_meta":{"progressToken":"p1"}}}"#,
        )
        .await;
        let mut progress = Vec::new();
        let response = loop {
            let msg = next_json(&mut lines).await;
            if msg["method"] == "notifications/progress" {
                assert_eq!(msg["params"]["progressToken"], "p1");
                assert_eq!(msg["params"]["total"], 3.0);
                progress.push(msg["params"]["progress"].as_f64().unwrap());
            } else {
                break msg;
            }
        };
        assert_eq!(progress, vec![1.0, 2.0, 3.0]);
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["structuredContent"]["steps"], 3);

        // Without a token: no notifications, just the response.
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"steps"}}"#,
        )
        .await;
        let response = next_json(&mut lines).await;
        assert_eq!(response["id"], 2, "{response}");
        tokio::io::AsyncWriteExt::shutdown(&mut w).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("run_io ends at EOF")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn handle_line_in_cancels_from_another_task() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Slow {
            done: Arc::clone(&done),
        }));
        let server = Arc::new(McpServer::new(reg));
        let session = Session::new();
        let call = {
            let (server, session) = (Arc::clone(&server), session.clone());
            tokio::spawn(async move {
                server
                    .handle_line_in(
                        r#"{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"name":"slow"}}"#,
                        &session,
                        None,
                    )
                    .await
            })
        };
        while session.in_flight() == 0 {
            tokio::task::yield_now().await;
        }
        let cancel =
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"a"}}"#;
        assert!(server
            .handle_line_in(cancel, &session, None)
            .await
            .is_none());
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        assert!(reply.is_none(), "a cancelled request gets no response");
        assert_eq!(session.in_flight(), 0);
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
    }
}
