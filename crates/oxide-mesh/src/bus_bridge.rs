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
//! The `source` field of a forwarded envelope is whatever the remote peer
//! wrote; do not treat it as proof of origin.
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
use oxide_k::bus::{Command, Envelope, Event, Message};
use tokio::io::AsyncWriteExt;
#[cfg(feature = "tls")]
use tokio::io::BufReader;
#[cfg(feature = "tls")]
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::error::{MeshError, Result};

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
    /// [`Envelope`]s that `policy` allows into `bus`.
    ///
    /// A connection is served only if the client presented a certificate
    /// verified by `acceptor` (mutual TLS, see
    /// [`crate::tcp::tls_server_config_mtls`]) or `policy` was built with
    /// [`BridgePolicy::insecure_allow_unauthenticated`]; otherwise it is
    /// closed without reading anything. Envelopes the policy does not permit
    /// and malformed lines are logged and skipped. An over-long line drops
    /// the connection.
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
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        tracing::info!(%addr, "bus bridge listening (tls)");
        serve_on(listener, bus, acceptor, Arc::new(policy)).await
    }
}

#[cfg(feature = "tls")]
async fn serve_on(
    listener: TcpListener,
    bus: MessageBus,
    acceptor: tokio_rustls::TlsAcceptor,
    policy: Arc<BridgePolicy>,
) -> Result<()> {
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|e| MeshError::Other(anyhow::anyhow!(e)))?;
        let acceptor = acceptor.clone();
        let bus = bus.clone();
        let policy = policy.clone();

        tokio::spawn(async move {
            match acceptor.accept(stream).await {
                Ok(tls) => {
                    // rustls only reports peer certificates after its client
                    // verifier accepted them.
                    let authenticated = tls
                        .get_ref()
                        .1
                        .peer_certificates()
                        .is_some_and(|certs| !certs.is_empty());
                    if let Err(e) = relay_inbound(tls, bus, &policy, authenticated).await {
                        tracing::warn!(?peer, ?e, "bus bridge connection ended");
                    }
                }
                Err(e) => tracing::warn!(?peer, ?e, "bus bridge tls handshake failed"),
            }
        });
    }
}

/// Read JSON-line envelopes from `stream` and publish the ones `policy`
/// permits onto `bus`. Refuses the connection outright when it is not
/// `authenticated` and the policy does not allow that.
#[cfg(feature = "tls")]
async fn relay_inbound<S>(
    stream: S,
    bus: MessageBus,
    policy: &BridgePolicy,
    authenticated: bool,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if !authenticated && !policy.allows_unauthenticated() {
        return Err(MeshError::Other(anyhow::anyhow!(
            "client presented no verified certificate; connection refused"
        )));
    }
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    while crate::tcp::read_line_capped(&mut reader, &mut line, crate::tcp::MAX_LINE_BYTES).await? {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Envelope>(trimmed) {
            Ok(env) if policy.permits(&env) => {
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
    Ok(())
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
            tokio::spawn(serve_on(listener, bus, acceptor, Arc::new(policy)));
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
            let res = relay_inbound(server, bus, &policy, true).await;
            assert!(matches!(res, Err(MeshError::FrameTooLarge { .. })));
            writer.await.unwrap();
        }
    }
}
