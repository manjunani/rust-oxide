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
//!   This is what the kernel uses by default:
//!   [`Kernel::in_memory`](crate::Kernel::in_memory) and
//!   [`Kernel::with_registry`](crate::Kernel::with_registry) build guarded
//!   buses. The constructor returns the bus together with a [`BusAuthority`],
//!   the only handle that can issue or revoke [`CapabilityToken`]s. Each token
//!   is bound to one holder id and one capability, and the bus checks both
//!   against the envelope (`source` and message).
//! * [`MessageBus::unguarded`] (also what a bare [`MessageBus::new`] and
//!   `Default` build, so standalone uses and tests keep working) — the
//!   explicit opt-out. Anything with a bus clone may publish anything,
//!   `Envelope::source` is whatever the sender wrote, and no tokens can be
//!   issued.
//!
//! ### Scoped buses
//!
//! [`BusAuthority::scoped_bus`] returns a bus clone that carries a holder id
//! and the tokens issued to it. Plain [`MessageBus::publish`],
//! [`MessageBus::send_command`] and [`MessageBus::emit_event`] on such a clone
//! succeed when one of its tokens covers the envelope, so module code keeps
//! calling `emit_event(my_id, ..)` and never sees a token.
//! [`ModuleManager::init`](crate::module::ModuleManager::init) hands each
//! module such a clone, scoped to its id with the right to emit its own events
//! ([`Capability::event_for`]). On an unscoped clone of a guarded bus, plain
//! publishes are denied; [`MessageBus::publish_with_capability`] takes an
//! explicit token.
//!
//! ## Routing
//!
//! Commands are routed, events are broadcast:
//!
//! | Subscription | Receives |
//! |---|---|
//! | `subscribe()` on a bus scoped to module `m` | commands addressed to `m` (`Invoke` / `Start` / `Stop` with `module_id == m`), every `Ping`, every event |
//! | `subscribe()` on an unscoped guarded bus | every event, no commands |
//! | `subscribe()` on an unscoped unguarded bus | everything (old behaviour) |
//! | [`MessageBus::subscribe_all`] / [`BusAuthority::subscribe_all`] | everything; on a guarded bus needs the [`Capability::monitor`] right |
//!
//! So a module cannot read the commands (and payloads) sent to other modules.
//! Events stay broadcast: a reply is visible to every subscriber, so do not
//! put secrets in reply payloads. The checks protect against other code in
//! the same process only as far as Rust privacy does (no `unsafe`).
//!
//! ## Replies
//!
//! A module answers a command with an event that carries the command's
//! [`Envelope::reply_correlation_id`] (see [`MessageBus::emit_reply`]); the
//! bundled modules all do this, so callers match replies by correlation id.
//!
//! ## Topology
//!
//! ```text
//! +--------+   send()   +-----------+   route   +-----------+
//! | Sender | ---------> | MessageBus| --------> | Subscriber|
//! +--------+            +-----------+           +-----------+
//! ```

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
/// A module id may not contain `:` or start with `@` (see
/// [`validate_module_id`]; the module manager refuses such ids). That keeps
/// the names unambiguous: `"a:b:c"` always means method `b:c` of module `a`,
/// and the `@` names never collide with a module. A message addressed to, or
/// emitted as, such an id is never permitted, and [`Capability::invoke`] /
/// [`Capability::event_for`] given such an id return a capability that
/// permits nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capability(pub String);

/// Check that `id` can be used as a module id: not empty, no `:` (the
/// separator in capability names) and no leading `@` (reserved for kernel
/// capabilities such as `"@ping"`).
///
/// # Errors
///
/// [`KernelError::Module`] naming the rule that `id` breaks.
pub fn validate_module_id(id: &str) -> Result<()> {
    let problem = if id.is_empty() {
        "is empty"
    } else if id.contains(':') {
        "contains ':' (the capability separator)"
    } else if id.starts_with('@') {
        "starts with '@' (reserved for kernel capabilities)"
    } else {
        return Ok(());
    };
    Err(KernelError::Module(format!(
        "invalid module id `{id}`: {problem}"
    )))
}

fn is_valid_module_id(id: &str) -> bool {
    validate_module_id(id).is_ok()
}

/// Prefix of capabilities built from an invalid module id. No message ever
/// requires a name with this prefix, so such a capability permits nothing.
const INVALID_PREFIX: &str = "@invalid-module-id:";

impl Capability {
    /// Create a capability name from any string.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The right to emit events as `module_id` (`"@event:<module_id>"`),
    /// including `Pong { from: module_id }`.
    ///
    /// For an invalid module id (see [`validate_module_id`]) the result
    /// permits nothing.
    pub fn event_for(module_id: &str) -> Self {
        if !is_valid_module_id(module_id) {
            return Self(format!("{INVALID_PREFIX}@event:{module_id}"));
        }
        Self(format!("@event:{module_id}"))
    }

    /// The right to invoke `method` on `module_id` (`"<module_id>:<method>"`;
    /// pass `"*"` as the method for every method of that module).
    ///
    /// For an invalid module id (see [`validate_module_id`]), e.g. `"a:b"`,
    /// the result permits nothing; in particular `invoke("a:b", "c")` does
    /// not allow method `b:c` of module `a`.
    pub fn invoke(module_id: &str, method: &str) -> Self {
        if !is_valid_module_id(module_id) {
            return Self(format!("{INVALID_PREFIX}{module_id}:{method}"));
        }
        Self(format!("{module_id}:{method}"))
    }

    /// The right to read every message on a guarded bus, commands to other
    /// modules included ([`MessageBus::subscribe_all`]). No message needs
    /// it, so it never allows a publish.
    pub fn monitor() -> Self {
        Self("@monitor".to_string())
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
    ///
    /// Always false when the message is addressed to, or emitted as, an
    /// invalid module id (see [`validate_module_id`]).
    pub fn permits(&self, message: &Message) -> bool {
        let target = match message {
            Message::Command(
                Command::Invoke { module_id, .. }
                | Command::Start { module_id }
                | Command::Stop { module_id },
            ) => Some(module_id),
            Message::Command(Command::Ping) => None,
            Message::Event(
                Event::ModuleStarted { module_id }
                | Event::ModuleStopped { module_id }
                | Event::Custom { module_id, .. }
                | Event::Pong { from: module_id },
            ) => Some(module_id),
        };
        if target.is_some_and(|id| !is_valid_module_id(id)) {
            return false;
        }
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

    /// Grant `holder` every capability in `capabilities` and return a bus
    /// clone scoped to `holder` that publishes with those tokens (see the
    /// [module docs](self#scoped-buses)). Its `subscribe()` gets the routed
    /// view for `holder`.
    ///
    /// The tokens live as long as they are not revoked;
    /// [`Self::revoke_holder`] invalidates every clone of the scoped bus.
    pub async fn scoped_bus(
        &self,
        holder: impl Into<String>,
        capabilities: impl IntoIterator<Item = Capability>,
    ) -> MessageBus {
        let holder = holder.into();
        let mut tokens = Vec::new();
        for capability in capabilities {
            tokens.push(self.grant(holder.clone(), capability).await);
        }
        self.bus.with_scope(Scope { holder, tokens })
    }

    /// The bus a module gets: scoped to `module_id`, allowed to emit events as
    /// `module_id` ([`Capability::event_for`]) and nothing else.
    pub async fn module_bus(&self, module_id: &str) -> MessageBus {
        self.scoped_bus(module_id, [Capability::event_for(module_id)])
            .await
    }

    /// Subscribe to every message on the bus (a kernel-side monitor).
    pub async fn subscribe_all(&self) -> Subscription {
        self.bus.subscribe_route(Route::All).await
    }

    /// A second handle to the same authority, for the kernel's own use.
    pub(crate) fn duplicate(&self) -> Self {
        Self {
            bus: self.bus.unscoped(),
        }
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

    /// The correlation id a reply to this envelope should carry: its own
    /// `correlation_id` when the sender set one, else its envelope `id`.
    ///
    /// The bundled modules answer every `Command::Invoke` with
    /// [`MessageBus::emit_reply`]`(.., Some(cmd.reply_correlation_id()), ..)`,
    /// so a caller can match the reply either to the correlation id it chose
    /// or to the id [`MessageBus::send_command`] returned.
    pub fn reply_correlation_id(&self) -> Uuid {
        self.correlation_id.unwrap_or(self.id)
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
/// [module docs](self) for the guarded and unguarded modes, scoped clones and
/// routing.
#[derive(Clone)]
pub struct MessageBus {
    inner: Arc<BusInner>,
    /// Set on clones made by [`BusAuthority::scoped_bus`] (and by the module
    /// manager): who this clone publishes and subscribes as.
    scope: Option<Arc<Scope>>,
}

impl Default for MessageBus {
    /// Same as [`MessageBus::new`]: an unguarded bus.
    fn default() -> Self {
        Self::new()
    }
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

/// Identity and rights of a scoped bus clone.
struct Scope {
    holder: String,
    tokens: Vec<CapabilityToken>,
}

/// Which envelopes a subscriber receives (see the routing table in the
/// [module docs](self#routing)).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    /// Everything.
    All,
    /// Events only.
    Events,
    /// Commands addressed to this module, every `Ping`, every event.
    Module(String),
}

impl Route {
    fn delivers(&self, message: &Message) -> bool {
        match (self, message) {
            (Route::All, _) | (_, Message::Event(_)) => true,
            (Route::Events, Message::Command(_)) => false,
            (Route::Module(_), Message::Command(Command::Ping)) => true,
            (
                Route::Module(me),
                Message::Command(
                    Command::Invoke { module_id, .. }
                    | Command::Start { module_id }
                    | Command::Stop { module_id },
                ),
            ) => module_id == me,
        }
    }
}

struct Subscriber {
    id: Uuid,
    tx: mpsc::Sender<Envelope>,
    route: Route,
}

impl MessageBus {
    /// Construct a new, empty, **unguarded** bus. Same as
    /// [`MessageBus::unguarded`]; kept under this name so existing callers
    /// keep working. The [`Kernel`](crate::Kernel) constructors build a
    /// guarded bus; prefer [`MessageBus::guarded`] for anything that loads
    /// modules you do not fully trust.
    pub fn new() -> Self {
        Self::unguarded()
    }

    /// Construct a bus with **no access control** (the explicit opt-out).
    ///
    /// Any holder of a clone may publish any message with any `source`, and
    /// an unscoped `subscribe()` sees every message.
    /// [`Self::publish_with_capability`] always fails on such a bus because
    /// nothing can issue tokens for it.
    pub fn unguarded() -> Self {
        Self {
            inner: Arc::new(BusInner::default()),
            scope: None,
        }
    }

    /// Construct a bus on which **every publish is capability-checked**, and
    /// the [`BusAuthority`] that issues the tokens.
    pub fn guarded() -> (Self, BusAuthority) {
        let bus = Self {
            inner: Arc::new(BusInner {
                guarded: true,
                ..BusInner::default()
            }),
            scope: None,
        };
        let authority = BusAuthority { bus: bus.clone() };
        (bus, authority)
    }

    /// Whether this bus enforces capability checks on every publish.
    pub fn is_guarded(&self) -> bool {
        self.inner.guarded
    }

    /// The holder id this clone is scoped to, if any (see
    /// [`BusAuthority::scoped_bus`]).
    pub fn holder(&self) -> Option<&str> {
        self.scope.as_deref().map(|s| s.holder.as_str())
    }

    /// A clone of this bus with `scope` attached.
    fn with_scope(&self, scope: Scope) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            scope: Some(Arc::new(scope)),
        }
    }

    /// A clone of this bus without any scope.
    fn unscoped(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            scope: None,
        }
    }

    /// A clone scoped to `holder` with **no** tokens: gets the routed view for
    /// `holder` and can publish only on an unguarded bus. Used by the module
    /// manager when it has no [`BusAuthority`].
    pub(crate) fn scoped_without_tokens(&self, holder: &str) -> Self {
        self.with_scope(Scope {
            holder: holder.to_string(),
            tokens: Vec::new(),
        })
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
    /// On success, routes the envelope (see the [module docs](self#routing)).
    pub async fn publish_with_capability(
        &self,
        envelope: Envelope,
        token: &CapabilityToken,
    ) -> Result<()> {
        if !self.token_is_live(token).await
            || envelope.source != token.holder
            || !token.capability.permits(&envelope.message)
        {
            return Err(denied(&envelope));
        }
        self.publish_unchecked(envelope).await
    }

    /// Whether `token` was issued by this bus's authority and not revoked.
    async fn token_is_live(&self, token: &CapabilityToken) -> bool {
        self.inner
            .grants
            .read()
            .await
            .get(&token.id)
            .is_some_and(|g| g.holder == token.holder && g.capability == token.capability.0)
    }

    // -----------------------------------------------------------------------
    // Subscribers
    // -----------------------------------------------------------------------

    /// Register a new subscriber and return a [`Subscription`] handle.
    ///
    /// What it receives depends on the clone (see the
    /// [routing table](self#routing)): on a clone scoped to module `m`, the
    /// commands addressed to `m`, every `Ping` and every event; on an
    /// unscoped guarded bus, events only; on an unscoped unguarded bus,
    /// everything.
    pub async fn subscribe(&self) -> Subscription {
        let route = match (&self.scope, self.inner.guarded) {
            (Some(scope), _) => Route::Module(scope.holder.clone()),
            (None, true) => Route::Events,
            (None, false) => Route::All,
        };
        self.subscribe_route(route).await
    }

    /// Subscribe to **every** message, commands to other modules included.
    ///
    /// Always allowed on an unguarded bus. On a guarded bus this clone must
    /// be scoped to a holder with a live [`Capability::monitor`] token;
    /// otherwise returns [`KernelError::Denied`]. The kernel itself uses
    /// [`BusAuthority::subscribe_all`].
    pub async fn subscribe_all(&self) -> Result<Subscription> {
        if self.inner.guarded {
            let monitor = Capability::monitor();
            let mut allowed = false;
            if let Some(scope) = &self.scope {
                for token in scope.tokens.iter().filter(|t| t.capability == monitor) {
                    if self.token_is_live(token).await {
                        allowed = true;
                        break;
                    }
                }
            }
            if !allowed {
                return Err(KernelError::Denied {
                    publisher: self.holder().unwrap_or("<unscoped>").to_string(),
                    capability: monitor.0,
                });
            }
        }
        Ok(self.subscribe_route(Route::All).await)
    }

    /// Kernel-internal: subscribe to every message without a check.
    pub(crate) async fn subscribe_everything(&self) -> Subscription {
        self.subscribe_route(Route::All).await
    }

    async fn subscribe_route(&self, route: Route) -> Subscription {
        let (tx, rx) = mpsc::channel(DEFAULT_SUBSCRIBER_CAPACITY);
        let id = Uuid::new_v4();
        self.inner
            .subscribers
            .write()
            .await
            .push(Subscriber { id, tx, route });
        Subscription { receiver: rx, id }
    }

    /// Publish an [`Envelope`].
    ///
    /// * Unguarded bus: delivered with no check.
    /// * Guarded bus, clone scoped by [`BusAuthority::scoped_bus`]: delivered
    ///   if one of the clone's tokens covers it (same checks as
    ///   [`Self::publish_with_capability`]), else [`KernelError::Denied`].
    /// * Guarded bus, unscoped clone: always [`KernelError::Denied`].
    ///
    /// Subscribers whose channels are closed are silently dropped. If a
    /// subscriber's channel is full the message is dropped *for that
    /// subscriber only* and a warning is traced; this prevents one slow
    /// subscriber from blocking the whole bus.
    pub async fn publish(&self, envelope: Envelope) -> Result<()> {
        if !self.inner.guarded {
            return self.publish_unchecked(envelope).await;
        }
        let token = self.scope.as_deref().and_then(|scope| {
            scope
                .tokens
                .iter()
                .find(|t| t.holder == envelope.source && t.capability.permits(&envelope.message))
        });
        match token {
            Some(token) => self.publish_with_capability(envelope, token).await,
            None => Err(denied(&envelope)),
        }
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

    /// Route to the matching subscribers. No access check: callers decide.
    async fn publish_unchecked(&self, envelope: Envelope) -> Result<()> {
        let mut subs = self.inner.subscribers.write().await;
        let mut alive = Vec::with_capacity(subs.len());

        for sub in subs.drain(..) {
            if sub.tx.is_closed() {
                tracing::debug!(subscriber = %sub.id, "dropping closed subscriber");
                continue;
            }
            if !sub.route.delivers(&envelope.message) {
                alive.push(sub);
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
    /// [`publish`](Self::publish) it.
    pub async fn send_command(&self, source: impl Into<String>, command: Command) -> Result<Uuid> {
        let envelope = Envelope::new(source, Message::Command(command));
        let id = envelope.id;
        self.publish(envelope).await?;
        Ok(id)
    }

    /// Convenience helper: wrap an [`Event`] in an [`Envelope`] and
    /// [`publish`](Self::publish) it.
    pub async fn emit_event(&self, source: impl Into<String>, event: Event) -> Result<Uuid> {
        self.emit_reply(source, None, event).await
    }

    /// Like [`Self::emit_event`], but the envelope carries `correlation_id`
    /// (when `Some`). Modules answer a command with this, passing the
    /// command's [`Envelope::correlation_id`], so callers can match the reply
    /// to their call.
    pub async fn emit_reply(
        &self,
        source: impl Into<String>,
        correlation_id: Option<Uuid>,
        event: Event,
    ) -> Result<Uuid> {
        let mut envelope = Envelope::new(source, Message::Event(event));
        envelope.correlation_id = correlation_id;
        let id = envelope.id;
        self.publish(envelope).await?;
        Ok(id)
    }

    /// Returns the number of live subscribers (best-effort).
    pub async fn subscriber_count(&self) -> usize {
        self.inner.subscribers.read().await.len()
    }
}

fn denied(envelope: &Envelope) -> KernelError {
    KernelError::Denied {
        publisher: envelope.source.clone(),
        capability: Capability::required_for(&envelope.message).0,
    }
}

impl std::fmt::Debug for MessageBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageBus")
            .field("guarded", &self.inner.guarded)
            .field("holder", &self.holder())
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
        let bus = MessageBus::unguarded();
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
        let bus = MessageBus::unguarded();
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
        let bus = MessageBus::unguarded();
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
        let bus = MessageBus::unguarded();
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

    /// `invoke("a:b", "c")` must not allow method `b:c` of module `a`, and
    /// ids with `:` or a leading `@` are never valid targets.
    #[test]
    fn colon_in_module_id_does_not_widen_a_capability() {
        let cap = Capability::invoke("a:b", "c");
        assert!(!cap.permits(&invoke("a", "b:c")));
        assert!(!cap.permits(&invoke("a:b", "c")));
        assert!(!Capability::invoke("a:b", "*").permits(&invoke("a", "b:c")));
        assert!(!Capability::new("a:b:*").permits(&invoke("a:b", "x")));
        assert!(
            !Capability::event_for("a:b").permits(&Message::Event(Event::Custom {
                module_id: "a:b".into(),
                kind: "k".into(),
                payload: serde_json::Value::Null,
            }))
        );
        assert!(
            !Capability::new("@lifecycle:@ping").permits(&Message::Command(Command::Start {
                module_id: "@ping".into()
            }))
        );

        // Valid ids keep working; a method may still contain ':'.
        assert!(Capability::invoke("a", "b:c").permits(&invoke("a", "b:c")));
        assert!(Capability::invoke("a", "*").permits(&invoke("a", "b")));
        assert!(Capability::new("a:b:c").permits(&invoke("a", "b:c")));
    }

    #[test]
    fn validate_module_id_rules() {
        for ok in ["mirror", "oxide-mirror", "a_b.c", "Browser1"] {
            assert!(validate_module_id(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a:b", ":", "@ping", "@event"] {
            assert!(validate_module_id(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn granted_capability_allows_publish() {
        let (bus, authority) = MessageBus::guarded();
        let mut sub = authority.subscribe_all().await;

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
        let (_bus, authority) = MessageBus::guarded();
        let mut sub = authority.subscribe_all().await;
        authority
            .publish(Envelope::new("kernel", Message::Command(Command::Ping)))
            .await
            .unwrap();
        let recv = sub.receiver.recv().await.unwrap();
        assert!(matches!(recv.message, Message::Command(Command::Ping)));
    }

    #[tokio::test]
    async fn unguarded_publish_bypasses_acl() {
        // The explicit opt-out: plain publish works.
        let bus = MessageBus::unguarded();
        assert!(!bus.is_guarded());
        let mut sub = bus.subscribe().await;
        bus.send_command("kernel-internal", Command::Ping)
            .await
            .unwrap();
        let recv = sub.receiver.recv().await.unwrap();
        assert!(matches!(recv.message, Message::Command(Command::Ping)));
    }

    // -------------------------------------------------------------------
    // S-20: guarded by default, scoped buses
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn new_and_default_stay_unguarded() {
        // Backward compatible: a bare bus is the opt-out; the kernel builds
        // guarded buses (see kernel.rs tests).
        for bus in [MessageBus::new(), MessageBus::default()] {
            assert!(!bus.is_guarded());
            bus.send_command("x", Command::Ping).await.unwrap();
        }
    }

    #[test]
    fn reply_correlation_id_falls_back_to_envelope_id() {
        let env = Envelope::new("c", Message::Command(Command::Ping));
        assert_eq!(env.reply_correlation_id(), env.id);
        let cid = Uuid::new_v4();
        let env = env.with_correlation_id(cid);
        assert_eq!(env.reply_correlation_id(), cid);
    }

    #[tokio::test]
    async fn scoped_bus_publishes_with_its_tokens_only() {
        let (bus, authority) = MessageBus::guarded();
        let mut all = authority.subscribe_all().await;
        let module = authority.module_bus("mirror").await;
        assert_eq!(module.holder(), Some("mirror"));

        // Its own events: allowed through plain emit_event.
        module
            .emit_event(
                "mirror",
                Event::Custom {
                    module_id: "mirror".into(),
                    kind: "sync.ok".into(),
                    payload: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        assert!(all.receiver.recv().await.is_some());

        // Not: another module's events, a forged source, or commands.
        for (source, message) in [
            (
                "mirror",
                Message::Event(Event::ModuleStarted {
                    module_id: "browser".into(),
                }),
            ),
            (
                "browser",
                Message::Event(Event::ModuleStarted {
                    module_id: "browser".into(),
                }),
            ),
            ("mirror", invoke("browser", "navigate")),
            ("mirror", Message::Command(Command::Ping)),
        ] {
            let err = module
                .publish(Envelope::new(source, message))
                .await
                .unwrap_err();
            assert!(matches!(err, KernelError::Denied { .. }), "got {err}");
        }
        // The unscoped bus still denies everything.
        assert!(bus.send_command("mirror", Command::Ping).await.is_err());

        // Revoking the holder disables every clone of the scoped bus.
        assert_eq!(authority.revoke_holder("mirror").await, 1);
        let err = module
            .emit_event(
                "mirror",
                Event::Pong {
                    from: "mirror".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Denied { .. }));
    }

    #[tokio::test]
    async fn emit_reply_carries_correlation_id() {
        let (_bus, authority) = MessageBus::guarded();
        let mut all = authority.subscribe_all().await;
        let module = authority.module_bus("m").await;
        let cid = Uuid::new_v4();
        module
            .emit_reply("m", Some(cid), Event::Pong { from: "m".into() })
            .await
            .unwrap();
        assert_eq!(all.receiver.recv().await.unwrap().correlation_id, Some(cid));
    }

    // -------------------------------------------------------------------
    // S-21: routing
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn invoke_reaches_only_the_target_module() {
        let (_bus, authority) = MessageBus::guarded();
        let mirror = authority.module_bus("mirror").await;
        let browser = authority.module_bus("browser").await;
        let mut mirror_sub = mirror.subscribe().await;
        let mut browser_sub = browser.subscribe().await;
        let client = authority
            .scoped_bus("client", [Capability::invoke("mirror", "*")])
            .await;
        let mut client_sub = client.subscribe().await;

        client
            .publish(Envelope::new("client", invoke("mirror", "query")))
            .await
            .unwrap();

        let got = mirror_sub.receiver.recv().await.unwrap();
        assert!(matches!(
            got.message,
            Message::Command(Command::Invoke { .. })
        ));
        assert!(browser_sub.receiver.try_recv().is_err(), "browser saw it");
        assert!(client_sub.receiver.try_recv().is_err(), "client saw it");

        // Events stay broadcast: everyone sees the reply.
        mirror
            .emit_event(
                "mirror",
                Event::Pong {
                    from: "mirror".into(),
                },
            )
            .await
            .unwrap();
        for sub in [&mut mirror_sub, &mut browser_sub, &mut client_sub] {
            let env = sub.receiver.recv().await.unwrap();
            assert!(matches!(env.message, Message::Event(Event::Pong { .. })));
        }
    }

    #[tokio::test]
    async fn lifecycle_commands_and_ping_are_routed() {
        let (_bus, authority) = MessageBus::guarded();
        let mut a = authority.module_bus("a").await.subscribe().await;
        let mut b = authority.module_bus("b").await.subscribe().await;
        authority
            .publish(Envelope::new(
                "kernel",
                Message::Command(Command::Stop {
                    module_id: "a".into(),
                }),
            ))
            .await
            .unwrap();
        authority
            .publish(Envelope::new("kernel", Message::Command(Command::Ping)))
            .await
            .unwrap();
        assert!(matches!(
            a.receiver.recv().await.unwrap().message,
            Message::Command(Command::Stop { .. })
        ));
        assert!(matches!(
            a.receiver.recv().await.unwrap().message,
            Message::Command(Command::Ping)
        ));
        assert!(matches!(
            b.receiver.recv().await.unwrap().message,
            Message::Command(Command::Ping)
        ));
        assert!(b.receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn unscoped_guarded_subscriber_sees_events_only() {
        let (bus, authority) = MessageBus::guarded();
        let mut sub = bus.subscribe().await;
        authority
            .publish(Envelope::new("kernel", invoke("mirror", "query")))
            .await
            .unwrap();
        authority
            .publish(Envelope::new(
                "kernel",
                Message::Event(Event::Pong { from: "k".into() }),
            ))
            .await
            .unwrap();
        let env = sub.receiver.recv().await.unwrap();
        assert!(matches!(env.message, Message::Event(_)));
        assert!(sub.receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn monitor_needs_the_monitor_capability() {
        let (bus, authority) = MessageBus::guarded();
        assert!(matches!(
            bus.subscribe_all().await,
            Err(KernelError::Denied { .. })
        ));
        let plain = authority.module_bus("plain").await;
        assert!(plain.subscribe_all().await.is_err());

        let observer = authority
            .scoped_bus("observer", [Capability::monitor()])
            .await;
        let mut sub = observer.subscribe_all().await.unwrap();
        // A monitor token does not allow publishing.
        assert!(observer
            .send_command("observer", Command::Ping)
            .await
            .is_err());
        authority
            .publish(Envelope::new("kernel", invoke("mirror", "query")))
            .await
            .unwrap();
        assert!(matches!(
            sub.receiver.recv().await.unwrap().message,
            Message::Command(Command::Invoke { .. })
        ));

        authority.revoke_holder("observer").await;
        assert!(observer.subscribe_all().await.is_err());

        // On an unguarded bus anyone may monitor.
        assert!(MessageBus::unguarded().subscribe_all().await.is_ok());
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
