//! # `oxide-toolset` — lean MCP toolsets
//!
//! An MCP server that exposes every operation of a large API as its own tool
//! puts every tool definition into the agent's context on each turn. A
//! generated GitHub client has hundreds of operations; their definitions can
//! use tens of thousands of tokens before the agent does anything, and models
//! pick the right tool less often as the list grows.
//!
//! [`LeanToolset`] wraps a [`ToolRegistry`] and exposes it as three tools:
//!
//! * `search_tools` — ranked keyword search (BM25) over tool names,
//!   descriptions and parameter names. Returns names and one-line summaries.
//! * `describe_tool` — the full input schema of one tool.
//! * `call_tool` — run a tool. The reply can be cut to chosen `fields`
//!   (with `oxide-compress`), drops `null` values, and is capped at
//!   `max_chars` so one large response cannot flood the context.
//!
//! The agent searches, reads one schema, and calls, so the tool list it
//! carries stays three entries long however big the API is.
//!
//! ```no_run
//! use oxide_mcp_server::{McpServer, ToolRegistry};
//! use oxide_toolset::LeanToolset;
//!
//! # async fn run() -> anyhow::Result<()> {
//! let mut full = ToolRegistry::new();
//! full.load_dir("./generated")?;
//! let lean = LeanToolset::new(full).into_registry();
//! let server = McpServer::new(lean);
//! server
//!     .run_io(tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout())
//!     .await?;
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]

mod index;

use std::sync::Arc;

use async_trait::async_trait;
use oxide_mcp_server::{
    McpError, Result, Tool, ToolContext, ToolDescriptor, ToolInputSchema, ToolRegistry,
};
use serde_json::{json, Map, Value};

pub use index::SearchIndex;

/// Default cap, in characters, on a `call_tool` reply.
pub const DEFAULT_MAX_CHARS: usize = 8_000;
/// Default number of `search_tools` results.
pub const DEFAULT_SEARCH_LIMIT: usize = 8;
/// Upper bound on `search_tools` results.
pub const MAX_SEARCH_LIMIT: usize = 50;

/// A registry served as three meta tools. See the crate docs.
#[derive(Clone)]
pub struct LeanToolset {
    inner: Arc<Inner>,
}

struct Inner {
    tools: ToolRegistry,
    descriptors: Vec<ToolDescriptor>,
    index: SearchIndex,
    default_max_chars: usize,
}

impl LeanToolset {
    /// Wrap `tools`. The search index is built once, here.
    pub fn new(tools: ToolRegistry) -> Self {
        Self::with_max_chars(tools, DEFAULT_MAX_CHARS)
    }

    /// Like [`LeanToolset::new`], with a different default reply cap.
    pub fn with_max_chars(tools: ToolRegistry, default_max_chars: usize) -> Self {
        let descriptors = tools.descriptors();
        let index = SearchIndex::new(&descriptors);
        Self {
            inner: Arc::new(Inner {
                tools,
                descriptors,
                index,
                default_max_chars: default_max_chars.max(256),
            }),
        }
    }

    /// Number of wrapped tools.
    pub fn len(&self) -> usize {
        self.inner.descriptors.len()
    }

    /// `true` when no tool is wrapped.
    pub fn is_empty(&self) -> bool {
        self.inner.descriptors.is_empty()
    }

    /// A registry holding only `search_tools`, `describe_tool` and
    /// `call_tool`, ready for [`oxide_mcp_server::McpServer::new`].
    pub fn into_registry(self) -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SearchTools(self.clone())));
        reg.register(Arc::new(DescribeTool(self.clone())));
        reg.register(Arc::new(CallTool(self)));
        reg
    }

    /// Ranked search: names and one-line summaries of the best matches.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Value> {
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        self.inner
            .index
            .search(query, limit)
            .into_iter()
            .map(|(i, score)| {
                let d = &self.inner.descriptors[i];
                json!({
                    "name": d.name,
                    "summary": summary(&d.description),
                    "score": (score * 100.0).round() / 100.0,
                })
            })
            .collect()
    }

    /// The full descriptor of `name`.
    pub fn describe(&self, name: &str) -> Option<&ToolDescriptor> {
        self.inner.descriptors.iter().find(|d| d.name == name)
    }

    fn unknown(&self, name: &str) -> McpError {
        let hints: Vec<String> = self
            .search(name, 3)
            .into_iter()
            .filter_map(|v| v["name"].as_str().map(str::to_string))
            .collect();
        McpError::ToolFailed {
            tool: name.to_string(),
            message: if hints.is_empty() {
                "no such tool; use search_tools to find one".to_string()
            } else {
                format!("no such tool; closest matches: {}", hints.join(", "))
            },
        }
    }
}

/// First sentence (or line) of a description, at most 160 characters.
fn summary(description: &str) -> String {
    let first_line = description.lines().next().unwrap_or("").trim();
    let end = first_line
        .find(". ")
        .map(|i| i + 1)
        .unwrap_or(first_line.len());
    let s = &first_line[..end];
    if s.chars().count() > 160 {
        let cut: String = s.chars().take(157).collect();
        format!("{cut}...")
    } else {
        s.to_string()
    }
}

/// Remove `null` object values, recursively. Agents gain nothing from
/// `"field": null`, and large API objects carry many of them.
pub fn drop_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, drop_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(drop_nulls).collect()),
        other => other,
    }
}

/// Shape a tool reply for the context window: keep only `fields` when
/// given (top level, or per element of a top-level array), drop `null`s,
/// and cap the serialized size at `max_chars`. A reply over the cap comes
/// back as `{"truncated": true, "total_chars": N, "preview": "..."}` with a
/// hint to ask for fewer fields.
pub fn shape_reply(value: Value, fields: &[String], max_chars: usize) -> Value {
    let value = if fields.is_empty() {
        value
    } else {
        let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
        let text = oxide_compress::select_fields(&value.to_string(), &refs);
        serde_json::from_str(&text).unwrap_or(value)
    };
    let value = drop_nulls(value);
    let text = value.to_string();
    let total = text.chars().count();
    if total <= max_chars {
        return value;
    }
    let preview: String = text.chars().take(max_chars).collect();
    json!({
        "truncated": true,
        "total_chars": total,
        "preview": preview,
        "hint": "The reply was cut. Call again with `fields` set to the keys you need, or a larger `max_chars`.",
    })
}

fn schema(properties: Value, required: &[&str]) -> ToolInputSchema {
    let Value::Object(properties) = properties else {
        unreachable!("schema properties are an object literal")
    };
    ToolInputSchema {
        kind: "object".into(),
        properties,
        required: required.iter().map(|s| s.to_string()).collect(),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str, tool: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::ToolFailed {
            tool: tool.to_string(),
            message: format!("`{key}` (string) is required"),
        })
}

struct SearchTools(LeanToolset);
struct DescribeTool(LeanToolset);
struct CallTool(LeanToolset);

#[async_trait]
impl Tool for SearchTools {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "search_tools".into(),
            description: format!(
                "Search the {} available API tools by keyword. Returns tool names and one-line summaries, best first. Then use describe_tool for the parameters and call_tool to run it.",
                self.0.len()
            ),
            input_schema: schema(
                json!({
                    "query": { "type": "string", "description": "What you want to do, in a few words (e.g. \"list open issues\")." },
                    "limit": { "type": "integer", "description": "Results to return (default 8, max 50)." }
                }),
                &["query"],
            ),
        }
    }

    async fn invoke(&self, args: Value) -> Result<Value> {
        let query = str_arg(&args, "query", "search_tools")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SEARCH_LIMIT);
        Ok(json!({ "tools": self.0.search(query, limit) }))
    }
}

#[async_trait]
impl Tool for DescribeTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "describe_tool".into(),
            description:
                "Get the full description and input schema of one tool found with search_tools."
                    .into(),
            input_schema: schema(
                json!({ "name": { "type": "string", "description": "Tool name from search_tools." } }),
                &["name"],
            ),
        }
    }

    async fn invoke(&self, args: Value) -> Result<Value> {
        let name = str_arg(&args, "name", "describe_tool")?;
        match self.0.describe(name) {
            Some(d) => Ok(serde_json::to_value(d)?),
            None => Err(self.0.unknown(name)),
        }
    }
}

#[async_trait]
impl Tool for CallTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "call_tool".into(),
            description: format!(
                "Run one tool by name with its arguments (see describe_tool). Set `fields` to keep only the keys you need from the reply. Replies over `max_chars` (default {}) are cut.",
                self.0.inner.default_max_chars
            ),
            input_schema: schema(
                json!({
                    "name": { "type": "string", "description": "Tool name." },
                    "arguments": { "type": "object", "description": "Arguments matching the tool's input schema." },
                    "fields": { "type": "array", "items": { "type": "string" }, "description": "Top-level reply keys to keep (applied to each item of a list)." },
                    "max_chars": { "type": "integer", "description": "Cap on the reply size in characters." }
                }),
                &["name"],
            ),
        }
    }

    async fn invoke(&self, args: Value) -> Result<Value> {
        self.invoke_with(args, &ToolContext::default()).await
    }

    async fn invoke_with(&self, args: Value, context: &ToolContext) -> Result<Value> {
        let name = str_arg(&args, "name", "call_tool")?;
        let Some(tool) = self.0.inner.tools.get(name) else {
            return Err(self.0.unknown(name));
        };
        let arguments = match args.get("arguments") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => {
                return Err(McpError::ToolFailed {
                    tool: "call_tool".into(),
                    message: "`arguments` must be an object".into(),
                })
            }
        };
        let fields: Vec<String> = args
            .get("fields")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).max(256))
            .unwrap_or(self.0.inner.default_max_chars);
        let reply = tool.invoke_with(arguments, context).await?;
        Ok(shape_reply(reply, &fields, max_chars))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(&'static str, &'static str);

    #[async_trait]
    impl Tool for Echo {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: self.0.into(),
                description: self.1.into(),
                input_schema: ToolInputSchema::empty(),
            }
        }
        async fn invoke(&self, args: Value) -> Result<Value> {
            Ok(
                json!({ "tool": self.0, "args": args, "empty": null, "items": [{"id": 1, "body": "x".repeat(50), "gone": null}] }),
            )
        }
    }

    fn toolset() -> LeanToolset {
        let mut reg = ToolRegistry::new();
        for (n, d) in [
            (
                "issues_list_for_repo",
                "List repository issues. Filters by state.",
            ),
            ("pulls_create", "Create a pull request."),
            ("repos_get", "Get a repository."),
            ("issues_create", "Create an issue."),
            ("users_get_authenticated", "Get the authenticated user."),
        ] {
            reg.register(Arc::new(Echo(n, d)));
        }
        LeanToolset::new(reg)
    }

    #[tokio::test]
    async fn registry_has_exactly_three_tools() {
        let reg = toolset().into_registry();
        let names: Vec<String> = reg.descriptors().into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["call_tool", "describe_tool", "search_tools"]);
    }

    #[tokio::test]
    async fn search_ranks_the_matching_tool_first() {
        let reg = toolset().into_registry();
        let out = reg
            .get("search_tools")
            .unwrap()
            .invoke(json!({ "query": "list issues in a repo" }))
            .await
            .unwrap();
        assert_eq!(out["tools"][0]["name"], "issues_list_for_repo", "{out}");
        assert_eq!(out["tools"][0]["summary"], "List repository issues.");
        let out = reg
            .get("search_tools")
            .unwrap()
            .invoke(json!({ "query": "open a pull request", "limit": 1 }))
            .await
            .unwrap();
        assert_eq!(out["tools"].as_array().unwrap().len(), 1);
        assert_eq!(out["tools"][0]["name"], "pulls_create", "{out}");
    }

    #[tokio::test]
    async fn describe_returns_the_schema_and_suggests_on_a_typo() {
        let reg = toolset().into_registry();
        let d = reg
            .get("describe_tool")
            .unwrap()
            .invoke(json!({ "name": "repos_get" }))
            .await
            .unwrap();
        assert_eq!(d["name"], "repos_get");
        assert_eq!(d["inputSchema"]["type"], "object");
        let err = reg
            .get("describe_tool")
            .unwrap()
            .invoke(json!({ "name": "repo_get" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("repos_get"), "{err}");
    }

    #[tokio::test]
    async fn call_runs_the_tool_and_shapes_the_reply() {
        let reg = toolset().into_registry();
        let call = reg.get("call_tool").unwrap();
        let out = call
            .invoke(json!({ "name": "repos_get", "arguments": { "owner": "o" } }))
            .await
            .unwrap();
        assert_eq!(out["tool"], "repos_get");
        assert_eq!(out["args"]["owner"], "o");
        assert!(out.get("empty").is_none(), "nulls are dropped: {out}");
        assert!(out["items"][0].get("gone").is_none());

        let out = call
            .invoke(json!({ "name": "repos_get", "fields": ["tool"] }))
            .await
            .unwrap();
        assert_eq!(out, json!({ "tool": "repos_get" }));

        let out = call
            .invoke(json!({ "name": "repos_get", "max_chars": 10 }))
            .await
            .unwrap();
        // The cap never goes below 256, so this small reply fits.
        assert_eq!(out["tool"], "repos_get");

        let err = call
            .invoke(json!({ "name": "repos_get", "arguments": [1] }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must be an object"), "{err}");
    }

    #[test]
    fn large_replies_are_cut_with_a_hint() {
        let big = json!({ "data": "y".repeat(10_000) });
        let out = shape_reply(big, &[], 500);
        assert_eq!(out["truncated"], true);
        assert!(out["total_chars"].as_u64().unwrap() > 10_000);
        assert_eq!(out["preview"].as_str().unwrap().chars().count(), 500);
    }

    #[test]
    fn fields_apply_to_each_item_of_a_list() {
        let list = json!([{ "id": 1, "title": "a", "body": "long" }, { "id": 2, "title": "b", "body": "long" }]);
        let out = shape_reply(list, &["id".into(), "title".into()], 1000);
        assert_eq!(
            out,
            json!([{ "id": 1, "title": "a" }, { "id": 2, "title": "b" }])
        );
    }

    #[test]
    fn summary_takes_the_first_sentence() {
        assert_eq!(summary("Get a repo. More text."), "Get a repo.");
        assert_eq!(summary("Line one\nline two"), "Line one");
        assert_eq!(summary(&"z".repeat(300)).chars().count(), 160);
    }
}
