//! How many tokens the tool list costs, full versus lean.
//!
//! ```text
//! cargo run -p oxide-toolset --example token_budget -- path/to/mcp.json "list issues for a repository"
//! ```
//!
//! Reads an `oxide-gen` `mcp.json` (no built binaries needed), builds the
//! `tools/list` reply an MCP server would send for every tool, and the reply
//! for the three lean tools, and counts both with the `o200k_base` and
//! `cl100k_base` tokenizers. With a query, it also counts one
//! `search_tools` + `describe_tool` round trip for that query.

use std::sync::Arc;

use async_trait::async_trait;
use oxide_mcp_server::{Result, Tool, ToolDescriptor, ToolInputSchema, ToolRegistry};
use oxide_toolset::LeanToolset;
use serde_json::{json, Value};

struct Stub(ToolDescriptor);

#[async_trait]
impl Tool for Stub {
    fn descriptor(&self) -> ToolDescriptor {
        self.0.clone()
    }
    async fn invoke(&self, _: Value) -> Result<Value> {
        Ok(Value::Null)
    }
}

fn tokens(text: &str) -> (usize, usize) {
    let o200k = tiktoken_rs::o200k_base().unwrap();
    let cl100k = tiktoken_rs::cl100k_base().unwrap();
    (
        o200k.encode_with_special_tokens(text).len(),
        cl100k.encode_with_special_tokens(text).len(),
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: token_budget <mcp.json> [query]");
    let query = args.next();
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;

    let mut full = ToolRegistry::new();
    for t in manifest["tools"].as_array().expect("tools array") {
        let input_schema: ToolInputSchema = serde_json::from_value(t["inputSchema"].clone())
            .unwrap_or_else(|_| ToolInputSchema::empty());
        full.register(Arc::new(Stub(ToolDescriptor {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            description: t["description"].as_str().unwrap_or_default().to_string(),
            input_schema,
        })));
    }
    let full_list = json!({ "tools": full.descriptors() }).to_string();
    let lean_set = LeanToolset::new(full);
    let lean = lean_set.clone().into_registry();
    let lean_list = json!({ "tools": lean.descriptors() }).to_string();

    let (f_o, f_c) = tokens(&full_list);
    let (l_o, l_c) = tokens(&lean_list);
    println!("tools: {}", lean_set.len());
    println!(
        "full tools/list: {f_o} tokens (o200k), {f_c} (cl100k), {} bytes",
        full_list.len()
    );
    println!(
        "lean tools/list: {l_o} tokens (o200k), {l_c} (cl100k), {} bytes",
        lean_list.len()
    );
    println!(
        "saved: {:.1}% (o200k)",
        100.0 * (1.0 - l_o as f64 / f_o as f64)
    );

    if let Some(q) = query {
        let found = lean
            .get("search_tools")
            .unwrap()
            .invoke(json!({ "query": q }))
            .await?;
        let top = found["tools"][0]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let described = lean
            .get("describe_tool")
            .unwrap()
            .invoke(json!({ "name": top }))
            .await?;
        let (s_o, _) = tokens(&found.to_string());
        let (d_o, _) = tokens(&described.to_string());
        println!("query {q:?}: top match {top}");
        println!("  search reply {s_o} tokens, describe reply {d_o} tokens");
        println!(
            "  lean list + search + describe: {} tokens (o200k)",
            l_o + s_o + d_o
        );
        for t in found["tools"].as_array().unwrap().iter().take(5) {
            println!("  - {} ({})", t["name"].as_str().unwrap_or(""), t["score"]);
        }
    }
    Ok(())
}
