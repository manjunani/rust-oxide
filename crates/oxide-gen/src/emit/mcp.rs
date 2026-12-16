//! Emit `mcp.json` — an MCP server configuration that exposes each generated
//! CLI subcommand as a callable tool.
//!
//! The shape is Ferroagent's own manifest, read by `oxide-mcp-server`
//! (`--tools-dir`, `ToolRegistry::load_dir`): the CLI `command`, the `env`
//! variables it reads, and a `tools` array describing each tool. It is not
//! a Claude Code configuration file.

use serde_json::{json, Map, Value};

use crate::emit::safe;
use crate::error::Result;
use crate::ir::{ApiSpec, Operation, ParamLocation};

/// Render the `mcp.json` contents as pretty-printed JSON.
pub fn render(spec: &ApiSpec) -> Result<String> {
    let spec = &safe::harden(spec);
    let bin = format!("{}-cli", spec.name.replace('_', "-"));

    let tools: Vec<Value> = spec
        .operations
        .iter()
        .zip(safe::cli_subcommands(spec))
        .map(|(op, (_, subcommand))| tool_for(&bin, op, &subcommand))
        .collect();

    // Environment variables the CLI reads. An MCP server that loads this
    // manifest passes these (and only these) through to the tool process.
    let mut env: Vec<Value> = vec![Value::String("OXIDE_BASE_URL".into())];
    for a in &spec.auth {
        env.push(Value::String(a.env_var.clone()));
    }

    let cfg = json!({
        "name": spec.name.replace('_', "-"),
        "displayName": spec.display_name,
        "version": spec.version,
        "type": "stdio",
        "command": bin,
        "env": env,
        "tools": tools,
    });

    Ok(serde_json::to_string_pretty(&cfg)?)
}

fn tool_for(bin: &str, op: &Operation, cli_subcommand: &str) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for p in &op.params {
        let mut prop = json_schema(&p.rust_type);
        if let Some(desc) = &p.description {
            prop.insert("description".into(), Value::String(desc.clone()));
        }
        prop.insert(
            "x-location".into(),
            Value::String(location_str(p.location).into()),
        );
        props.insert(p.name.clone(), Value::Object(prop));
        if p.required {
            required.push(Value::String(p.name.clone()));
        }
    }

    json!({
        "name": op.id,
        "description": op.description.clone().unwrap_or_else(|| format!("Invoke {} ({})", op.original_id, op.endpoint)),
        "endpoint": op.endpoint,
        "command": bin,
        "args": ["{subcommand}"],
        "subcommand": cli_subcommand,
        "inputSchema": {
            "type": "object",
            "properties": Value::Object(props),
            "required": Value::Array(required),
        }
    })
}

/// JSON Schema for a parameter of Rust type `rust_ty`.
///
/// `Vec<T>` is an array of `T` (the CLI takes it as one JSON-encoded flag
/// value, which is what MCP callers send for an array). Other non-primitive
/// types are advertised as `string` (a JSON-encoded value) as before; their
/// shape is not described here. Inside an array such a type has no `type`
/// at all, since its items are JSON values, not JSON-encoded strings.
fn json_schema(rust_ty: &str) -> Map<String, Value> {
    schema_for(rust_ty, false)
}

fn schema_for(rust_ty: &str, in_array: bool) -> Map<String, Value> {
    let mut out = Map::new();
    let inner = rust_ty
        .strip_prefix("Option<")
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(rust_ty);
    if let Some(item) = inner.strip_prefix("Vec<").and_then(|t| t.strip_suffix('>')) {
        out.insert("type".into(), Value::String("array".into()));
        out.insert("items".into(), Value::Object(schema_for(item, true)));
        return out;
    }
    let ty = match inner {
        "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => "integer",
        "f32" | "f64" => "number",
        "bool" => "boolean",
        "String" => "string",
        _ if in_array => return out,
        _ => "string",
    };
    out.insert("type".into(), Value::String(ty.into()));
    out
}

fn location_str(loc: ParamLocation) -> &'static str {
    match loc {
        ParamLocation::Path => "path",
        ParamLocation::Query => "query",
        ParamLocation::Body => "body",
        ParamLocation::Header => "header",
        ParamLocation::GrpcField => "grpc-field",
        ParamLocation::GraphQlVariable => "graphql-variable",
    }
}
