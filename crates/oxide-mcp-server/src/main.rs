//! `oxide-mcp-server` binary — stdio MCP server.
//!
//! The binary starts with an empty tool registry: it answers the protocol
//! (`initialize`, `ping`, `tools/list`, `server/discover`) but offers no
//! tools. To serve tools, embed the library and build a
//! [`ToolRegistry`] in code (see `examples/stdio_demo.rs`).
//!
//! Only JSON-RPC messages go to stdout; logs go to stderr.

use oxide_mcp_server::{McpServer, ToolRegistry};
use tokio::io::BufReader;
use tracing::Level;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Log to stderr only — stdout is the JSON-RPC channel.
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let registry = ToolRegistry::new();
    let server = McpServer::new(registry);

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    server.run_io(stdin, stdout).await?;
    Ok(())
}
