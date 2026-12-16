//! `oxide-toolset` binary — serve generated API tools over stdio MCP as
//! three lean tools (`search_tools`, `describe_tool`, `call_tool`).
//!
//! ```text
//! oxide-toolset --tools-dir ./generated [--pass-env NAME]... [--max-chars N]
//! ```
//!
//! `--tools-dir` loads every `oxide-gen` `mcp.json` under the folder (and
//! runs programs from it, so point it only at code you trust). Each tool
//! receives the environment variables its manifest lists, plus any
//! `--pass-env` names. Only JSON-RPC goes to stdout; logs go to stderr.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use oxide_mcp_server::{McpServer, ToolRegistry};
use oxide_toolset::{LeanToolset, DEFAULT_MAX_CHARS};
use tokio::io::BufReader;
use tracing::{info, warn, Level};

#[derive(Parser, Debug)]
#[command(
    name = "oxide-toolset",
    about = "Serve oxide-gen generated CLIs over MCP as three tools: search, describe, call.",
    version
)]
struct Args {
    /// Directory to scan for `mcp.json` manifests emitted by `oxide-gen`
    /// (may be given more than once). Build each generated crate first.
    #[arg(long = "tools-dir", value_name = "DIR", required = true)]
    tools_dir: Vec<PathBuf>,

    /// Extra environment variable to pass through to every tool (may be
    /// given more than once).
    #[arg(long = "pass-env", value_name = "NAME")]
    pass_env: Vec<String>,

    /// Default cap on a `call_tool` reply, in characters.
    #[arg(long = "max-chars", default_value_t = DEFAULT_MAX_CHARS)]
    max_chars: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let args = Args::parse();
    let mut full = ToolRegistry::new();
    for key in &args.pass_env {
        full.pass_env(key.clone());
    }
    for dir in &args.tools_dir {
        let n = full
            .load_dir(dir)
            .with_context(|| format!("loading tools from {}", dir.display()))?;
        info!(dir = %dir.display(), tools = n, "loaded tools");
    }
    if full.is_empty() {
        warn!("no tools were loaded; build each generated crate (cargo build --release) first");
    }

    let lean = LeanToolset::with_max_chars(full, args.max_chars);
    info!(
        tools = lean.len(),
        "serving as search_tools / describe_tool / call_tool"
    );
    let server = McpServer::new(lean.into_registry());
    server
        .run_io(BufReader::new(tokio::io::stdin()), tokio::io::stdout())
        .await?;
    Ok(())
}
