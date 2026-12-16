//! JSON-line framed TCP transport — plain and TLS.
//!
//! `TcpMesh` is a thin server: it accepts connections, frames messages as one
//! JSON-encoded [`PeerMessage`] per line, and publishes each into the supplied
//! [`LocalMesh`]. Each remote peer is registered in that mesh under its
//! `Hello` id, and every message routed to it (Direct, Task, Broadcast, …) is
//! written back to its socket with the same one-line-per-message framing.
//! [`TcpClient::recv`] reads those lines on the client side.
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
//!   [`MeshError::FrameTooLarge`]. Outbound messages that would encode to a
//!   longer line are not sent to the peer (and are logged).
//! * When the connection ends, its id is released. A newer connection that
//!   took over the id in the meantime keeps it.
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
//! # Peer identity under mutual TLS
//!
//! When the client presented a verified certificate, the `Hello` peer id is
//! **bound to that certificate**: the id must be a name the certificate is
//! valid for, and spelled exactly as the certificate spells it. The id must
//! equal, byte for byte, one of the certificate's DNS subject alternative
//! names (so a certificate for `alice` admits `alice` but not `ALICE`,
//! `Alice` or `alice.`), or match a wildcard SAN such as `*.agents.example`
//! with one **lowercase** label (`a.agents.example`, not `A.agents.example`),
//! or be the canonical text form of one of its IP address SANs (`127.0.0.1`,
//! `::1`). Mesh ids are case-sensitive while DNS names are not, so this
//! keeps one certificate from claiming several ids. The subject CN is not
//! used. A `Hello` with any other id is refused with
//! [`MeshError::PeerIdMismatch`] and the connection is dropped. Peer ids that
//! are not valid DNS names (for example ones containing `_` or spaces) can
//! therefore not be used under mutual TLS. Plain TCP and server-only TLS have
//! no client certificate, so there the id is not bound to anything.
//!
//! # Limits
//!
//! Every server applies [`ConnectionLimits`] (see [`TcpMesh::with_limits`]):
//!
//! * **handshake timeout** (default 10 s): the TLS handshake, the
//!   shared-secret line and the `Hello` must all arrive within this time of
//!   the connection being accepted;
//! * **idle timeout** (default 5 min): a connection that sends no line for
//!   this long is dropped, and so is one whose socket does not take an
//!   outbound line within this time;
//! * **max connections** (default 256): connections over the limit are
//!   closed as soon as they are accepted.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};
use tokio::time::Instant;

use crate::error::{MeshError, Result};
use crate::local::{LocalMesh, MeshHandle};
use crate::message::PeerMessage;

/// Default upper bound for one inbound JSON line, in bytes (1 MiB).
///
/// A connection that sends a longer line is dropped.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Time and count limits for inbound connections, used by [`TcpMesh`] and
/// by [`crate::BusBridge::serve_tls_with_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimits {
    /// Time from accepting a connection until it is fully set up: TLS
    /// handshake, then (for [`TcpMesh`]) the shared-secret line and the
    /// `Hello`. A connection that takes longer is dropped.
    pub handshake_timeout: Duration,
    /// Longest wait for the next line once the connection is set up. A
    /// connection that stays silent longer is dropped.
    pub idle_timeout: Duration,
    /// Most connections served at once. A connection accepted while the
    /// limit is reached is closed at once.
    pub max_connections: usize,
}

impl ConnectionLimits {
    /// Default handshake timeout: 10 seconds.
    pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    /// Default idle timeout: 5 minutes.
    pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
    /// Default connection limit: 256.
    pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            handshake_timeout: Self::DEFAULT_HANDSHAKE_TIMEOUT,
            idle_timeout: Self::DEFAULT_IDLE_TIMEOUT,
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
        }
    }
}

/// Take a connection slot, or `None` when the limit is reached.
pub(crate) fn try_admit(slots: &Arc<Semaphore>, peer: SocketAddr) -> Option<OwnedSlot> {
    match Arc::clone(slots).try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            tracing::warn!(?peer, "connection limit reached; closing connection");
            None
        }
    }
}

/// A held connection slot; released on drop.
pub(crate) type OwnedSlot = tokio::sync::OwnedSemaphorePermit;

/// Checks whether a peer id may be used on this connection (see "Peer
/// identity under mutual TLS" in the module docs). `None`: no restriction.
pub(crate) type IdCheck = Option<Box<dyn Fn(&str) -> bool + Send + Sync>>;

/// Per-connection settings shared by every accepted socket.
#[derive(Clone)]
struct ConnConfig {
    max_line_bytes: usize,
    shared_secret: Option<Arc<str>>,
    limits: ConnectionLimits,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_LINE_BYTES,
            shared_secret: None,
            limits: ConnectionLimits::default(),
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

    /// Replace all connection limits at once (see [`ConnectionLimits`]).
    #[must_use]
    pub fn with_limits(mut self, limits: ConnectionLimits) -> Self {
        self.cfg.limits = limits;
        self
    }

    /// Set the handshake timeout (default 10 s): TLS handshake, secret line
    /// and `Hello` must arrive within this time of the accept.
    #[must_use]
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.cfg.limits.handshake_timeout = timeout;
        self
    }

    /// Set the idle timeout (default 5 min): a connection that sends no line
    /// for this long is dropped.
    #[must_use]
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.cfg.limits.idle_timeout = timeout;
        self
    }

    /// Set the most connections served at once (default 256). Connections
    /// over the limit are closed when accepted.
    #[must_use]
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.cfg.limits.max_connections = max;
        self
    }

    /// Bind to `addr` and serve **plain** TCP connections until cancellation.
    ///
    /// Plain TCP is unauthenticated and unencrypted: use it on trusted
    /// networks only (see the module docs).
    pub async fn serve(self, addr: SocketAddr) -> Result<()> {
        let listener = TcpListener::bind(addr).await?;
        tracing::info!(%addr, "tcp mesh listening (plain)");
        self.serve_plain_on(listener).await
    }

    async fn serve_plain_on(self, listener: TcpListener) -> Result<()> {
        let slots = Arc::new(Semaphore::new(self.cfg.limits.max_connections));
        loop {
            let (socket, peer) = listener.accept().await?;
            let Some(slot) = try_admit(&slots, peer) else {
                continue;
            };
            tracing::debug!(?peer, "tcp peer connected");
            let local = self.local.clone();
            let cfg = self.cfg.clone();
            let deadline = Instant::now() + cfg.limits.handshake_timeout;
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(e) = handle_connection(socket, local, cfg, None, deadline).await {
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
    ///
    /// With mutual TLS the `Hello` peer id must match the client
    /// certificate (see the module docs).
    #[cfg(feature = "tls")]
    pub async fn serve_tls(
        self,
        addr: SocketAddr,
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> Result<()> {
        let listener = TcpListener::bind(addr).await?;
        tracing::info!(%addr, "tcp mesh listening (tls)");
        self.serve_tls_on(listener, acceptor).await
    }

    #[cfg(feature = "tls")]
    async fn serve_tls_on(
        self,
        listener: TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> Result<()> {
        let slots = Arc::new(Semaphore::new(self.cfg.limits.max_connections));
        loop {
            let (socket, peer) = listener.accept().await?;
            let Some(slot) = try_admit(&slots, peer) else {
                continue;
            };
            let acceptor = acceptor.clone();
            let local = self.local.clone();
            let cfg = self.cfg.clone();
            let deadline = Instant::now() + cfg.limits.handshake_timeout;
            tokio::spawn(async move {
                let _slot = slot;
                let tls = match tokio::time::timeout_at(deadline, acceptor.accept(socket)).await {
                    Ok(Ok(tls)) => tls,
                    Ok(Err(e)) => return tracing::warn!(?peer, ?e, "tls handshake failed"),
                    Err(_) => return tracing::warn!(?peer, "tls handshake timed out"),
                };
                let check = client_cert_id_check(tls.get_ref().1);
                if let Err(e) = handle_connection(tls, local, cfg, check, deadline).await {
                    tracing::warn!(?peer, ?e, "tls connection ended");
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

type BoxedReader = BufReader<Box<dyn AsyncRead + Send + Unpin>>;

/// Client handle returned by [`TcpMesh::connect`] or [`TcpMesh::connect_tls`].
#[derive(Clone)]
pub struct TcpClient {
    inner: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
    reader: Arc<Mutex<(BoxedReader, Vec<u8>)>>,
}

impl TcpClient {
    /// Send the optional secret line, then `hello`, and wrap the stream.
    async fn start<S>(stream: S, secret: Option<&str>, hello: PeerMessage) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (read_half, mut stream) = tokio::io::split(stream);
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
        let reader: Box<dyn AsyncRead + Send + Unpin> = Box::new(read_half);
        Ok(Self {
            inner: Arc::new(Mutex::new(
                Box::new(stream) as Box<dyn AsyncWrite + Send + Unpin>
            )),
            reader: Arc::new(Mutex::new((BufReader::new(reader), Vec::new()))),
        })
    }

    /// Wait for the next message the server routes to this peer. Returns
    /// `Ok(None)` when the server closed the connection. Lines that are not
    /// a valid [`PeerMessage`] are skipped; a line longer than
    /// [`MAX_LINE_BYTES`] fails with [`MeshError::FrameTooLarge`].
    pub async fn recv(&self) -> Result<Option<PeerMessage>> {
        let mut guard = self.reader.lock().await;
        let (reader, buf) = &mut *guard;
        loop {
            if !read_line_capped(reader, buf, MAX_LINE_BYTES).await? {
                return Ok(None);
            }
            let line = buf.trim_ascii();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice(line) {
                Ok(msg) => return Ok(Some(msg)),
                Err(e) => tracing::warn!(?e, "tcp client: discarding malformed line"),
            }
        }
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
// Peer identity from the client certificate.
// ---------------------------------------------------------------------------

/// True when `cert` (DER) names the peer id `id` exactly: `cert` is valid
/// for `id` as a TLS server name **and** `id` is spelled as the certificate
/// spells it. DNS names match case-insensitively in TLS, but mesh ids are
/// case-sensitive, so `id` must be byte-equal to a DNS SAN, or be one
/// lowercase label plus the suffix of a wildcard SAN, or be the canonical
/// text of an IP address SAN.
#[cfg(feature = "tls")]
pub(crate) fn cert_names_peer(cert: &rustls::pki_types::CertificateDer<'_>, id: &str) -> bool {
    use rustls::pki_types::ServerName;

    let Ok(end_entity) = webpki::EndEntityCert::try_from(cert) else {
        return false;
    };
    let Ok(name) = ServerName::try_from(id) else {
        return false;
    };
    if end_entity.verify_is_valid_for_subject_name(&name).is_err() {
        return false;
    }
    match name {
        ServerName::DnsName(_) => end_entity
            .valid_dns_names()
            .any(|san| dns_san_names_exactly(san, id)),
        ServerName::IpAddress(ip) => std::net::IpAddr::from(ip).to_string() == id,
        _ => false,
    }
}

/// Whether the DNS SAN `san` names `id` with the exact same spelling. A
/// wildcard SAN `*.<suffix>` names `<label>.<suffix>` for one non-empty
/// label written in lowercase.
#[cfg(feature = "tls")]
fn dns_san_names_exactly(san: &str, id: &str) -> bool {
    match san.strip_prefix("*.") {
        None => san == id,
        Some(suffix) => id
            .strip_suffix(suffix)
            .and_then(|head| head.strip_suffix('.'))
            .is_some_and(|label| {
                !label.is_empty()
                    && !label.contains('.')
                    && !label.bytes().any(|b| b.is_ascii_uppercase())
            }),
    }
}

/// The id check for a TLS connection: bound to the leaf client certificate
/// when the client presented one (rustls only reports certificates its
/// verifier accepted), otherwise none.
#[cfg(feature = "tls")]
pub(crate) fn client_cert_id_check(conn: &rustls::ServerConnection) -> IdCheck {
    let leaf = conn.peer_certificates()?.first()?.clone().into_owned();
    Some(Box::new(move |id: &str| cert_names_peer(&leaf, id)))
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

/// Serve one connection. `check` restricts the `Hello` id; `deadline` is
/// when the handshake (secret + `Hello`) must be complete.
///
/// The read side publishes inbound lines into `local`; once the `Hello` is
/// in, the write side drains the peer's mesh receiver onto the socket. The
/// connection ends when either side ends, and both stop together.
async fn handle_connection<S>(
    socket: S,
    local: LocalMesh,
    cfg: ConnConfig,
    check: IdCheck,
    deadline: Instant,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, write_half) = tokio::io::split(socket);
    let mut reader = BufReader::new(read_half);
    let mut joined: Option<MeshHandle> = None;
    let (outbox_tx, outbox_rx) = oneshot::channel();
    let outcome = tokio::select! {
        r = read_messages(&mut reader, &local, &cfg, &check, deadline, &mut joined, outbox_tx) => r,
        w = write_messages(write_half, outbox_rx, &cfg) => w,
    };
    // Always release the id this connection registered, also on error, but
    // only if it is still ours: a newer connection may have taken it over
    // once our receiver was dropped above.
    if let Some(handle) = joined {
        handle.leave().await;
    }
    outcome
}

/// Write every message routed to this connection's peer to the socket, one
/// JSON line each. Waits until the `Hello` hands over the peer's receiver;
/// never finishes before that.
async fn write_messages<W>(
    mut writer: W,
    outbox: oneshot::Receiver<mpsc::Receiver<PeerMessage>>,
    cfg: &ConnConfig,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let Ok(mut receiver) = outbox.await else {
        // No session was set up; the read side decides how this ends.
        return std::future::pending().await;
    };
    // `None`: the peer's registration was removed from the mesh.
    while let Some(msg) = receiver.recv().await {
        let mut line = serde_json::to_vec(&msg)?;
        if line.len() > cfg.max_line_bytes {
            tracing::warn!(
                from = %msg.sender(),
                bytes = line.len(),
                limit = cfg.max_line_bytes,
                "not sending a message over the frame limit to tcp peer"
            );
            continue;
        }
        line.push(b'\n');
        let write = async {
            writer.write_all(&line).await?;
            writer.flush().await
        };
        match tokio::time::timeout(cfg.limits.idle_timeout, write).await {
            Ok(res) => res?,
            Err(_) => return Err(MeshError::Timeout("write")),
        }
    }
    Ok(())
}

async fn read_messages<R>(
    reader: &mut R,
    local: &LocalMesh,
    cfg: &ConnConfig,
    check: &IdCheck,
    deadline: Instant,
    joined: &mut Option<MeshHandle>,
    outbox: oneshot::Sender<mpsc::Receiver<PeerMessage>>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    let mut authed = cfg.shared_secret.is_none();
    let mut outbox = Some(outbox);
    // Set once the `Hello` is in. The peer's receiver goes to the write
    // side; keeping it alive is what marks the id as in use for
    // `LocalMesh::try_join`.
    let mut session: Option<MeshHandle> = None;
    loop {
        // Until the `Hello` is in, the handshake deadline applies; after
        // that, the idle timeout per line.
        let (limit, phase) = if session.is_none() {
            (deadline, "handshake")
        } else {
            (Instant::now() + cfg.limits.idle_timeout, "idle")
        };
        let read = read_line_capped(reader, &mut line, cfg.max_line_bytes);
        match tokio::time::timeout_at(limit, read).await {
            Ok(more) => {
                if !more? {
                    return Ok(());
                }
            }
            Err(_) => return Err(MeshError::Timeout(phase)),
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
        let Some(handle) = &session else {
            // First message: must be a Hello with an id nobody holds.
            let PeerMessage::Hello { from, capabilities } = &msg else {
                return Err(MeshError::Other(anyhow::anyhow!(
                    "first message must be hello"
                )));
            };
            if check.as_ref().is_some_and(|allows| !allows(from)) {
                return Err(MeshError::PeerIdMismatch(from.clone()));
            }
            let (peer, handle) = local
                .try_join(from.clone(), capabilities.clone(), Vec::new())
                .await?;
            *joined = Some(handle.clone());
            if let Some(outbox) = outbox.take() {
                // The write side only goes away with this future.
                let _ = outbox.send(peer.receiver);
            }
            handle.publish(msg).await?;
            session = Some(handle);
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

    /// A handshake deadline far enough away not to matter.
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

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
                    let _ =
                        handle_connection(socket, local, ConnConfig::default(), None, far()).await;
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
        let key_pem = cert.signing_key.serialize_pem();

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
                            let _ =
                                handle_connection(tls, local, ConnConfig::default(), None, far())
                                    .await;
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
        let task = tokio::spawn(handle_connection(server, local.clone(), cfg, None, far()));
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
            handle_connection(socket, local_clone, cfg, None, far()).await
        });
        let client = TcpMesh::connect_with_secret(addr, "s3cret", hello("remote"))
            .await
            .unwrap();
        wait_for_peers(&local, 1).await;
        drop(client);
        accept.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handshake_timeout_drops_a_silent_connection() {
        let local = LocalMesh::new();
        let (client, server) = tokio::io::duplex(1024);
        let deadline = Instant::now() + Duration::from_millis(50);
        let res =
            handle_connection(server, local.clone(), ConnConfig::default(), None, deadline).await;
        assert!(
            matches!(res, Err(MeshError::Timeout("handshake"))),
            "{res:?}"
        );
        drop(client);
        assert_eq!(local.peer_count().await, 0);
    }

    #[tokio::test]
    async fn idle_timeout_drops_a_quiet_peer_and_frees_its_id() {
        let local = LocalMesh::new();
        let cfg = ConnConfig {
            limits: ConnectionLimits {
                idle_timeout: Duration::from_millis(50),
                ..ConnectionLimits::default()
            },
            ..ConnConfig::default()
        };
        let (mut client, task) = pipe(&local, cfg);
        write_msg(&mut client, &hello("quiet")).await;
        let res = task.await.unwrap();
        assert!(matches!(res, Err(MeshError::Timeout("idle"))), "{res:?}");
        assert_eq!(local.peer_count().await, 0);
    }

    #[tokio::test]
    async fn connections_over_the_limit_are_closed() {
        use tokio::io::AsyncReadExt;

        let local = LocalMesh::new();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = TcpMesh::new(local.clone()).with_max_connections(1);
        let task = tokio::spawn(server.serve_plain_on(listener));

        let first = TcpMesh::connect(addr, hello("first")).await.unwrap();
        wait_for_peers(&local, 1).await;

        // The second connection is closed by the server: reading sees EOF.
        let mut second = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), second.read(&mut buf))
            .await
            .expect("server closes the extra connection")
            .unwrap_or(0);
        assert_eq!(n, 0);

        // Once the first one leaves, a new connection is served again.
        drop(first);
        wait_for_peers(&local, 0).await;
        let _third = TcpMesh::connect(addr, hello("third")).await.unwrap();
        wait_for_peers(&local, 1).await;
        task.abort();
    }

    /// Start a plain TCP server on an ephemeral port.
    async fn plain_server(local: &LocalMesh) -> (SocketAddr, tokio::task::JoinHandle<Result<()>>) {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(TcpMesh::new(local.clone()).serve_plain_on(listener));
        (addr, task)
    }

    /// Read JSON lines from `reader` until one satisfies `pick`.
    async fn next_matching<R, T>(
        reader: &mut R,
        mut pick: impl FnMut(PeerMessage) -> Option<T>,
    ) -> T
    where
        R: AsyncBufRead + Unpin,
    {
        let mut buf = Vec::new();
        loop {
            let more = tokio::time::timeout(
                Duration::from_secs(2),
                read_line_capped(reader, &mut buf, MAX_LINE_BYTES),
            )
            .await
            .expect("remote peer receives a line in time")
            .unwrap();
            assert!(more, "connection closed before the message arrived");
            if let Ok(msg) = serde_json::from_slice::<PeerMessage>(&buf) {
                if let Some(found) = pick(msg) {
                    return found;
                }
            }
        }
    }

    #[tokio::test]
    async fn remote_peer_receives_direct_over_tcp() {
        let local = LocalMesh::new();
        let (_pa, ha) = local.join("a", caps("x"), vec![]).await.unwrap();
        let (addr, server) = plain_server(&local).await;

        let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
        let line = format!("{}\n", serde_json::to_string(&hello("b")).unwrap());
        wr.write_all(line.as_bytes()).await.unwrap();
        wait_for_peers(&local, 2).await;

        ha.publish(PeerMessage::direct("a", "b", json!({"n": 7})))
            .await
            .unwrap();
        let mut rd = BufReader::new(rd);
        let payload = next_matching(&mut rd, |m| match m {
            PeerMessage::Direct { from, to, payload } if from == "a" && to == "b" => Some(payload),
            _ => None,
        })
        .await;
        assert_eq!(payload, json!({"n": 7}));
        server.abort();
    }

    #[tokio::test]
    async fn remote_peer_task_round_trip_over_tcp() {
        let local = LocalMesh::new();
        let (mut pa, ha) = local.join("a", caps("x"), vec![]).await.unwrap();
        let (addr, server) = plain_server(&local).await;

        let (rd, mut wr) = TcpStream::connect(addr).await.unwrap().into_split();
        let line = format!("{}\n", serde_json::to_string(&hello("b")).unwrap());
        wr.write_all(line.as_bytes()).await.unwrap();
        wait_for_peers(&local, 2).await;

        ha.publish(PeerMessage::task("a", json!({"do": "sum"})))
            .await
            .unwrap();
        let mut rd = BufReader::new(rd);
        let task_id = next_matching(&mut rd, |m| match m {
            PeerMessage::Task { from, task_id, .. } if from == "a" => Some(task_id),
            _ => None,
        })
        .await;

        let result = PeerMessage::Result {
            from: "b".into(),
            task_id: task_id.clone(),
            result: json!(42),
            ok: true,
        };
        let line = format!("{}\n", serde_json::to_string(&result).unwrap());
        wr.write_all(line.as_bytes()).await.unwrap();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(2), pa.receiver.recv())
                .await
                .expect("result arrives in time")
                .unwrap();
            if let PeerMessage::Result {
                from,
                task_id: id,
                result,
                ok,
            } = msg
            {
                assert_eq!(
                    (from.as_str(), id, result, ok),
                    ("b", task_id, json!(42), true)
                );
                break;
            }
        }
        server.abort();
    }

    /// A new connection that takes over an id after the old connection's
    /// receiver is gone must survive the old connection's cleanup.
    #[tokio::test]
    async fn reconnect_with_same_id_is_not_evicted_by_old_session_cleanup() {
        let local = LocalMesh::new();
        let (_pa, ha) = local.join("a", caps("x"), vec![]).await.unwrap();
        let (mut old, old_task) = pipe(&local, ConnConfig::default());
        write_msg(&mut old, &hello("r")).await;
        wait_for_peers(&local, 2).await;

        // Hold the registry so both writers queue: the new connection's
        // join first, then the old connection's cleanup.
        let guard = local.hold_registry_for_test().await;
        let (mut new, _new_task) = pipe(&local, ConnConfig::default());
        write_msg(&mut new, &hello("r")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(old); // EOF: the old session ends and drops its receiver.
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(guard);
        old_task.await.unwrap().unwrap();

        assert_eq!(
            local.peer_count().await,
            2,
            "new connection must stay registered"
        );
        ha.publish(PeerMessage::direct("a", "r", json!("still here")))
            .await
            .unwrap();
        let mut rd = BufReader::new(new);
        let payload = next_matching(&mut rd, |m| match m {
            PeerMessage::Direct { payload, .. } => Some(payload),
            _ => None,
        })
        .await;
        assert_eq!(payload, json!("still here"));
    }

    /// mTLS: the `Hello` id must be a name in the client certificate.
    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn mtls_binds_the_peer_id_to_the_client_certificate() {
        use rustls::pki_types::ServerName;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        let pki = test_pki::Pki::new();
        let local = LocalMesh::new();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(pki.server_mtls()));
        let task = tokio::spawn(TcpMesh::new(local.clone()).serve_tls_on(listener, acceptor));

        let connector = || {
            TlsConnector::from(Arc::new(
                tls_client_config_mtls(
                    pki.server_cert.as_bytes(),
                    pki.client_cert.as_bytes(),
                    pki.client_key.as_bytes(),
                )
                .unwrap(),
            ))
        };
        let name = || ServerName::try_from("localhost").unwrap();

        // The certificate names "client" (DNS SAN): any other id is refused.
        let _intruder = TcpMesh::connect_tls(addr, hello("other"), name(), connector())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(local.peer_count().await, 0, "mismatched id must not join");

        let _client = TcpMesh::connect_tls(addr, hello("client"), name(), connector())
            .await
            .unwrap();
        wait_for_peers(&local, 1).await;
        task.abort();
    }

    /// TLS: messages routed to a remote peer reach it over the TLS stream,
    /// and `TcpClient::recv` reads them.
    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn tls_remote_peer_receives_direct_via_client_recv() {
        use rustls::pki_types::ServerName;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        let pki = test_pki::Pki::new();
        let local = LocalMesh::new();
        let (_pa, ha) = local.join("a", caps("x"), vec![]).await.unwrap();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(pki.server_plain()));
        let task = tokio::spawn(TcpMesh::new(local.clone()).serve_tls_on(listener, acceptor));

        let connector = TlsConnector::from(Arc::new(
            tls_client_config(pki.server_cert.as_bytes()).unwrap(),
        ));
        let client = TcpMesh::connect_tls(
            addr,
            hello("b"),
            ServerName::try_from("localhost").unwrap(),
            connector,
        )
        .await
        .unwrap();
        wait_for_peers(&local, 2).await;

        ha.publish(PeerMessage::direct("a", "b", json!("over tls")))
            .await
            .unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), client.recv())
            .await
            .expect("message arrives in time")
            .unwrap()
            .unwrap();
        assert!(
            matches!(&msg, PeerMessage::Direct { from, payload, .. } if from == "a" && *payload == json!("over tls")),
            "{msg:?}"
        );

        // The client answers a task through the same connection.
        ha.publish(PeerMessage::task("a", json!(1))).await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), client.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(msg, PeerMessage::Task { .. }), "{msg:?}");
        task.abort();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn cert_name_matching() {
        let pki = test_pki::Pki::new();
        let der = rustls_pemfile::certs(&mut pki.client_cert.as_bytes())
            .next()
            .unwrap()
            .unwrap();
        assert!(cert_names_peer(&der, "client"));
        assert!(!cert_names_peer(&der, "client2"));
        assert!(!cert_names_peer(&der, "Client "));
        assert!(!cert_names_peer(&der, "not a dns name"));
        assert!(!cert_names_peer(&der, ""));
        // DNS matching is case-insensitive, mesh ids are not: one
        // certificate must not admit several spellings of its id.
        assert!(!cert_names_peer(&der, "CLIENT"));
        assert!(!cert_names_peer(&der, "Client"));
        assert!(!cert_names_peer(&der, "client."));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn cert_name_matching_wildcards_and_ips() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec![
            "*.agents.example".to_string(),
            "Mixed".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ])
        .unwrap();
        let der = cert.cert.der().clone();
        assert!(cert_names_peer(&der, "a.agents.example"));
        assert!(!cert_names_peer(&der, "A.agents.example"));
        assert!(!cert_names_peer(&der, "a.AGENTS.example"));
        assert!(!cert_names_peer(&der, "a.agents.example."));
        assert!(!cert_names_peer(&der, "x.a.agents.example"));
        assert!(!cert_names_peer(&der, "agents.example"));
        // A SAN spelled with capitals is matched only as spelled.
        assert!(cert_names_peer(&der, "Mixed"));
        assert!(!cert_names_peer(&der, "mixed"));
        // IP SANs: only the canonical text form.
        assert!(cert_names_peer(&der, "127.0.0.1"));
        assert!(cert_names_peer(&der, "::1"));
        assert!(!cert_names_peer(&der, "0:0:0:0:0:0:0:1"));
        assert!(!cert_names_peer(&der, "127.0.0.2"));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn dns_san_exact_rules() {
        assert!(dns_san_names_exactly("alice", "alice"));
        assert!(!dns_san_names_exactly("alice", "ALICE"));
        assert!(dns_san_names_exactly("*.m", "bob.m"));
        assert!(!dns_san_names_exactly("*.m", ".m"));
        assert!(!dns_san_names_exactly("*.m", "Bob.m"));
        assert!(!dns_san_names_exactly("*.m", "a.b.m"));
        assert!(!dns_san_names_exactly("*.m", "xm"));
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
            let client = client_params
                .signed_by(
                    &client_key,
                    &rcgen::Issuer::from_params(&ca_params, &ca_key),
                )
                .unwrap();

            Self {
                server_cert: server.cert.pem(),
                server_key: server.signing_key.serialize_pem(),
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
