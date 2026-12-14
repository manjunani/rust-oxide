//! Protocol conformance: whole sessions driven through the stdio loop
//! ([`McpServer::run_io`]) over in-memory pipes. Nothing external is started.
//!
//! The expectations follow the MCP specification revisions listed in
//! `docs/mcp-conformance.md`.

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
        ToolDescriptor {
            name: "echo".into(),
            description: "Returns its arguments".into(),
            input_schema: ToolInputSchema::empty(),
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
            message: "boom".into(),
        })
    }
}

/// Returns a bare string, to check how non-object results are wrapped.
struct Word;

#[async_trait]
impl Tool for Word {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "word".into(),
            description: "Returns a string".into(),
            input_schema: ToolInputSchema::empty(),
        }
    }
    async fn invoke(&self, _arguments: Value) -> Result<Value> {
        Ok(json!("hello"))
    }
}

fn server() -> McpServer {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(Echo));
    registry.register(Arc::new(Fail));
    registry.register(Arc::new(Word));
    McpServer::new(registry)
}

/// Feed `lines` to the stdio loop and return every line it wrote, parsed.
/// Panics if the server writes anything that is not one JSON value per line.
async fn session(lines: &[&str]) -> Vec<Value> {
    let input = lines.join("\n") + "\n";
    let mut output: Vec<u8> = Vec::new();
    server()
        .run_io(input.as_bytes(), &mut output)
        .await
        .expect("stdio loop failed");
    let text = String::from_utf8(output).expect("output is UTF-8");
    assert!(text.is_empty() || text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).expect("each output line is JSON"))
        .collect()
}

const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

#[tokio::test]
async fn handshake_session_end_to_end() {
    let out = session(&[
        // 1 initialize
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        // initialized notification: no reply
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        // 2 ping
        r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#,
        // 3 tools/list
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
        // 4 tools/call success
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"echo","arguments":{"a":1}}}"#,
        // 5 tools/call failure
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"fail","arguments":{}}}"#,
        // 6 unknown tool
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"nope"}}"#,
        // 7 unknown method
        r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
        // malformed JSON
        r#"{"jsonrpc":"2.0","id":8,"method":"#,
        // blank line: skipped
        "",
        // unknown notification: no reply
        r#"{"jsonrpc":"2.0","method":"notifications/whatever","params":{}}"#,
    ])
    .await;
    assert_eq!(out.len(), 8, "one reply per request, none per notification");

    // initialize
    assert_eq!(out[0]["jsonrpc"], "2.0");
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(out[0]["result"]["serverInfo"]["name"], "oxide-mcp-server");
    assert!(out[0]["result"]["serverInfo"]["version"].is_string());
    assert_eq!(
        out[0]["result"]["capabilities"],
        json!({"tools": {"listChanged": false}})
    );
    // Handshake-era results carry no 2026-07-28 fields.
    assert!(out[0]["result"].get("resultType").is_none());

    // ping: empty result
    assert_eq!(out[1], json!({"jsonrpc":"2.0","id":"p","result":{}}));

    // tools/list
    let tools = out[2]["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["echo", "fail", "word"], "sorted, stable order");
    for tool in tools {
        assert!(tool["description"].is_string());
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["inputSchema"]["properties"].is_object());
    }
    assert!(out[2]["result"].get("nextCursor").is_none());

    // tools/call success
    let ok = &out[3]["result"];
    assert_eq!(ok["isError"], false);
    assert_eq!(ok["content"][0]["type"], "text");
    let text: Value = serde_json::from_str(ok["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, json!({"echoed": {"a": 1}}));
    assert_eq!(ok["structuredContent"], json!({"echoed": {"a": 1}}));

    // tools/call failure: a result with isError, not a JSON-RPC error
    assert!(out[4].get("error").is_none());
    assert_eq!(out[4]["id"], 5);
    assert_eq!(out[4]["result"]["isError"], true);
    assert_eq!(out[4]["result"]["content"][0]["type"], "text");
    assert!(out[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("boom"));

    // unknown tool: protocol error -32602
    assert_eq!(out[5]["id"], 6);
    assert_eq!(out[5]["error"]["code"], -32602);
    assert!(out[5].get("result").is_none());

    // unknown method: -32601
    assert_eq!(out[6]["id"], 7);
    assert_eq!(out[6]["error"]["code"], -32601);

    // malformed JSON: -32700 with a null id
    assert_eq!(out[7]["error"]["code"], -32700);
    assert!(out[7]["id"].is_null());
}

#[tokio::test]
async fn initialize_negotiates_the_version() {
    let init = |v: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{v}","capabilities":{{}},"clientInfo":{{"name":"t","version":"0"}}}}}}"#
        )
    };
    // Every handshake revision is answered with itself.
    for v in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
        let out = session(&[&init(v)]).await;
        assert_eq!(out[0]["result"]["protocolVersion"], v);
    }
    // Anything else gets the newest handshake revision, including
    // 2026-07-28, which has no `initialize`.
    for v in ["1999-01-01", "2026-07-28"] {
        let out = session(&[&init(v)]).await;
        assert_eq!(out[0]["result"]["protocolVersion"], "2025-11-25");
    }
}

#[tokio::test]
async fn notifications_never_run_anything_or_get_a_reply() {
    let out = session(&[
        // A request method sent without an id must not be answered.
        r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"echo"}}"#,
        r#"{"jsonrpc":"2.0","method":"ping"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        // A stray response is ignored too.
        r#"{"jsonrpc":"2.0","id":9,"result":{}}"#,
    ])
    .await;
    assert!(out.is_empty(), "got {out:?}");
}

#[tokio::test]
async fn invalid_requests_get_32600() {
    let out = session(&[
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":5}"#,
        r#"42"#,
        r#"[]"#,
    ])
    .await;
    assert_eq!(out.len(), 7);
    for reply in &out {
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(reply["id"].is_null());
    }
}

#[tokio::test]
async fn bad_params_get_32602() {
    let out = session(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":[1]}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":[1]}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{"cursor":"abc"}}"#,
    ])
    .await;
    assert_eq!(out.len(), 4);
    for (i, reply) in out.iter().enumerate() {
        assert_eq!(reply["id"], i + 1);
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
}

#[tokio::test]
async fn non_object_tool_output_has_no_structured_content_before_2026() {
    let out = session(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"word"}}"#,
        &format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"word",{META}}}}}"#
        ),
    ])
    .await;
    assert_eq!(out[0]["result"]["content"][0]["text"], "\"hello\"");
    assert!(out[0]["result"].get("structuredContent").is_none());
    assert_eq!(out[1]["result"]["structuredContent"], "hello");
}

#[tokio::test]
async fn batch_is_answered_as_a_batch() {
    let out = session(&[
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"nope"}]"#,
        r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
    ])
    .await;
    assert_eq!(out.len(), 1, "a batch of notifications gets no reply");
    let batch = out[0].as_array().unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0], json!({"jsonrpc":"2.0","id":1,"result":{}}));
    assert_eq!(batch[1]["error"]["code"], -32601);
}

#[tokio::test]
async fn per_request_session_2026_07_28() {
    let req = |id: u32, method: &str, extra: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{{extra}{META}}}}}"#)
    };
    let out = session(&[
        &req(1, "server/discover", ""),
        &req(2, "tools/list", ""),
        &req(3, "tools/call", r#""name":"echo","arguments":{"a":1},"#),
        &req(4, "tools/call", r#""name":"fail","#),
        &req(5, "tools/call", r#""name":"nope","#),
        // `ping` was removed in 2026-07-28.
        &req(6, "ping", ""),
        // Unsupported version.
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"1900-01-01","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        // Missing required client capabilities.
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
        // server/discover without metadata.
        r#"{"jsonrpc":"2.0","id":9,"method":"server/discover"}"#,
        // subscriptions/listen: acknowledged with nothing subscribed.
        &req(10, "subscriptions/listen", r#""notifications":{"toolsListChanged":true},"#),
    ])
    .await;
    assert_eq!(out.len(), 10);
    let identity =
        |v: &Value| v["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"].clone();

    // server/discover
    let d = &out[0]["result"];
    assert_eq!(d["resultType"], "complete");
    assert_eq!(
        d["supportedVersions"],
        json!([
            "2026-07-28",
            "2025-11-25",
            "2025-06-18",
            "2025-03-26",
            "2024-11-05"
        ])
    );
    assert_eq!(d["capabilities"], json!({"tools": {"listChanged": false}}));
    assert_eq!(d["ttlMs"], 0);
    assert_eq!(d["cacheScope"], "public");
    assert_eq!(identity(&out[0]), "oxide-mcp-server");

    // tools/list
    let l = &out[1]["result"];
    assert_eq!(l["resultType"], "complete");
    assert_eq!(l["tools"].as_array().unwrap().len(), 3);
    assert_eq!(l["ttlMs"], 0);
    assert_eq!(l["cacheScope"], "public");
    assert_eq!(identity(&out[1]), "oxide-mcp-server");

    // tools/call success and failure
    assert_eq!(out[2]["result"]["resultType"], "complete");
    assert_eq!(out[2]["result"]["isError"], false);
    assert_eq!(out[2]["result"]["structuredContent"]["echoed"]["a"], 1);
    assert_eq!(out[3]["result"]["resultType"], "complete");
    assert_eq!(out[3]["result"]["isError"], true);

    // unknown tool, removed ping
    assert_eq!(out[4]["error"]["code"], -32602);
    assert_eq!(out[5]["error"]["code"], -32601);

    // unsupported version
    assert_eq!(out[6]["error"]["code"], -32022);
    assert_eq!(out[6]["error"]["data"]["requested"], "1900-01-01");
    assert_eq!(out[6]["error"]["data"]["supported"][0], "2026-07-28");

    // missing metadata
    assert_eq!(out[7]["error"]["code"], -32602);
    assert_eq!(out[8]["error"]["code"], -32602);

    // subscriptions/listen
    assert_eq!(out[9]["method"], "notifications/subscriptions/acknowledged");
    assert!(out[9].get("id").is_none());
    assert_eq!(
        out[9]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        10
    );
    assert_eq!(out[9]["params"]["notifications"], json!({}));
}
