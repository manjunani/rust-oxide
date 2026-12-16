//! # `oxide-graph` — Semantic Knowledge Graph
//!
//! In-memory typed property graph used by Ferroagent to fuse data from
//! `oxide-mirror` (structured API rows), `oxide-browser-sh` (web
//! extractions), and any other module that emits facts. The graph stays
//! pure-Rust + dependency-free so it works in tests and embedded contexts;
//! the same shape can later back onto a remote Neo4j / Dgraph cluster via an
//! alternate [`GraphStore`] implementation.
//!
//! Layout:
//!
//! * [`graph`] — `Node`, `Edge`, in-memory [`InMemoryGraph`] with id-keyed
//!   storage, label / property indices, and undirected lookup.
//! * [`query`] — `NodeQuery`, `EdgeQuery`, traversal primitives.
//! * [`ingest`] — build helpers that translate mirrored records into nodes
//!   and follow JSON references to seed edges.
//! * [`kernel`] — [`GraphModule`] wires the graph onto
//!   the `oxide-k` message bus.

#![deny(rust_2018_idioms)]
#![warn(missing_docs)]

pub mod error;
pub mod graph;
pub mod ingest;
pub mod kernel;
#[cfg(feature = "neo4j")]
pub mod neo4j;
#[cfg(feature = "persist")]
pub mod persist;
pub mod query;

pub use error::{GraphError, Result};
pub use graph::{Edge, EdgeId, GraphStore, InMemoryGraph, Node, NodeId};
pub use ingest::{ingest_edge_id, ingest_record, ingest_record_with, IngestOptions, RecordRef};
pub use kernel::GraphModule;
#[cfg(feature = "neo4j")]
pub use neo4j::Neo4jGraph;
pub use query::{EdgeQuery, NodeQuery};
