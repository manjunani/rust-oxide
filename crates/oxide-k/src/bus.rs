//! # Message Bus
//!
//! An asynchronous message-passing layer for inter-module communication.
//!
//! The bus is built on top of `tokio::sync::mpsc` channels. Modules publish
//! [`Envelope`]s onto the bus and receive routed messages on their own receivers.
//! Every envelope carries provenance metadata (source, timestamp, correlation id).
//!
//! ## Access control
//!
//! A bus is built in one of two modes:
//!
//! * [`MessageBus::guarded`] — capability checks are **on for every publish**.
//!   The constructor returns the bus together with a [`BusAuthority`], the only
//!   handle that can issue or revoke [`CapabilityToken`]s. Plain
//!   [`MessageBus::publish`], [`MessageBus::send_command`] and
//!   [`MessageBus::emit_event`] return [`KernelError::Denied`]; a module must
//!   use [`MessageBus::publish_with_capability`] with a token the authority
//!   issued to it. The token is bound to one holder id and one capability, and
//!   the bus checks both against the envelope (`source` and message).
//! * [`MessageBus::unguarded`] (also what [`MessageBus::new`] and `Default`
//!   build, for backward compatibility) — the explicit opt-out. Anything with
//!   a bus clone may publish anything, `Envelope::source` is whatever the
//!   sender wrote, and no tokens can be issued.
//!
//! What the guarded mode does **not** do: delivery is still broadcast, so every
//! subscriber can read every envelope, and the checks protect against other
//! code in the same process only as far as Rust privacy does (no `unsafe`).
//!
//! ## Topology
//!
//! ```text
//! +--------+   send()   +-----------+   route   +-----------+
//! | Sender | ---------> | MessageBus| --------> | Subscriber|
//! +--------+            +-----------+           +-----------+
//! ```
//!
//! For the bootstrap implementation the bus performs broadcast-style routing:
//! every subscriber receives a clone of each published envelope. This is the
//! simplest model that satisfies the kernel's needs for now; targeted routing
//! may be layered on top in later iterations.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, RwLock};
use uuid::Uuid;

use crate::error::{KernelError, Result};

// ---------------------------------------------------------------------------
// Capability tokens
// ---------------------------------------------------------------------------

/// The name of a right on the bus, e.g. `"browser:navigate"`.
///
/// A `Capability` is only a name: constructing one grants nothing. Rights are
/// held as [`CapabilityToken`]s, which only a [`BusAuthority`] can issue.
///
/// Which capability a message needs (see [`Capability::required_for`]):
///
/// | Message | Capability |
/// |---|---|
/// | `Command::Invoke { module_id, method, .. }` | `"<module_id>:<method>"` (or the wildcard `"<module_id>:*"`) |
/// | `Command::Start` / `Command::Stop` | `"@lifecycle:<module_id>"` |
/// | `Command::Ping` | `"@ping"` |
/// | any `Event` | `"@event:<module_id>"` (for `Pong`, the `from` id) |
///
/// Module ids that start with `@` can collide with the reserved names above;
/// the authority should not grant capabilities for such ids.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capability(pub String);

impl Capability {
    /// Create a capability name from any string.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The exact capability a message needs on a guarded bus.
    pub fn required_for(message: &Message) -> Self {
        Self(match message {
            Message::Command(Command::Invoke {
                module_id, method, ..
            }) => format!("{module_id}:{method}"),
            Message::Command(Command::Start { module_id })
            | Message::Command(Command::Stop { module_id }) => format!("@lifecycle:{module_id}"),
            Message::Command(Command::Ping) => "@ping".to_string(),
            Message::Event(
                Event::ModuleStarted { module_id }
                | Event::ModuleStopped { module_id }
                | Event::Custom { module_id, .. }
                | Event::Pong { from: module_id },
            ) => format!("@event:{module_id}"),
        })
    }

    /// Whether this capability covers `message`.
    ///
    /// True when it equals [`Capability::required_for`] the message, or when
    /// the message is a `Command::Invoke` on module `m` and this capability
    /// is the wildcard `"m:*"`.
    pub fn permits(&self, message: &Message) -> bool {
        if *self == Self::required_for(message) {
            return true;
        }
        match message {
            Message::Command(Command::Invoke { module_id, .. }) => self
                .0
                .strip_suffix(":*")
                .is_some_and(|prefix| prefix == module_id),
            _ => false,
        }
    }
}

/// Proof that a [`BusAuthority`] gave one holder one [`Capability`].
///
/// A token cannot be built, cloned or deserialized by other code: its fields
/// are private and it carries a random id that the bus looks up on every
/// guarded publish. It is valid only on the bus whose authority issued it,
/// only for envelopes whose `source` equals [`CapabilityToken::holder`], and
/// only for messages its capability [permits](Capability::permits).
pub struct CapabilityToken {
    id: Uuid,
    holder: String,
    capability: Capability,
}

impl CapabilityToken {
    /// The module / subsystem id this token was issued to.
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// The capability this token carries.
    pub fn capability(&self) -> &Capability {
        &self.capability
    }
}

impl std::fmt::Debug for CapabilityToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The id is the secret part; never print it.
        f.debug_struct("CapabilityToken")
            .field("holder", &self.holder)
            .field("capability", &self.capability.0)
            .finish_non_exhaustive()
    }
}

/// The kernel-owned handle that controls access on a guarded bus.
///
/// Returned once, by [`MessageBus::guarded`]. It is not `Clone` and cannot be
/// obtained from a [`MessageBus`] clone, so modules (which only ever receive
/// the bus) cannot grant themselves anything. Whoever builds the bus must keep
/// this handle away from module code.
pub struct BusAuthority {
    bus: MessageBus,
}

impl BusAuthority {
    /// Issue a token that lets `holder` publish messages covered by
    /// `capability`.
    pub async fn grant(
        &self,
        holder: impl Into<String>,
        capability: Capability,
    ) -> CapabilityToken {
        let token = CapabilityToken {
            id: Uuid::new_v4(),
            holder: holder.into(),
            capability,
        };
        self.bus.inner.grants.write().await.insert(
            token.id,
            Grant {
                holder: token.holder.clone(),
                capability: token.capability.0.clone(),
            },
        );
        token
    }

    /// Revoke a token. Later publishes with it are denied.
    pub async fn revoke(&self, token: &CapabilityToken) {
        self.bus.inner.grants.write().await.remove(&token.id);
    }

    /// Revoke every token issued to `holder` (e.g. when a module is unloaded).
    /// Returns how many were revoked.
    pub async fn revoke_holder(&self, holder: &str) -> usize {
        let mut grants = self.bus.inner.grants.write().await;
        let before = grants.len();
        grants.retain(|_, g| g.holder != holder);
        before - grants.len()
    }

    /// Publish as the kernel, without a capability check.
    pub async fn publish(&self, envelope: Envelope) -> Result<()> {
        self.bus.publish_unchecked(envelope).await
    }

    /// The bus this authority controls.
    pub fn bus(&self) -> &MessageBus {
        &self.bus
    }
}

impl std::fmt::Debug for BusAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BusAuthority").finish_non_exhaustive()
    }
}

/// A command instructs a module (or the kernel) to perform an action.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Request a module to start.
    Start {
        /// The target module id.
        module_id: String,
    },
    /// Request a module to stop.
    Stop {
        /// The target module id.
        module_id: String,
    },
    /// Invoke a named method on a module with an arbitrary JSON payload.
    Invoke {
        /// The target module id.
        module_id: String,
        /// The method name to invoke.
        method: String,
        /// Method arguments encoded as JSON.
        payload: serde_json::Value,
    },
    /// A heartbeat ping used to verify subscribers are alive.
    Ping,
}

/// An event reports something that has already happened.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A module has finished starting.
    ModuleStarted {
        /// The module id that just started.
        module_id: String,
    },
    /// A module has stopped.
    ModuleStopped {
        /// The module id that just stopped.
        module_id: String,
    },
    /// A module emitted a generic, semi-structured event.
    Custom {
        /// The module id that emitted the event.
        module_id: String,
        /// Event kind, free-form for now.
        ///
        /// Serialised as `event_kind`: the plain name `kind` is already the
        /// tag of [`Message`], and the two would collide in the JSON form
        /// of an [`Envelope`].
        #[serde(rename = "event_kind")]
        kind: String,
        /// Payload encoded as JSON.
        payload: serde_json::Value,
    },
    /// A heartbeat pong matching a [`Command::Ping`].
    Pong {
        /// The id of the responder.
        from: String,
    },
}

/// The payload carried by an [`Envelope`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Message {
    /// A command sent to a module.
    Command(Command),
    /// An event emitted by a module.
    Event(Event),
}

/// An envelope wraps a [`Message`] with provenance metadata.
///
/// Every message routed through the bus is wrapped in an [`Envelope`]. The
/// metadata fields make the bus auditable and enable future capability checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    /// Unique identifier of this envelope.
    pub id: Uuid,
    /// Source module / subsystem name.
    pub source: String,
    /// Optional correlation id to tie a command to its response event.
    pub correlation_id: Option<Uuid>,
    /// Time the envelope was created.
    pub timestamp: DateTime<Utc>,
    /// The actual message payload.
    pub message: Message,
}

impl Envelope {
    /// Wrap a [`Message`] in a new envelope tagged with the given source.
    pub fn new(source: impl Into<String>, message: Message) -> Self {
        Self {
            id: Uuid::new_v4(),
            source: source.into(),
            correlation_id: None,
            timestamp: Utc::now(),
            message,
        }
    }

    /// Builder helper to attach a correlation id.
    #[must_use]
    pub fn with_correlation_id(mut self, correlation_id: Uuid) -> Self {
        self.correlation_id = Some(correlation_id);
        self
    }
}

/// The capacity of every subscriber channel.
///
/// Small enough to surface back-pressure quickly, large enough to absorb short
/// bursts. Tuned later based on real workloads.
const DEFAULT_SUBSCRIBER_CAPACITY: usize = 128;

/// A subscription returned by [`MessageBus::subscribe`].
///
/// Holding the [`Subscription`] alive keeps the underlying channel open. When it
/// is dropped, the subscriber is removed from the bus on the next publish.
pub struct Subscription {
    /// Receiver end of the subscriber channel.
    pub receiver: mpsc::Receiver<Envelope>,
    /// Stable id for this subscription. Useful for diagnostics.
    pub id: Uuid,
}

/// The kernel-internal message bus.
///
/// `MessageBus` is cheaply cloneable; clones share the same underlying state and
/// can be handed out to modules and subsystems freely. See the
/// [module docs](self) for the guarded and unguarded modes.
#[derive(Clone, Default)]
pub struct MessageBus {
    inner: Arc<BusInner>,
}

#[derive(Default)]
struct BusInner {
    subscribers: RwLock<Vec<Subscriber>>,
    /// `true` when every publish needs a capability token.
    guarded: bool,
    /// Live tokens by id. Only a [`BusAuthority`] writes here.
    grants: RwLock<HashMap<Uuid, Grant>>,
}

struct Grant {
    holder: String,
    capability: String,
}

struct Subscriber {
    id: Uuid,
    tx: mpsc::Sender<Envelope>,
}

impl MessageBus {
    /// Construct a new, empty, **unguarded** bus. Same as
    /// [`MessageBus::unguarded`]; kept under this name so existing callers
    /// keep working. Prefer [`MessageBus::guarded`] for anything that loads
    /// modules you do not fully trust.
    pub fn new() -> Self {
        Self::unguarded()
    }

    /// Construct a bus with **no access control** (the explicit opt-out).
    ///
    /// Any holder of a clone may publish any message with any `source`.
    /// [`Self::publish_with_capability`] always fails on such a bus because
    /// nothing can issue tokens for it.
    pub fn unguarded() -> Self {
        Self::default()
    }

    /// Construct a bus on which **every publish is capability-checked**, and
    /// the [`BusAuthority`] that issues the tokens.
    pub fn guarded() -> (Self, BusAuthority) {
        let bus = Self {
            inner: Arc::new(BusInner {
                guarded: true,
                ..BusInner::default()
            }),
        };
        let authority = BusAuthority { bus: bus.clone() };
        (bus, authority)
    }

    /// Whether this bus enforces capability checks on every publish.
    pub fn is_guarded(&self) -> bool {
        self.inner.guarded
    }

    // -----------------------------------------------------------------------
    // Guarded publish
    // -----------------------------------------------------------------------

    /// Publish an [`Envelope`] under a [`CapabilityToken`].
    ///
    /// Returns [`KernelError::Denied`] unless all of these hold:
    ///
    /// 1. the token was issued by this bus's [`BusAuthority`] and not revoked;
    /// 2. `envelope.source` equals the token's holder;
    /// 3. the token's capability [permits](Capability::permits) the message.
    ///
    /// On success, routes the envelope to every subscriber.
    pub async fn publish_with_capability(
        &self,
        envelope: Envelope,
        token: &CapabilityToken,
    ) -> Result<()> {
        let denied = |envelope: &Envelope| KernelError::Denied {
            publisher: envelope.source.clone(),
            capability: Capability::required_for(&envelope.message).0,
        };

        {
            let grants = self.inner.grants.read().await;
            let live = grants
                .get(&token.id)
                .is_some_and(|g| g.holder == token.holder && g.capability == token.capability.0);
            if !live {
                return Err(denied(&envelope));
            }
        }
        if envelope.source != token.holder || !token.capability.permits(&envelope.message) {
            return Err(denied(&envelope));
        }
        self.publish_unchecked(envelope).await
    }

    // -----------------------------------------------------------------------
    // Subscribers
    // -----------------------------------------------------------------------

    /// Register a new subscriber and return a [`Subscription`] handle.
    pub async fn subscribe(&self) -> Subscription {
        let (tx, rx) = mpsc::channel(DEFAULT_SUBSCRIBER_CAPACITY);
        let id = Uuid::new_v4();
        self.inner
            .subscribers
            .write()
            .await
            .push(Subscriber { id, tx });
        Subscription { receiver: rx, id }
    }

    /// Publish an [`Envelope`] to every subscriber **without a token**.
    ///
    /// On a [guarded](Self::guarded) bus this always returns
    /// [`KernelError::Denied`]; use [`Self::publish_with_capability`]. On an
    /// [unguarded](Self::unguarded) bus it delivers with no check.
    ///
    /// Subscribers whose channels are closed are silently dropped. If a
    /// subscriber's channel is full the message is dropped *for that
    /// subscriber only* and a warning is traced; this prevents one slow
    /// subscriber from blocking the whole bus.
    pub async fn publish(&self, envelope: Envelope) -> Result<()> {
        if self.inner.guarded {
            return Err(KernelError::Denied {
                publisher: envelope.source.clone(),
                capability: Capability::required_for(&envelope.message).0,
            });
        }
        self.publish_unchecked(envelope).await
    }

    /// Kernel-internal event emission that skips the capability check. Used by
    /// the [`ModuleManager`](crate::module::ModuleManager) for lifecycle
    /// events; not reachable from outside this crate.
    pub(crate) async fn emit_kernel_event(&self, event: Event) -> Result<Uuid> {
        let envelope = Envelope::new("kernel", Message::Event(event));
        let id = envelope.id;
        self.publish_unchecked(envelope).await?;
        Ok(id)
    }

    /// Deliver to every subscriber. No access check: callers decide.
    async fn publish_unchecked(&self, envelope: Envelope) -> Result<()> {
        let mut subs = self.inner.subscribers.write().await;
        let mut alive = Vec::with_capacity(subs.len());

        for sub in subs.drain(..) {
            if sub.tx.is_closed() {
                tracing::debug!(subscriber = %sub.id, "dropping closed subscriber");
                continue;
            }
            match sub.tx.try_send(envelope.clone()) {
                Ok(()) => alive.push(sub),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(subscriber = %sub.id, "subscriber channel full; message dropped");
                    alive.push(sub);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    tracing::debug!(subscriber = %sub.id, "subscriber closed during publish");
                }
            }
        }

        *subs = alive;
        Ok(())
    }

    /// Convenience helper: wrap a [`Command`] in an [`Envelope`] and
    /// [`publish`](Self::publish) it (so it is denied on a guarded bus).
    pub async fn send_command(&self, source: impl Into<String>, command: Command) -> Result<Uuid> {
        let envelope = Envelope::new(source, Message::Command(command));
        let id = envelope.id;
        self.publish(envelope).await?;
        Ok(id)
    }

    /// Convenience helper: wrap an [`Event`] in an [`Envelope`] and
    /// [`publish`](Self::publish) it (so it is denied on a guarded bus).
    pub async fn emit_event(&self, source: impl Into<String>, event: Event) -> Result<Uuid> {
        let envelope = Envelope::new(source, Message::Event(event));
        let id = envelope.id;
        self.publish(envelope).await?;
        Ok(id)
    }

    /// Returns the number of live subscribers (best-effort).
    pub async fn subscriber_count(&self) -> usize {
        self.inner.subscribers.read().await.len()
    }
}

impl std::fmt::Debug for MessageBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageBus")
            .field("guarded", &self.inner.guarded)
            .finish_non_exhaustive()
    }
}

// `From<mpsc::error::SendError<T>>` is hard to implement generically because
// `T` would have to be `'static`. Instead we expose a small helper that callers
// can use when they explicitly want to convert a send failure.
impl<T> From<mpsc::error::SendError<T>> for KernelError {
    fn from(err: mpsc::error::SendError<T>) -> Self {
        KernelError::Bus(format!("channel send failed: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_delivers_to_all_subscribers() {
        let bus = MessageBus::new();
        let mut sub_a = bus.subscribe().await;
        let mut sub_b = bus.subscribe().await;
        assert_eq!(bus.subscriber_count().await, 2);

        bus.send_command("test", Command::Ping).await.unwrap();

        let a = sub_a.receiver.recv().await.expect("a received");
        let b = sub_b.receiver.recv().await.expect("b received");
        assert!(matches!(a.message, Message::Command(Command::Ping)));
        assert!(matches!(b.message, Message::Command(Command::Ping)));
    }

    #[tokio::test]
    async fn closed_subscribers_are_pruned() {
        let bus = MessageBus::new();
        {
            let _sub = bus.subscribe().await;
            assert_eq!(bus.subscriber_count().await, 1);
        }
        // Dropping the subscription closes the receiver end. The bus prunes it
        // on the next publish.
        bus.emit_event("test", Event::Pong { from: "x".into() })
            .await
            .unwrap();
        assert_eq!(bus.subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn envelope_carries_provenance() {
        let bus = MessageBus::new();
        let mut sub = bus.subscribe().await;

        bus.emit_event(
            "kernel",
            Event::ModuleStarted {
                module_id: "echo".into(),
            },
        )
        .await
        .unwrap();

        let env = sub.receiver.recv().await.unwrap();
        assert_eq!(env.source, "kernel");
        assert!(env.id != Uuid::nil());
        match env.message {
            Message::Event(Event::ModuleStarted { module_id }) => {
                assert_eq!(module_id, "echo");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn correlation_id_round_trips() {
        let bus = MessageBus::new();
        let mut sub = bus.subscribe().await;
        let cid = Uuid::new_v4();

        let env = Envelope::new("test", Message::Command(Command::Ping)).with_correlation_id(cid);
        bus.publish(env).await.unwrap();

        let received = sub.receiver.recv().await.unwrap();
        assert_eq!(received.correlation_id, Some(cid));
    }

    // -------------------------------------------------------------------
    // Capability ACL tests (R-19, S-08)
    // -------------------------------------------------------------------

    fn invoke(module_id: &str, method: &str) -> Message {
        Message::Command(Command::Invoke {
            module_id: module_id.into(),
            method: method.into(),
            payload: serde_json::Value::Null,
        })
    }

    #[tokio::test]
    async fn granted_capability_allows_publish() {
        let (bus, authority) = MessageBus::guarded();
        let mut sub = bus.subscribe().await;

        let token = authority
            .grant("planner", Capability::new("browser:navigate"))
            .await;
        let env = Envelope::new("planner", invoke("browser", "navigate"));
        bus.publish_with_capability(env, &token).await.unwrap();

        let recv = sub.receiver.recv().await.unwrap();
        assert_eq!(recv.source, "planner");
        assert!(matches!(
            recv.message,
            Message::Command(Command::Invoke { .. })
        ));
    }

    #[tokio::test]
    async fn guarded_bus_denies_plain_publish() {
        let (bus, _authority) = MessageBus::guarded();
        assert!(bus.is_guarded());
        let mut sub = bus.subscribe().await;

        let err = bus.send_command("anyone", Command::Ping).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
        let err = bus
            .emit_event("anyone", Event::Pong { from: "x".into() })
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
        let err = bus
            .publish(Envelope::new("anyone", invoke("browser", "navigate")))
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
        assert!(sub.receiver.try_recv().is_err(), "nothing was delivered");
    }

    /// S-08: a module holding only a bus clone cannot grant itself anything.
    /// The only tokens it could present are ones issued for a different bus,
    /// and those are refused.
    #[tokio::test]
    async fn unauthorised_grant_is_refused() {
        let (bus, _authority) = MessageBus::guarded();
        let mut sub = bus.subscribe().await;

        // The attacker builds its own bus to get an authority, and issues
        // itself the exact token it wants.
        let (_rogue_bus, rogue_authority) = MessageBus::guarded();
        let forged = rogue_authority
            .grant("planner", Capability::new("browser:navigate"))
            .await;

        let env = Envelope::new("planner", invoke("browser", "navigate"));
        let err = bus.publish_with_capability(env, &forged).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
        assert!(sub.receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn token_is_bound_to_its_holder() {
        let (bus, authority) = MessageBus::guarded();
        let token = authority
            .grant("planner", Capability::new("browser:navigate"))
            .await;

        // Same capability, but the envelope claims another source.
        let env = Envelope::new("someone-else", invoke("browser", "navigate"));
        let err = bus.publish_with_capability(env, &token).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
    }

    #[tokio::test]
    async fn token_is_bound_to_the_message() {
        let (bus, authority) = MessageBus::guarded();
        let token = authority
            .grant("planner", Capability::new("browser:navigate"))
            .await;

        for message in [
            invoke("browser", "click"),
            invoke("mirror", "navigate"),
            Message::Command(Command::Ping),
            Message::Command(Command::Stop {
                module_id: "browser".into(),
            }),
            Message::Event(Event::Pong {
                from: "planner".into(),
            }),
        ] {
            let env = Envelope::new("planner", message);
            let err = bus.publish_with_capability(env, &token).await.unwrap_err();
            match err {
                KernelError::Denied { publisher, .. } => assert_eq!(publisher, "planner"),
                other => panic!("expected Denied, got {other}"),
            }
        }
    }

    #[tokio::test]
    async fn wildcard_covers_one_modules_methods_only() {
        let (bus, authority) = MessageBus::guarded();
        let token = authority
            .grant("planner", Capability::new("browser:*"))
            .await;

        bus.publish_with_capability(Envelope::new("planner", invoke("browser", "click")), &token)
            .await
            .unwrap();
        let err = bus
            .publish_with_capability(Envelope::new("planner", invoke("mirror", "query")), &token)
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }));
    }

    #[tokio::test]
    async fn revoked_capability_is_denied() {
        let (bus, authority) = MessageBus::guarded();
        let token = authority
            .grant("mirror-client", Capability::new("mirror:sync"))
            .await;
        let other = authority
            .grant("mirror-client", Capability::new("mirror:query"))
            .await;
        authority.revoke(&token).await;

        let env = Envelope::new("mirror-client", invoke("mirror", "sync"));
        let err = bus.publish_with_capability(env, &token).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }));

        assert_eq!(authority.revoke_holder("mirror-client").await, 1);
        let env = Envelope::new("mirror-client", invoke("mirror", "query"));
        let err = bus.publish_with_capability(env, &other).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }));
    }

    #[tokio::test]
    async fn authority_publishes_without_a_token() {
        let (bus, authority) = MessageBus::guarded();
        let mut sub = bus.subscribe().await;
        authority
            .publish(Envelope::new("kernel", Message::Command(Command::Ping)))
            .await
            .unwrap();
        let recv = sub.receiver.recv().await.unwrap();
        assert!(matches!(recv.message, Message::Command(Command::Ping)));
    }

    #[tokio::test]
    async fn unguarded_publish_bypasses_acl() {
        // The explicit opt-out: plain publish works, and so does `new()`.
        for bus in [MessageBus::unguarded(), MessageBus::new()] {
            assert!(!bus.is_guarded());
            let mut sub = bus.subscribe().await;
            bus.send_command("kernel-internal", Command::Ping)
                .await
                .unwrap();
            let recv = sub.receiver.recv().await.unwrap();
            assert!(matches!(recv.message, Message::Command(Command::Ping)));
        }
    }

    #[tokio::test]
    async fn tokens_do_not_work_on_an_unguarded_bus() {
        let bus = MessageBus::unguarded();
        let (_other, authority) = MessageBus::guarded();
        let token = authority.grant("x", Capability::new("@ping")).await;
        let env = Envelope::new("x", Message::Command(Command::Ping));
        let err = bus.publish_with_capability(env, &token).await.unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }));
    }
}
