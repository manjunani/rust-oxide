//! # Bus Bridge — bus-over-TLS for cross-process kernels (R-21)
//!
//! [`BusBridge`] relays `oxide_k::bus::Envelope` messages from one kernel to
//! another over a TLS connection, using the JSON-line framing of
//! [`crate::tcp`]. The link is one-way: the client forwards, the server
//! publishes onto its local bus.
//!
//! ## Protocol
//!
//! The client sends one JSON-serialized [`oxide_k::bus::Envelope`] per line
//! (`\n` terminated). A line longer than [`crate::tcp::MAX_LINE_BYTES`] drops
//! the connection.
//!
//! ## Security
//!
//! Anything published on the kernel bus can drive modules, so the server
//! side is **deny by default**:
//!
//! * **Authentication.** A connection is forwarded only if the client
//!   presented a TLS certificate that the acceptor verified, i.e. the
//!   acceptor was built with mutual TLS
//!   ([`crate::tcp::tls_server_config_mtls`]). With a server-only TLS config
//!   ([`crate::tcp::tls_server_config`]) TLS gives confidentiality but does
//!   **not** identify the client, and every connection is refused unless the
//!   policy says [`BridgePolicy::insecure_allow_unauthenticated`].
//! * **Allowlist.** [`BridgePolicy`] names what a remote peer may publish:
//!   `Event::Custom` kinds, `Command::Invoke` targets (module, or module +
//!   method) and `Command::Ping`. Everything else is dropped and logged.
//!   Lifecycle messages (`Command::Start`, `Command::Stop`,
//!   `Event::ModuleStarted`, `Event::ModuleStopped`, `Event::Pong`) are never
//!   forwarded.
//!
//! * **Limits.** [`BusBridge::serve_tls_with_limits`] applies
//!   [`ConnectionLimits`]: a TLS handshake timeout, an idle timeout between
//!   lines and a cap on connections served at once. [`BusBridge::serve_tls`]
//!   uses the defaults (10 s, 5 min, 256).
//!
//! ## Guarded buses and `source`
//!
//! On the kernel's default **guarded** bus a plain publish only succeeds when
//! the publisher holds a token for the envelope's `source` and message, so
//! the remote's own `source` (which no local token covers) would be refused.
//! Hand the bridge a bus scoped to a holder id with the rights it needs:
//!
//! ```text
//! let policy = BridgePolicy::deny_all().allow_invoke_method("mirror", "counts");
//! let bus = kernel.client_bus("bus-bridge", policy.capabilities()).await;
//! BusBridge::serve_tls(addr, bus, acceptor, policy).await;
//! ```
//!
//! When the bus is scoped ([`MessageBus::holder`] is set), every relayed
//! envelope's `source` is **rewritten to that holder id** before it is
//! published, so the capability check applies to the bridge and modules see
//! `"bus-bridge"` as the sender. The envelope `id`, `correlation_id`,
//! `timestamp` and message are kept, so replies still match. The remote's
//! claimed `source` and the peer address are logged (`tracing`, debug level)
//! for each relayed envelope; `Envelope` has no metadata field to keep them
//! in. For `Event::Custom` envelopes, also grant
//! [`Capability::event_for`](oxide_k::bus::Capability::event_for) for each
//! `module_id` the remote may emit as. [`BusBridge::serve_tls`] refuses an
//! unscoped clone of a guarded bus at start, since nothing could be
//! published on it.
//!
//! On an **unguarded** bus without a scope (`MessageBus::new()`), the
//! `source` stays whatever the remote peer wrote; do not treat it as proof
//! of origin.
//!
//! ## Usage
//!
//! ```text
//! // Kernel A (server): mutual TLS, remote may only send "metrics" events.
//! let policy = BridgePolicy::deny_all().allow_event_kind("metrics");
//! BusBridge::serve_tls(addr, bus_a, acceptor, policy).await;
//!
//! // Kernel B (client)
//! let bridge = BusBridge::connect_tls(addr, connector, server_name).await?;
//! bridge.forward(&envelope).await?;
//! ```
//!
//! Requires the `tls` Cargo feature on `oxide-mesh`.

use std::collections::HashSet;
#[cfg(feature = "tls")]
use std::net::SocketAddr;
use std::sync::Arc;

#[cfg(feature = "tls")]
use oxide_k::bus::MessageBus;
use oxide_k::bus::{Capability, Command, Envelope, Event, Message};
use tokio::io::AsyncWriteExt;
#[cfg(feature = "tls")]
use tokio::io::BufReader;
#[cfg(feature = "tls")]
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::error::{MeshError, Result};
#[cfg(feature = "tls")]
use crate::tcp::ConnectionLimits;

/// What a remote peer may publish onto the local bus through
/// [`BusBridge::serve_tls`].
///
/// The default ([`BridgePolicy::deny_all`]) forwards nothing and refuses
/// clients that did not authenticate with a TLS client certificate. Add
/// permissions with the builder methods.
#[derive(Debug, Clone, Default)]
pub struct BridgePolicy {
    event_kinds: HashSet<String>,
    invoke_modules: HashSet<String>,
    invoke_methods: HashSet<(String, String)>,
    allow_ping: bool,
    allow_unauthenticated: bool,
}

impl BridgePolicy {
    /// A policy that forwards nothing.
    pub fn deny_all() -> Self {
        Self::default()
    }

    /// Allow `Event::Custom` envelopes whose `kind` equals `kind`.
    #[must_use]
    pub fn allow_event_kind(mut self, kind: impl Into<String>) -> Self {
        self.event_kinds.insert(kind.into());
        self
    }

    /// Allow `Command::Invoke` for **every** method of module `module_id`.
    #[must_use]
    pub fn allow_invoke_module(mut self, module_id: impl Into<String>) -> Self {
        self.invoke_modules.insert(module_id.into());
        self
    }

    /// Allow `Command::Invoke` for one `method` of module `module_id`.
    #[must_use]
    pub fn allow_invoke_method(
        mut self,
        module_id: impl Into<String>,
        method: impl Into<String>,
    ) -> Self {
        self.invoke_methods
            .insert((module_id.into(), method.into()));
        self
    }

    /// Allow `Command::Ping`.
    #[must_use]
    pub fn allow_ping(mut self) -> Self {
        self.allow_ping = true;
        self
    }

    /// Forward allowlisted messages even from clients that presented no
    /// verified TLS client certificate.
    ///
    /// **Insecure:** anyone who can reach the port can then publish every
    /// allowlisted message. Only for trusted networks or tests.
    #[must_use]
    pub fn insecure_allow_unauthenticated(mut self) -> Self {
        self.allow_unauthenticated = true;
        self
    }

    /// Whether unauthenticated clients are accepted.
    pub fn allows_unauthenticated(&self) -> bool {
        self.allow_unauthenticated
    }

    /// The bus capabilities needed to publish the commands this policy
    /// allows: [`Capability::invoke`] for every allowed module (`"m:*"`) and
    /// method, and `"@ping"` when pings are allowed. Pass them to
    /// `Kernel::client_bus` to build the bus for [`BusBridge::serve_tls`] on
    /// a guarded kernel. Events are not covered (the policy names event
    /// kinds, the bus checks the emitting module): add
    /// [`Capability::event_for`] for each module id whose events the remote
    /// may relay.
    pub fn capabilities(&self) -> Vec<Capability> {
        let mut caps: Vec<Capability> = self
            .invoke_modules
            .iter()
            .map(|m| Capability::invoke(m, "*"))
            .chain(
                self.invoke_methods
                    .iter()
                    .map(|(m, method)| Capability::invoke(m, method)),
            )
            .collect();
        if self.allow_ping {
            caps.push(Capability::required_for(&Message::Command(Command::Ping)));
        }
        caps.sort_by(|a, b| a.0.cmp(&b.0));
        caps
    }

    /// Whether this policy lets a remote peer publish `envelope`.
    pub fn permits(&self, envelope: &Envelope) -> bool {
        match &envelope.message {
            Message::Event(Event::Custom { kind, .. }) => self.event_kinds.contains(kind),
            Message::Command(Command::Invoke {
                module_id, method, ..
            }) => {
                self.invoke_modules.contains(module_id)
                    || self
                        .invoke_methods
                        .contains(&(module_id.clone(), method.clone()))
            }
            Message::Command(Command::Ping) => self.allow_ping,
            // Lifecycle commands and events are never accepted from a remote.
            Message::Command(Command::Start { .. } | Command::Stop { .. })
            | Message::Event(
                Event::ModuleStarted { .. } | Event::ModuleStopped { .. } | Event::Pong { .. },
            ) => false,
        }
    }
}

/// A handle to a TLS connection between two kernels' buses.
///
/// Obtain via [`BusBridge::connect_tls`]. Call [`BusBridge::forward`] to send
/// an envelope to the remote kernel.
#[derive(Clone)]
pub struct BusBridge {
    inner: Arc<Mutex<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>>,
}

impl BusBridge {
    /// Connect to a remote kernel's bus bridge over TLS.
    ///
    /// `server_name` must match the CN/SAN of the server certificate.
    /// `connector` is built from a [`rustls::ClientConfig`] that trusts the
    /// server's CA. The server refuses clients without a certificate unless
    /// it is explicitly configured as insecure, so build the config with
    /// [`crate::tcp::tls_client_config_mtls`];
    /// [`crate::tcp::tls_client_config`] presents no client certificate.
    #[cfg(feature = "tls")]
    pub async fn connect_tls(
        addr: SocketAddr,
        connector: tokio_rustls::TlsConnector,
        server_name: tokio_rustls::rustls::pki_types::ServerName<'static>,
    ) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        let tls = connector
            .connect(server_name, stream)
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(
                Box::new(tls) as Box<dyn tokio::io::AsyncWrite + Send + Unpin>
            )),
        })
    }

    /// Send an [`Envelope`] to the remote kernel.
    ///
    /// The envelope is serialized to a single JSON line and written over the
    /// TLS stream. Success means the bytes were written, not that the remote
    /// accepted the envelope: the remote drops what its [`BridgePolicy`]
    /// does not allow, without a reply.
    pub async fn forward(&self, envelope: &Envelope) -> Result<()> {
        let json =
            serde_json::to_string(envelope).map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        let line = format!("{json}\n");
        self.inner
            .lock()
            .await
            .write_all(line.as_bytes())
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        Ok(())
    }

    /// Serve a TLS bus bridge: accept connections and relay the received
    /// [`Envelope`]s that `policy` allows into `bus`, with the default
    /// [`ConnectionLimits`]. See [`BusBridge::serve_tls_with_limits`].
    ///
    /// This function runs indefinitely; cancel it with
    /// `tokio::task::JoinHandle::abort()`.
    #[cfg(feature = "tls")]
    pub async fn serve_tls(
        addr: SocketAddr,
        bus: MessageBus,
        acceptor: tokio_rustls::TlsAcceptor,
        policy: BridgePolicy,
    ) -> Result<()> {
        Self::serve_tls_with_limits(addr, bus, acceptor, policy, ConnectionLimits::default()).await
    }

    /// Serve a TLS bus bridge with explicit [`ConnectionLimits`].
    ///
    /// A connection is served only if the client presented a certificate
    /// verified by `acceptor` (mutual TLS, see
    /// [`crate::tcp::tls_server_config_mtls`]) or `policy` was built with
    /// [`BridgePolicy::insecure_allow_unauthenticated`]; otherwise it is
    /// closed without reading anything. Envelopes the policy does not permit
    /// and malformed lines are logged and skipped. An over-long line, a TLS
    /// handshake slower than `limits.handshake_timeout` or a silence longer
    /// than `limits.idle_timeout` drops the connection; connections over
    /// `limits.max_connections` are closed when accepted.
    ///
    /// On a guarded bus, `bus` must be scoped (see the [module
    /// docs](self#guarded-buses-and-source)); an unscoped clone of a guarded
    /// bus is refused with an error before binding.
    #[cfg(feature = "tls")]
    pub async fn serve_tls_with_limits(
        addr: SocketAddr,
        bus: MessageBus,
        acceptor: tokio_rustls::TlsAcceptor,
        policy: BridgePolicy,
        limits: ConnectionLimits,
    ) -> Result<()> {
        check_bus(&bus)?;
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        tracing::info!(%addr, "bus bridge listening (tls)");
        serve_on(listener, bus, acceptor, Arc::new(policy), limits).await
    }
}

/// A guarded bus without a holder cannot publish anything for the bridge.
#[cfg(feature = "tls")]
fn check_bus(bus: &MessageBus) -> Result<()> {
    if bus.is_guarded() && bus.holder().is_none() {
        return Err(MeshError::Other(anyhow::anyhow!(
            "bus bridge needs a scoped bus on a guarded kernel; \
             pass kernel.client_bus(\"bus-bridge\", policy.capabilities())"
        )));
    }
    Ok(())
}

#[cfg(feature = "tls")]
async fn serve_on(
    listener: TcpListener,
    bus: MessageBus,
    acceptor: tokio_rustls::TlsAcceptor,
    policy: Arc<BridgePolicy>,
    limits: ConnectionLimits,
) -> Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        let Some(slot) = crate::tcp::try_admit(&slots, peer) else {
            continue;
        };
        let acceptor = acceptor.clone();
        let bus = bus.clone();
        let policy = policy.clone();

        tokio::spawn(async move {
            let _slot = slot;
            let tls = match tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream))
                .await
            {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => return tracing::warn!(?peer, ?e, "bus bridge tls handshake failed"),
                Err(_) => return tracing::warn!(?peer, "bus bridge tls handshake timed out"),
            };
            // rustls only reports peer certificates after its client
            // verifier accepted them.
            let authenticated = tls
                .get_ref()
                .1
                .peer_certificates()
                .is_some_and(|certs| !certs.is_empty());
            let link = Link {
                authenticated,
                idle_timeout: limits.idle_timeout,
                peer: Some(peer),
            };
            if let Err(e) = relay_inbound(tls, bus, &policy, link).await {
                tracing::warn!(?peer, ?e, "bus bridge connection ended");
            }
        });
    }
}

/// Per-connection facts for [`relay_inbound`].
#[cfg(feature = "tls")]
struct Link {
    authenticated: bool,
    idle_timeout: std::time::Duration,
    peer: Option<SocketAddr>,
}

/// Read JSON-line envelopes from `stream` and publish the ones `policy`
/// permits onto `bus`. Refuses the connection outright when it is not
/// authenticated and the policy does not allow that. On a scoped bus the
/// `source` is rewritten to the bus holder.
#[cfg(feature = "tls")]
async fn relay_inbound<S>(
    stream: S,
    bus: MessageBus,
    policy: &BridgePolicy,
    link: Link,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if !link.authenticated && !policy.allows_unauthenticated() {
        return Err(MeshError::Other(anyhow::anyhow!(
            "client presented no verified certificate; connection refused"
        )));
    }
    let holder = bus.holder().map(str::to_owned);
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        let read = crate::tcp::read_line_capped(&mut reader, &mut line, crate::tcp::MAX_LINE_BYTES);
        match tokio::time::timeout(link.idle_timeout, read).await {
            Ok(more) => {
                if !more? {
                    return Ok(());
                }
            }
            Err(_) => return Err(MeshError::Timeout("idle")),
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Envelope>(trimmed) {
            Ok(mut env) if policy.permits(&env) => {
                if let Some(holder) = &holder {
                    tracing::debug!(
                        peer = ?link.peer,
                        claimed_source = %env.source,
                        envelope = %env.id,
                        "bus bridge: relaying as `{holder}`"
                    );
                    env.source.clone_from(holder);
                }
                if let Err(e) = bus.publish(env).await {
                    tracing::warn!(?e, "bus bridge: failed to publish relay envelope");
                }
            }
            Ok(env) => {
                tracing::warn!(source = %env.source, "bus bridge: dropping envelope not on the allowlist");
            }
            Err(e) => tracing::warn!(?e, "bus bridge: discarding malformed envelope line"),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn invoke(module: &str, method: &str) -> Envelope {
        Envelope::new(
            "remote",
            Message::Command(Command::Invoke {
                module_id: module.into(),
                method: method.into(),
                payload: json!({}),
            }),
        )
    }

    fn custom(kind: &str) -> Envelope {
        Envelope::new(
            "remote",
            Message::Event(Event::Custom {
                module_id: "m".into(),
                kind: kind.into(),
                payload: json!({}),
            }),
        )
    }

    /// A custom event must survive the JSON form used on the wire. Its
    /// `kind` field once clashed with the `kind` tag of `Message`.
    #[test]
    fn custom_event_envelope_round_trips_json() {
        let json = serde_json::to_string(&custom("metrics")).unwrap();
        let back = serde_json::from_str::<Envelope>(&json).unwrap();
        assert!(matches!(
            back.message,
            Message::Event(Event::Custom { ref kind, .. }) if kind == "metrics"
        ));
    }

    #[test]
    fn policy_denies_everything_by_default() {
        let p = BridgePolicy::deny_all();
        assert!(!p.allows_unauthenticated());
        assert!(!p.permits(&Envelope::new("r", Message::Command(Command::Ping))));
        assert!(!p.permits(&invoke("mirror", "query")));
        assert!(!p.permits(&custom("metrics")));
    }

    #[test]
    fn policy_allows_only_what_is_listed() {
        let p = BridgePolicy::deny_all()
            .allow_ping()
            .allow_event_kind("metrics")
            .allow_invoke_module("mesh")
            .allow_invoke_method("mirror", "counts");
        assert!(p.permits(&Envelope::new("r", Message::Command(Command::Ping))));
        assert!(p.permits(&custom("metrics")));
        assert!(!p.permits(&custom("other")));
        assert!(p.permits(&invoke("mesh", "anything")));
        assert!(p.permits(&invoke("mirror", "counts")));
        assert!(!p.permits(&invoke("mirror", "query")));
        assert!(!p.permits(&invoke("browser", "navigate")));
        // Lifecycle messages can never be allowlisted.
        for msg in [
            Message::Command(Command::Start {
                module_id: "mesh".into(),
            }),
            Message::Command(Command::Stop {
                module_id: "mesh".into(),
            }),
            Message::Event(Event::ModuleStopped {
                module_id: "mesh".into(),
            }),
            Message::Event(Event::Pong { from: "x".into() }),
        ] {
            assert!(!p.permits(&Envelope::new("r", msg)));
        }
    }

    #[test]
    fn policy_capabilities_cover_allowed_commands() {
        let p = BridgePolicy::deny_all()
            .allow_ping()
            .allow_event_kind("metrics")
            .allow_invoke_module("mesh")
            .allow_invoke_method("mirror", "counts");
        let caps = p.capabilities();
        let names: Vec<&str> = caps.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(names, vec!["@ping", "mesh:*", "mirror:counts"]);
        assert!(caps
            .iter()
            .any(|c| c.permits(&invoke("mesh", "anything").message)));
        assert!(!caps
            .iter()
            .any(|c| c.permits(&invoke("mirror", "query").message)));
        assert!(BridgePolicy::deny_all().capabilities().is_empty());
    }

    #[cfg(feature = "tls")]
    mod tls {
        use super::super::*;
        use super::invoke;
        use crate::tcp::test_pki::Pki;
        use crate::tcp::{tls_client_config, tls_client_config_mtls};
        use std::net::Ipv4Addr;
        use std::time::Duration;
        use tokio_rustls::rustls::pki_types::ServerName;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        /// Start a bridge server on an ephemeral port.
        async fn start(
            acceptor: TlsAcceptor,
            policy: BridgePolicy,
        ) -> (SocketAddr, oxide_k::bus::Subscription) {
            let bus = MessageBus::new();
            let sub = bus.subscribe().await;
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(serve_on(
                listener,
                bus,
                acceptor,
                Arc::new(policy),
                ConnectionLimits::default(),
            ));
            (addr, sub)
        }

        async fn connect(addr: SocketAddr, cfg: rustls::ClientConfig) -> BusBridge {
            let name = ServerName::try_from("localhost").unwrap();
            BusBridge::connect_tls(addr, TlsConnector::from(Arc::new(cfg)), name)
                .await
                .unwrap()
        }

        async fn next(sub: &mut oxide_k::bus::Subscription) -> Option<Envelope> {
            tokio::time::timeout(Duration::from_millis(500), sub.receiver.recv())
                .await
                .ok()
                .flatten()
        }

        /// mTLS client: allowlisted envelopes arrive, everything else is
        /// dropped.
        #[tokio::test]
        async fn mtls_bridge_forwards_only_allowlisted_envelopes() {
            let pki = Pki::new();
            let policy = BridgePolicy::deny_all()
                .allow_ping()
                .allow_invoke_method("mirror", "counts");
            let (addr, mut sub) =
                start(TlsAcceptor::from(Arc::new(pki.server_mtls())), policy).await;

            let cfg = tls_client_config_mtls(
                pki.server_cert.as_bytes(),
                pki.client_cert.as_bytes(),
                pki.client_key.as_bytes(),
            )
            .unwrap();
            let bridge = connect(addr, cfg).await;

            // Not allowlisted: must never reach the bus.
            bridge.forward(&invoke("mirror", "query")).await.unwrap();
            bridge
                .forward(&invoke("browser", "navigate"))
                .await
                .unwrap();
            bridge
                .forward(&Envelope::new(
                    "r",
                    Message::Command(Command::Stop {
                        module_id: "mirror".into(),
                    }),
                ))
                .await
                .unwrap();
            // Allowlisted.
            bridge.forward(&invoke("mirror", "counts")).await.unwrap();
            bridge
                .forward(&Envelope::new("r", Message::Command(Command::Ping)))
                .await
                .unwrap();

            let first = next(&mut sub).await.expect("allowlisted invoke");
            assert!(matches!(
                first.message,
                Message::Command(Command::Invoke { ref method, .. }) if method == "counts"
            ));
            let second = next(&mut sub).await.expect("allowlisted ping");
            assert!(matches!(second.message, Message::Command(Command::Ping)));
            assert!(next(&mut sub).await.is_none(), "nothing else may arrive");
        }

        /// Server-only TLS: the client is not authenticated, so nothing is
        /// forwarded even when the allowlist would permit it.
        #[tokio::test]
        async fn bridge_refuses_unauthenticated_client_by_default() {
            let pki = Pki::new();
            let policy = BridgePolicy::deny_all().allow_ping();
            let (addr, mut sub) =
                start(TlsAcceptor::from(Arc::new(pki.server_plain())), policy).await;

            let bridge =
                connect(addr, tls_client_config(pki.server_cert.as_bytes()).unwrap()).await;
            // The server closes the connection; the write may or may not fail.
            let _ = bridge
                .forward(&Envelope::new("r", Message::Command(Command::Ping)))
                .await;
            assert!(next(&mut sub).await.is_none());
        }

        /// Explicit insecure opt-in: unauthenticated clients are served, but
        /// still only for allowlisted messages.
        #[tokio::test]
        async fn bridge_insecure_opt_in_still_applies_allowlist() {
            let pki = Pki::new();
            let policy = BridgePolicy::deny_all()
                .allow_ping()
                .insecure_allow_unauthenticated();
            let (addr, mut sub) =
                start(TlsAcceptor::from(Arc::new(pki.server_plain())), policy).await;

            let bridge =
                connect(addr, tls_client_config(pki.server_cert.as_bytes()).unwrap()).await;
            bridge.forward(&invoke("mirror", "query")).await.unwrap();
            bridge
                .forward(&Envelope::new(
                    "remote-kernel",
                    Message::Command(Command::Ping),
                ))
                .await
                .unwrap();

            let received = next(&mut sub).await.expect("ping");
            assert_eq!(received.source, "remote-kernel");
            assert!(matches!(received.message, Message::Command(Command::Ping)));
            assert!(next(&mut sub).await.is_none());
        }

        /// S-20: on a guarded kernel the bridge publishes through a scoped
        /// bus; the source becomes the bridge's holder id, the correlation
        /// id is kept, and the target module answers it.
        #[tokio::test]
        async fn bridge_relays_onto_a_guarded_kernel() {
            let kernel = oxide_k::Kernel::in_memory().await.unwrap();
            assert!(kernel.bus().is_guarded());
            kernel
                .modules()
                .register_native(crate::MeshModule::new())
                .await
                .unwrap();
            kernel.modules().init("mesh").await.unwrap();
            kernel.modules().start("mesh").await.unwrap();

            let policy = BridgePolicy::deny_all().allow_invoke_method("mesh", "peer_count");
            // An unscoped clone of the guarded bus is refused up front.
            assert!(check_bus(kernel.bus()).is_err());
            let bus = kernel.client_bus("bus-bridge", policy.capabilities()).await;
            assert!(check_bus(&bus).is_ok());
            let mut monitor = kernel.subscribe_all().await;

            let pki = Pki::new();
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let acceptor = TlsAcceptor::from(Arc::new(pki.server_mtls()));
            let server = tokio::spawn(serve_on(
                listener,
                bus,
                acceptor,
                Arc::new(policy),
                ConnectionLimits::default(),
            ));
            let cfg = tls_client_config_mtls(
                pki.server_cert.as_bytes(),
                pki.client_cert.as_bytes(),
                pki.client_key.as_bytes(),
            )
            .unwrap();
            let bridge = connect(addr, cfg).await;

            let call_id = uuid::Uuid::new_v4();
            let command = Envelope::new(
                "remote-kernel",
                Message::Command(Command::Invoke {
                    module_id: "mesh".into(),
                    method: "peer_count".into(),
                    payload: serde_json::Value::Null,
                }),
            )
            .with_correlation_id(call_id);
            bridge.forward(&command).await.unwrap();

            let (mut saw_command, mut saw_reply) = (false, false);
            while !(saw_command && saw_reply) {
                let env = tokio::time::timeout(Duration::from_secs(5), monitor.receiver.recv())
                    .await
                    .expect("bridge traffic within 5 s")
                    .expect("bus open");
                match &env.message {
                    Message::Command(Command::Invoke { method, .. }) if method == "peer_count" => {
                        assert_eq!(env.source, "bus-bridge");
                        assert_eq!(env.id, command.id);
                        assert_eq!(env.correlation_id, Some(call_id));
                        saw_command = true;
                    }
                    Message::Event(Event::Custom { kind, .. }) if kind == "peer_count.ok" => {
                        assert_eq!(env.correlation_id, Some(call_id));
                        saw_reply = true;
                    }
                    _ => {}
                }
            }
            server.abort();
            kernel.modules().stop("mesh").await.unwrap();
        }

        /// A TLS handshake that never starts is dropped after the timeout.
        #[tokio::test]
        async fn bridge_drops_a_stalled_handshake() {
            use tokio::io::AsyncReadExt;
            let pki = Pki::new();
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let limits = ConnectionLimits {
                handshake_timeout: Duration::from_millis(100),
                ..ConnectionLimits::default()
            };
            let server = tokio::spawn(serve_on(
                listener,
                MessageBus::new(),
                TlsAcceptor::from(Arc::new(pki.server_mtls())),
                Arc::new(BridgePolicy::deny_all()),
                limits,
            ));
            let mut raw = TcpStream::connect(addr).await.unwrap();
            let mut buf = [0u8; 8];
            let n = tokio::time::timeout(Duration::from_secs(3), raw.read(&mut buf))
                .await
                .expect("server closes the stalled connection")
                .unwrap_or(0);
            assert_eq!(n, 0);
            server.abort();
        }

        /// An authenticated link that stays silent is dropped.
        #[tokio::test]
        async fn bridge_idle_timeout_ends_the_relay() {
            let (_client, server) = tokio::io::duplex(1024);
            let link = Link {
                authenticated: true,
                idle_timeout: Duration::from_millis(50),
                peer: None,
            };
            let res =
                relay_inbound(server, MessageBus::new(), &BridgePolicy::deny_all(), link).await;
            assert!(matches!(res, Err(MeshError::Timeout("idle"))), "{res:?}");
        }

        /// A line over the frame limit ends the relay with an error.
        #[tokio::test]
        async fn bridge_drops_connection_on_oversized_line() {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let bus = MessageBus::new();
            let policy = BridgePolicy::deny_all().allow_ping();
            let writer = tokio::spawn(async move {
                let chunk = vec![b'a'; 64 * 1024];
                for _ in 0..(crate::tcp::MAX_LINE_BYTES / chunk.len() + 2) {
                    if client.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
            });
            let link = Link {
                authenticated: true,
                idle_timeout: Duration::from_secs(60),
                peer: None,
            };
            let res = relay_inbound(server, bus, &policy, link).await;
            assert!(matches!(res, Err(MeshError::FrameTooLarge { .. })));
            writer.await.unwrap();
        }
    }
}
