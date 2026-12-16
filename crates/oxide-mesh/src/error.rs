//! Error type.

use thiserror::Error;

/// All errors produced by the mesh.
#[derive(Debug, Error)]
pub enum MeshError {
    /// I/O failure (TCP transport).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON (de)serialization.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Peer was not found in the local registry.
    #[error("unknown peer `{0}`")]
    UnknownPeer(String),

    /// A peer id is already held by a live peer and may not be replaced.
    #[error("peer id `{0}` is already in use")]
    DuplicatePeer(String),

    /// An inbound line exceeded the frame limit; the connection is dropped.
    #[error("inbound line exceeds the {limit}-byte limit")]
    FrameTooLarge {
        /// The limit that was exceeded, in bytes.
        limit: usize,
    },

    /// The `Hello` peer id is not a name in the client's TLS certificate;
    /// the connection is dropped.
    #[error("peer id `{0}` does not match the client certificate")]
    PeerIdMismatch(String),

    /// A peer published a message whose `from` is not its own peer id. The
    /// message is not delivered.
    #[error("peer `{peer}` may not send as `{claimed}`")]
    SenderMismatch {
        /// The id the message claimed as its sender.
        claimed: String,
        /// The id of the peer that published it.
        peer: String,
    },

    /// A message could not be queued for a peer: its channel is full (the
    /// peer is not keeping up) or closed (the peer is gone). The message was
    /// not delivered to that peer.
    #[error("could not deliver to peer `{peer}`: channel {reason}")]
    Undeliverable {
        /// The peer that did not get the message.
        peer: String,
        /// Why it was not queued.
        reason: DeliveryFailure,
    },

    /// A connection did not finish its handshake, stayed silent, or did not
    /// take an outbound line, for longer than allowed; the connection is
    /// dropped. Holds the phase (`"handshake"`, `"idle"` or `"write"`).
    #[error("connection timed out during {0}")]
    Timeout(&'static str),

    /// Wrapped kernel error.
    #[error("kernel error: {0}")]
    Kernel(#[from] oxide_k::KernelError),

    /// Catch-all.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Why a message could not be queued for a peer (see
/// [`MeshError::Undeliverable`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryFailure {
    /// The peer's channel is at capacity.
    Full,
    /// The peer's receiver has been dropped.
    Closed,
}

impl std::fmt::Display for DeliveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DeliveryFailure::Full => "full",
            DeliveryFailure::Closed => "closed",
        })
    }
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, MeshError>;
