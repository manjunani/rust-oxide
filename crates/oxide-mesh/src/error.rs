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

    /// A connection did not finish its handshake, or stayed silent, for
    /// longer than allowed; the connection is dropped. Holds the phase
    /// (`"handshake"` or `"idle"`).
    #[error("connection timed out during {0}")]
    Timeout(&'static str),

    /// Wrapped kernel error.
    #[error("kernel error: {0}")]
    Kernel(#[from] oxide_k::KernelError),

    /// Catch-all.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, MeshError>;
