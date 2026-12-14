//! Per-connection state for cancellation and progress (MCP utilities
//! `notifications/cancelled` and `notifications/progress`).
//!
//! * A [`Session`] tracks the `tools/call` requests that are running. A
//!   `notifications/cancelled` naming one of them stops it: the tool's
//!   future is dropped (a [`crate::CliTool`] child is killed) and **no
//!   response** is sent for that request, as the specification asks.
//!   A cancellation for a request that has not started yet (still queued
//!   behind another one) is remembered, and that request is then skipped
//!   with no response. Up to [`MAX_EARLY_CANCELS`] such ids are kept per
//!   session (oldest dropped first); a cancellation for a request that has
//!   already finished is also kept and has no effect unless the client
//!   reuses that id, which the specification forbids.
//! * A [`ToolContext`] is handed to [`crate::Tool::invoke_with`]. When the
//!   request carried `params._meta.progressToken`, the tool can report
//!   progress with [`ToolContext::progress`]; the server sends each report as
//!   a `notifications/progress` message before the response. Reports whose
//!   `progress` does not increase are dropped, and the context cannot outlive
//!   the call, so no report follows the response.
//!
//! The stdio loop ([`crate::McpServer::run_io`]) keeps one session per
//! process; the Streamable HTTP transport keeps one per `Mcp-Session-Id`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::rpc::RpcId;

/// Where out-of-band messages (progress notifications) for one request are
/// sent. Each item is one serialized JSON-RPC message.
pub type Notifier = mpsc::UnboundedSender<String>;

/// How many cancellations for requests that have not started yet a
/// [`Session`] remembers.
pub const MAX_EARLY_CANCELS: usize = 1024;

/// The requests running on one connection, so that they can be cancelled.
///
/// Cheap to clone; clones share the same state.
#[derive(Clone, Default)]
pub struct Session {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    in_flight: HashMap<String, watch::Sender<bool>>,
    /// Ids cancelled before their request started; `order` is the same set
    /// in arrival order, for dropping the oldest.
    early: HashSet<String>,
    order: VecDeque<String>,
}

impl State {
    fn take_early(&mut self, k: &str) -> bool {
        if self.early.remove(k) {
            self.order.retain(|o| o != k);
            true
        } else {
            false
        }
    }
}

/// Result of [`Session::begin`].
pub(crate) enum Begin {
    /// The request is registered and can be cancelled.
    Running(InFlight),
    /// A request with the same id is already running; the new one cannot be
    /// cancelled.
    Duplicate,
    /// The client cancelled this request before it started: skip it.
    Cancelled,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("in_flight", &self.in_flight())
            .finish()
    }
}

fn key(id: &RpcId) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

impl Session {
    /// An empty session.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Cancel request `id`. Returns whether it was running. When it is not
    /// running, the id is remembered so that the request is skipped if it
    /// starts later (it may still be queued). The integer `1` and the string
    /// `"1"` are different ids.
    pub fn cancel(&self, id: &RpcId) -> bool {
        let k = key(id);
        let mut state = self.lock();
        if let Some(tx) = state.in_flight.get(&k) {
            let _ = tx.send(true);
            return true;
        }
        if state.early.insert(k.clone()) {
            state.order.push_back(k);
            while state.order.len() > MAX_EARLY_CANCELS {
                if let Some(oldest) = state.order.pop_front() {
                    state.early.remove(&oldest);
                }
            }
        }
        false
    }

    /// Cancel every running request (used when a session ends).
    pub fn cancel_all(&self) {
        for tx in self.lock().in_flight.values() {
            let _ = tx.send(true);
        }
    }

    /// How many requests are running.
    pub fn in_flight(&self) -> usize {
        self.lock().in_flight.len()
    }

    /// Whether request `id` was cancelled before it started; consumes the
    /// record, so it answers `true` at most once per cancellation.
    pub(crate) fn take_cancelled(&self, id: &RpcId) -> bool {
        self.lock().take_early(&key(id))
    }

    /// Register request `id` as running, unless the client already cancelled
    /// it. Checking and registering happen under one lock, so a cancellation
    /// cannot slip between them.
    pub(crate) fn begin(&self, id: &RpcId) -> Begin {
        let k = key(id);
        let mut state = self.lock();
        if state.take_early(&k) {
            return Begin::Cancelled;
        }
        if state.in_flight.contains_key(&k) {
            return Begin::Duplicate;
        }
        let (tx, rx) = watch::channel(false);
        state.in_flight.insert(k.clone(), tx);
        Begin::Running(InFlight {
            session: self.clone(),
            key: k,
            rx,
        })
    }
}

/// A running request; removed from its session when dropped.
pub(crate) struct InFlight {
    session: Session,
    key: String,
    rx: watch::Receiver<bool>,
}

impl InFlight {
    pub(crate) fn receiver(&self) -> watch::Receiver<bool> {
        self.rx.clone()
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.session.lock().in_flight.remove(&self.key);
    }
}

/// Wait until `rx` reports a cancellation; pending forever otherwise.
pub(crate) async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    if rx.wait_for(|cancelled| *cancelled).await.is_err() {
        // The sender is gone without a cancellation: never resolve.
        std::future::pending::<()>().await;
    }
}

/// What a tool can see about the request it is serving.
///
/// Built by the server for every `tools/call`; [`ToolContext::default`] is a
/// context with no progress token and no cancellation (for direct calls and
/// tests).
#[derive(Default)]
pub struct ToolContext {
    progress: Option<ProgressSink>,
    cancelled: Option<watch::Receiver<bool>>,
}

struct ProgressSink {
    token: Value,
    notifier: Notifier,
    last: Mutex<Option<f64>>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("progress_token", &self.progress.as_ref().map(|p| &p.token))
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ToolContext {
    /// A context for a request. `token` is the request's
    /// `_meta.progressToken` (only strings and integers are used);
    /// `notifier` receives the progress notifications.
    pub fn new(
        token: Option<Value>,
        notifier: Option<Notifier>,
        cancelled: Option<watch::Receiver<bool>>,
    ) -> Self {
        let token = token.filter(|t| t.is_string() || t.is_i64() || t.is_u64());
        let progress = match (token, notifier) {
            (Some(token), Some(notifier)) => Some(ProgressSink {
                token,
                notifier,
                last: Mutex::new(None),
            }),
            _ => None,
        };
        Self {
            progress,
            cancelled,
        }
    }

    /// Whether progress reports from this call reach the client (the request
    /// carried a progress token and the transport can send notifications).
    pub fn wants_progress(&self) -> bool {
        self.progress.is_some()
    }

    /// Report progress. Sends `notifications/progress` with the request's
    /// token. `progress` must be greater than the last reported value (the
    /// specification requires it to increase); a report that is not, or that
    /// is not a finite number, is dropped. Returns whether it was sent.
    pub fn progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) -> bool {
        let Some(sink) = &self.progress else {
            return false;
        };
        if !progress.is_finite() {
            return false;
        }
        {
            let mut last = sink.last.lock().unwrap_or_else(|p| p.into_inner());
            if last.is_some_and(|prev| progress <= prev) {
                return false;
            }
            *last = Some(progress);
        }
        let mut params = json!({ "progressToken": sink.token, "progress": progress });
        if let Some(total) = total.filter(|t| t.is_finite()) {
            params["total"] = json!(total);
        }
        if let Some(message) = message {
            params["message"] = json!(message);
        }
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        });
        sink.notifier.send(notification.to_string()).is_ok()
    }

    /// Whether the client has cancelled this request. A tool that loops can
    /// check this to stop early; the server also drops the call's future on
    /// cancellation.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// Resolves when the client cancels this request; never resolves for a
    /// request that cannot be cancelled.
    pub async fn cancelled(&self) {
        match &self.cancelled {
            Some(rx) => wait_cancelled(rx.clone()).await,
            None => std::future::pending::<()>().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_must_increase_and_needs_a_token() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctx = ToolContext::new(Some(json!("tok")), Some(tx.clone()), None);
        assert!(ctx.wants_progress());
        assert!(ctx.progress(1.0, Some(3.0), Some("one")));
        assert!(!ctx.progress(1.0, None, None), "equal value dropped");
        assert!(!ctx.progress(0.5, None, None), "smaller value dropped");
        assert!(!ctx.progress(f64::NAN, None, None));
        assert!(ctx.progress(2.0, None, None));
        let first: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(first["method"], "notifications/progress");
        assert_eq!(first["params"]["progressToken"], "tok");
        assert_eq!(first["params"]["progress"], 1.0);
        assert_eq!(first["params"]["total"], 3.0);
        assert_eq!(first["params"]["message"], "one");
        let second: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(second["params"]["progress"], 2.0);
        assert!(second["params"].get("total").is_none());
        assert!(rx.try_recv().is_err());

        // No token, or a token of the wrong type: nothing is sent.
        let none = ToolContext::new(None, Some(tx.clone()), None);
        assert!(!none.progress(1.0, None, None));
        let bad = ToolContext::new(Some(json!(1.5)), Some(tx), None);
        assert!(!bad.wants_progress());
    }

    fn running(b: Begin) -> InFlight {
        match b {
            Begin::Running(f) => f,
            Begin::Duplicate => panic!("duplicate"),
            Begin::Cancelled => panic!("cancelled"),
        }
    }

    #[test]
    fn early_cancel_skips_the_request_once() {
        let session = Session::new();
        assert!(!session.cancel(&RpcId::Number(7)), "not running yet");
        assert!(matches!(session.begin(&RpcId::Number(7)), Begin::Cancelled));
        // Consumed: a later request with the id runs.
        let f = running(session.begin(&RpcId::Number(7)));
        drop(f);

        assert!(!session.cancel(&RpcId::Str("x".into())));
        assert!(session.take_cancelled(&RpcId::Str("x".into())));
        assert!(!session.take_cancelled(&RpcId::Str("x".into())));
    }

    #[test]
    fn early_cancels_are_bounded() {
        let session = Session::new();
        for n in 0..(MAX_EARLY_CANCELS as i64 + 10) {
            session.cancel(&RpcId::Number(n));
        }
        assert_eq!(session.lock().early.len(), MAX_EARLY_CANCELS);
        assert_eq!(session.lock().order.len(), MAX_EARLY_CANCELS);
        // The oldest were dropped, the newest kept.
        assert!(!session.take_cancelled(&RpcId::Number(0)));
        assert!(session.take_cancelled(&RpcId::Number(MAX_EARLY_CANCELS as i64 + 9)));
    }

    #[tokio::test]
    async fn cancel_reaches_only_the_named_request() {
        let session = Session::new();
        let one = running(session.begin(&RpcId::Number(1)));
        let text = running(session.begin(&RpcId::Str("1".into())));
        assert!(
            matches!(session.begin(&RpcId::Number(1)), Begin::Duplicate),
            "duplicate id"
        );
        assert_eq!(session.in_flight(), 2);

        assert!(session.cancel(&RpcId::Number(1)));
        assert!(!session.cancel(&RpcId::Number(9)));
        let ctx = ToolContext::new(None, None, Some(one.receiver()));
        assert!(ctx.is_cancelled());
        ctx.cancelled().await;
        assert!(!*text.receiver().borrow());

        drop(one);
        drop(text);
        assert_eq!(session.in_flight(), 0);
        assert!(!session.cancel(&RpcId::Number(1)), "finished request");
    }
}
