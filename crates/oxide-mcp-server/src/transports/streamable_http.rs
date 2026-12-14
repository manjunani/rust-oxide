//! Streamable HTTP transport (MCP revisions `2025-03-26` and later).
//!
//! One endpoint, [`MCP_ENDPOINT`]:
//!
//! * `POST` — the body is one JSON-RPC message (a JSON array is answered as
//!   a batch, which only `2025-03-26` defines).
//!   * Only notifications or responses: `202 Accepted`, no body. A
//!     `notifications/cancelled` here stops a `tools/call` that is running
//!     in another request of the same session.
//!   * A request: `200` with `Content-Type: application/json` and the
//!     response, or, when a request carries `params._meta.progressToken`
//!     (or the client does not accept JSON) and the client accepts
//!     `text/event-stream`, an SSE stream with the `notifications/progress`
//!     messages and then the response; the stream ends after the response.
//!     A request cancelled while it runs gets `202` and no body (JSON) or a
//!     stream that ends without a response (SSE).
//! * `GET` — `405 Method Not Allowed`: the server sends no messages of its
//!   own, so it offers no server-to-client stream.
//! * `DELETE` with `Mcp-Session-Id` — ends the session (`200`) and cancels
//!   its running requests.
//!
//! # Sessions
//!
//! A successful `initialize` response carries a new `Mcp-Session-Id` (a
//! random UUID). Every later request must send it: without it the answer is
//! `400`, with an unknown or ended one `404`. Requests that carry the
//! `2026-07-28` per-request revision in `params._meta` need no session
//! (that revision has no `initialize`).
//!
//! A session ends by `DELETE`, or when it has not been used for the idle
//! timeout ([`TransportOptions::session_idle_timeout`], default 30 minutes;
//! a session with a request still running does not expire). Expired sessions
//! are swept whenever a session is looked up or created; a request with an
//! expired id gets `404`, like an ended one. At most [`MAX_SESSIONS`]
//! sessions are open at once: an `initialize` beyond that ends the least
//! recently used session that has no request running, and gets `503` only
//! when every open session has one.
//!
//! # Headers
//!
//! * `MCP-Protocol-Version`, when present, must be a revision the server
//!   supports, or the request gets `400`. Without it nothing is assumed.
//! * `Accept`, when present, must allow `application/json` or
//!   `text/event-stream` (or a wildcard), or the request gets `406`.
//! * `Host`, `Origin` and `Authorization` are checked as described in the
//!   [transport docs](super) (`403` / `401`).
//!
//! # Not implemented
//!
//! SSE event ids and resumption (`Last-Event-ID`), the `GET` stream and
//! server-to-client requests.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::post,
    Router,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{admit_http, serve_http, TransportOptions};
use crate::error::Result;
use crate::rpc::codes;
use crate::server::{McpServer, SUPPORTED_PROTOCOL_VERSIONS};
use crate::session::Session;

/// Path of the single MCP endpoint.
pub const MCP_ENDPOINT: &str = "/mcp";

/// Header that carries the session id.
pub const SESSION_HEADER: &str = "mcp-session-id";

/// Header that carries the client's protocol revision.
pub const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

/// Most sessions open at the same time.
pub const MAX_SESSIONS: usize = 1024;

/// The open sessions, with idle expiry and least-recently-used eviction.
struct SessionTable {
    entries: HashMap<String, Entry>,
    idle_timeout: Duration,
    max: usize,
}

struct Entry {
    session: Session,
    last_used: Instant,
}

impl SessionTable {
    fn new(idle_timeout: Duration, max: usize) -> Self {
        Self {
            entries: HashMap::new(),
            idle_timeout,
            max,
        }
    }

    /// Drop every session unused for longer than the idle timeout, unless a
    /// request of it is still running.
    fn sweep(&mut self, now: Instant) {
        let timeout = self.idle_timeout;
        self.entries.retain(|_, e| {
            e.session.in_flight() > 0 || now.saturating_duration_since(e.last_used) <= timeout
        });
    }

    /// The session `id`, marked as used now; `None` if unknown, ended or
    /// expired.
    fn get(&mut self, id: &str, now: Instant) -> Option<Session> {
        self.sweep(now);
        let entry = self.entries.get_mut(id)?;
        entry.last_used = now;
        Some(entry.session.clone())
    }

    /// Whether a new session fits, after sweeping and, if needed, ending the
    /// least recently used session that has no request running.
    fn make_room(&mut self, now: Instant) -> bool {
        self.sweep(now);
        if self.entries.len() < self.max {
            return true;
        }
        let victim = self
            .entries
            .iter()
            .filter(|(_, e)| e.session.in_flight() == 0)
            .min_by_key(|(_, e)| e.last_used)
            .map(|(id, _)| id.clone());
        match victim {
            Some(id) => {
                if let Some(e) = self.entries.remove(&id) {
                    e.session.cancel_all();
                }
                true
            }
            None => false,
        }
    }

    /// Add a session; `false` (and nothing added) when there is no room.
    fn insert(&mut self, id: String, session: Session, now: Instant) -> bool {
        if !self.make_room(now) {
            return false;
        }
        self.entries.insert(
            id,
            Entry {
                session,
                last_used: now,
            },
        );
        true
    }

    fn remove(&mut self, id: &str) -> Option<Session> {
        self.entries.remove(id).map(|e| e.session)
    }
}

type Sessions = Arc<Mutex<SessionTable>>;

#[derive(Clone)]
struct HttpState {
    server: Arc<McpServer>,
    sessions: Sessions,
    options: Arc<TransportOptions>,
}

fn lock(sessions: &Sessions) -> std::sync::MutexGuard<'_, SessionTable> {
    sessions.lock().unwrap_or_else(|p| p.into_inner())
}

/// Serve MCP over Streamable HTTP on `addr` with the default (strict)
/// [`TransportOptions`]. See [`run_streamable_http_with`].
pub async fn run_streamable_http(server: Arc<McpServer>, addr: &str) -> Result<()> {
    run_streamable_http_with(server, addr, TransportOptions::default()).await
}

/// Serve MCP over Streamable HTTP on `addr` (endpoint [`MCP_ENDPOINT`]),
/// applying the access rules and TLS setting in `options`. See the
/// [module docs](self) for the protocol details.
pub async fn run_streamable_http_with(
    server: Arc<McpServer>,
    addr: &str,
    options: TransportOptions,
) -> Result<()> {
    let options = options.with_bound_host(addr);
    let addrs = options.bind_addrs(addr)?;
    let listener = tokio::net::TcpListener::bind(&addrs[..]).await?;
    let options = Arc::new(options);
    let state = HttpState {
        server,
        sessions: Arc::new(Mutex::new(SessionTable::new(
            options.session_idle_timeout_or_default(),
            MAX_SESSIONS,
        ))),
        options: Arc::clone(&options),
    };
    let app = Router::new()
        .route(
            MCP_ENDPOINT,
            post(handle_post).get(handle_get).delete(handle_delete),
        )
        .with_state(state);
    serve_http(listener, app, &options).await
}

/// A response whose body is a JSON-RPC error without an id.
fn error_response(status: StatusCode, message: &str) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": { "code": codes::INVALID_REQUEST, "message": message },
    });
    json_response(status, body.to_string())
}

fn json_response(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// What the `Accept` header allows: (JSON, SSE). No header allows JSON.
fn accepted(headers: &HeaderMap) -> (bool, bool) {
    let values: Vec<String> = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .collect();
    if values.is_empty() {
        return (true, false);
    }
    let any = |types: &[&str]| values.iter().any(|v| types.contains(&v.as_str()));
    (
        any(&["application/json", "application/*", "*/*"]),
        any(&["text/event-stream", "text/*", "*/*"]),
    )
}

fn has_request(message: &Value) -> bool {
    message.get("method").is_some() && message.get("id").is_some()
}

async fn handle_post(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(status) = admit_http(&state.options, &headers) {
        return status.into_response();
    }
    if let Some(version) = headers.get(PROTOCOL_VERSION_HEADER) {
        let supported = version
            .to_str()
            .is_ok_and(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(&v.trim()));
        if !supported {
            return error_response(
                StatusCode::BAD_REQUEST,
                "unsupported MCP-Protocol-Version header",
            );
        }
    }
    let (accepts_json, accepts_sse) = accepted(&headers);
    if !accepts_json && !accepts_sse {
        return error_response(
            StatusCode::NOT_ACCEPTABLE,
            "Accept must allow application/json or text/event-stream",
        );
    }

    let Ok(text) = std::str::from_utf8(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "body is not UTF-8");
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        // The core turns this into a -32700 parse error.
        let reply = state.server.handle_line(text).await.unwrap_or_default();
        return json_response(StatusCode::BAD_REQUEST, reply);
    };
    let messages: Vec<&Value> = match &parsed {
        Value::Array(items) => items.iter().collect(),
        single => vec![single],
    };
    let is_initialize = parsed.get("method").and_then(Value::as_str) == Some("initialize");
    let per_request = !messages.is_empty()
        && messages.iter().all(|m| {
            m.pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
                .is_some()
        });

    // Find the session, or start one for `initialize`.
    let given = headers
        .get(SESSION_HEADER)
        .map(|v| v.to_str().unwrap_or(""));
    let (session, new_id) = match given {
        Some(id) => match lock(&state.sessions).get(id, Instant::now()) {
            Some(session) => (session, None),
            None => return error_response(StatusCode::NOT_FOUND, "unknown or ended session"),
        },
        None if is_initialize => {
            if !lock(&state.sessions).make_room(Instant::now()) {
                return error_response(StatusCode::SERVICE_UNAVAILABLE, "too many open sessions");
            }
            (Session::new(), Some(uuid::Uuid::new_v4().to_string()))
        }
        None if per_request => (Session::new(), None),
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing Mcp-Session-Id header (send initialize first)",
            )
        }
    };

    // Only notifications / responses: accept them.
    if !messages.iter().any(|m| has_request(m)) {
        return match state.server.handle_line_in(text, &session, None).await {
            // E.g. a malformed message the core answered with an error.
            Some(reply) => json_response(StatusCode::BAD_REQUEST, reply),
            None => StatusCode::ACCEPTED.into_response(),
        };
    }

    let wants_progress = messages
        .iter()
        .any(|m| m.pointer("/params/_meta/progressToken").is_some());
    let stream = new_id.is_none() && accepts_sse && (wants_progress || !accepts_json);
    if stream {
        return sse_response(state.server, text.to_owned(), session);
    }

    let reply = state.server.handle_line_in(text, &session, None).await;
    let Some(reply) = reply else {
        // Every request in the body was cancelled.
        return StatusCode::ACCEPTED.into_response();
    };
    let initialized = new_id.is_some()
        && serde_json::from_str::<Value>(&reply).is_ok_and(|v| v.get("result").is_some());
    let mut response = json_response(StatusCode::OK, reply);
    if let (true, Some(id)) = (initialized, new_id) {
        if let Ok(value) = HeaderValue::from_str(&id) {
            if !lock(&state.sessions).insert(id, session, Instant::now()) {
                return error_response(StatusCode::SERVICE_UNAVAILABLE, "too many open sessions");
            }
            response.headers_mut().insert(SESSION_HEADER, value);
        }
    }
    response
}

/// Run the request on its own task and stream its progress notifications,
/// then its response, as SSE `message` events. The task keeps running if
/// the client disconnects (the specification does not treat a disconnect as
/// a cancellation).
fn sse_response(server: Arc<McpServer>, text: String, session: Session) -> Response {
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        if let Some(reply) = server.handle_line_in(&text, &session, Some(&tx)).await {
            let _ = tx.send(reply);
        }
    });
    let events = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|data| {
            let event = Ok::<_, Infallible>(Event::default().event("message").data(data));
            (event, rx)
        })
    });
    Sse::new(events).into_response()
}

async fn handle_get(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if let Err(status) = admit_http(&state.options, &headers) {
        return status.into_response();
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
    )
        .into_response()
}

async fn handle_delete(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if let Err(status) = admit_http(&state.options, &headers) {
        return status.into_response();
    }
    let Some(id) = headers
        .get(SESSION_HEADER)
        .map(|v| v.to_str().unwrap_or(""))
    else {
        return error_response(StatusCode::BAD_REQUEST, "missing Mcp-Session-Id header");
    };
    match lock(&state.sessions).remove(id) {
        Some(session) => {
            session.cancel_all();
            StatusCode::OK.into_response()
        }
        None => error_response(StatusCode::NOT_FOUND, "unknown or ended session"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::RpcId;

    #[test]
    fn idle_sessions_expire_unless_a_request_runs() {
        let t0 = Instant::now();
        let mut table = SessionTable::new(Duration::from_secs(10), 8);
        let busy = Session::new();
        assert!(table.insert("idle".into(), Session::new(), t0));
        assert!(table.insert("busy".into(), busy.clone(), t0));
        let _running = busy.begin(&RpcId::Number(1));

        // Used within the timeout: kept, and the use resets the clock.
        assert!(table.get("idle", t0 + Duration::from_secs(5)).is_some());
        assert!(table.get("idle", t0 + Duration::from_secs(14)).is_some());
        // Unused for longer than the timeout: gone.
        assert!(table.get("idle", t0 + Duration::from_secs(25)).is_none());
        // A session with a running request does not expire.
        assert!(table.get("busy", t0 + Duration::from_secs(60)).is_some());
    }

    #[test]
    fn full_table_evicts_the_least_recently_used_idle_session() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut table = SessionTable::new(s(3600), 2);
        let busy = Session::new();
        assert!(table.insert("busy".into(), busy.clone(), t0));
        assert!(table.insert("a".into(), Session::new(), t0 + s(1)));
        let _running = busy.begin(&RpcId::Number(1));

        // "busy" is older but has a request running: "a" goes.
        assert!(table.insert("b".into(), Session::new(), t0 + s(2)));
        assert!(table.get("a", t0 + s(3)).is_none());
        assert!(table.get("busy", t0 + s(3)).is_some());
        assert!(table.get("b", t0 + s(3)).is_some());

        // Every session busy: no room.
        let b = table.get("b", t0 + s(4)).unwrap();
        let _running_b = b.begin(&RpcId::Number(2));
        assert!(!table.make_room(t0 + s(5)));
        assert!(!table.insert("c".into(), Session::new(), t0 + s(5)));
        assert_eq!(table.entries.len(), 2);
    }
}
