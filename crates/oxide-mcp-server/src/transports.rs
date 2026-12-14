//! Optional network transports for [`crate::server::McpServer`]:
//! SSE and WebSocket.
//!
//! Enable via Cargo features:
//! * `sse` — HTTP + Server-Sent Events transport as defined by MCP
//!   2024-11-05. Later revisions deprecate it in favour of "Streamable
//!   HTTP", which this crate does not implement (see
//!   `docs/mcp-conformance.md`).
//! * `websocket` — WebSocket transport. Not a transport the MCP
//!   specification defines; one JSON-RPC message per text frame.
//!
//! Both transports share the purely-functional
//! [`crate::server::McpServer::handle_line`] core.
//!
//! # Access control
//!
//! A network transport lets anything that can reach the port call tools, and
//! a web page open in a browser on the same machine can reach `127.0.0.1`.
//! Both transports therefore apply the rules in [`TransportOptions`]:
//!
//! * **Bind address.** Only loopback addresses are accepted unless
//!   [`TransportOptions::allow_non_loopback`] is set.
//! * **`Origin` header.** Browsers attach it to cross-site requests and to
//!   every WebSocket handshake. A request with an `Origin` is refused (403)
//!   unless the origin is a loopback one (`http(s)://localhost`,
//!   `127.0.0.1` or `[::1]`, any port) or was added with
//!   [`TransportOptions::allow_origin`]. A request without an `Origin`
//!   (command-line and SDK clients) is let through.
//! * **Bearer token (optional).** With [`TransportOptions::bearer_token`]
//!   set, every request must carry `Authorization: Bearer <token>` or it is
//!   refused (401). The comparison takes the same time whatever the input.
//!   Browser WebSocket clients cannot set this header.
//!
//! Without a token, any local process can still call tools; the `Origin`
//! rule only keeps web pages out. Neither transport does TLS, so a token
//! sent to a non-loopback address travels in clear text.

// `TransportOptions` only exists with a transport feature, so the links
// above cannot resolve in a build without one.
#![cfg_attr(
    not(any(feature = "sse", feature = "websocket")),
    allow(rustdoc::broken_intra_doc_links)
)]

#[cfg(any(feature = "sse", feature = "websocket"))]
use std::sync::Arc;

#[cfg(any(feature = "sse", feature = "websocket"))]
use crate::{error::Result, server::McpServer};

// ---------------------------------------------------------------------------
// Access control shared by both transports
// ---------------------------------------------------------------------------

/// Access rules for the network transports. See the [module docs](self).
///
/// The default is the strict setting: loopback bind only, loopback origins
/// only, no token.
#[cfg(any(feature = "sse", feature = "websocket"))]
#[derive(Clone, Default)]
pub struct TransportOptions {
    bearer_token: Option<String>,
    allowed_origins: Vec<String>,
    allow_non_loopback: bool,
}

#[cfg(any(feature = "sse", feature = "websocket"))]
impl std::fmt::Debug for TransportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportOptions")
            .field("bearer_token", &self.bearer_token.as_ref().map(|_| "<set>"))
            .field("allowed_origins", &self.allowed_origins)
            .field("allow_non_loopback", &self.allow_non_loopback)
            .finish()
    }
}

/// Why a request was refused.
#[cfg(any(feature = "sse", feature = "websocket"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Denied {
    /// `Origin` header present and not allowed (HTTP 403).
    Origin,
    /// Bearer token missing or wrong (HTTP 401).
    Token,
}

#[cfg(any(feature = "sse", feature = "websocket"))]
impl Denied {
    fn status(self) -> u16 {
        match self {
            Denied::Origin => 403,
            Denied::Token => 401,
        }
    }
}

#[cfg(any(feature = "sse", feature = "websocket"))]
impl TransportOptions {
    /// Strict defaults: loopback bind only, loopback origins only, no token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Require `Authorization: Bearer <token>` on every request.
    #[must_use]
    pub fn bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Also accept requests whose `Origin` header equals `origin`
    /// (for example `"https://app.example.com"`). Loopback origins are
    /// always accepted.
    #[must_use]
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        self.allowed_origins.push(origin.into());
        self
    }

    /// Allow binding to an address that is not loopback (for example
    /// `0.0.0.0`). Off by default. Set a bearer token when you turn this on.
    #[must_use]
    pub fn allow_non_loopback(mut self, allow: bool) -> Self {
        self.allow_non_loopback = allow;
        self
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        is_loopback_origin(origin)
            || self
                .allowed_origins
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(origin))
    }

    /// Check one request. `origins` holds every `Origin` header value and
    /// `authorization` the `Authorization` header value, if any.
    fn authorize(
        &self,
        origins: &[String],
        authorization: Option<&str>,
    ) -> std::result::Result<(), Denied> {
        if !origins.iter().all(|origin| self.origin_allowed(origin)) {
            return Err(Denied::Origin);
        }
        if let Some(expected) = &self.bearer_token {
            let given = authorization
                .and_then(|value| value.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim());
            match given {
                Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => {}
                _ => return Err(Denied::Token),
            }
        }
        Ok(())
    }

    /// Resolve `addr` and refuse it if any result is not loopback, unless
    /// non-loopback binds were allowed.
    fn bind_addrs(&self, addr: &str) -> Result<Vec<std::net::SocketAddr>> {
        use std::net::ToSocketAddrs;
        let addrs: Vec<_> = addr.to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(anyhow::anyhow!("`{addr}` did not resolve to an address").into());
        }
        if !self.allow_non_loopback && !addrs.iter().all(|a| a.ip().is_loopback()) {
            return Err(anyhow::anyhow!(
                "refusing to bind `{addr}`: not a loopback address \
                 (set TransportOptions::allow_non_loopback(true) to allow it)"
            )
            .into());
        }
        Ok(addrs)
    }
}

/// True for `http(s)://localhost`, `127.0.0.1` or `[::1]`, with or without
/// a port. Anything else, including the opaque origin `null`, is false.
#[cfg(any(feature = "sse", feature = "websocket"))]
fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        match v6.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, after)) => match after.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                // Text after `]` that is not a port, e.g. `[::1]evil.example`.
                None => return false,
            },
            None => return false,
        }
    } else {
        match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    };
    let port_ok = match port {
        None => true,
        Some(p) => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
    };
    port_ok && matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Compare two byte strings without stopping at the first difference. The
/// time taken depends on the lengths only, not on where they differ.
#[cfg(any(feature = "sse", feature = "websocket"))]
fn constant_time_eq(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = given.len() ^ expected.len();
    for (i, byte) in expected.iter().enumerate() {
        // Index `given` modulo its length so the loop always runs
        // `expected.len()` times.
        let other = if given.is_empty() {
            0
        } else {
            given[i % given.len()]
        };
        diff |= usize::from(byte ^ other);
    }
    std::hint::black_box(diff) == 0
}

// ---------------------------------------------------------------------------
// SSE transport
// ---------------------------------------------------------------------------

/// Serve MCP over HTTP / Server-Sent Events on `addr` with the default
/// (strict) [`TransportOptions`]. See [`run_sse_with`].
#[cfg(feature = "sse")]
pub async fn run_sse(server: Arc<McpServer>, addr: &str) -> Result<()> {
    run_sse_with(server, addr, TransportOptions::default()).await
}

/// Serve MCP over HTTP / Server-Sent Events on `addr`.
///
/// Exposes two HTTP routes:
/// * `GET /sse` — client opens a persistent SSE connection; server immediately
///   emits `event: endpoint` with the POST URL for this session.
/// * `POST /message?session_id=<id>` — client sends a JSON-RPC request;
///   server replies via the matching SSE stream. A POST for a session that
///   is not open is refused with 404 and nothing is run.
///
/// Both routes apply the access rules in `options`. A session is forgotten
/// as soon as its SSE stream is closed.
#[cfg(feature = "sse")]
pub async fn run_sse_with(
    server: Arc<McpServer>,
    addr: &str,
    options: TransportOptions,
) -> Result<()> {
    use std::collections::HashMap;
    use std::convert::Infallible;
    use std::sync::Mutex;

    use axum::{
        body::Bytes,
        extract::{Query, State},
        http::{header, HeaderMap, StatusCode},
        response::sse::{Event, KeepAlive, Sse},
        routing::{get, post},
        Router,
    };
    use tokio::sync::mpsc;

    type Sessions = Arc<Mutex<HashMap<String, mpsc::Sender<String>>>>;

    fn lock(
        sessions: &Sessions,
    ) -> std::sync::MutexGuard<'_, HashMap<String, mpsc::Sender<String>>> {
        sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Removes the session from the map when the SSE stream is dropped.
    struct SessionGuard {
        sessions: Sessions,
        id: String,
    }

    impl Drop for SessionGuard {
        fn drop(&mut self) {
            lock(&self.sessions).remove(&self.id);
        }
    }

    #[derive(Clone)]
    struct SseState {
        server: Arc<McpServer>,
        sessions: Sessions,
        options: Arc<TransportOptions>,
    }

    #[derive(serde::Deserialize)]
    struct SessionParam {
        session_id: String,
    }

    fn authorize(
        options: &TransportOptions,
        headers: &HeaderMap,
    ) -> std::result::Result<(), StatusCode> {
        let origins: Vec<String> = headers
            .get_all(header::ORIGIN)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        options
            .authorize(&origins, authorization)
            .map_err(|denied| {
                StatusCode::from_u16(denied.status()).unwrap_or(StatusCode::FORBIDDEN)
            })
    }

    async fn sse_endpoint(
        State(state): State<SseState>,
        headers: HeaderMap,
    ) -> std::result::Result<
        Sse<impl futures::Stream<Item = std::result::Result<Event, Infallible>> + Send>,
        StatusCode,
    > {
        authorize(&state.options, &headers)?;

        let session_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = mpsc::channel::<String>(64);
        lock(&state.sessions).insert(session_id.clone(), tx);
        let guard = SessionGuard {
            sessions: Arc::clone(&state.sessions),
            id: session_id.clone(),
        };

        // Build a stream: first event tells the client where to POST; then
        // relay everything written to the channel. The guard lives in the
        // stream state, so closing the stream removes the session.
        let stream = futures::stream::unfold(
            (Some(session_id), rx, guard),
            |(maybe_init, mut rx, guard)| async move {
                if let Some(sid) = maybe_init {
                    let event = Ok(Event::default()
                        .event("endpoint")
                        .data(format!("/message?session_id={sid}")));
                    return Some((event, (None, rx, guard)));
                }
                rx.recv().await.map(|data| {
                    let event = Ok(Event::default().event("message").data(data));
                    (event, (None, rx, guard))
                })
            },
        );

        Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
    }

    async fn post_message(
        State(state): State<SseState>,
        Query(params): Query<SessionParam>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        if let Err(status) = authorize(&state.options, &headers) {
            return status;
        }
        // Look the session up before running anything.
        let Some(tx) = lock(&state.sessions).get(&params.session_id).cloned() else {
            return StatusCode::NOT_FOUND;
        };
        let line = String::from_utf8_lossy(&body).into_owned();
        if let Some(resp) = state.server.handle_line(&line).await {
            let _ = tx.try_send(resp);
        }
        StatusCode::ACCEPTED
    }

    let addrs = options.bind_addrs(addr)?;
    let state = SseState {
        server,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        options: Arc::new(options),
    };

    let app = Router::new()
        .route("/sse", get(sse_endpoint))
        .route("/message", post(post_message))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addrs[..]).await?;
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// WebSocket transport
// ---------------------------------------------------------------------------

/// Serve MCP over WebSocket on `addr` with the default (strict)
/// [`TransportOptions`]. See [`run_websocket_with`].
#[cfg(feature = "websocket")]
pub async fn run_websocket(server: Arc<McpServer>, addr: &str) -> Result<()> {
    run_websocket_with(server, addr, TransportOptions::default()).await
}

/// Serve MCP over WebSocket on `addr`.
///
/// Each text frame is treated as one JSON-RPC request line. The server writes
/// the JSON-RPC response back as a text frame. Notifications (no `id`) produce
/// no frame. Binary / Ping / Pong frames are silently ignored.
///
/// The access rules in `options` are checked during the handshake; a refused
/// handshake gets an HTTP 403 or 401 and no WebSocket is opened.
#[cfg(feature = "websocket")]
pub async fn run_websocket_with(
    server: Arc<McpServer>,
    addr: &str,
    options: TransportOptions,
) -> Result<()> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::{header, StatusCode};
    use tokio_tungstenite::tungstenite::Message;

    // Bind with address reuse to avoid transient bind failures in tests
    let addrs = options.bind_addrs(addr)?;
    let std_listener = std::net::TcpListener::bind(&addrs[..])?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    let options = Arc::new(options);

    loop {
        let (stream, peer_addr) = listener.accept().await?;
        let server = Arc::clone(&server);
        let options = Arc::clone(&options);
        tokio::spawn(async move {
            let check = |req: &Request, resp: Response| {
                let origins: Vec<String> = req
                    .headers()
                    .get_all(header::ORIGIN)
                    .iter()
                    .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                    .collect();
                let authorization = req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                match options.authorize(&origins, authorization) {
                    Ok(()) => Ok(resp),
                    Err(denied) => {
                        let mut refuse = ErrorResponse::new(Some("request refused".into()));
                        *refuse.status_mut() =
                            StatusCode::from_u16(denied.status()).unwrap_or(StatusCode::FORBIDDEN);
                        Err(refuse)
                    }
                }
            };
            match tokio_tungstenite::accept_hdr_async(stream, check).await {
                Ok(ws_stream) => {
                    let (mut sink, mut source) = ws_stream.split();
                    while let Some(msg) = source.next().await {
                        match msg {
                            Ok(Message::Text(text)) => {
                                let line: &str = &text;
                                if let Some(response) = server.handle_line(line).await {
                                    if let Err(e) = sink.send(Message::Text(response)).await {
                                        tracing::warn!(%peer_addr, "ws send error: {e}");
                                        break;
                                    }
                                }
                            }
                            Ok(Message::Close(_)) | Err(_) => break,
                            _ => {}
                        }
                    }
                }
                Err(e) => tracing::warn!(%peer_addr, "ws handshake error: {e}"),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "sse", feature = "websocket"))]
    use std::sync::Arc;

    #[cfg(any(feature = "sse", feature = "websocket"))]
    use crate::server::McpServer;
    #[cfg(any(feature = "sse", feature = "websocket"))]
    use crate::tool::{Tool, ToolDescriptor, ToolInputSchema, ToolRegistry};
    #[cfg(any(feature = "sse", feature = "websocket"))]
    use async_trait::async_trait;

    #[cfg(any(feature = "sse", feature = "websocket"))]
    struct EchoTool;

    #[cfg(any(feature = "sse", feature = "websocket"))]
    #[async_trait]
    impl Tool for EchoTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "echo".into(),
                description: "echo".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(&self, args: serde_json::Value) -> crate::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "echoed": args }))
        }
    }

    #[cfg(any(feature = "sse", feature = "websocket"))]
    fn test_server() -> Arc<McpServer> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        Arc::new(McpServer::new(reg))
    }

    // -----------------------------------------------------------------------
    // WebSocket roundtrip
    // -----------------------------------------------------------------------

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_initialize_roundtrip() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let server = test_server();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // run_websocket will rebind

        let addr_str = addr.to_string();
        let server_clone = Arc::clone(&server);
        tokio::spawn(async move {
            server_clone.run_websocket(&addr_str).await.ok();
        });

        // let server start
        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;

        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("ws connect");
        let (mut sink, mut source) = ws.split();

        sink.send(Message::Text(
            r#"{"jsonrpc":"2.0","method":"initialize","id":1}"#.to_owned(),
        ))
        .await
        .unwrap();

        let msg = source.next().await.unwrap().unwrap();
        if let Message::Text(text) = msg {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["result"]["serverInfo"]["name"], "oxide-mcp-server");
        } else {
            panic!("expected text frame, got {msg:?}");
        }
    }

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_tools_call_roundtrip() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let server = test_server();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let addr_str = addr.to_string();
        let server_clone = Arc::clone(&server);
        tokio::spawn(async move {
            server_clone.run_websocket(&addr_str).await.ok();
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;

        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (mut sink, mut source) = ws.split();

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 2,
            "params": { "name": "echo", "arguments": { "ping": "pong" } }
        });
        sink.send(Message::Text(req.to_string())).await.unwrap();

        let msg = source.next().await.unwrap().unwrap();
        if let Message::Text(text) = msg {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["result"]["structuredContent"]["echoed"]["ping"], "pong");
        } else {
            panic!("expected text frame");
        }
    }

    // -----------------------------------------------------------------------
    // SSE: verify HTTP routes exist and return correct content-type
    // -----------------------------------------------------------------------

    #[cfg(feature = "sse")]
    #[tokio::test]
    async fn sse_get_returns_event_stream_content_type() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = test_server();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let addr_str = addr.to_string();
        let server_clone = Arc::clone(&server);
        tokio::spawn(async move {
            server_clone.run_sse(&addr_str).await.ok();
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"GET /sse HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

        // Read enough to see the HTTP response headers.
        let mut buf = vec![0u8; 2048];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
            .await
            .expect("read timeout")
            .unwrap();

        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(
            response.contains("text/event-stream"),
            "expected text/event-stream, got:\n{response}"
        );
        // First SSE event must carry the endpoint path.
        // (May arrive in same read or need another tick — use contains on full buffer)
        // Just verify headers for now; E2E POST→SSE tested manually / integration.
        assert!(response.starts_with("HTTP/1.1 200"), "got:\n{response}");
    }

    // -----------------------------------------------------------------------
    // Access control (S-02) and session cleanup (S-17)
    // -----------------------------------------------------------------------

    #[cfg(any(feature = "sse", feature = "websocket"))]
    use super::{constant_time_eq, is_loopback_origin, Denied, TransportOptions};

    #[cfg(any(feature = "sse", feature = "websocket"))]
    #[test]
    fn origin_rules() {
        for ok in [
            "http://localhost",
            "http://localhost:3000",
            "https://LOCALHOST:8443",
            "http://127.0.0.1:5173",
            "http://[::1]:80",
        ] {
            assert!(is_loopback_origin(ok), "{ok}");
        }
        for bad in [
            "null",
            "",
            "http://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://localhost:80@evil.example",
            "http://evil.example/localhost",
            "file://localhost",
            "http://[::1",
            "http://[::1]evil.example",
            "http://[::1]:",
        ] {
            assert!(!is_loopback_origin(bad), "{bad}");
        }

        let opts = TransportOptions::new().allow_origin("https://app.example.com");
        let one = |o: &str| vec![o.to_string()];
        assert_eq!(opts.authorize(&[], None), Ok(()));
        assert_eq!(
            opts.authorize(&one("https://app.example.com"), None),
            Ok(())
        );
        assert_eq!(
            opts.authorize(&one("https://evil.example"), None),
            Err(Denied::Origin)
        );
        // Every Origin value must pass.
        let two = vec!["http://localhost".to_string(), "http://evil.example".into()];
        assert_eq!(opts.authorize(&two, None), Err(Denied::Origin));
    }

    #[cfg(any(feature = "sse", feature = "websocket"))]
    #[test]
    fn bearer_token_rules() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secreT", b"secret"));
        assert!(!constant_time_eq(b"secretsecret", b"secret"));
        assert!(!constant_time_eq(b"", b"secret"));
        assert!(!constant_time_eq(b"s", b""));

        let opts = TransportOptions::new().bearer_token("secret");
        assert_eq!(opts.authorize(&[], Some("Bearer secret")), Ok(()));
        assert_eq!(opts.authorize(&[], Some("bearer secret")), Ok(()));
        assert_eq!(opts.authorize(&[], None), Err(Denied::Token));
        assert_eq!(
            opts.authorize(&[], Some("Bearer wrong")),
            Err(Denied::Token)
        );
        assert_eq!(opts.authorize(&[], Some("secret")), Err(Denied::Token));
        assert_eq!(
            opts.authorize(&[], Some("Basic secret")),
            Err(Denied::Token)
        );
        // The token does not show up in debug output.
        assert!(!format!("{opts:?}").contains("secret"));
    }

    #[cfg(any(feature = "sse", feature = "websocket"))]
    #[test]
    fn bind_is_loopback_only_by_default() {
        let strict = TransportOptions::new();
        assert!(strict.bind_addrs("127.0.0.1:0").is_ok());
        assert!(strict.bind_addrs("[::1]:0").is_ok());
        let err = strict.bind_addrs("0.0.0.0:0").unwrap_err();
        assert!(err.to_string().contains("loopback"), "{err}");
        let open = TransportOptions::new().allow_non_loopback(true);
        assert!(open.bind_addrs("0.0.0.0:0").is_ok());
    }

    #[cfg(feature = "websocket")]
    async fn start_ws(options: TransportOptions) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let server = test_server();
        tokio::spawn(async move {
            server
                .run_websocket_with(&addr.to_string(), options)
                .await
                .ok();
        });
        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;
        addr
    }

    #[cfg(feature = "websocket")]
    async fn ws_connect_status(addr: std::net::SocketAddr, headers: &[(&str, &str)]) -> u16 {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
        use tokio_tungstenite::tungstenite::Error;

        let mut req = format!("ws://{addr}").into_client_request().unwrap();
        for (name, value) in headers {
            req.headers_mut().insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        match tokio_tungstenite::connect_async(req).await {
            Ok((_, resp)) => resp.status().as_u16(),
            Err(Error::Http(resp)) => resp.status().as_u16(),
            Err(other) => panic!("unexpected ws error: {other}"),
        }
    }

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_checks_origin_and_token() {
        let addr = start_ws(TransportOptions::new()).await;
        assert_eq!(ws_connect_status(addr, &[]).await, 101);
        let local = [("origin", "http://localhost:3000")];
        assert_eq!(ws_connect_status(addr, &local).await, 101);
        let evil = [("origin", "https://evil.example")];
        assert_eq!(ws_connect_status(addr, &evil).await, 403);

        let addr = start_ws(TransportOptions::new().bearer_token("s3cret")).await;
        assert_eq!(ws_connect_status(addr, &[]).await, 401);
        let wrong = [("authorization", "Bearer nope")];
        assert_eq!(ws_connect_status(addr, &wrong).await, 401);
        let right = [("authorization", "Bearer s3cret")];
        assert_eq!(ws_connect_status(addr, &right).await, 101);
    }

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_refuses_non_loopback_bind_by_default() {
        let err = test_server().run_websocket("0.0.0.0:0").await.unwrap_err();
        assert!(err.to_string().contains("loopback"), "{err}");
    }

    #[cfg(feature = "sse")]
    async fn start_sse(options: TransportOptions) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let server = test_server();
        tokio::spawn(async move {
            server.run_sse_with(&addr.to_string(), options).await.ok();
        });
        tokio::time::sleep(tokio::time::Duration::from_millis(30)).await;
        addr
    }

    /// Send one HTTP/1.1 request and return the status code.
    #[cfg(feature = "sse")]
    async fn http_status(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 64];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
            .await
            .expect("read timeout")
            .unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        head.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Open `GET /sse` and return the stream plus the POST path it announced.
    #[cfg(feature = "sse")]
    async fn open_sse(addr: std::net::SocketAddr) -> (tokio::net::TcpStream, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut seen = String::new();
        let mut buf = vec![0u8; 2048];
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("read timeout")
                .unwrap();
            assert!(n > 0, "stream closed early: {seen}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            if let Some(at) = seen.find("/message?session_id=") {
                if let Some(len) = seen[at..].find(['\r', '\n']) {
                    return (stream, seen[at..at + len].to_string());
                }
            }
        }
    }

    #[cfg(feature = "sse")]
    #[tokio::test]
    async fn sse_checks_origin_and_token() {
        let ping = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        let evil = [("Origin", "https://evil.example")];
        let local = [("Origin", "http://127.0.0.1:8080")];

        let addr = start_sse(TransportOptions::new()).await;
        assert_eq!(http_status(addr, "GET", "/sse", &evil, "").await, 403);
        let (_stream, path) = open_sse(addr).await;
        assert_eq!(http_status(addr, "POST", &path, &evil, ping).await, 403);
        assert_eq!(http_status(addr, "POST", &path, &local, ping).await, 202);
        assert_eq!(http_status(addr, "POST", &path, &[], ping).await, 202);

        let addr = start_sse(TransportOptions::new().bearer_token("s3cret")).await;
        assert_eq!(http_status(addr, "GET", "/sse", &[], "").await, 401);
        let wrong = [("Authorization", "Bearer nope")];
        assert_eq!(http_status(addr, "GET", "/sse", &wrong, "").await, 401);
        let right = [("Authorization", "Bearer s3cret")];
        assert_eq!(http_status(addr, "GET", "/sse", &right, "").await, 200);
    }

    #[cfg(feature = "sse")]
    #[tokio::test]
    async fn sse_post_needs_an_open_session_and_sessions_are_removed() {
        let ping = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        let addr = start_sse(TransportOptions::new()).await;

        // Unknown session: refused, nothing is run.
        let unknown = "/message?session_id=anything";
        assert_eq!(http_status(addr, "POST", unknown, &[], ping).await, 404);

        let (stream, path) = open_sse(addr).await;
        assert_eq!(http_status(addr, "POST", &path, &[], ping).await, 202);

        // Closing the stream removes the session (S-17).
        drop(stream);
        let mut status = 0;
        for _ in 0..100 {
            status = http_status(addr, "POST", &path, &[], ping).await;
            if status == 404 {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
        assert_eq!(status, 404, "session still present after the stream closed");
    }
}
