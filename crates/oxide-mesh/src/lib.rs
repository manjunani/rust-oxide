//! # `oxide-mesh` — Inter-Agent Communication
//!
//! Lightweight, transport-agnostic peer-to-peer fabric for Ferroagent agents.
//! Two transports ship today:
//!
//! * [`local`] — in-process `tokio::sync::mpsc` channels. Used by tests and
//!   embedded multi-agent setups where every peer shares the same Tokio
//!   runtime.
//! * [`tcp`] — JSON-line framed TCP. Used for cross-process / cross-host
//!   peers. The wire format is one [`PeerMessage`] per line, so it inter-
//!   operates with hand-rolled clients (netcat for debugging is fine).
//!
//! # Security
//!
//! Plain TCP is unauthenticated and unencrypted: trusted networks only. With
//! the `tls` feature, [`tcp::tls_server_config`] gives server-authenticated
//! TLS (any client may connect) and [`tcp::tls_server_config_mtls`] requires
//! client certificates. [`BusBridge`] forwards nothing onto the kernel bus
//! unless a [`BridgePolicy`] allowlists it, and refuses clients without a
//! verified certificate unless told otherwise. See the [`tcp`] and
//! [`bus_bridge`] module docs.
//!
//! The protocol is intentionally small — five message kinds — and is
//! deliberately *not* libp2p. Future federated-learning work will pile gossip
//! and CRDT primitives on top of this base layer rather than adopting a
//! whole networking stack.
//!
//! [`MeshModule`] exposes the mesh on the `oxide-k` bus so agents can send
//! broadcasts, direct messages, and task assignments through standard kernel
//! plumbing.

#![deny(rust_2018_idioms)]
#![warn(missing_docs)]
// Items behind the `tls` feature are linked from the docs; without the
// feature those links have no target. CI builds docs with all features,
// where the links are checked.
#![cfg_attr(not(feature = "tls"), allow(rustdoc::broken_intra_doc_links))]

pub mod bus_bridge;
pub mod crdt;
pub mod error;
pub mod kernel;
#[cfg(feature = "libp2p")]
pub mod libp2p_mesh;
pub mod local;
pub mod message;
pub mod tcp;

pub use bus_bridge::{BridgePolicy, BusBridge};
pub use crdt::{GSet, LwwRegister, PnCounter};
pub use error::{DeliveryFailure, MeshError, Result};
pub use kernel::MeshModule;
#[cfg(feature = "libp2p")]
pub use libp2p_mesh::Libp2pMesh;
pub use local::{LocalMesh, MeshHandle, PeerHandle};
pub use message::{PeerCapability, PeerId, PeerMessage};
pub use tcp::{ConnectionLimits, TcpMesh};
