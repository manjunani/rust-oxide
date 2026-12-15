//! Optional network transports for [`crate::server::McpServer`]:
//! Streamable HTTP, SSE and WebSocket.
//!
//! Enable via Cargo features:
//! * `streamable-http` — the **Streamable HTTP** transport of MCP revisions
//!   `2025-03-26` and later: one endpoint ([`MCP_ENDPOINT`], `/mcp`) taking
//!   `POST` (JSON-RPC in, JSON or an SSE stream out) and `DELETE` (end the
//!   session), with `Mcp-Session-Id` sessions. See
//!   [`run_streamable_http_with`].
//! * `sse` — HTTP + Server-Sent Events transport as defined by MCP
//!   2024-11-05. Later revisions deprecate it in favour of Streamable HTTP.
//! * `websocket` — WebSocket transport. Not a transport the MCP
//!   specification defines; one JSON-RPC message per text frame.
//! * `tls` — serve any of the above over TLS (rustls); see
//!   [`TransportOptions::tls`].
//!
//! All of them share the [`crate::server::McpServer::handle_line`] core.
//!
//! # Access control
//!
//! A network transport lets anything that can reach the port call tools, and
//! a web page open in a browser on the same machine can reach `127.0.0.1`.
//! Every transport therefore applies the rules in [`TransportOptions`]:
//!
//! * **Bind address.** Only loopback addresses are accepted unless
//!   [`TransportOptions::allow_non_loopback`] is set.
//! * **`Host` header (DNS rebinding).** A web page can make its own domain
//!   name resolve to `127.0.0.1`; the browser then sends that name in the
//!   `Host` header, and treats the response as same-origin. Every request
//!   must carry a `Host` whose name (port ignored, case ignored) is
//!   `localhost`, `127.0.0.1` or `[::1]`, the host part of the address the
//!   server was started on (unless that is `0.0.0.0` / `[::]`), or a name
//!   added with [`TransportOptions::allow_host`]. Anything else, or no
//!   `Host`, is refused with 403. A server reached under a public name must
//!   list that name.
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
//! Without a token, any local process can still call tools; the `Host` and
//! `Origin` rules only keep web pages out.
//!
//! # TLS
//!
//! With the `tls` feature, [`TransportOptions::tls`] (or
//! [`TransportOptions::tls_pem_files`]) makes the transport accept only TLS
//! connections (HTTP/1.1 over TLS, `wss://` for WebSocket). The TLS
//! handshake must finish within 10 seconds. Without it, traffic (and a bearer
//! token) travels in clear text, so set it, or put a TLS proxy in front,
//! whenever the server listens on a non-loopback address. Client
//! certificates are not requested by [`tls_server_config`]; pass your own
//! [`rustls::ServerConfig`] for that.

// The items linked above exist only with their features, so the links
// cannot all resolve unless every feature is on.
#![cfg_attr(
    not(all(
        feature = "sse",
        feature = "websocket",
        feature = "streamable-http",
        feature = "tls"
    )),
    allow(rustdoc::broken_intra_doc_links)
)]

#[cfg(any(feature = "sse", feature = "websocket", feature = "tls"))]
use std::sync::Arc;

#[cfg(any(
    feature = "sse",
    feature = "websocket",
    feature = "streamable-http",
    feature = "tls"
))]
use crate::error::Result;
#[cfg(any(feature = "sse", feature = "websocket"))]
use crate::server::McpServer;

#[cfg(feature = "streamable-http")]
pub mod streamable_http;
#[cfg(feature = "streamable-http")]
pub use streamable_http::{
    run_streamable_http, run_streamable_http_with, MAX_SESSIONS, MCP_ENDPOINT,
    PROTOCOL_VERSION_HEADER, SESSION_HEADER,
};

/// How long a Streamable HTTP session may stay unused by default before it
/// is dropped (see [`TransportOptions::session_idle_timeout`]).
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
pub const DEFAULT_SESSION_IDLE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// Re-export of the `rustls` crate the `tls` feature uses, so callers can
/// build a [`rustls::ServerConfig`] with the same version.
#[cfg(feature = "tls")]
pub use rustls;

/// How long a client has to finish the TLS handshake.
#[cfg(feature = "tls")]
pub const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Access control shared by both transports
// ---------------------------------------------------------------------------

/// Access rules for the network transports. See the [module docs](self).
///
/// The default is the strict setting: loopback bind only, loopback hosts
/// and origins only, no token, no TLS.
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
#[derive(Clone, Default)]
pub struct TransportOptions {
    bearer_token: Option<String>,
    allowed_origins: Vec<String>,
    allowed_hosts: Vec<String>,
    bound_host: Option<String>,
    allow_non_loopback: bool,
    session_idle_timeout: Option<std::time::Duration>,
    #[cfg(feature = "tls")]
    tls: Option<Arc<rustls::ServerConfig>>,
}

#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
impl std::fmt::Debug for TransportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportOptions")
            .field("bearer_token", &self.bearer_token.as_ref().map(|_| "<set>"))
            .field("allowed_origins", &self.allowed_origins)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("bound_host", &self.bound_host)
            .field("allow_non_loopback", &self.allow_non_loopback)
            .field("session_idle_timeout", &self.session_idle_timeout)
            .field("tls", &self.tls_enabled())
            .finish()
    }
}

/// Why a request was refused.
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Denied {
    /// `Host` header missing or not one of the server's names (HTTP 403).
    Host,
    /// `Origin` header present and not allowed (HTTP 403).
    Origin,
    /// Bearer token missing or wrong (HTTP 401).
    Token,
}

#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
impl Denied {
    fn status(self) -> u16 {
        match self {
            Denied::Host | Denied::Origin => 403,
            Denied::Token => 401,
        }
    }
}

#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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

    /// Also accept requests whose `Host` header names `host` (for example
    /// `"mcp.example.com"`; a port, if given, is ignored, and so is case).
    /// `localhost`, `127.0.0.1`, `[::1]` and the host part of the bind
    /// address are always accepted.
    #[must_use]
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_hosts.push(host.into());
        self
    }

    /// Serve TLS only, with `config` (HTTP/1.1 over TLS, or `wss://` for
    /// the WebSocket transport). Requires the `tls` feature. For HTTP
    /// transports the config should offer the ALPN protocol `http/1.1` or
    /// none; [`tls_server_config`] sets that up.
    #[cfg(feature = "tls")]
    #[must_use]
    pub fn tls(mut self, config: rustls::ServerConfig) -> Self {
        self.tls = Some(Arc::new(config));
        self
    }

    /// Serve TLS only, with a PEM certificate chain and private key read
    /// from files (see [`tls_server_config`]). Requires the `tls` feature.
    #[cfg(feature = "tls")]
    pub fn tls_pem_files(
        self,
        cert_path: impl AsRef<std::path::Path>,
        key_path: impl AsRef<std::path::Path>,
    ) -> Result<Self> {
        let cert = std::fs::read(cert_path.as_ref())?;
        let key = std::fs::read(key_path.as_ref())?;
        Ok(self.tls(tls_server_config(&cert, &key)?))
    }

    /// Whether TLS is configured.
    pub fn tls_enabled(&self) -> bool {
        #[cfg(feature = "tls")]
        {
            self.tls.is_some()
        }
        #[cfg(not(feature = "tls"))]
        {
            false
        }
    }

    /// Remember the host part of the bind address as an accepted `Host`
    /// (not for the wildcard addresses `0.0.0.0` and `[::]`).
    fn with_bound_host(mut self, addr: &str) -> Self {
        self.bound_host = host_name(addr).filter(|h| h != "0.0.0.0" && h != "::");
        self
    }

    /// Check the `Host` header value (`None` when the request has none).
    fn check_host(&self, host: Option<&str>) -> std::result::Result<(), Denied> {
        let Some(name) = host.and_then(host_name) else {
            return Err(Denied::Host);
        };
        let allowed = matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
            || self.bound_host.as_deref() == Some(name.as_str())
            || self
                .allowed_hosts
                .iter()
                .filter_map(|h| host_name(h))
                .any(|h| h == name);
        if allowed {
            Ok(())
        } else {
            Err(Denied::Host)
        }
    }

    /// Check one request: `Host`, then `Origin`, then the bearer token.
    fn admit(
        &self,
        host: Option<&str>,
        origins: &[String],
        authorization: Option<&str>,
    ) -> std::result::Result<(), Denied> {
        self.check_host(host)?;
        self.authorize(origins, authorization)
    }

    /// Allow binding to an address that is not loopback (for example
    /// `0.0.0.0`). Off by default. Set a bearer token when you turn this on.
    #[must_use]
    pub fn allow_non_loopback(mut self, allow: bool) -> Self {
        self.allow_non_loopback = allow;
        self
    }

    /// How long a Streamable HTTP session may stay unused before it is
    /// dropped (default [`DEFAULT_SESSION_IDLE_TIMEOUT`], 30 minutes). A
    /// session with a request still running is never dropped. Only the
    /// Streamable HTTP transport has sessions; the others ignore this.
    #[must_use]
    pub fn session_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.session_idle_timeout = Some(timeout);
        self
    }

    /// The idle timeout in effect (see [`Self::session_idle_timeout`]).
    pub fn session_idle_timeout_or_default(&self) -> std::time::Duration {
        self.session_idle_timeout
            .unwrap_or(DEFAULT_SESSION_IDLE_TIMEOUT)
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

/// The host name in a `Host` header value or `host:port` address, lower
/// case, without port, brackets or a trailing dot. `None` when the value is
/// not a well-formed host (empty, a bad port, an unbracketed IPv6 address,
/// characters a host name cannot have).
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
fn host_name(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let port_ok = |port: &str| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let host = if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if !(after.is_empty() || after.strip_prefix(':').is_some_and(port_ok)) {
            return None;
        }
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return None;
        }
        host.to_string()
    } else {
        let host = match value.split_once(':') {
            Some((host, port)) if port_ok(port) => host,
            Some(_) => return None,
            None => value.as_str(),
        };
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
        {
            return None;
        }
        host.to_string()
    };
    Some(host)
}

/// Check an axum request's headers against `options` (`Host`, `Origin`,
/// bearer token).
#[cfg(any(feature = "sse", feature = "streamable-http"))]
fn admit_http(
    options: &TransportOptions,
    headers: &axum::http::HeaderMap,
) -> std::result::Result<(), axum::http::StatusCode> {
    use axum::http::{header, StatusCode};
    let hosts: Vec<_> = headers.get_all(header::HOST).iter().collect();
    // Exactly one Host header (HTTP/1.1 requires it).
    let host = match hosts.as_slice() {
        [one] => one.to_str().ok(),
        _ => None,
    };
    let origins: Vec<String> = headers
        .get_all(header::ORIGIN)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect();
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    options
        .admit(host, &origins, authorization)
        .map_err(|denied| StatusCode::from_u16(denied.status()).unwrap_or(StatusCode::FORBIDDEN))
}

/// Build a server-authenticated [`rustls::ServerConfig`] from a PEM
/// certificate chain and a PEM private key (PKCS#8, PKCS#1 or SEC1), with
/// the `aws-lc-rs` provider, safe default protocol versions and the ALPN
/// protocol `http/1.1`. Client certificates are not requested. Requires
/// the `tls` feature.
#[cfg(feature = "tls")]
pub fn tls_server_config(cert_pem: &[u8], key_pem: &[u8]) -> Result<rustls::ServerConfig> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::Cursor::new(cert_pem))
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("tls certificate: {e}"))?;
    if certs.is_empty() {
        return Err(anyhow::anyhow!("tls certificate: no certificate found").into());
    }
    let key = rustls_pemfile::private_key(&mut std::io::Cursor::new(key_pem))
        .map_err(|e| anyhow::anyhow!("tls key: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("tls key: no private key found"))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("tls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| anyhow::anyhow!("tls config: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Serve an axum app on `listener`, over TLS when `options` has a TLS
/// config.
#[cfg(any(feature = "sse", feature = "streamable-http"))]
async fn serve_http(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    options: &TransportOptions,
) -> Result<()> {
    #[cfg(feature = "tls")]
    if let Some(config) = options.tls.clone() {
        return serve_https(listener, app, config).await;
    }
    #[cfg(not(feature = "tls"))]
    let _ = options;
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(())
}

/// The TLS accept loop for axum apps: each connection gets its handshake
/// (bounded by [`TLS_HANDSHAKE_TIMEOUT`]) and is then served as HTTP/1.1.
#[cfg(all(feature = "tls", any(feature = "sse", feature = "streamable-http")))]
async fn serve_https(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    config: Arc<rustls::ServerConfig>,
) -> Result<()> {
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // E.g. out of file descriptors: wait a little and go on.
                tracing::warn!("accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let tls = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await
            {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => return tracing::debug!(%peer, "tls handshake failed: {e}"),
                Err(_) => return tracing::debug!(%peer, "tls handshake timed out"),
            };
            let service = hyper_util::service::TowerToHyperService::new(app);
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                .with_upgrades()
                .await
            {
                tracing::debug!(%peer, "https connection ended: {e}");
            }
        });
    }
}

/// True for `http(s)://localhost`, `127.0.0.1` or `[::1]`, with or without
/// a port. Anything else, including the opaque origin `null`, is false.
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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
#[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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
/// Both routes apply the access rules in `options` (`Host`, `Origin`,
/// bearer token) and use TLS when `options` has it. A session is forgotten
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
        http::{HeaderMap, StatusCode},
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
        admit_http(options, headers)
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

    let options = options.with_bound_host(addr);
    let addrs = options.bind_addrs(addr)?;
    let options = Arc::new(options);
    let state = SseState {
        server,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        options: Arc::clone(&options),
    };

    let app = Router::new()
        .route("/sse", get(sse_endpoint))
        .route("/message", post(post_message))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addrs[..]).await?;
    serve_http(listener, app, &options).await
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
/// The access rules in `options` (`Host`, `Origin`, bearer token) are
/// checked during the handshake; a refused handshake gets an HTTP 403 or 401
/// and no WebSocket is opened. With TLS in `options` only `wss://`
/// connections are accepted.
#[cfg(feature = "websocket")]
pub async fn run_websocket_with(
    server: Arc<McpServer>,
    addr: &str,
    options: TransportOptions,
) -> Result<()> {
    // Bind with address reuse to avoid transient bind failures in tests
    let options = options.with_bound_host(addr);
    let addrs = options.bind_addrs(addr)?;
    let std_listener = std::net::TcpListener::bind(&addrs[..])?;
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    #[cfg(feature = "tls")]
    let acceptor = options.tls.clone().map(tokio_rustls::TlsAcceptor::from);
    let options = Arc::new(options);

    loop {
        let (stream, peer_addr) = listener.accept().await?;
        let server = Arc::clone(&server);
        let options = Arc::clone(&options);
        #[cfg(feature = "tls")]
        if let Some(acceptor) = acceptor.clone() {
            tokio::spawn(async move {
                match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => serve_websocket(tls, peer_addr, server, options).await,
                    Ok(Err(e)) => tracing::debug!(%peer_addr, "tls handshake failed: {e}"),
                    Err(_) => tracing::debug!(%peer_addr, "tls handshake timed out"),
                }
            });
            continue;
        }
        tokio::spawn(serve_websocket(stream, peer_addr, server, options));
    }
}

/// One WebSocket connection: handshake with the access check, then one
/// JSON-RPC message per text frame.
#[cfg(feature = "websocket")]
async fn serve_websocket<S>(
    stream: S,
    peer_addr: std::net::SocketAddr,
    server: Arc<McpServer>,
    options: Arc<TransportOptions>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::{header, StatusCode};
    use tokio_tungstenite::tungstenite::Message;

    let check = |req: &Request, resp: Response| {
        let hosts: Vec<_> = req.headers().get_all(header::HOST).iter().collect();
        let host = match hosts.as_slice() {
            [one] => one.to_str().ok(),
            _ => None,
        };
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
        match options.admit(host, &origins, authorization) {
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
                            if let Err(e) = sink.send(Message::Text(response.into())).await {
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
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    use std::sync::Arc;

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    use crate::server::McpServer;
    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    use crate::tool::{Tool, ToolDescriptor, ToolInputSchema, ToolRegistry};
    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    use async_trait::async_trait;

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    struct EchoTool;

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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
            r#"{"jsonrpc":"2.0","method":"initialize","id":1}"#.into(),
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
        sink.send(Message::Text(req.to_string().into()))
            .await
            .unwrap();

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

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    use super::{constant_time_eq, is_loopback_origin, Denied, TransportOptions};

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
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

        let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
            req.push_str("Host: localhost\r\n");
        }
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

    // -----------------------------------------------------------------------
    // S-27: Host header (DNS rebinding)
    // -----------------------------------------------------------------------

    #[cfg(any(feature = "sse", feature = "websocket", feature = "streamable-http"))]
    #[test]
    fn host_rules() {
        use super::host_name;
        assert_eq!(host_name("LocalHost:8080").as_deref(), Some("localhost"));
        assert_eq!(host_name("[::1]:3000").as_deref(), Some("::1"));
        assert_eq!(host_name("example.com.").as_deref(), Some("example.com"));
        for bad in [
            "",
            "::1",
            "[::1",
            "[::1]x",
            "a b",
            "evil.example:",
            "evil:80:80",
            "a@b",
        ] {
            assert_eq!(host_name(bad), None, "{bad}");
        }

        let strict = TransportOptions::new().with_bound_host("127.0.0.1:0");
        for ok in [
            "localhost",
            "localhost:9",
            "127.0.0.1:3001",
            "[::1]:3001",
            "LOCALHOST",
        ] {
            assert_eq!(strict.check_host(Some(ok)), Ok(()), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:3001",
            "localhost.evil.example",
            "127.0.0.1.nip.io",
            "",
        ] {
            assert_eq!(strict.check_host(Some(bad)), Err(Denied::Host), "{bad}");
        }
        assert_eq!(strict.check_host(None), Err(Denied::Host));

        // Extra names, and the bound host (not the wildcard).
        let named = TransportOptions::new()
            .allow_host("MCP.example.com:443")
            .with_bound_host("10.0.0.5:8080");
        assert_eq!(named.check_host(Some("mcp.example.com")), Ok(()));
        assert_eq!(named.check_host(Some("10.0.0.5:8080")), Ok(()));
        assert_eq!(named.check_host(Some("10.0.0.6")), Err(Denied::Host));
        let wild = TransportOptions::new().with_bound_host("0.0.0.0:8080");
        assert_eq!(wild.check_host(Some("0.0.0.0")), Err(Denied::Host));

        // Host is checked before Origin and token.
        assert_eq!(
            strict.admit(Some("evil.example"), &[], None),
            Err(Denied::Host)
        );
        assert_eq!(strict.admit(Some("localhost"), &[], None), Ok(()));
    }

    #[cfg(feature = "sse")]
    #[tokio::test]
    async fn sse_checks_host() {
        let addr = start_sse(TransportOptions::new()).await;
        let evil = [("Host", "evil.example")];
        assert_eq!(http_status(addr, "GET", "/sse", &evil, "").await, 403);
        let port = format!("127.0.0.1:{}", addr.port());
        let (_stream, path) = open_sse(addr).await;
        let ping = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        assert_eq!(http_status(addr, "POST", &path, &evil, ping).await, 403);
        let good = [("Host", port.as_str())];
        assert_eq!(http_status(addr, "POST", &path, &good, ping).await, 202);

        let addr = start_sse(TransportOptions::new().allow_host("mcp.example")).await;
        let named = [("Host", "mcp.example:443")];
        assert_eq!(http_status(addr, "GET", "/sse", &named, "").await, 200);
    }

    #[cfg(feature = "websocket")]
    #[tokio::test]
    async fn websocket_checks_host() {
        let addr = start_ws(TransportOptions::new()).await;
        assert_eq!(
            ws_connect_status(addr, &[("host", "evil.example")]).await,
            403
        );
        let port = format!("localhost:{}", addr.port());
        assert_eq!(ws_connect_status(addr, &[("host", &port)]).await, 101);

        let addr = start_ws(TransportOptions::new().allow_host("mcp.example")).await;
        assert_eq!(
            ws_connect_status(addr, &[("host", "mcp.example")]).await,
            101
        );
        assert_eq!(
            ws_connect_status(addr, &[("host", "other.example")]).await,
            403
        );
    }

    // -----------------------------------------------------------------------
    // G-03: Streamable HTTP
    // -----------------------------------------------------------------------

    #[cfg(feature = "streamable-http")]
    struct SlowTool(Arc<std::sync::atomic::AtomicBool>);

    #[cfg(feature = "streamable-http")]
    #[async_trait]
    impl Tool for SlowTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "slow".into(),
                description: "sleeps 30 s".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(
            &self,
            _args: serde_json::Value,
        ) -> crate::error::Result<serde_json::Value> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({}))
        }
    }

    #[cfg(feature = "streamable-http")]
    struct StepsTool;

    #[cfg(feature = "streamable-http")]
    #[async_trait]
    impl Tool for StepsTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "steps".into(),
                description: "reports progress".into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(
            &self,
            _args: serde_json::Value,
        ) -> crate::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "steps": 2 }))
        }
        async fn invoke_with(
            &self,
            args: serde_json::Value,
            ctx: &crate::session::ToolContext,
        ) -> crate::error::Result<serde_json::Value> {
            ctx.progress(1.0, Some(2.0), Some("half"));
            ctx.progress(2.0, Some(2.0), Some("done"));
            self.invoke(args).await
        }
    }

    #[cfg(feature = "streamable-http")]
    async fn start_http(
        options: TransportOptions,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        reg.register(Arc::new(SlowTool(Arc::clone(&done))));
        reg.register(Arc::new(StepsTool));
        let server = Arc::new(McpServer::new(reg));
        tokio::spawn(async move {
            server
                .run_streamable_http_with(&addr.to_string(), options)
                .await
                .ok();
        });
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        (addr, done)
    }

    /// A parsed HTTP/1.1 response: status, lower-cased head, body.
    #[cfg(feature = "streamable-http")]
    struct Reply {
        status: u16,
        head: String,
        body: String,
    }

    #[cfg(feature = "streamable-http")]
    impl Reply {
        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().find_map(|line| {
                let (n, v) = line.split_once(':')?;
                n.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
        }
        fn json(&self) -> serde_json::Value {
            serde_json::from_str(self.body.trim()).unwrap_or_else(|e| panic!("{e}: {}", self.body))
        }
    }

    /// Send one request (with `Connection: close`) over `stream` and read
    /// the whole response.
    #[cfg(feature = "streamable-http")]
    async fn exchange<S>(
        mut stream: S,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Reply
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
            req.push_str("Host: localhost\r\n");
        }
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
                .await
                .expect("response within 5 s")
            {
                Ok(0) | Err(_) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
            }
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let chunked = head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked");
        Reply {
            status,
            head: head.to_string(),
            body: if chunked {
                dechunk(body)
            } else {
                body.to_string()
            },
        }
    }

    #[cfg(feature = "streamable-http")]
    fn dechunk(mut body: &str) -> String {
        let mut out = String::new();
        while let Some((size, rest)) = body.split_once("\r\n") {
            let Ok(n) = usize::from_str_radix(size.trim(), 16) else {
                break;
            };
            if n == 0 || rest.len() < n {
                break;
            }
            out.push_str(&rest[..n]);
            body = rest[n..].strip_prefix("\r\n").unwrap_or(&rest[n..]);
        }
        out
    }

    #[cfg(feature = "streamable-http")]
    async fn mcp(
        addr: std::net::SocketAddr,
        method: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Reply {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        exchange(stream, method, super::MCP_ENDPOINT, headers, body).await
    }

    #[cfg(feature = "streamable-http")]
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

    #[cfg(feature = "streamable-http")]
    const ACCEPT_BOTH: (&str, &str) = ("Accept", "application/json, text/event-stream");

    #[cfg(feature = "streamable-http")]
    #[tokio::test]
    async fn streamable_http_session_lifecycle() {
        let (addr, _) = start_http(TransportOptions::new()).await;
        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"hi":"there"}}}"#;

        // initialize: JSON answer plus a session id.
        let init = mcp(addr, "POST", &[ACCEPT_BOTH], INIT).await;
        assert_eq!(init.status, 200, "{}", init.body);
        assert!(init
            .header("content-type")
            .unwrap()
            .starts_with("application/json"));
        assert_eq!(
            init.json()["result"]["serverInfo"]["name"],
            "oxide-mcp-server"
        );
        assert_eq!(init.json()["result"]["protocolVersion"], "2025-11-25");
        let sid = init.header("mcp-session-id").expect("session id");
        assert_eq!(sid.len(), 36);
        let with_sid = [ACCEPT_BOTH, ("Mcp-Session-Id", sid.as_str())];

        // Without / with an unknown session id.
        assert_eq!(mcp(addr, "POST", &[ACCEPT_BOTH], call).await.status, 400);
        let bogus = [ACCEPT_BOTH, ("Mcp-Session-Id", "nope")];
        assert_eq!(mcp(addr, "POST", &bogus, call).await.status, 404);

        // A notification: 202, no body.
        let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let note = mcp(addr, "POST", &with_sid, initialized).await;
        assert_eq!(note.status, 202);
        assert!(note.body.is_empty());

        // A request in the session.
        let reply = mcp(addr, "POST", &with_sid, call).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.json()["id"], 2);
        assert_eq!(
            reply.json()["result"]["structuredContent"]["echoed"]["hi"],
            "there"
        );

        // MCP-Protocol-Version must be supported when sent.
        let versioned = [
            ACCEPT_BOTH,
            ("Mcp-Session-Id", sid.as_str()),
            ("MCP-Protocol-Version", "2025-11-25"),
        ];
        assert_eq!(mcp(addr, "POST", &versioned, call).await.status, 200);
        let bad_version = [
            ACCEPT_BOTH,
            ("Mcp-Session-Id", sid.as_str()),
            ("MCP-Protocol-Version", "1999-01-01"),
        ];
        assert_eq!(mcp(addr, "POST", &bad_version, call).await.status, 400);
        let html_only = [("Accept", "text/html"), ("Mcp-Session-Id", sid.as_str())];
        assert_eq!(mcp(addr, "POST", &html_only, call).await.status, 406);

        // No server stream.
        let get = mcp(addr, "GET", &with_sid, "").await;
        assert_eq!(get.status, 405);
        assert_eq!(get.header("allow").as_deref(), Some("POST, DELETE"));

        // DELETE ends the session.
        assert_eq!(mcp(addr, "DELETE", &with_sid, "").await.status, 200);
        assert_eq!(mcp(addr, "POST", &with_sid, call).await.status, 404);
        assert_eq!(mcp(addr, "DELETE", &with_sid, "").await.status, 404);
        assert_eq!(mcp(addr, "DELETE", &[], "").await.status, 400);

        // 2026-07-28 requests carry their revision and need no session.
        let stateless = r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#;
        let reply = mcp(addr, "POST", &[ACCEPT_BOTH], stateless).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.json()["result"]["resultType"], "complete");

        // Malformed JSON: 400 with a parse error.
        let bad = mcp(addr, "POST", &with_sid, "{not json").await;
        assert_eq!(bad.status, 400);
        assert_eq!(bad.json()["error"]["code"], -32700);
    }

    #[cfg(feature = "streamable-http")]
    #[tokio::test]
    async fn streamable_http_streams_progress_then_the_response() {
        let (addr, _) = start_http(TransportOptions::new()).await;
        let sid = mcp(addr, "POST", &[ACCEPT_BOTH], INIT)
            .await
            .header("mcp-session-id")
            .unwrap();
        let headers = [ACCEPT_BOTH, ("Mcp-Session-Id", sid.as_str())];
        let call = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"steps","_meta":{"progressToken":7}}}"#;
        let reply = mcp(addr, "POST", &headers, call).await;
        assert_eq!(reply.status, 200);
        assert!(reply
            .header("content-type")
            .unwrap()
            .starts_with("text/event-stream"));
        let messages: Vec<serde_json::Value> = reply
            .body
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|d| serde_json::from_str(d.trim()).unwrap())
            .collect();
        assert_eq!(messages.len(), 3, "{}", reply.body);
        assert_eq!(messages[0]["method"], "notifications/progress");
        assert_eq!(messages[0]["params"]["progressToken"], 7);
        assert_eq!(messages[0]["params"]["progress"], 1.0);
        assert_eq!(messages[1]["params"]["progress"], 2.0);
        assert_eq!(messages[1]["params"]["message"], "done");
        assert_eq!(messages[2]["id"], 5);
        assert_eq!(messages[2]["result"]["structuredContent"]["steps"], 2);

        // Without a progress token the same call is answered as JSON.
        let plain = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"steps"}}"#;
        let reply = mcp(addr, "POST", &headers, plain).await;
        assert!(reply
            .header("content-type")
            .unwrap()
            .starts_with("application/json"));
        assert_eq!(reply.json()["id"], 6);
    }

    #[cfg(feature = "streamable-http")]
    #[tokio::test]
    async fn streamable_http_cancellation_stops_a_slow_tool() {
        let (addr, done) = start_http(TransportOptions::new()).await;
        let sid = mcp(addr, "POST", &[ACCEPT_BOTH], INIT)
            .await
            .header("mcp-session-id")
            .unwrap();
        let started = std::time::Instant::now();
        let slow = {
            let sid = sid.clone();
            tokio::spawn(async move {
                let headers = [ACCEPT_BOTH, ("Mcp-Session-Id", sid.as_str())];
                let call =
                    r#"{"jsonrpc":"2.0","id":"s1","method":"tools/call","params":{"name":"slow"}}"#;
                mcp(addr, "POST", &headers, call).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let headers = [ACCEPT_BOTH, ("Mcp-Session-Id", sid.as_str())];
        let cancel = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"s1","reason":"test"}}"#;
        assert_eq!(mcp(addr, "POST", &headers, cancel).await.status, 202);
        let reply = slow.await.unwrap();
        assert_eq!(reply.status, 202, "{}", reply.body);
        assert!(reply.body.is_empty(), "no response for a cancelled request");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(feature = "streamable-http")]
    #[tokio::test]
    async fn streamable_http_idle_session_expires() {
        let options =
            TransportOptions::new().session_idle_timeout(std::time::Duration::from_millis(300));
        let (addr, _) = start_http(options).await;
        let sid = mcp(addr, "POST", &[ACCEPT_BOTH], INIT)
            .await
            .header("mcp-session-id")
            .unwrap();
        let headers = [ACCEPT_BOTH, ("Mcp-Session-Id", sid.as_str())];
        let ping = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        assert_eq!(mcp(addr, "POST", &headers, ping).await.status, 200);
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert_eq!(mcp(addr, "POST", &headers, ping).await.status, 404);
        // A new initialize still works.
        assert_eq!(mcp(addr, "POST", &[ACCEPT_BOTH], INIT).await.status, 200);
    }

    #[cfg(feature = "streamable-http")]
    #[tokio::test]
    async fn streamable_http_checks_host_origin_and_token() {
        let (addr, _) = start_http(TransportOptions::new()).await;
        let evil_host = [ACCEPT_BOTH, ("Host", "evil.example")];
        assert_eq!(mcp(addr, "POST", &evil_host, INIT).await.status, 403);
        let port = format!("localhost:{}", addr.port());
        let good_host = [ACCEPT_BOTH, ("Host", port.as_str())];
        assert_eq!(mcp(addr, "POST", &good_host, INIT).await.status, 200);
        let evil_origin = [ACCEPT_BOTH, ("Origin", "https://evil.example")];
        assert_eq!(mcp(addr, "POST", &evil_origin, INIT).await.status, 403);
        assert_eq!(mcp(addr, "GET", &evil_host, "").await.status, 403);
        assert_eq!(mcp(addr, "DELETE", &evil_host, "").await.status, 403);

        let (addr, _) = start_http(TransportOptions::new().bearer_token("s3cret")).await;
        assert_eq!(mcp(addr, "POST", &[ACCEPT_BOTH], INIT).await.status, 401);
        let right = [ACCEPT_BOTH, ("Authorization", "Bearer s3cret")];
        assert_eq!(mcp(addr, "POST", &right, INIT).await.status, 200);
    }

    // -----------------------------------------------------------------------
    // S-27: TLS
    // -----------------------------------------------------------------------

    /// A self-signed certificate for `localhost`, the server options using
    /// it and a client connector that trusts it.
    #[cfg(all(
        feature = "tls",
        any(feature = "sse", feature = "websocket", feature = "streamable-http")
    ))]
    fn tls_pair() -> (rustls::ServerConfig, tokio_rustls::TlsConnector) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let server = super::tls_server_config(
            cert.cert.pem().as_bytes(),
            cert.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![b"http/1.1".to_vec()];
        (server, tokio_rustls::TlsConnector::from(Arc::new(client)))
    }

    #[cfg(all(
        feature = "tls",
        any(feature = "sse", feature = "websocket", feature = "streamable-http")
    ))]
    async fn tls_connect(
        addr: std::net::SocketAddr,
        connector: &tokio_rustls::TlsConnector,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        connector.connect(name, tcp).await.expect("tls handshake")
    }

    #[cfg(all(
        feature = "tls",
        any(feature = "sse", feature = "websocket", feature = "streamable-http")
    ))]
    #[test]
    fn tls_config_rejects_bad_pem() {
        assert!(super::tls_server_config(b"", b"").is_err());
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        assert!(super::tls_server_config(cert.cert.pem().as_bytes(), b"").is_err());
        let dir = tempfile::tempdir().unwrap();
        let (c, k) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        std::fs::write(&c, cert.cert.pem()).unwrap();
        std::fs::write(&k, cert.signing_key.serialize_pem()).unwrap();
        let opts = TransportOptions::new().tls_pem_files(&c, &k).unwrap();
        assert!(opts.tls_enabled());
        assert!(TransportOptions::new()
            .tls_pem_files(&c, dir.path().join("missing"))
            .is_err());
    }

    #[cfg(all(feature = "tls", feature = "streamable-http"))]
    #[tokio::test]
    async fn streamable_http_over_tls() {
        let (server_cfg, connector) = tls_pair();
        let (addr, _) = start_http(TransportOptions::new().tls(server_cfg)).await;
        let stream = tls_connect(addr, &connector).await;
        let reply = exchange(stream, "POST", super::MCP_ENDPOINT, &[ACCEPT_BOTH], INIT).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(
            reply.json()["result"]["serverInfo"]["name"],
            "oxide-mcp-server"
        );
        assert!(reply.header("mcp-session-id").is_some());

        // Plain HTTP to the TLS port gets no HTTP answer.
        let plain = mcp(addr, "POST", &[ACCEPT_BOTH], INIT).await;
        assert_eq!(plain.status, 0);
    }

    #[cfg(all(feature = "tls", feature = "sse"))]
    #[tokio::test]
    async fn sse_over_tls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (server_cfg, connector) = tls_pair();
        let addr = start_sse(TransportOptions::new().tls(server_cfg)).await;
        let mut stream = tls_connect(addr, &connector).await;
        stream
            .write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 2048];
        while !seen.contains("/message?session_id=") {
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
                .await
                .expect("read timeout")
                .unwrap();
            assert!(n > 0, "closed early: {seen}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        assert!(seen.contains("text/event-stream"), "{seen}");
    }

    #[cfg(all(feature = "tls", feature = "websocket"))]
    #[tokio::test]
    async fn websocket_over_tls() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let (server_cfg, connector) = tls_pair();
        let addr = start_ws(TransportOptions::new().tls(server_cfg)).await;
        let stream = tls_connect(addr, &connector).await;
        let url = format!("wss://localhost:{}", addr.port());
        let (ws, resp) = tokio_tungstenite::client_async(url, stream)
            .await
            .expect("wss handshake");
        assert_eq!(resp.status().as_u16(), 101);
        let (mut sink, mut source) = ws.split();
        sink.send(Message::Text(
            r#"{"jsonrpc":"2.0","method":"initialize","id":1}"#.into(),
        ))
        .await
        .unwrap();
        let Message::Text(text) = source.next().await.unwrap().unwrap() else {
            panic!("expected a text frame");
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["result"]["serverInfo"]["name"], "oxide-mcp-server");

        // A plain ws:// handshake on the TLS port fails.
        assert!(tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .is_err());
    }
}
