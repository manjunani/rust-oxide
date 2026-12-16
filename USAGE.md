# How to Use Ferroagent

A practical, no-marketing tour of what each crate does, how to drive it, and what it deliberately does **not** do. If `README.md` is the spec, this is the operator's manual.

---

## 1. What it is, in one paragraph

Ferroagent is a set of nine cooperating Rust crates (pre-1.0, experimental) that give an AI agent a Unix-like toolbox for the digital world: turn API specs into typed clients, drive real or simulated browsers with self-healing, mirror remote data into local SQLite for cross-service SQL, talk to LLMs, link facts into a knowledge graph, gossip between peers, and expose any of it to MCP-compatible runtimes. There is no daemon and no GUI. You compose the pieces in Rust code (or drive the generated CLIs from any language).

---

## 2. What works today

| Crate | You can | You cannot (yet) |
|-------|---------|------------------|
| `oxide-k` | Boot a kernel, register modules, send `Command`/`Event` envelopes on a bus, store config + module records in SQLite, append XAI decisions, execute `.wasm` with a JSON-in / JSON-out ABI (`wasmtime-runtime` feature), encrypt config values (`encrypted` feature), check capability tokens with `publish_with_capability` | Enforce access control by default (plain `publish` is unguarded); encrypt module metadata or the XAI log; derive the key with a salted KDF or read it from the OS keyring; isolate or resource-limit modules |
| `oxide-compress` | Prune JSON fields, strip HTML/boilerplate, chunk text — both native Rust and WebAssembly (`wasm-pack build --target web`) | Auto-detect "irrelevant" content beyond the static phrase list |
| `oxide-gen` | Take an OpenAPI 3.x YAML/JSON, a GraphQL SDL, or a `.proto` file → emit a self-contained Rust crate with types, `reqwest` client (or `tonic` client built by a generated `build.rs`, needs `protoc`), GraphQL subscriptions over WebSocket, `clap` CLI, `SKILL.md`, `mcp.json`, `module.json` | Parse full proto3 (`oneof`, `map` and `option` lines are skipped; imports are not followed); model `oneOf`/`anyOf` and deep refs (they fall back to `serde_json::Value`). Not yet tried on large public specs |
| `oxide-browser-sh` | Navigate, click, type, scroll, screenshot, extract Markdown — using real headless Chromium (`chromium` feature) **or** a scraper-backed `MockBackend`. Resolve `Selector::Role` / `Selector::Text` via CDP `Accessibility.getFullAXTree` (with HTML synthesis fallback). XPath selectors and iframe scoping on the Chromium backend. Self-heal via rules or via an LLM | XPath on the mock backend (never matches); flows that depend on precise timing |
| `oxide-mirror` | Pull deltas from anything implementing `SyncSource`, persist them to SQLite with full provenance, run **read-only** SQL across all mirrored tables, resolve conflicts with `LastWriteWins` / `HighestConfidence` / `KeepLocal` / `MergeJson`, migrate the schema with `migrate_to`, drain live `subscribe` streams | Write back to the source |
| `oxide-llm-orchestrator` | Call any OpenAI-compatible `/v1/chat/completions` endpoint (OpenAI, OpenRouter, Ollama, vLLM, …); stream tokens; pass tool definitions and read tool calls; cap dollars, tokens and requests per minute with `BudgetGuard`; summarise text; analyse errors; act as a healing strategy for the browser; call the Anthropic Messages API with `AnthropicClient` | See [Known limitations](./README.md#known-limitations) |
| `oxide-mcp-server` | Speak MCP JSON-RPC over stdio, SSE (`sse` feature) or WebSocket (`websocket` feature). Expose subprocess CLIs (`CliTool`) and kernel bus methods (`BusTool`) as MCP tools. Auto-load tools from generated `mcp.json` files with `ToolRegistry::load_dir` | Sandbox the subprocesses it starts; authenticate network clients; MCP resources and prompts |
| `oxide-graph` | Build a knowledge graph of typed nodes + labelled edges in memory, in SQLite (`persist` feature) or in Neo4j (`neo4j` feature, experimental); ingest mirrored records (foreign-key strings auto-become edges); query by label + property; traverse BFS | Rich query language; the Neo4j adapter is only tested against a local container |
| `oxide-mesh` | Spin up an in-process peer fabric over `tokio::mpsc`, a JSON-line TCP transport with optional TLS (`tls` feature), or libp2p gossip (`libp2p` feature, experimental). Send `Hello` / `Broadcast` / `Direct` / `Task` / `Result` messages. Maintain `GSet`, `LwwRegister`, `PnCounter` CRDTs | Authorize what a connected peer may ask for; federate ML weights (dropped, see `docs/ROADMAP.md`) |

Every crate has tests against fixtures and mocks. Features behind a Cargo feature flag are only tested when that flag is on.

---

## 3. The first 10 minutes

```bash
git clone https://github.com/manjunani/rust-oxide
cd rust-oxide
cargo test --workspace   # needs no Chrome, LLM key or network
cargo run -p oxide-k   # boots a kernel demo, prints lifecycle events
```

That's it. Nothing depends on Chrome, an LLM key, or a network — every test backend is in-process.

---

## 4. Concrete recipes

### A. Generate a typed client from an OpenAPI spec

```bash
cargo run -p oxide-gen -- \
    --spec crates/oxide-gen/tests/fixtures/petstore.yaml \
    --output ./generated/petstore
```

You get a working crate:

```
generated/petstore/
├── Cargo.toml
├── module.json     # oxide-k discovery manifest
├── SKILL.md        # Claude Code skill descriptor (YAML frontmatter)
├── mcp.json        # MCP tool descriptor
└── src/
    ├── lib.rs      # Pet struct, PetStatus enum, async Client
    └── main.rs     # pet-store-cli with subcommands list-pets / get-pet / create-pet
```

Build + run it:

```bash
cd generated/petstore
cargo run --bin pet-store-cli -- list-pets --limit 5
cargo run --bin pet-store-cli -- get-pet --pet-id 42
```

Override the base URL via `--base-url https://my.api/` or the `OXIDE_BASE_URL` environment variable. Use `--kind graphql` or `--kind grpc` for the other spec formats.

> **Gotcha:** a generated gRPC crate has a `build.rs` that runs `tonic-build`, so `protoc` must be on `PATH` to build it.

### B. Drive a website (mock, no Chrome required)

```rust
use std::sync::Arc;
use oxide_browser_sh::{BrowserSession, MockBackend, Selector};

let backend = Arc::new(MockBackend::new());
backend.register_page(
    "https://shop.example/",
    r#"<button id="cta" class="primary">Buy now</button>"#,
);
let session = BrowserSession::with_default_healing(backend);
session.navigate("https://shop.example/").await?;
session
    .click(&Selector::role_named("button", "Buy now"))
    .await?;
println!("{:?}", session.stats());
```

For a real browser, swap `MockBackend` for `oxide_browser_sh::chromium::ChromiumBackend::launch().await?`. Chrome / Chromium must be on `$PATH`.

`navigate` refuses private, loopback and link-local hosts (`localhost`, `127.0.0.1`, `10.x`, `192.168.x`, `169.254.169.254`, `[::1]`, `fc00::/7`, and names that resolve to them), also when a public URL redirects there. To drive a local test server, opt in with `BrowserSession::with_private_hosts_allowed(true)`. Call `ChromiumBackend::close().await` when done so the browser exits before its temp profile folder is removed (dropping it also works, but blocks briefly).

### C. Mirror a remote API and query it locally

```rust
use std::sync::Arc;
use oxide_mirror::{Delta, MirrorStore, StaticSource, Syncer};

let store = MirrorStore::in_memory().await?;
let source = Arc::new(StaticSource::from_deltas(
    "petstore",
    vec![
        Delta::upsert("pets", "1", serde_json::json!({"name": "Rex"}), "petstore"),
        Delta::upsert("pets", "2", serde_json::json!({"name": "Buddy"}), "petstore"),
    ],
));
let mut syncer = Syncer::new(store.clone());
syncer.register_source(source);

let report = syncer.sync_source("petstore").await?;
println!("pulled {} applied {}", report.pulled, report.applied);

let rows = store
    .query("SELECT record_id, payload FROM mirror_records WHERE resource = 'pets'")
    .await?;
for row in rows {
    println!("{:?}", row);
}
```

Replace `StaticSource` with anything that implements `SyncSource` — typically the `Client` you got out of `oxide-gen`, wrapped to translate `list_pets()` into a `Delta` batch.

### D. Ask an LLM (no key required for tests)

```rust
use std::sync::Arc;
use oxide_llm_orchestrator::{
    ChatRequest, LlmClient, MockLlmClient, OpenAiClient, Summarizer,
};

// Test / offline:
let client: Arc<dyn LlmClient> = Arc::new(MockLlmClient::single("short."));

// Production: any OpenAI-compatible endpoint
// let client: Arc<dyn LlmClient> = Arc::new(
//     OpenAiClient::new("https://api.openai.com", Some(std::env::var("OPENAI_API_KEY")?), "gpt-4o-mini")?
// );

// Or the native Anthropic Messages API (reads ANTHROPIC_API_KEY when no key is set):
// let client: Arc<dyn LlmClient> = Arc::new(
//     oxide_llm_orchestrator::AnthropicClient::builder().build()?
// );

let summarizer = Summarizer::new(client.clone(), "gpt-4o-mini");
let summary = summarizer
    .summarize("a very long article about ...", 60, None)
    .await?;
println!("{summary}");
```

### E. Expose tools to Claude Code via MCP

```rust
use std::sync::Arc;
use oxide_mcp_server::{CliTool, McpServer, ToolDescriptor, ToolInputSchema, ToolRegistry};

let descriptor = ToolDescriptor {
    name: "list-pets".into(),
    description: "List all pets in the petstore".into(),
    input_schema: ToolInputSchema::empty(),
};
let mut registry = ToolRegistry::new();
registry.register(Arc::new(CliTool::new(
    descriptor,
    "./target/debug/pet-store-cli",
    vec!["list-pets".into()],
)));

let server = McpServer::new(registry);
let stdin = tokio::io::BufReader::new(tokio::io::stdin());
let stdout = tokio::io::stdout();
server.run_io(stdin, stdout).await?;
```

Add it to Claude Code's `mcp.json`:

```json
{
  "servers": {
    "rust-oxide": {
      "command": "/path/to/rust-oxide/target/debug/oxide-mcp-server-launcher",
      "transport": "stdio"
    }
  }
}
```

To serve generated crates without writing a launcher, run the shipped binary with `--tools-dir`: it loads every `mcp.json` that `oxide-gen` emitted under that folder (build each generated crate first). Pass the variables the tools need with `--pass-env`, because tools start from an almost empty environment:

```bash
OXIDE_BASE_URL=https://my.api/ \
    ./target/debug/oxide-mcp-server --tools-dir ./generated --pass-env OXIDE_BASE_URL
```

With no flags the binary starts with an empty registry, for code that builds its own as above.

### F. Knowledge graph from mirror records

```rust
use oxide_graph::{ingest_record, InMemoryGraph, NodeQuery, RecordRef};
use serde_json::json;

let g = InMemoryGraph::new();
for rec in store.list_records("pets").await? {
    ingest_record(&g, RecordRef {
        resource: &rec.resource,
        record_id: &rec.record_id,
        payload: &rec.payload,
        source: &rec.source,
    }).await?;
}

let available = NodeQuery::label("pets")
    .property_eq("status", json!("available"))
    .run(&g)
    .await?;
println!("{} pets available", available.len());
```

### G. Multi-agent fabric (in process)

```rust
use oxide_mesh::{LocalMesh, PeerCapability, PeerMessage};
use serde_json::json;

let mesh = LocalMesh::new();
let (mut peer_a, handle_a) = mesh.join("alpha", vec![PeerCapability { name: "browser".into(), version: None }], vec![]).await?;
let (mut peer_b, _handle_b) = mesh.join("beta", vec![], vec![]).await?;

handle_a.publish(PeerMessage::broadcast("alpha", "events", json!({"hello": 1}))).await?;
let received = peer_b.receiver.recv().await.unwrap();
```

For cross-host, swap `LocalMesh::new()` for `TcpMesh::serve(addr)` on the listener side and `TcpMesh::connect(addr, hello)` on the client side. Same wire format.

---

## 5. What it deliberately does not do

* **It is not a runtime / daemon.** Nothing listens by default. You build a Rust binary, you call the APIs.
* **It does not provide a web UI.** All output is JSON, Markdown, or stdout.
* **It does not ship a managed LLM.** Bring your own OpenAI-compatible endpoint or Anthropic API key.
* **It does not enforce auth/authz by default.** The default kernel bus and the plain TCP mesh assume a trusted local context. A guarded bus (`MessageBus::guarded()`), mutual TLS on the mesh and a bearer token on the MCP network transports exist but are opt-in. The MCP network transports bind to loopback and check `Origin` by default.
* **It does not sandbox anything at the OS level.** Generated CLIs and MCP `CliTool`s run with the file and network rights of the user who started them (the environment is cleared to a small allowlist, and output and run time are capped).
* **It does not promise zero-downtime upgrades**, hot module reload, or graceful crash recovery — modules are registered programmatically and restart by re-running the host binary.
* **It is not stable.** `0.3.0` is on crates.io, but it is pre-1.0 and APIs will move.

---

## 6. Mental model

```
                    ┌────────────────────────────┐
                    │  Your binary (you write)   │
                    └──────────────┬─────────────┘
                                   │
                                   ▼
   ┌───────────────────────  oxide-k  ───────────────────────┐
   │  MessageBus  ·  ModuleManager  ·  StateRegistry         │
   │  ModuleManifest discovery  ·  XAI decision log          │
   │  wasm_exec (feature-gated)                              │
   └─────────────┬─────────────────────┬─────────────────────┘
                 │                     │
   ┌─────────────┴───────┐ ┌───────────┴────────────┐
   │ Module trait impls  │ │ External transports    │
   │ • oxide-browser-sh  │ │ • oxide-mcp-server     │
   │ • oxide-mirror      │ │ • oxide-mesh (TCP/mpsc)│
   │ • oxide-llm-orch.   │ │ • oxide-gen CLIs       │
   │ • oxide-graph       │ └────────────────────────┘
   └─────────────────────┘
              │
              ▼
   oxide-compress (WASM) — token reducer plumbed where useful
```

Everything is async-first, `tokio` everywhere, no globals.

---

## 7. When you hit a wall

* **Tests fail** — `cargo test --workspace -- --nocapture` shows stdout/stderr. The failing assertion usually points at a wire-format change.
* **Generated client won't compile** — your spec triggered a fallback to `serde_json::Value`. Open the emitted `src/lib.rs`, replace the alias with the concrete struct you want, and re-run.
* **Browser session loops** — check `session.stats().history` for the healing trail. The `LlmStubHealing` and the real `LlmHealing` both log the prompt they would send.
* **MCP client can't see tools** — confirm logs go to stderr (default) so they don't pollute the JSON-RPC channel on stdout.
* **Mirror query returns `Null`** — your column is computed (`COUNT(*)`, `1+1`). The store handles this via `try_get_unchecked`; if you wrote a custom adapter, mirror the same pattern.

---

## 8. Where to read next

* Per-crate docs: `cargo doc --workspace --no-deps --open`
* End-to-end examples: each crate's `src/.../kernel.rs` shows the bus integration shape.
* CI workflows: `.github/workflows/ci.yml` is also a runnable spec — every step there should pass locally.
* Tests as documentation: `crates/<x>/src/**/tests` and `crates/oxide-gen/tests/integration.rs` are the authoritative usage examples.
