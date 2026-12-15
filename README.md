# Ferroagent

*Formerly Rust Oxide. The repository is still `manjunani/rust-oxide`, and the crates keep their `oxide-*` names.*

**Point it at an OpenAPI, GraphQL or gRPC spec and get a typed Rust client, a CLI and working MCP tools for Claude Code and other agents.**

A Rust toolkit for building AI agents: turn API specs (OpenAPI, GraphQL, gRPC) into typed clients, CLIs and MCP tools, drive a browser, cut tokens, mirror remote data into local SQLite, and pass messages between modules and peers.

> **Maturity: pre-1.0, experimental.** One maintainer, no production users yet. APIs will change. It is a set of libraries you compose in your own binary, not an operating system: there is no scheduler, no process isolation and no resource limiting. Read [Known limitations](#known-limitations) before relying on any security-related feature.

## Quickstart: API spec to MCP tools

Three commands take an API spec to tools an agent can call. This uses the Pet Store spec in the repo; swap in your own spec and base URL.

```bash
git clone https://github.com/manjunani/rust-oxide && cd rust-oxide

# 1. Generate a crate (typed client + CLI + mcp.json) from the spec
cargo run -p oxide-gen -- --spec crates/oxide-gen/tests/fixtures/petstore.yaml \
    --output ./generated/petstore

# 2. Build the generated CLI
(cd generated/petstore && cargo build --release)

# 3. Serve every generated crate under ./generated as MCP tools over stdio
cargo build -p oxide-mcp-server
OXIDE_BASE_URL=https://your.api/v1 \
    ./target/debug/oxide-mcp-server --tools-dir ./generated --pass-env OXIDE_BASE_URL
```

The server finds `generated/petstore/mcp.json` and exposes `list_pets`, `get_pet` and `create_pet`. Each call runs the generated CLI, which calls the API and returns its JSON.

To use it from Claude Code, register the same command with absolute paths:

```bash
claude mcp add petstore --env OXIDE_BASE_URL=https://your.api/v1 -- \
    /abs/path/rust-oxide/target/debug/oxide-mcp-server \
    --tools-dir /abs/path/rust-oxide/generated --pass-env OXIDE_BASE_URL
```

Tools start from an almost empty environment, so pass every variable the API needs (base URL, tokens) with `--pass-env`. `--tools-dir` runs programs from that folder: point it only at code you generated or trust. More recipes are in [`USAGE.md`](./USAGE.md).

Authentication comes from the spec's `securitySchemes` (API key in a header, query or cookie; HTTP bearer or basic; OAuth 2 and OpenID Connect as a bearer token). Each scheme reads its credential from an environment variable named `<API>_<SCHEME>`, for example `VAULT_ITEMS_API_KEY`. The generated `mcp.json` lists these variables and the MCP server passes exactly those through to the tool, so set them in the server's environment (for Claude Code, with `--env`). OpenAPI 3.0 and 3.1 specs are both read.

## Big APIs: three tools instead of hundreds

A generated GitHub REST client has 1,295 operations. Served one tool per operation, its `tools/list` alone is about 189,000 tokens. `oxide-toolset` serves the same tools as three: `search_tools`, `describe_tool` and `call_tool`, about 300 tokens, and caps each reply (`fields` to keep only some keys, `max_chars` to cut the rest). Measurements are in [`docs/toolset-benchmarks.md`](./docs/toolset-benchmarks.md).

```bash
cargo build -p oxide-toolset
./target/debug/oxide-toolset --tools-dir ./generated
```

It takes the same `--tools-dir` and `--pass-env` flags as `oxide-mcp-server`.

## Status

Crates and what each does today (`oxide-mesh` libp2p and `oxide-graph` Neo4j support are the least exercised parts; treat them as experimental):

| Phase | Crate | What it does |
|-------|-------|--------------|
| 1 | `oxide-k` | Micro-kernel: module orchestration, message bus, state registry, manifest discovery |
| 2 | `oxide-compress` | WASM-bound token compression: field selection, metadata stripping, semantic chunking |
| 3 | `oxide-gen` | Spec-to-crate generator for OpenAPI / GraphQL / gRPC |
| 4 | `oxide-browser-sh` | Self-healing browser automation built on `chromiumoxide` |
| 5 | `oxide-mirror` | Event-sourced local data mirror with conflict strategies and SQL query interface |
| 6 | `oxide-llm-orchestrator` | LLM front-door — chat client, prompt templates, LLM-driven self-healing |
| 6 | `oxide-mcp-server` | MCP (Model Context Protocol) server exposing CLI + bus tools over stdio, with optional Streamable HTTP, SSE and WebSocket transports |
| 7 | `oxide-graph` | Semantic knowledge graph: in-memory typed nodes + labelled edges, pattern queries, BFS traversal, mirror-record ingestion |
| 7 | `oxide-mesh` | Inter-agent communication: in-process `tokio::mpsc` fabric + JSON-line TCP transport, capability advertising, broadcast / direct / task messages |
| 7 | `oxide-k::xai` | Append-only Explainable-AI decision log: actor, action, rationale, inputs, output, confidence, queryable by actor / recent |
| 7 | `oxide-gen` streaming | GraphQL `type Subscription` fields + gRPC `stream` request / response detected and tagged as `ServerStream` / `ClientStream` / `BidiStream`; emitter renders streaming stubs |
| 8 | `oxide-k::wasm_exec` | `wasmtime`-backed `WasmExecutor` (feature `wasmtime-runtime`) — loads `.wasm` artefacts, enumerates exports, invokes typed functions |
| 8 | `oxide-browser-sh` CDP | Real `Accessibility.getFullAXTree` ingestion path; HTML synthesis kept as fallback |
| 8 | `oxide-mesh::crdt` | `GSet`, `LwwRegister`, `PnCounter` CRDT primitives for eventually-consistent federated state |
| 8 | CI / Release / Docs | GitHub Actions workflows for fmt + clippy + test + WASM + cross-platform release + `crates.io` publish, plus `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, dual MIT/Apache-2.0 license |

Added after the bootstrap (roadmap R-05 to R-25, see [`docs/ROADMAP.md`](./docs/ROADMAP.md)): LLM token streaming, tool-call passthrough and a budget guard; MCP tool auto-discovery plus SSE and WebSocket transports; `tonic-build` gRPC clients and GraphQL subscriptions in `oxide-gen`; SQLite and Neo4j graph stores; mirror migrations and live subscriptions; an optional encrypted config store and capability tokens in `oxide-k`; TLS and libp2p transports for `oxide-mesh`; a JSON-in / JSON-out WASM ABI; XPath and iframe support in the Chromium backend.

**Verification:** run `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check` yourself, or check the latest [CI run](https://github.com/manjunani/rust-oxide/actions/workflows/ci.yml). This README no longer quotes a test count, because quoted counts went stale.

## Architecture at a glance

```mermaid
flowchart TD
    classDef l1 fill:#0c4a6e,stroke:#38bdf8,color:#f0f9ff,stroke-width:2px;
    classDef l2 fill:#581c87,stroke:#c084fc,color:#faf5ff,stroke-width:2px;
    classDef l3 fill:#064e3b,stroke:#34d399,color:#ecfdf5,stroke-width:2px;
    classDef agent fill:#7c2d12,stroke:#fb923c,color:#fff7ed,stroke-width:2px;

    AGENT["Your binary<br/>main.rs — composes modules,<br/>drives the agent loop"]:::agent

    subgraph L1["Layer 1 — Native Core"]
        direction LR
        K1[oxide-k<br/>kernel + bus + registry<br/>+ XAI + wasm_exec]:::l1
        K2[oxide-mirror<br/>event-sourced SQLite mirror]:::l1
        K3[oxide-graph<br/>knowledge graph]:::l1
    end

    subgraph L2["Layer 2 — WASM Plugins"]
        direction LR
        W1[oxide-compress<br/>token reducer]:::l2
    end

    subgraph L3["Layer 3 — AI Harness"]
        direction LR
        AH1[oxide-browser-sh<br/>self-healing browser]:::l3
        AH2[oxide-llm-orchestrator<br/>LLM client + healing]:::l3
    end

    subgraph T["Transports / Generators"]
        direction LR
        T1[oxide-gen<br/>spec → crate]:::agent
        T2[oxide-mcp-server<br/>MCP JSON-RPC]:::agent
        T3[oxide-mesh<br/>P2P + CRDTs]:::agent
    end

    AGENT --> L1
    AGENT --> L2
    AGENT --> L3
    AGENT --> T
    L3 -. "bus events" .-> L1
    L2 -. "WASM calls" .-> L1
    T -. "external traffic" .-> L1
```

Five more diagrams (crate deps, message-bus sequence, module lifecycle, end-to-end pipeline, MCP integration, mesh topology) live in [`docs/architecture.md`](./docs/architecture.md).

## Runnable example agents

Sister repository [`rust-oxide-lib`](https://github.com/manjunani/rust-oxide-lib) ships three example agents built on top of this SDK:

| Sample | What it teaches |
|--------|-----------------|
| `hello-agent` | Boot the kernel, register a custom module, observe `Ping`/`Pong` over the bus |
| `news-agent` | Full end-to-end: browser → extract → compress → mirror → LLM → XAI → graph query, with a printed final report |
| `mcp-launcher` | Host the browser + mirror modules as MCP tools over stdio for Claude Code |

Clone it as a sibling directory (`../rust-oxide-lib`) — the path deps wire up automatically.

## Workspace layout

```
rust-oxide/
├── Cargo.toml                   # workspace
├── rust-toolchain.toml
├── crates/
│   ├── oxide-k/                 # kernel: bus, modules, registry, XAI log, WASM executor
│   ├── oxide-compress/          # token compression (native + WASM)
│   ├── oxide-gen/               # spec-to-crate generator
│   ├── oxide-browser-sh/        # self-healing browser automation
│   ├── oxide-mirror/            # event-sourced SQLite mirror
│   ├── oxide-llm-orchestrator/  # LLM client, prompts, budget guard, healing
│   ├── oxide-mcp-server/        # MCP server: stdio, SSE, WebSocket
│   ├── oxide-graph/             # knowledge graph: in-memory, SQLite, Neo4j
│   └── oxide-mesh/              # peer messaging: in-process, TCP/TLS, libp2p, CRDTs
├── docs/{architecture, ROADMAP}.md
├── USAGE.md                     # operator's manual
└── BACKLOG.md                   # what is still open
```

## `oxide-k` — micro-kernel

Three cooperating subsystems plus a manifest loader:

| Subsystem | File | Responsibility |
|-----------|------|----------------|
| Module orchestration | `module.rs` | `Module` and `WasmModule` traits, `ModuleManager` lifecycle |
| Secure message bus | `bus.rs` | `tokio::sync::mpsc` channels; commands routed to their target module, events broadcast; capability tokens on the (default) guarded bus; `Command`/`Event` envelopes with correlation ids |
| Global state registry | `registry.rs` | `sqlx` + SQLite (in-memory by default) for module metadata and config |
| Manifest discovery | `manifest.rs` | `ModuleManifest` + `Kernel::register_module_from_manifest(path)` |

Tied together by the `Kernel` façade (`kernel.rs`).

## `oxide-compress` — token-compression plugin

| Function | Purpose |
|----------|---------|
| `select_fields(json_data, fields)` | Prune JSON to a chosen set of top-level fields |
| `strip_metadata(text)` | HTML tag stripping, entity decoding, boilerplate removal, whitespace collapsing |
| `chunk_text(text, max_len)` | Char-bounded chunks preferring paragraph → sentence → word boundaries |

Builds for both native (rlib) and `wasm32-unknown-unknown` (cdylib). WASM bindings via `wasm-bindgen` are gated on the wasm target.

## `oxide-gen` — spec-to-crate generator

Takes an OpenAPI 3.x JSON/YAML, a GraphQL SDL, or a `.proto` file and emits a self-contained Rust crate.

### Pipeline

```
spec file ──► parser ──► ApiSpec (IR) ──► emitters ──► crate dir
                                              │
                                              ├── Cargo.toml
                                              ├── src/lib.rs        (types + reqwest/tonic client)
                                              ├── src/main.rs       (clap CLI per operation)
                                              ├── SKILL.md          (Claude Code skill descriptor)
                                              ├── mcp.json          (MCP server config)
                                              └── module.json       (oxide-k discovery manifest)
```

### Parsers

| Format | Crate / approach | Notes |
|--------|------------------|-------|
| OpenAPI 3.x | [`openapiv3`] 2.x | JSON or YAML; handles primitives, refs, arrays, object schemas, path/query/body/header parameters |
| GraphQL SDL | [`apollo-parser`] 0.8 | Walks the CST; emits structs for object/input types, enums for enum types, ops for `Query` / `Mutation` / `Subscription` fields (or the roots a `schema` block names), each with a GraphQL document: schema-typed variables and a default selection set |
| gRPC `.proto` | `protox` | compiled to a descriptor set; proto2 and proto3, imports (`--proto-include`), `oneof`, `map`, nested types, enums |

All three normalize to a common `ApiSpec` IR (`crates/oxide-gen/src/ir.rs`).

### Emitters

| File | Purpose |
|------|---------|
| `Cargo.toml` | Generated crate manifest, with `reqwest` for OpenAPI/GraphQL or `tonic` scaffolding for gRPC |
| `src/lib.rs` | Type definitions + async `Client` struct with one method per operation |
| `src/main.rs` | `clap`-derived CLI with one subcommand per operation; pretty-prints JSON output |
| `SKILL.md` | YAML-frontmatter skill descriptor enumerating every command and its args; spec text in it is marked as untrusted and neutralised |
| `mcp.json` | MCP stdio server config exposing each subcommand as a callable tool |
| `module.json` | Manifest consumed by `oxide-k`'s `Kernel::register_module_from_manifest` |

### Usage

```bash
cargo run -p oxide-gen -- \
  --spec crates/oxide-gen/tests/fixtures/petstore.yaml \
  --output /tmp/petstore

cd /tmp/petstore
cargo check          # generated crate compiles independently
cargo run -- list-pets --base-url https://petstore.example.com/v1
```

`--kind {openapi,graphql,grpc}` can override auto-detection (defaults to the file extension). `--name <crate_name>` overrides the inferred crate name.

### `oxide-k` integration

Once generated, the kernel can discover the crate via its `module.json`:

```rust
let kernel = oxide_k::Kernel::in_memory().await?;
let resolved = kernel
    .register_module_from_manifest(Path::new("/tmp/petstore"))
    .await?;
println!("{:?}", resolved.binary_path);   // /tmp/petstore/pet-store-cli
```

The module is recorded in the registry in `ModuleState::Loaded`. Spawning the binary as a sandboxed child process is the responsibility of a future process supervisor.

## `oxide-browser-sh` — self-healing browser automation

Provides headless-Chromium control with accessibility-tree-first targeting and a self-healing retry loop.

| Layer | Module | What it does |
|-------|--------|--------------|
| Trait | `backend.rs` | `BrowserBackend` — async trait for `navigate / click / input / scroll / html / url / screenshot / accessibility_tree` |
| Backends | `chromium.rs` / `mock.rs` | Real `chromiumoxide` driver and an in-memory `scraper`-backed mock for offline tests |
| Selectors | `action.rs` | `Selector::{Role{role,name}, Text, Css, XPath}` — semantic first, brittle last |
| AX layer | `accessibility.rs` | `AxNode` tree + `AxQuery`; synthesizes a tree from HTML when CDP is unavailable |
| Healing | `healing.rs` | `HealingStrategy` trait, `DefaultHealing` (rule-based AX→CSS rewrites), `LlmStubHealing` (placeholder for `oxide-llm-orchestrator`) |
| Session | `session.rs` | `BrowserSession` orchestrator: every action runs through `heal_loop` and is recorded in `SessionStats` |
| Extraction | `extract.rs` | HTML → clean Markdown, post-processed through `oxide_compress::strip_metadata` + `chunk_text` |
| Kernel | `kernel.rs` | `BrowserModule` implements `oxide_k::module::Module`; routes `Command::Invoke { module_id: "browser", method, payload }` to session methods |

### Bus methods

| Method | Payload | Action |
|--------|---------|--------|
| `navigate` | `{"url": "..."}` | Open the URL (`http`/`https`, public hosts only unless the session opts in) |
| `click` | `{"selector": <Selector>}` | Click element (with healing) |
| `input` | `{"selector": <Selector>, "text": "..."}` | Type into element |
| `scroll` | `{"direction": "down", "amount": 240}` | Scroll the viewport |
| `extract` | `{"max_chunk_chars": 800, "strip_boilerplate": true}` | Render the current page to Markdown + chunks |
| `stats` | `{}` | Return the session's action history |

Every invocation emits an `Event::Custom { kind: "<method>.ok" | "<method>.err", payload }` on the bus.

### Real-browser tests

Tests that actually launch Chromium are gated behind the `live-browser` feature and tagged `#[ignore]`:

```bash
cargo test -p oxide-browser-sh --features live-browser -- --ignored
```

## `oxide-mirror` — local event-sourced data mirror

Persistent SQLite store that pulls deltas from API sources, resolves conflicts, and answers read-only SQL queries with full data provenance.

| Component | File | Responsibility |
|-----------|------|----------------|
| Events | `event.rs` | `Delta`, `DeltaOp::{Upsert,Delete}`, `Provenance { source, confidence }`, `MirroredRecord { resource, record_id, payload, source, last_synced_at, confidence, version }` |
| Source trait | `source.rs` | `SyncSource::pull(cursor) → PullResult { deltas, next_cursor, has_more }`. `oxide-gen` generated clients implement this. `StaticSource` for tests. |
| Store | `store.rs` | `MirrorStore` (sqlx + SQLite). Tables: `mirror_resources`, `mirror_events` (append-only audit log), `mirror_records` (materialised state), `mirror_cursors` (per-source-per-resource resume points). |
| Conflict | `conflict.rs` | `ConflictStrategy` trait + `LastWriteWins`, `HighestConfidence`, `KeepLocal`, `MergeJson` (deep JSON merge). |
| Sync | `sync.rs` | `Syncer` orchestrator: paginates the source, applies through chosen strategy, advances cursors per-resource + global. Returns `SyncReport { pulled, applied, skipped, final_cursor, per_resource }`. |
| Query | `store.rs` | `MirrorStore::query(sql)` — accepts one `SELECT` / `WITH` / read-only `PRAGMA` statement and runs it with `PRAGMA query_only = ON`, so SQLite refuses writes. Returns `Vec<serde_json::Map>` with proper SQLite-type → JSON mapping (handles computed columns with no declared type). |
| Kernel | `kernel.rs` | `MirrorModule` implements `oxide_k::module::Module`. Bus methods: `sync`, `query`, `get_record`, `list_records`, `resources`, `counts`. Emits `Event::Custom { kind: "<method>.{ok,err}" }`. |

### Bus methods

| Method | Payload | Returns |
|--------|---------|---------|
| `sync` | `{"source": "<id>"}` | `SyncReport` |
| `query` | `{"sql": "SELECT …"}` | `{"rows": [...], "count": N}` |
| `get_record` | `{"resource": "...", "record_id": "..."}` | `MirroredRecord` or `null` |
| `list_records` | `{"resource": "..."}` | `[MirroredRecord]` |
| `resources` | `{}` | `{"resources": [...]}` |
| `counts` | `{}` | `[[resource, count], ...]` |

### Provenance

Every `mirror_records` row carries:
- `source` — id of the writer (matches `Provenance::source` on the originating delta)
- `last_synced_at` — RFC3339 UTC timestamp of the latest applied delta
- `confidence` — float in `[0.0, 1.0]`
- `version` — monotonic per-record counter, incremented on every successful apply

`mirror_events` is the full append-only audit trail. Even skipped deltas (due to conflict strategy) are recorded with `applied = 0` and the strategy's decision label.

## `oxide-llm-orchestrator` — LLM front-door

Provider-agnostic chat client + prompt templates + LLM-driven healing for `oxide-browser-sh`.

| Component | File | Responsibility |
|-----------|------|----------------|
| Client | `client.rs` | `LlmClient` async trait; `OpenAiClient` HTTP impl for any OpenAI-compatible `/v1/chat/completions`; `MockLlmClient` with a canned-response queue + call log for tests |
| Anthropic client | `anthropic.rs` | `AnthropicClient`: the native Anthropic Messages API behind the same `LlmClient` trait (system prompt, tool use, streaming, usage). Tested against a mock server only |
| Prompts | `prompts.rs` | `PromptTemplate::{HealingSelector, ErrorAnalysis, Summarize}` with stable system messages and a `Renderable` trait for input substitution. Healing + error-analysis templates auto-request `response_format: json_object` |
| Healing | `healing.rs` | `LlmHealing` implements `oxide_browser_sh::HealingStrategy` — truncates HTML, builds a healing prompt, parses the LLM's JSON, returns a new `Selector`. Falls back to `DefaultHealing` on any LLM error or unparseable response |
| Summarisation | `summarize.rs` | `Summarizer` wraps the summarise prompt with optional focus question + word budget |
| Kernel | `kernel.rs` | `LlmModule` implements `oxide_k::module::Module`. Bus methods: `complete`, `summarize`, `analyze`. Emits `Event::Custom { kind: "<method>.{ok,err}" }` |

### Bus methods

| Method | Payload | Returns |
|--------|---------|---------|
| `complete` | `{"messages":[…], "model"?, "temperature"?, "json"?}` | `{"content": …, "model": …, "usage": …}` |
| `summarize` | `{"text":…, "target_words"?, "focus"?}` | `{"summary":…, "model":…, "usage":…}` |
| `analyze` | `{"operation":…, "error":…, "context"?}` | `{"analysis":…, "model":…, "usage":…}` |

The `HealingStrategy` trait in `oxide-browser-sh` is now async to support remote (LLM) healers.

## `oxide-mcp-server` — Model Context Protocol stdio server

Exposes generated `oxide-gen` CLIs and `oxide-k` bus actions to MCP-compatible agent runtimes.

| Component | File | Responsibility |
|-----------|------|----------------|
| RPC | `rpc.rs` | JSON-RPC 2.0 envelope (`JsonRpcRequest`, `JsonRpcResponse`, `JsonRpcError`, `RpcId`); standard + MCP-specific error codes |
| Tools | `tool.rs` | `Tool` async trait + `ToolDescriptor`/`ToolInputSchema`; `CliTool` spawns a subprocess (flag-mapped or stdin-JSON, with timeout); `BusTool` sends `Command::Invoke` on a `MessageBus` and awaits the `<method>.{ok,err}` event that carries its correlation id (calls run concurrently); `ToolRegistry` keeps them in a name-keyed map |
| Server | `server.rs` | `McpServer::handle_line` dispatches `initialize`, `tools/list`, `tools/call`, `ping`, and acknowledges MCP lifecycle notifications. `run_io` is the stdio loop (one JSON request per line) |
| Binary | `main.rs` | Stdio server. `--tools-dir <DIR>` loads every `oxide-gen` `mcp.json` under `DIR` as tools; `--pass-env <NAME>` passes a variable through to them. With no flags it starts with an empty registry, for embedders that build their own |

### MCP-protocol coverage

| Method | Returns |
|--------|---------|
| `initialize` | `{protocolVersion, serverInfo:{name,version}, capabilities:{tools:{listChanged:false}}}` |
| `tools/list` | `{tools:[ToolDescriptor]}` (sorted by name) |
| `tools/call` | `{content:[{type:"text", text:<json>}], structuredContent:<json>, isError:false}` |
| `notifications/initialized` `notifications/cancelled` | acknowledged, no response |
| `ping` | `{pong:true}` |

Logs go to **stderr only** — stdout is the JSON-RPC channel.

## `oxide-graph` — semantic knowledge graph

In-process property graph that fuses `oxide-mirror` rows, `oxide-browser-sh` extractions, and any other module's facts.

| Component | File | Responsibility |
|-----------|------|----------------|
| Graph | `graph.rs` | `Node{id,labels,properties}`, `Edge{id,from,to,label,properties}`, `GraphStore` async trait, `InMemoryGraph` with label / out-edge / in-edge indices |
| Query | `query.rs` | `NodeQuery::label(L).property_eq(K,V)`, `EdgeQuery::outbound/inbound/either`, `traverse(start, edge_label?, max_depth)` BFS |
| Ingest | `ingest.rs` | `ingest_record(RecordRef)` — maps a JSON object into a node; string fields shaped `"<resource>:<id>"` become reference edges (with placeholder nodes on dangling refs) |
| Kernel | `kernel.rs` | `GraphModule` bus methods: `ingest`, `upsert_node`, `add_edge`, `get_node`, `node_query`, `edge_query`, `traverse`, `stats` |

## `oxide-mesh` — inter-agent communication

Transport-agnostic peer fabric. Two backends ship: `tokio::mpsc` for in-process federation, JSON-line TCP for cross-host.

| Component | File | Responsibility |
|-----------|------|----------------|
| Protocol | `message.rs` | `PeerMessage::{Hello, Broadcast, Direct, Task, Result}` with `PeerCapability` advertising |
| Local | `local.rs` | `LocalMesh` channel registry; topic-filtered broadcast + direct routing |
| TCP | `tcp.rs` | `TcpMesh::serve(addr)` accepts JSON-line peers; `TcpMesh::connect(addr, hello)` returns a `TcpClient` |
| Kernel | `kernel.rs` | `MeshModule` registers `kernel` as a peer, forwards inbound peer traffic onto the bus as `peer.{hello,broadcast,direct,task,result}` Custom events; bus methods: `publish`, `directory`, `peer_count` |

## XAI — `oxide-k::xai`

Append-only decision log inside the kernel registry. Used by healers, mirrors, and any agent that wants to explain itself.

```rust
use oxide_k::xai::{Decision, DecisionLog};

let log = DecisionLog::open(kernel.registry()).await?;
log.log(
    &Decision::new("healer", "rewrite-selector", "AX role match found")
        .with_inputs(serde_json::json!({"css": ".primary"}))
        .with_output(serde_json::json!({"role": "button", "name": "Sign up"}))
        .with_confidence(0.85),
).await?;
```

Stored in a `xai_decisions` SQLite table next to `modules` / `config`. Queryable via `recent(n)` and `by_actor(id)`. Confidence is clamped to `[0.0, 1.0]`.

## `oxide-gen` streaming refinements

GraphQL fields under `type Subscription { ... }` are tagged with `StreamingMode::ServerStream`. Proto `rpc Method (stream X) returns (stream Y)` becomes `BidiStream`; the four combinations (`Unary` / `ServerStream` / `ClientStream` / `BidiStream`) map directly. Emitted client methods include a streaming-mode comment and a runtime `anyhow::bail!` stub so callers know to wire `tonic`'s server-streaming or a GraphQL subscription client before relying on them. `SKILL.md` notes the streaming mode per command.

## Known limitations

Stated plainly so nobody builds on a guarantee that is not there.

| Area | What the code does | What it does not do |
|------|--------------------|---------------------|
| Registry encryption (`oxide-k`, feature `encrypted`) | AES-256-GCM on config values, module metadata (name, version, kind, state, description) and the XAI log (action, rationale, inputs, output); the key is derived with Argon2id and a random salt per file; each value is bound to its key name or row and column | No SQLCipher, no OS keyring; config key names, module ids, XAI actors, confidences and timestamps stay plain text; module and XAI rows written as plain text before 0.4 are refused until sealed with a one-off `migrate_plain_rows()`; registries written by 0.3.x need a one-off `migrate_legacy_encryption()` |
| Bus access control (`oxide-k`) | The kernel's bus is guarded by default (`Kernel::in_memory()`, `Kernel::with_registry()`): every publish needs a token from the `BusAuthority`, bound to its holder; each module gets a bus scoped to its id that may only emit its own events; outside code gets a scoped bus from `Kernel::client_bus`. Module ids may not contain `:` or start with `@`, so capability names are unambiguous. A command reaches only its target module; replies carry the command's correlation id | Events (replies included) are still broadcast to every subscriber; a bare `MessageBus::new()` and `Kernel::in_memory_unguarded()` are unguarded; the checks hold against other code in the process only as far as Rust privacy does |
| Generated CLIs and `CliTool` (`oxide-gen`, `oxide-mcp-server`) | Run as child processes with a timeout that kills the child, a cleared environment plus a small allowlist, capped output, and only schema-declared flags | No OS sandbox: a tool has the full file and network rights of the user that started the server |
| MCP network transports (`oxide-mcp-server`, features `streamable-http`, `sse`, `websocket`, `tls`) | Loopback bind by default; `Host` header check against loopback names, the bind host and an allow-list (DNS rebinding); `Origin` check; optional bearer token; optional TLS (rustls, PEM files) | No OAuth and no client certificates by default; Streamable HTTP sessions are capped at 1024 and expire after 30 minutes idle (configurable; at the cap the least recently used idle session is ended); no SSE resumption |
| MCP protocol (`oxide-mcp-server`) | stdio and Streamable HTTP with version negotiation and tools; `notifications/cancelled` stops a running tool call, `progressToken` requests get `notifications/progress`; checked requirement by requirement in [`docs/mcp-conformance.md`](./docs/mcp-conformance.md) | No OAuth, resources, prompts or server-to-client requests; not yet run against the official MCP inspector |
| Compression (`oxide-compress`) | Measured before/after sizes in [`docs/compress-benchmarks.md`](./docs/compress-benchmarks.md) | Token savings are measured with two published BPE tokenizers (cl100k_base, o200k_base: 85% saved on the default modes), not with Claude's tokenizer; in plain text, `strip_metadata` still removes a placeholder that is also an HTML element name (`<a>`, `<code>`) or that appears both opened and closed (`<T>` … `</T>`); other placeholders such as `<service-name>` are kept |
| Mesh and bus bridge (`oxide-mesh`) | Optional mutual TLS, under which the `Hello` peer id must be a DNS or IP name of the client certificate, spelled exactly as in the certificate (ids are case-sensitive); handshake timeout (10 s), idle timeout (5 min) and a connection cap (256) by default; the bridge forwards only what a `BridgePolicy` allowlists and works on a guarded kernel through a scoped bus (relayed envelopes get the bridge's holder id as `source`); frame size cap; duplicate peer ids refused | Plain TCP and server-only TLS are unauthenticated (trusted networks only); the remote's own `source` is only logged, not kept on the envelope |
| WASM executor (`oxide-k`, feature `wasmtime-runtime`) | Fuel budget per call and a memory cap; bad guest pointers return an error; async entry points (`call_json_async`, `call_i32_to_i32_async`) run the guest on Tokio's blocking pool | No WASI, no per-module capability list; dropping an async call does not stop a running guest (fuel does) |
| Browser automation (`oxide-browser-sh`) | `navigate` takes `http` and `https` only unless a scheme is opted in, and refuses private, loopback, link-local and other non-public hosts (also by DNS and on the final URL after redirects) unless `with_private_hosts_allowed(true)`; LLM healing sends an accessibility-tree outline, not raw HTML, and a healed selector must match one element of the original target's role; password fields are never healed; `ChromiumBackend::close` (or drop) removes the profile folder | Intermediate redirect hops, sub-resources and DNS rebinding are not checked; the role check works on an HTML snapshot, not the live page; iframe access is same-origin only |
| "Kernel" | Module lifecycle, message bus and state registry inside one process | Not an OS kernel: no scheduling, isolation or resource limits |
| LLM client | Any OpenAI-compatible `/v1/chat/completions` endpoint, and a native Anthropic Messages API client (`AnthropicClient`) | The Anthropic client is tested against a mock server only, not the real API; tool results are text only (no images, no `is_error`) |
| gRPC input (`oxide-gen`) | `.proto` files compiled with `protox` (proto2 and proto3, imports, `oneof`, `map`, nested types, enums); the generated crate builds from an embedded descriptor, no `protoc` needed | A `oneof` becomes several `Option` fields ("exactly one" is not enforced); custom options such as `google.api.http`, extensions and default values are ignored |
| Schemas (`oxide-gen`) | Primitives, refs, arrays, objects; request bodies as JSON, `application/x-www-form-urlencoded` (nested values as `a[b]`, `a[0]`, the Stripe / `qs` form) or `multipart/form-data` (binary properties as file parts; the generated CLI reads a local file from `"@path"` only when `OXIDE_ALLOW_FILE_ARGS=1` is set, limited to `OXIDE_FILE_ARGS_DIR` when that is set); bool flags take `--x`, `--x=false` or `--x false`; names that clash after conversion get a number and keep their wire name | `oneOf` / `anyOf` and deep refs fall back to `serde_json::Value`; raw binary and XML bodies are left out; the OpenAPI `encoding`, `style` and `explode` settings are not read |
| GraphQL input (`oxide-gen`) | Each operation sends a full document: variables with their schema types and a default selection set (scalar and enum fields, two object levels deep); documents are checked against the schema in tests, and the generated client against a mock server | Not run against a live GraphQL server; fields with required arguments and objects deeper than two levels are not selected, so object-typed fields are `Option` in the generated structs; no fragments, aliases or custom selections |
| Generated `SKILL.md` (`oxide-gen`) | The frontmatter description is generated wording; spec text (titles, descriptions) is put on lines marked as untrusted, with HTML, control and invisible characters removed, Markdown escaped and length capped, and the file says that such text is data, not instructions | Wording cannot be made harmless: an agent can still be swayed by the sense of the text; crate and command names come from the spec (reduced to `[a-z0-9-]`); `mcp.json` tool descriptions are copied as they are |
| Real-world testing | Unit and integration tests; `oxide-gen` run on public specs (Petstore, Twilio, Stripe, GitHub REST and GraphQL, googleapis), see [`docs/real-specs.md`](./docs/real-specs.md) | The GitHub REST crate is too large to check on a laptop and is left to the weekly CI job; the Stripe crate has not been regenerated and rechecked since form bodies were added; nothing is tested under load |
| Releases | Tag-triggered publish to crates.io, gated on fmt, clippy and tests | Uses a long-lived crates.io token, not trusted publishing |

## Build & run

```bash
# everything
cargo build
cargo test --workspace           # everything that needs no Chrome, LLM key or network

# kernel demo
cargo run -p oxide-k

# WASM compress build
cargo build -p oxide-compress --target wasm32-unknown-unknown --release
wasm-pack build crates/oxide-compress --target nodejs --release

# generate from a spec
cargo run -p oxide-gen -- --spec <SPEC> --output <DIR> [--kind <K>] [--name <CRATE>]

# serve generated crates as MCP tools
cargo run -p oxide-mcp-server -- --tools-dir <DIR> [--pass-env <NAME>]
```

## License

MIT OR Apache-2.0
