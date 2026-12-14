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

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::Result;
use crate::rpc::{codes, JsonRpcError, JsonRpcResponse, RpcId};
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

/// What a request produces: a response, or (for `subscriptions/listen`) a
/// notification with the response left open.
enum Outcome {
    Result(Value),
    Notification(Value),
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
                    if let Some(reply) = self.handle_message(item).await {
                        replies.push(reply);
                    }
                }
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            single => self.handle_message(single).await,
        };
        reply.map(|v| v.to_string())
    }

    /// Handle one JSON-RPC message (request, notification or response).
    async fn handle_message(&self, message: Value) -> Option<Value> {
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
            return None;
        };

        let params = match message.remove("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(p)) => p,
            Some(_) => {
                let failure = Failure::new(codes::INVALID_PARAMS, "`params` must be an object");
                return Some(failure.into_response(id));
            }
        };

        match self.dispatch(&method, &params, &id).await {
            Ok(Outcome::Result(result)) => {
                serde_json::to_value(JsonRpcResponse::ok(id, result)).ok()
            }
            Ok(Outcome::Notification(notification)) => Some(notification),
            Err(failure) => Some(failure.into_response(id)),
        }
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

            ("tools/call", _) => self.call_tool(era, params).await,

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

        let mut result = Map::new();
        match tool.invoke(arguments).await {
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

    /// Synchronous entry point used by the stdio loop in `main.rs`.
    pub async fn run_io<R, W>(&self, reader: R, mut writer: W) -> Result<()>
    where
        R: tokio::io::AsyncBufRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let mut lines = reader.lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            if let Some(response) = self.handle_line(&line).await {
                writer.write_all(response.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
        }
        Ok(())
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
}
