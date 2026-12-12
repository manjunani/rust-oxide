//! JSON-line framed TCP transport — plain and TLS.
//!
//! `TcpMesh` is a thin server: it accepts connections, frames messages as one
//! JSON-encoded [`PeerMessage`] per line, and publishes each into the supplied
//! [`LocalMesh`]. The transport is **inbound only**: messages from a remote
//! peer reach local peers, but nothing is written back to the remote socket.
//!
//! # Connection rules
//!
//! * The first message on a connection must be [`PeerMessage::Hello`]. The
//!   connection is dropped otherwise.
//! * The `Hello` id must not belong to a live peer (in-process or another
//!   connection). A duplicate id is refused with
//!   [`MeshError::DuplicatePeer`] and the connection is dropped; the existing
//!   peer is left untouched.
//! * Every later message must carry the same `from` as the `Hello`. Messages
//!   with another sender id are discarded.
//! * A line longer than the frame limit ([`MAX_LINE_BYTES`] by default, see
//!   [`TcpMesh::with_max_line_bytes`]) drops the connection with
//!   [`MeshError::FrameTooLarge`].
//!
//! # Security
//!
//! **Plain TCP ([`TcpMesh::serve`]) is unauthenticated and unencrypted.** Use
//! it only on a trusted network or loopback. Anyone who can reach the port
//! can join under any unused peer id.
//!
//! [`TcpMesh::with_shared_secret`] adds a simple admission check: the client
//! must send the secret as its first line
//! ([`TcpMesh::connect_with_secret`]). Over plain TCP the secret travels in
//! clear text, so it stops accidental or casual connections, not an attacker
//! who can read the traffic.
//!
//! # TLS
//!
//! Enable the `tls` Cargo feature to unlock [`TcpMesh::serve_tls`] and
//! [`TcpMesh::connect_tls`].
//!
//! * [`tls_server_config`] + [`tls_client_config`]: **server-authenticated
//!   TLS only.** The client verifies the server; the server accepts any
//!   client. This gives confidentiality, not client authentication.
//! * [`tls_server_config_mtls`] + [`tls_client_config_mtls`]: **mutual TLS.**
//!   The server requires a client certificate that chains to the given client
//!   CA and fails the handshake otherwise.
//!
//! Mutual TLS proves that a client holds a certificate issued by the client
//! CA. It does not tie the `Hello` peer id to the certificate: any admitted
//! client may pick any unused peer id.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::error::{MeshError, Result};
use crate::local::LocalMesh;
use crate::message::PeerMessage;

/// Default upper bound for one inbound JSON line, in bytes (1 MiB).
///
/// A connection that sends a longer line is dropped.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Per-connection settings shared by every accepted socket.
#[derive(Clone)]
struct ConnConfig {
    max_line_bytes: usize,
    shared_secret: Option<Arc<str>>,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_LINE_BYTES,
            shared_secret: None,
        }
    }
}

/// TCP mesh server bound to a [`LocalMesh`] for routing.
pub struct TcpMesh {
    local: LocalMesh,
    cfg: ConnConfig,
}

impl TcpMesh {
    /// Build a TCP wrapper around `local`.
    pub fn new(local: LocalMesh) -> Self {
        Self {
            local,
            cfg: ConnConfig::default(),
        }
    }

    /// Set the largest inbound line accepted, in bytes (default
    /// [`MAX_LINE_BYTES`]). Longer lines drop the connection.
    #[must_use]
    pub fn with_max_line_bytes(mut self, max: usize) -> Self {
        self.cfg.max_line_bytes = max;
        self
    }

    /// Require every client (plain and TLS) to send `secret` as its first
    /// line before `Hello`; see [`TcpMesh::connect_with_secret`]. A missing
    /// or wrong secret drops the connection.
    ///
    /// Over plain TCP the secret is sent in clear text. It is an admission
    /// check for trusted networks, not a replacement for mutual TLS.
    #[must_use]
    pub fn with_shared_secret(mut self, secret: impl Into<String>) -> Self {
        self.cfg.shared_secret = Some(Arc::from(secret.into()));
        self
    }

    /// Bind to `addr` and serve **plain** TCP connections until cancellation.
    ///
    /// Plain TCP is unauthenticated and unencrypted: use it on trusted
    /// networks only (see the module docs).
    pub async fn serve(self, addr: SocketAddr) -> Result<()> {
        let listener = TcpListener::bind(addr).await?;
        tracing::info!(%addr, "tcp mesh listening (plain)");
        loop {
            let (socket, peer) = listener.accept().await?;
            tracing::debug!(?peer, "tcp peer connected");
            let local = self.local.clone();
            let cfg = self.cfg.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_connection(socket, local, cfg).await {
                    tracing::warn!(?peer, ?e, "tcp connection ended");
                }
            });
        }
    }

    /// Bind to `addr` and serve **TLS** connections.
    ///
    /// `acceptor` is a [`tokio_rustls::TlsAcceptor`] built from a
    /// [`rustls::ServerConfig`]. [`tls_server_config`] gives
    /// server-authenticated TLS (any client may connect);
    /// [`tls_server_config_mtls`] requires a client certificate.
    #[cfg(feature = "tls")]
    pub async fn serve_tls(
        self,
        addr: SocketAddr,
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> Result<()> {
        let listener = TcpListener::bind(addr).await?;
        tracing::info!(%addr, "tcp mesh listening (tls)");
        loop {
            let (socket, peer) = listener.accept().await?;
            let acceptor = acceptor.clone();
            let local = self.local.clone();
            let cfg = self.cfg.clone();
            tokio::spawn(async move {
                match acceptor.accept(socket).await {
                    Ok(tls) => {
                        if let Err(e) = handle_connection(tls, local, cfg).await {
                            tracing::warn!(?peer, ?e, "tls connection ended");
                        }
                    }
                    Err(e) => tracing::warn!(?peer, ?e, "tls handshake failed"),
                }
            });
        }
    }

    /// Connect to a remote `addr` over **plain** TCP, send `hello`, and
    /// return a [`TcpClient`].
    pub async fn connect(addr: SocketAddr, hello: PeerMessage) -> Result<TcpClient> {
        let socket = TcpStream::connect(addr).await?;
        TcpClient::start(socket, None, hello).await
    }

    /// Like [`TcpMesh::connect`], but first sends `secret` for a server
    /// built with [`TcpMesh::with_shared_secret`]. The secret is sent in
    /// clear text.
    pub async fn connect_with_secret(
        addr: SocketAddr,
        secret: &str,
        hello: PeerMessage,
    ) -> Result<TcpClient> {
        let socket = TcpStream::connect(addr).await?;
        TcpClient::start(socket, Some(secret), hello).await
    }

    /// Connect to a remote `addr` over **TLS**, send `hello`, and return a
    /// [`TcpClient`].
    ///
    /// `server_name` must match the CN / SAN in the server certificate.
    /// `connector` is a [`tokio_rustls::TlsConnector`] built from a
    /// [`rustls::ClientConfig`] that trusts the server's CA
    /// ([`tls_client_config`], or [`tls_client_config_mtls`] to also present
    /// a client certificate).
    #[cfg(feature = "tls")]
    pub async fn connect_tls(
        addr: SocketAddr,
        hello: PeerMessage,
        server_name: tokio_rustls::rustls::pki_types::ServerName<'static>,
        connector: tokio_rustls::TlsConnector,
    ) -> Result<TcpClient> {
        let stream = TcpStream::connect(addr).await?;
        let tls = connector.connect(server_name, stream).await?;
        TcpClient::start(tls, None, hello).await
    }

    /// Like [`TcpMesh::connect_tls`], but first sends `secret` for a server
    /// built with [`TcpMesh::with_shared_secret`].
    #[cfg(feature = "tls")]
    pub async fn connect_tls_with_secret(
        addr: SocketAddr,
        secret: &str,
        hello: PeerMessage,
        server_name: tokio_rustls::rustls::pki_types::ServerName<'static>,
        connector: tokio_rustls::TlsConnector,
    ) -> Result<TcpClient> {
        let stream = TcpStream::connect(addr).await?;
        let tls = connector.connect(server_name, stream).await?;
        TcpClient::start(tls, Some(secret), hello).await
    }
}

/// Client handle returned by [`TcpMesh::connect`] or [`TcpMesh::connect_tls`].
#[derive(Clone)]
pub struct TcpClient {
    inner: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
}

impl TcpClient {
    /// Send the optional secret line, then `hello`, and wrap the stream.
    async fn start<S>(mut stream: S, secret: Option<&str>, hello: PeerMessage) -> Result<Self>
    where
        S: AsyncWrite + Send + Unpin + 'static,
    {
        let mut out = String::new();
        if let Some(secret) = secret {
            out.push_str(&serde_json::to_string(&AuthLine {
                auth: secret.to_owned(),
            })?);
            out.push('\n');
        }
        out.push_str(&serde_json::to_string(&hello)?);
        out.push('\n');
        stream.write_all(out.as_bytes()).await?;
        Ok(Self {
            inner: Arc::new(Mutex::new(
                Box::new(stream) as Box<dyn AsyncWrite + Send + Unpin>
            )),
        })
    }

    /// Send `msg` as a single JSON line.
    pub async fn send(&self, msg: &PeerMessage) -> Result<()> {
        let line = format!("{}\n", serde_json::to_string(msg)?);
        self.inner.lock().await.write_all(line.as_bytes()).await?;
        Ok(())
    }
}

/// First line of a connection to a server that requires a shared secret.
#[derive(serde::Serialize, serde::Deserialize)]
struct AuthLine {
    auth: String,
}

/// Compare two byte strings without stopping at the first difference.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------
// Bounded line reader, shared with the bus bridge.
// ---------------------------------------------------------------------------

/// Read one `\n`-terminated line into `buf` (cleared first, newline not
/// included). Returns `Ok(false)` at end of stream with nothing read.
///
/// Fails with [`MeshError::FrameTooLarge`] as soon as the line grows past
/// `max` bytes, so a peer that never sends a newline cannot grow the buffer
/// without bound. The caller must drop the connection on that error.
pub(crate) async fn read_line_capped<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<bool>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(!buf.is_empty());
        }
        let (chunk, consumed, done) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (&available[..i], i + 1, true),
            None => (available, available.len(), false),
        };
        if buf.len() + chunk.len() > max {
            return Err(MeshError::FrameTooLarge { limit: max });
        }
        buf.extend_from_slice(chunk);
        reader.consume(consumed);
        if done {
            return Ok(true);
        }
    }
}

// ---------------------------------------------------------------------------
// Generic connection handler — works over plain TCP and TLS streams.
// ---------------------------------------------------------------------------

async fn handle_connection<S>(socket: S, local: LocalMesh, cfg: ConnConfig) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(socket);
    let mut joined: Option<String> = None;
    let outcome = read_messages(&mut reader, &local, &cfg, &mut joined).await;
    // Always release the id this connection registered, also on error.
    if let Some(id) = joined {
        let _ = local.leave(&id).await;
    }
    outcome
}

async fn read_messages<R>(
    reader: &mut R,
    local: &LocalMesh,
    cfg: &ConnConfig,
    joined: &mut Option<String>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    let mut authed = cfg.shared_secret.is_none();
    // Held for the life of the connection: keeping the receiver alive is
    // what marks the peer id as in use for `LocalMesh::try_join`.
    let mut session = None;
    loop {
        if !read_line_capped(reader, &mut line, cfg.max_line_bytes).await? {
            return Ok(());
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if !authed {
            let expected = cfg.shared_secret.as_deref().unwrap_or_default();
            let ok = serde_json::from_slice::<AuthLine>(trimmed)
                .is_ok_and(|a| constant_time_eq(a.auth.as_bytes(), expected.as_bytes()));
            if !ok {
                return Err(MeshError::Other(anyhow::anyhow!(
                    "shared secret missing or wrong"
                )));
            }
            authed = true;
            continue;
        }
        let msg: PeerMessage = match serde_json::from_slice(trimmed) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(?e, "discarding malformed line");
                continue;
            }
        };
        let Some((_peer, handle)) = &session else {
            // First message: must be a Hello with an id nobody holds.
            let PeerMessage::Hello { from, capabilities } = &msg else {
                return Err(MeshError::Other(anyhow::anyhow!(
                    "first message must be hello"
                )));
            };
            let (peer, handle) = local
                .try_join(from.clone(), capabilities.clone(), Vec::new())
                .await?;
            *joined = Some(from.clone());
            handle.publish(msg).await?;
            session = Some((peer, handle));
            continue;
        };
        if msg.sender() != handle.sender() {
            tracing::warn!(
                claimed = %msg.sender(),
                peer = %handle.sender(),
                "discarding message with a sender id other than the hello id"
            );
            continue;
        }
        if matches!(msg, PeerMessage::Hello { .. }) {
            continue; // repeated hello on the same connection
        }
        if let Err(e) = handle.publish(msg).await {
            tracing::warn!(?e, "could not route message from tcp peer");
        }
    }
}

// ---------------------------------------------------------------------------
// TLS config helpers
// ---------------------------------------------------------------------------

#[cfg(feature = "tls")]
fn parse_certs(
    pem: &[u8],
    what: &str,
) -> anyhow::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::Cursor::new(pem))
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("{what} parse: {e}"))?;
    if certs.is_empty() {
        anyhow::bail!("{what}: no certificate found");
    }
    Ok(certs)
}

#[cfg(feature = "tls")]
fn parse_key(pem: &[u8]) -> anyhow::Result<rustls::pki_types::PrivateKeyDer<'static>> {
    rustls_pemfile::private_key(&mut std::io::Cursor::new(pem))
        .map_err(|e| anyhow::anyhow!("key parse: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("no private key found"))
}

#[cfg(feature = "tls")]
fn root_store(ca_pem: &[u8], what: &str) -> anyhow::Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in parse_certs(ca_pem, what)? {
        roots
            .add(cert)
            .map_err(|e| anyhow::anyhow!("add root: {e}"))?;
    }
    Ok(roots)
}

#[cfg(feature = "tls")]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Build a [`rustls::ServerConfig`] from PEM-encoded certificate + private key.
///
/// **Server-authenticated TLS only.** The returned config does not request
/// client certificates, so any client that can reach the port may connect.
/// Use [`tls_server_config_mtls`] to authenticate clients.
#[cfg(feature = "tls")]
pub fn tls_server_config(cert_pem: &[u8], key_pem: &[u8]) -> anyhow::Result<rustls::ServerConfig> {
    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("tls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(parse_certs(cert_pem, "cert")?, parse_key(key_pem)?)
        .map_err(|e| anyhow::anyhow!("tls config: {e}"))?;
    Ok(config)
}

/// Build a mutual-TLS [`rustls::ServerConfig`].
///
/// Like [`tls_server_config`], but every client **must** present a
/// certificate that chains to one of the CA certificates in `client_ca_pem`
/// (PEM). The handshake fails for clients with no certificate or one issued
/// by another CA.
#[cfg(feature = "tls")]
pub fn tls_server_config_mtls(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> anyhow::Result<rustls::ServerConfig> {
    let roots = Arc::new(root_store(client_ca_pem, "client ca cert")?);
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots, provider())
        .build()
        .map_err(|e| anyhow::anyhow!("client verifier: {e}"))?;
    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("tls versions: {e}"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(parse_certs(cert_pem, "cert")?, parse_key(key_pem)?)
        .map_err(|e| anyhow::anyhow!("tls config: {e}"))?;
    Ok(config)
}

/// Build a [`rustls::ClientConfig`] that trusts a single CA certificate (PEM).
///
/// Suitable for connecting to servers that present a self-signed or
/// `rcgen`-generated certificate. The client presents **no** certificate;
/// use [`tls_client_config_mtls`] for servers that require one.
#[cfg(feature = "tls")]
pub fn tls_client_config(ca_cert_pem: &[u8]) -> anyhow::Result<rustls::ClientConfig> {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("tls versions: {e}"))?
        .with_root_certificates(root_store(ca_cert_pem, "ca cert")?)
        .with_no_client_auth();
    Ok(config)
}

/// Build a mutual-TLS [`rustls::ClientConfig`].
///
/// Trusts the server CA in `ca_cert_pem` and presents the client certificate
/// chain `client_cert_pem` with private key `client_key_pem` (all PEM).
#[cfg(feature = "tls")]
pub fn tls_client_config_mtls(
    ca_cert_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
) -> anyhow::Result<rustls::ClientConfig> {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("tls versions: {e}"))?
        .with_root_certificates(root_store(ca_cert_pem, "ca cert")?)
        .with_client_auth_cert(
            parse_certs(client_cert_pem, "client cert")?,
            parse_key(client_key_pem)?,
        )
        .map_err(|e| anyhow::anyhow!("client auth: {e}"))?;
    Ok(config)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::PeerCapability;
    use serde_json::json;
    use std::net::Ipv4Addr;

    fn caps(name: &str) -> Vec<PeerCapability> {
        vec![PeerCapability {
            name: name.into(),
            version: None,
        }]
    }

    #[tokio::test]
    async fn tcp_round_trip_delivers_broadcast() {
        let local = LocalMesh::new();
        let (mut listener_handle, _h) = local.join("listener", caps("x"), vec![]).await.unwrap();

        let server = TcpMesh::new(local.clone());
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let local_clone = local.clone();
        let accept_task = tokio::spawn(async move {
            let _ = server;
            while let Ok((socket, _)) = listener.accept().await {
                let local = local_clone.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(socket, local, ConnConfig::default()).await;
                });
            }
        });

        let hello = PeerMessage::Hello {
            from: "remote".into(),
            capabilities: caps("remote"),
        };
        let client = TcpMesh::connect(addr, hello).await.unwrap();
        client
            .send(&PeerMessage::broadcast("remote", "topic", json!({"v": 1})))
            .await
            .unwrap();

        let mut saw_broadcast = false;
        for _ in 0..6 {
            let recv = tokio::time::timeout(
                std::time::Duration::from_millis(400),
                listener_handle.receiver.recv(),
            )
            .await;
            match recv {
                Ok(Some(PeerMessage::Broadcast { from, topic, .. })) => {
                    assert_eq!(from, "remote");
                    assert_eq!(topic, "topic");
                    saw_broadcast = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_broadcast, "expected a Broadcast to arrive");
        accept_task.abort();
    }

    /// End-to-end TLS round-trip using an rcgen self-signed certificate.
    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn tls_round_trip_delivers_broadcast() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::ServerName;
        use std::sync::Arc;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        // Install aws-lc-rs as the default crypto provider (idempotent).
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        // Generate a self-signed cert for "localhost".
        let cert = generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.key_pair.serialize_pem();

        // Server config.
        let server_cfg = tls_server_config(cert_pem.as_bytes(), key_pem.as_bytes()).unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

        // Client config — trusts the same cert as CA.
        let client_cfg = tls_client_config(cert_pem.as_bytes()).unwrap();
        let connector = TlsConnector::from(Arc::new(client_cfg));

        let local = LocalMesh::new();
        let (mut listener_handle, _h) = local.join("listener", caps("x"), vec![]).await.unwrap();

        // Bind the TLS server manually so we can pick an ephemeral port.
        let std_listener =
            std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let tls_listener = TcpListener::from_std(std_listener).unwrap();
        let addr = tls_listener.local_addr().unwrap();

        let local_clone = local.clone();
        let accept_task = tokio::spawn(async move {
            while let Ok((socket, peer)) = tls_listener.accept().await {
                let acceptor = acceptor.clone();
                let local = local_clone.clone();
                tokio::spawn(async move {
                    match acceptor.accept(socket).await {
                        Ok(tls) => {
                            let _ = handle_connection(tls, local, ConnConfig::default()).await;
                        }
                        Err(e) => tracing::warn!(?peer, ?e, "tls handshake failed in test"),
                    }
                });
            }
        });

        let hello = PeerMessage::Hello {
            from: "tls-remote".into(),
            capabilities: caps("tls-remote"),
        };
        let server_name = ServerName::try_from("localhost").unwrap();
        let client = TcpMesh::connect_tls(addr, hello, server_name, connector)
            .await
            .unwrap();
        client
            .send(&PeerMessage::broadcast(
                "tls-remote",
                "tls-topic",
                json!({"secure": true}),
            ))
            .await
            .unwrap();

        let mut saw_broadcast = false;
        for _ in 0..6 {
            let recv = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                listener_handle.receiver.recv(),
            )
            .await;
            match recv {
                Ok(Some(PeerMessage::Broadcast { from, topic, .. })) => {
                    assert_eq!(from, "tls-remote");
                    assert_eq!(topic, "tls-topic");
                    saw_broadcast = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_broadcast, "expected a TLS Broadcast to arrive");
        accept_task.abort();
    }

    /// Run `handle_connection` over an in-memory pipe; returns the client
    /// end and the server task.
    fn pipe(
        local: &LocalMesh,
        cfg: ConnConfig,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<Result<()>>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(handle_connection(server, local.clone(), cfg));
        (client, task)
    }

    async fn write_msg(stream: &mut tokio::io::DuplexStream, msg: &PeerMessage) {
        let line = format!("{}\n", serde_json::to_string(msg).unwrap());
        stream.write_all(line.as_bytes()).await.unwrap();
    }

    fn hello(id: &str) -> PeerMessage {
        PeerMessage::Hello {
            from: id.into(),
            capabilities: caps("x"),
        }
    }

    async fn wait_for_peers(local: &LocalMesh, n: usize) {
        for _ in 0..100 {
            if local.peer_count().await == n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("peer count never reached {n}");
    }

    #[tokio::test]
    async fn oversized_line_drops_connection() {
        let local = LocalMesh::new();
        let cfg = ConnConfig {
            max_line_bytes: 1024,
            ..ConnConfig::default()
        };
        let (mut client, task) = pipe(&local, cfg);
        write_msg(&mut client, &hello("big")).await;
        // 4 KiB with no newline: over the 1 KiB limit.
        client.write_all(&vec![b'a'; 4096]).await.unwrap();
        let res = task.await.unwrap();
        assert!(matches!(res, Err(MeshError::FrameTooLarge { limit: 1024 })));
        // The peer id is released when the connection is dropped.
        assert_eq!(local.peer_count().await, 0);
    }

    #[tokio::test]
    async fn line_at_the_limit_is_accepted() {
        let mut data = vec![b'a'; 16];
        data.push(b'\n');
        let mut reader = BufReader::new(&data[..]);
        let mut buf = Vec::new();
        assert!(read_line_capped(&mut reader, &mut buf, 16).await.unwrap());
        assert_eq!(buf.len(), 16);
        let mut reader = BufReader::new(&data[..]);
        assert!(matches!(
            read_line_capped(&mut reader, &mut buf, 15).await,
            Err(MeshError::FrameTooLarge { limit: 15 })
        ));
    }

    #[tokio::test]
    async fn duplicate_peer_id_is_rejected_and_existing_peer_kept() {
        let local = LocalMesh::new();
        // An in-process peer and a first remote connection.
        let (mut listener, _h) = local.join("listener", caps("x"), vec![]).await.unwrap();
        let (mut first, first_task) = pipe(&local, ConnConfig::default());
        write_msg(&mut first, &hello("remote")).await;
        wait_for_peers(&local, 2).await;

        // A second connection claims the remote's id, a third the local id.
        for id in ["remote", "listener"] {
            let (mut intruder, task) = pipe(&local, ConnConfig::default());
            write_msg(&mut intruder, &hello(id)).await;
            let res = task.await.unwrap();
            assert!(matches!(res, Err(MeshError::DuplicatePeer(ref p)) if p == id));
        }

        // Both original peers are still registered and still work.
        assert_eq!(local.peer_count().await, 2);
        write_msg(&mut first, &PeerMessage::broadcast("remote", "t", json!(1))).await;
        loop {
            let msg = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                listener.receiver.recv(),
            )
            .await
            .expect("listener still receives")
            .unwrap();
            if matches!(msg, PeerMessage::Broadcast { .. }) {
                break;
            }
        }
        // Closing the first connection frees its id.
        drop(first);
        first_task.await.unwrap().unwrap();
        assert_eq!(local.peer_count().await, 1);
    }

    #[tokio::test]
    async fn messages_need_hello_first_and_a_matching_sender() {
        let local = LocalMesh::new();
        let (mut listener, _h) = local.join("listener", caps("x"), vec![]).await.unwrap();

        // No hello: connection dropped, nothing delivered.
        let (mut anon, task) = pipe(&local, ConnConfig::default());
        write_msg(&mut anon, &PeerMessage::broadcast("anon", "t", json!(1))).await;
        assert!(task.await.unwrap().is_err());

        // Spoofed sender after hello: discarded; honest message delivered.
        let (mut remote, task) = pipe(&local, ConnConfig::default());
        write_msg(&mut remote, &hello("remote")).await;
        write_msg(
            &mut remote,
            &PeerMessage::broadcast("listener", "spoof", json!(1)),
        )
        .await;
        write_msg(
            &mut remote,
            &PeerMessage::broadcast("remote", "real", json!(1)),
        )
        .await;
        drop(remote);
        task.await.unwrap().unwrap();

        let mut topics = Vec::new();
        while let Ok(msg) = listener.receiver.try_recv() {
            if let PeerMessage::Broadcast { topic, .. } = msg {
                topics.push(topic);
            }
        }
        assert_eq!(topics, vec!["real".to_string()]);
    }

    #[tokio::test]
    async fn shared_secret_is_required_when_configured() {
        let local = LocalMesh::new();
        let cfg = ConnConfig {
            shared_secret: Some(Arc::from("s3cret")),
            ..ConnConfig::default()
        };

        // No secret, and a wrong secret: both dropped before joining.
        let (mut c, task) = pipe(&local, cfg.clone());
        write_msg(&mut c, &hello("remote")).await;
        assert!(task.await.unwrap().is_err());
        let (mut c, task) = pipe(&local, cfg.clone());
        c.write_all(b"{\"auth\":\"wrong\"}\n").await.unwrap();
        write_msg(&mut c, &hello("remote")).await;
        assert!(task.await.unwrap().is_err());
        assert_eq!(local.peer_count().await, 0);

        // Correct secret through the real client over TCP.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let local_clone = local.clone();
        let accept = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            handle_connection(socket, local_clone, cfg).await
        });
        let client = TcpMesh::connect_with_secret(addr, "s3cret", hello("remote"))
            .await
            .unwrap();
        wait_for_peers(&local, 1).await;
        drop(client);
        accept.await.unwrap().unwrap();
    }

    /// mTLS: a client with a certificate from the client CA is accepted, a
    /// client without one (or with one from another CA) is rejected.
    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn mtls_accepts_valid_client_cert_and_rejects_others() {
        use rustls::pki_types::ServerName;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        let pki = test_pki::Pki::new();
        let other = test_pki::Pki::new();
        let acceptor = TlsAcceptor::from(Arc::new(pki.server_mtls()));
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();

        // Server: report per connection whether the handshake succeeded and
        // whether a client certificate was seen.
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let outcome = acceptor
                    .accept(socket)
                    .await
                    .map(|tls| tls.get_ref().1.peer_certificates().is_some());
                let _ = tx.send(outcome).await;
            }
        });

        let server_ca = pki.server_cert.as_bytes();
        let configs = [
            // (client config, expected to be accepted)
            (
                tls_client_config_mtls(
                    server_ca,
                    pki.client_cert.as_bytes(),
                    pki.client_key.as_bytes(),
                )
                .unwrap(),
                true,
            ),
            (tls_client_config(server_ca).unwrap(), false),
            (
                tls_client_config_mtls(
                    server_ca,
                    other.client_cert.as_bytes(),
                    other.client_key.as_bytes(),
                )
                .unwrap(),
                false,
            ),
        ];
        for (cfg, accepted) in configs {
            let connector = TlsConnector::from(Arc::new(cfg));
            let stream = TcpStream::connect(addr).await.unwrap();
            // In TLS 1.3 the client side can finish before the server
            // rejects, so the verdict is taken from the server.
            let _client = connector
                .connect(ServerName::try_from("localhost").unwrap(), stream)
                .await;
            let outcome = rx.recv().await.unwrap();
            if accepted {
                assert!(outcome.unwrap(), "valid client cert must be accepted");
            } else {
                assert!(outcome.is_err(), "client must be rejected");
            }
        }
    }
}

/// Test certificates: a server certificate, a client CA and a client
/// certificate issued by that CA.
#[cfg(all(test, feature = "tls"))]
pub(crate) mod test_pki {
    use super::{tls_server_config, tls_server_config_mtls};
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };

    pub(crate) struct Pki {
        pub server_cert: String,
        pub server_key: String,
        pub client_ca: String,
        pub client_cert: String,
        pub client_key: String,
    }

    impl Pki {
        pub(crate) fn new() -> Self {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

            let server = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();

            let ca_key = KeyPair::generate().unwrap();
            let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let ca = ca_params.self_signed(&ca_key).unwrap();

            let client_key = KeyPair::generate().unwrap();
            let mut client_params = CertificateParams::new(vec!["client".to_string()]).unwrap();
            client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
            let client = client_params.signed_by(&client_key, &ca, &ca_key).unwrap();

            Self {
                server_cert: server.cert.pem(),
                server_key: server.key_pair.serialize_pem(),
                client_ca: ca.pem(),
                client_cert: client.pem(),
                client_key: client_key.serialize_pem(),
            }
        }

        /// Server config that requires a client certificate.
        pub(crate) fn server_mtls(&self) -> rustls::ServerConfig {
            tls_server_config_mtls(
                self.server_cert.as_bytes(),
                self.server_key.as_bytes(),
                self.client_ca.as_bytes(),
            )
            .unwrap()
        }

        /// Server config without client authentication.
        pub(crate) fn server_plain(&self) -> rustls::ServerConfig {
            tls_server_config(self.server_cert.as_bytes(), self.server_key.as_bytes()).unwrap()
        }
    }
}
