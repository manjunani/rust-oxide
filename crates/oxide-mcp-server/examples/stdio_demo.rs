//! Minimal stdio MCP server with two in-process tools, for trying the
//! server with an MCP client or the MCP inspector:
//!
//! ```text
//! cargo run -p oxide-mcp-server --example stdio_demo
//! ```
//!
//! * `echo` returns its arguments.
//! * `fail` always fails, to show how a tool failure is reported
//!   (`isError: true` in the `tools/call` result).

use std::sync::Arc;

use async_trait::async_trait;
use oxide_mcp_server::{
    McpError, McpServer, Result, Tool, ToolDescriptor, ToolInputSchema, ToolRegistry,
};
use serde_json::{json, Value};

struct Echo;

#[async_trait]
impl Tool for Echo {
    fn descriptor(&self) -> ToolDescriptor {
        let mut schema = ToolInputSchema::empty();
        schema.properties.insert(
            "message".into(),
            json!({ "type": "string", "description": "Text to send back" }),
        );
        ToolDescriptor {
            name: "echo".into(),
            description: "Returns the arguments it was called with".into(),
            input_schema: schema,
        }
    }

    async fn invoke(&self, arguments: Value) -> Result<Value> {
        Ok(json!({ "echoed": arguments }))
    }
}

struct Fail;

#[async_trait]
impl Tool for Fail {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "fail".into(),
            description: "Always fails".into(),
            input_schema: ToolInputSchema::empty(),
        }
    }

    async fn invoke(&self, _arguments: Value) -> Result<Value> {
        Err(McpError::ToolFailed {
            tool: "fail".into(),
            message: "this tool always fails".into(),
        })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Logs go to stderr: stdout carries only JSON-RPC messages.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(Echo));
    registry.register(Arc::new(Fail));

    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    McpServer::new(registry)
        .run_io(stdin, tokio::io::stdout())
        .await?;
    Ok(())
}
