//! # `oxide-mcp-server` — MCP server for Ferroagent
//!
//! Implements a stdio JSON-RPC 2.0 server for the
//! [Model Context Protocol](https://modelcontextprotocol.io) (revisions
//! `2024-11-05` to `2026-07-28`, tools only; what was checked and what is
//! missing is listed in `docs/mcp-conformance.md`) and exposes two flavours
//! of tools:
//!
//! * [`CliTool`] — wraps an `oxide-gen` generated CLI binary
//!   (or any subprocess) and forwards arguments derived from the JSON-RPC
//!   request.
//! * [`BusTool`] — dispatches the call through an attached
//!   [`oxide_k::bus::MessageBus`], so browser actions (`oxide-browser-sh`)
//!   and any other kernel-resident module can be invoked from MCP clients.
//!
//! `notifications/cancelled` and progress notifications are supported for
//! `tools/call` (see [`session`]).
//!
//! The transport (stdio loop in `main.rs`) is a thin wrapper around the
//! purely-functional [`McpServer::handle_line`] which returns the JSON-RPC
//! response for a request line. Tests poke `handle_line` directly without
//! spawning a process or opening a socket.
//!
//! # Security
//!
//! * **No OS sandbox.** A [`CliTool`] child runs with the
//!   server's user, files and network. It gets a cleared environment plus a
//!   short allow-list, an optional working directory, a timeout that kills
//!   it, capped output, and flags built only from keys in its input schema.
//!   See the [`tool`] module docs.
//! * [`ToolRegistry::load_dir`] registers
//!   programs found under a directory: only use it on folders you trust.
//! * The optional network transports (features `streamable-http`, `sse`,
//!   `websocket`) bind to loopback only, refuse `Host` headers that are not
//!   the server's own name (DNS rebinding) and non-loopback `Origin`
//!   headers, can require a bearer token and, with the `tls` feature, serve
//!   over TLS. See the [`transports`] module docs.

#![deny(rust_2018_idioms)]
#![warn(missing_docs)]

pub mod error;
pub mod rpc;
pub mod server;
pub mod session;
pub mod tool;
pub mod transports;

pub use error::{McpError, Result};
pub use rpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, RpcId};
pub use server::{McpServer, ServerInfo};
pub use session::{Notifier, Session, ToolContext};
pub use tool::{BusTool, CliTool, FlagCase, Tool, ToolDescriptor, ToolInputSchema, ToolRegistry};
