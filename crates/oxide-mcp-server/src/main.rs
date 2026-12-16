//! `oxide-mcp-server` binary — stdio MCP server.
//!
//! With no arguments the server starts with an empty tool registry: it
//! answers the protocol (`initialize`, `ping`, `tools/list`,
//! `server/discover`) but offers no tools.
//!
//! Pass `--tools-dir <DIR>` (repeatable) to serve the crates that `oxide-gen`
//! generated under `DIR`: every `mcp.json` found there is loaded with
//! [`ToolRegistry::load_dir`], and each declared tool runs the crate's built
//! CLI binary. **This runs programs from that folder**, so only point it at
//! directories whose contents you trust.
//!
//! To build a registry in code instead, embed the library (see
//! `examples/stdio_demo.rs`).
//!
//! Only JSON-RPC messages go to stdout; logs go to stderr.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use oxide_mcp_server::{McpServer, ToolRegistry};
use tokio::io::BufReader;
use tracing::{info, warn, Level};

#[derive(Parser, Debug)]
#[command(
    name = "oxide-mcp-server",
    about = "Serve oxide-gen generated CLIs as MCP tools over stdio.",
    version
)]
struct Args {
    /// Directory to scan for `mcp.json` manifests emitted by `oxide-gen`
    /// (may be given more than once). Each generated crate must be built
    /// first, so its CLI binary sits under `target/release/` or
    /// `target/debug/` next to the manifest.
    #[arg(long = "tools-dir", value_name = "DIR")]
    tools_dir: Vec<PathBuf>,

    /// Environment variable to pass through to the loaded tools (may be
    /// given more than once), for example `OXIDE_BASE_URL` or an API token.
    /// Tools otherwise start from an almost empty environment.
    #[arg(long = "pass-env", value_name = "NAME")]
    pass_env: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Log to stderr only — stdout is the JSON-RPC channel.
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let args = Args::parse();

    let mut registry = ToolRegistry::new();
    for key in &args.pass_env {
        registry.pass_env(key.clone());
    }
    for dir in &args.tools_dir {
        let n = registry
            .load_dir(dir)
            .with_context(|| format!("loading tools from {}", dir.display()))?;
        info!(dir = %dir.display(), tools = n, "loaded tools");
    }
    if !args.tools_dir.is_empty() && registry.is_empty() {
        warn!("no tools were loaded; build each generated crate (cargo build --release) first");
    }

    let server = McpServer::new(registry);

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    server.run_io(stdin, stdout).await?;
    Ok(())
}
