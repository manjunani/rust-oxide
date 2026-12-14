# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added and fixed — proof on real inputs and the Anthropic client (2026-12-14)

Closes backlog items P-01, P-02, P-03, P-04, G-01, H-07 and part of H-08. What is still open is in `BACKLOG.md`.

**`oxide-gen` — descriptor-based proto parsing and real-spec runs (P-02, P-01)**

- `.proto` files are compiled with `protox` to a descriptor set; the old hand-written parser is removed.
  Now supported: `oneof` (one `Option` field per member), `map`, nested messages and enums (flattened names),
  enums, `optional`, imports (spec folder plus the new repeatable `--proto-include <DIR>` flag; `..` and
  absolute imports are refused), comments as descriptions, and proto2. Invalid proto is now an error.
- Generated gRPC crates build from an embedded `proto/descriptor.bin`, so they need no `protoc`.
  Client-streaming methods return one message (before, the crate did not compile).
- **Breaking:** `ir::ApiSpec` has a new field `proto: Option<ProtoBundle>`; struct literals need `proto: None`.
  New: `parsers::proto::parse_file`, `GenerateOptions`, `generate_from_path_with`.
- Fixes found on real specs: OpenAPI `$ref` parameters, request bodies and responses are resolved (they were
  dropped); path-level parameters are included; vendor JSON media types are accepted; list, enum and object
  parameters are serialised correctly; duplicate and reserved names get a suffix; unknown references and alias
  cycles fall back to `serde_json::Value`; recursive structs are boxed. GraphQL interfaces become structs,
  unions and custom scalars become `serde_json::Value`, and arguments keep their schema names.
- New `scripts/real-specs.sh` and a manual-plus-weekly `Real specs` workflow run the generator on pinned
  public specs and `cargo check` each result. Results and fallbacks are in `docs/real-specs.md`.

**`oxide-llm-orchestrator` — native Anthropic Messages API client (G-01)**

- New `AnthropicClient` (`anthropic.rs`) behind the existing `LlmClient` trait: system prompt, tool use,
  streaming, usage counts, error mapping. Builder for key, base URL, API version, model, `max_tokens`, timeout.
- `Pricing::with_claude_models()` adds list prices for the current Claude models to the budget guard.
- Tested against a local mock server only. It has not been run against the real API.

**`oxide-mcp-server` — protocol conformance (P-03)**

- Version negotiation for the `2025-11-25`, `2025-06-18`, `2025-03-26` and `2024-11-05` revisions.
- **Behaviour change:** a tool that fails returns a result with `isError: true` instead of a JSON-RPC error;
  an unknown tool gets `-32602`; a request that is valid JSON but not a valid request gets `-32600`
  (was `-32700`); `tools/call` sent without an id is no longer run; `ping` returns `{}`.
- New `tests/conformance.rs`, `examples/stdio_demo.rs` and `docs/mcp-conformance.md`, which lists every
  requirement checked and the known gaps. The official MCP inspector was not run.

**`oxide-compress` — measured sizes and two content-loss fixes (P-04)**

- New `docs/compress-benchmarks.md` with before/after sizes on seven sample inputs, reproducible with
  `cargo run -p oxide-compress --example token_report`. Token counts are estimates, not a real tokenizer.
- **Fixed:** `strip_metadata` treated any `<` as a tag start and deleted text such as `p95 latency < 400 ms`.
  It now only strips `<` followed by a letter, `/`, `!` or `?`, and keeps a `<` that is never closed.
- **Fixed:** the text of `<script>` and `<style>` elements and HTML comments is now removed, not kept as content.
- `&amp;` is decoded last, so `&amp;lt;` stays `&lt;`.
- Known loss, recorded in a test: an angle-bracket placeholder such as `<service-name>` in plain text is
  still removed. Do not run `strip_metadata` on text that is not HTML.

**`oxide-browser-sh` — real-Chrome fixes (H-07)**

- The `live-browser` tests compile and pass against a real Chrome.
- **Fixed:** the CDP handler task stopped at the first event it could not decode, which cancelled every
  later call. It now logs and continues.
- **Fixed:** `aria-label` is used as the accessible name for every role.
- **Fixed:** `ChromiumBackend::launch` gives each browser its own profile folder. Before, two browsers
  started at the same time shared one profile and the second aborted with a `SingletonLock` error.
  The folder is removed on drop when possible; Chrome may still hold it, so some can stay in the temp folder.
- `ChromiumBackend::frame` now works: it returns a backend scoped to a same-origin iframe (nested by name).
  `navigate`, `screenshot` and XPath are not supported inside a frame; cross-origin frames are not reachable.

### Security — hardening batch after the independent review (2026-12-12)

Fixes the four high findings and most medium findings of `docs/reviews/2026-12-12-fit-review.md`.
Several of these change behaviour; each crate's list says how. What is still open is in `BACKLOG.md`.

**`oxide-gen` — a hostile spec can no longer inject code or dependencies**

- Every string from the spec is escaped for the place it is written to (Rust string, doc comment, identifier,
  TOML, YAML, Markdown, URL template). New `emit/safe.rs`.
- **Behaviour change:** a spec version that is not semver (`v2`, a date) becomes `0.1.0`; `1` and `1.2` are padded.
  Names that are Rust keywords get a suffix (`self` → `self_`). Code fences in descriptions are neutralised
  so they cannot run as doctests in the generated crate.

**`oxide-mcp-server` — network transports and `CliTool`**

- SSE and WebSocket: loopback bind unless `TransportOptions::allow_non_loopback(true)`; requests with a
  non-loopback `Origin` get 403; optional bearer token; unknown SSE session gets 404; closed sessions are removed.
- `CliTool`: only keys declared in the tool's input schema become flags; `false` no longer sets a flag;
  values are sent as `--key=value`; the child is killed on timeout; the environment is cleared to a small
  allowlist (`with_env` / `inherit_env` add more); output is capped at 1 MiB; optional working directory.
- `load_dir`: a manifest can only register a binary that sits next to it (no `$PATH` fallback) and can never
  replace an already registered tool.
- `BusTool`: calls carry a correlation id and same-method calls are serialised, so replies cannot cross.
- **Behaviour change:** binding to `0.0.0.0` now needs an explicit opt-in; `CliTool` children no longer see
  the server's environment (including API tokens) unless told to.

**`oxide-mesh` — bus bridge and TCP mesh**

- Mutual TLS: `tls_server_config_mtls` requires a client certificate; `tls_client_config_mtls` presents one.
- **Breaking:** `BusBridge::serve_tls` takes a `BridgePolicy`. It forwards nothing unless allowlisted and
  refuses clients without a verified certificate unless set insecure on purpose.
- TCP mesh: 1 MiB line cap, first message must be `Hello`, an id already in use is refused, a sender cannot
  claim another peer's id, optional shared secret. `MeshError` gains `DuplicatePeer` and `FrameTooLarge`.

**`oxide-k` — bus, WASM executor, registry encryption**

- Capability tokens are issued only by a `BusAuthority` (from `MessageBus::guarded()`), are bound to their
  holder, and are checked against the message. On a guarded bus plain `publish` is denied.
  **Breaking:** `grant_capability` / `revoke_capability` are removed; `publish_with_capability` takes a
  `&CapabilityToken`. The default bus is still unguarded.
- WASM executor: fuel budget per call, 64 MiB memory cap (`WasmLimits`), bad guest pointers return an error
  instead of panicking the host.
- Registry encryption: Argon2id with a per-file salt instead of plain SHA-256; empty keys are rejected; each
  value is bound to its config key name. **Migration:** registries encrypted by 0.3.x must run
  `StateRegistry::migrate_legacy_encryption()` once; until then reads of old values return an error that says so.
- `Event::Custom` now serialises its `kind` field as `event_kind`. Before, it clashed with the `kind` tag of
  `Message`, so a custom event could not survive a JSON round trip (for example across the bus bridge).

**`oxide-browser-sh`, `oxide-llm-orchestrator`**

- `BrowserSession::navigate` accepts only `http` and `https` unless `with_allowed_schemes` adds more.
- LLM healing: page HTML is fenced as untrusted data and capped; the model's reply must be one small JSON
  object naming an allowed selector kind for the failed action, otherwise the rule-based fallback is used.
- Budget guard: streaming calls are counted; a call without usage data is estimated; with a dollar cap set,
  a model that has no price entry is refused.

**CI and release**

- Actions are pinned by commit hash; `wasm-pack` is installed with `cargo install --locked` instead of `curl | sh`.
- Release: read-only permissions except the job that creates the GitHub Release; a `verify` job (fmt, clippy,
  tests) gates every build and publish; `cargo publish` no longer uses `--no-verify`, no longer puts the token
  on a command line, and fails on any error other than "already published".
- CI: new job that tests the optional features; a new push cancels the older run on the same branch.

### Security — `MirrorStore::query` is now read-only (2026-12-12)

- Before, `query` checked only the first word of the SQL, so `WITH x AS (SELECT 1) DELETE FROM ...`
  and `PRAGMA user_version = 99` ran. This was finding S-05 in `BACKLOG.md`.
- `query` now runs the statement on a connection with `PRAGMA query_only = ON`, so SQLite refuses any write.
  The pool clears the flag each time it hands out a connection.
- **Behaviour change:** only PRAGMAs on a short read-only list are accepted (`table_info`, `table_xinfo`,
  `table_list`, `index_list`, `index_info`, `index_xinfo`, `foreign_key_list`, `database_list`, `user_version`,
  `schema_version`, `page_count`, `page_size`, `freelist_count`, `compile_options`). A PRAGMA with `=` is refused.
  Other PRAGMAs return `MirrorError::QueryNotReadOnly`; use `MirrorStore::pool()` for those.

### Security — dependency bump clears all `cargo audit` advisories (2026-12-12)

- `cargo update` across the workspace, plus three major bumps needed for patched versions:
  `sqlx` 0.8 → 0.9, `libp2p` 0.56 → 0.57, `wasmtime` 44 → 48.0.11
  (51 needs rustc 1.97, so the patched 48.0.x line is used).
- `oxide-mesh` TLS now uses the `aws-lc-rs` crypto provider with explicit
  `builder_with_provider`; the `ring` provider and provider-less builders are deprecated in current `rustls`.
- `sqlx` feature `runtime-tokio-rustls` no longer exists in 0.9; the workspace uses `runtime-tokio` (SQLite needs no TLS).
- `oxide-mirror`: dynamic SQL in `MirrorStore::query` is wrapped in `AssertSqlSafe`, as sqlx 0.9 requires.
- Removed an unused import that broke `oxide-mcp-server` builds with the `websocket` feature under `-D warnings`.
- Added `docs/reviews/2026-12-12-fit-review.md` (independent idea, market and security review); its four high findings are in `BACKLOG.md` as S-05 to S-08.

### Changed — documentation now matches the code (2026-12-09)

- README, USAGE, ROADMAP, BACKLOG and CLAUDE.md no longer call the project an "Agent-Native OS"; it is described as a pre-1.0 agent toolkit.
- New "Known limitations" section in the README: registry encryption covers config values only (AES-256-GCM, SHA-256 key, no SQLCipher or keyring), bus access control is opt-in, subprocess tools are not sandboxed, the LLM client is OpenAI-compatible only, the proto parser skips `oneof` / `map` / `option`.
- USAGE "What works today" table updated for everything shipped in R-05 to R-25.
- `BACKLOG.md` rewritten: it listed R-12 to R-25 as open although they were done. It now holds repo health, security gaps and proof-on-real-inputs work.
- R-26 (`oxide-fed`, federated learning) dropped.
- Hard-coded test counts removed from the docs (three different numbers were quoted).
- Crate descriptions in `Cargo.toml` updated to match.

### Added — R-11: MCP SSE + WebSocket transports

- **R-11**: `oxide-mcp-server` gains two optional network transports behind
  Cargo features:
  - `sse` — HTTP / Server-Sent Events transport (`GET /sse` + `POST /message`).
    Sessions are keyed by UUID; the server pushes `event: endpoint` on connect
    and `event: message` per JSON-RPC response. Backed by `axum 0.7` +
    `tokio::sync::mpsc`.
  - `websocket` — WebSocket transport using `tokio-tungstenite 0.23`.
    Each text frame is one JSON-RPC request/response pair; notifications
    produce no frame.
  - Both transports share the existing `McpServer::handle_line` core unchanged.
  - Three new tests: WS initialize roundtrip, WS tools/call roundtrip,
    SSE content-type + 200 OK.
  - `McpServer` derives `Clone` enabling cheap Arc-based sharing across
    async tasks.
- `BACKLOG.md` added: tracks all open roadmap items (R-12..R-26 + manual tasks).

### Added — backlog burn-down (roadmap items R-02, R-04..R-10)

- **R-02**: crate-name availability verified — every `oxide-*` workspace
  crate is unclaimed on crates.io; no renames needed.
- **R-04**: `SECURITY.md` now points at GitHub's private vulnerability
  reporting flow with a documented SLA (72h ack → 7d triage → 30d patch).
- **R-05**: `oxide-browser-sh` gains a `chromium` feature flag.
  `chromiumoxide` (+ `futures`) are now optional dependencies; default
  builds drop the full CDP / async-tungstenite tree.
- **R-06**: `LlmClient::complete_stream` for token streaming.
  `OpenAiClient` implements real SSE decoding (`data: {…}\n\n` chunked
  events, JSON `delta.content` extraction). Default trait impl synthesises
  a single-item stream over `complete()` for backends that don't natively
  stream.
- **R-07**: tool-use passthrough. `ChatRequest.tools: Vec<ToolSpec>` flows
  into `tools[].function` payloads; `ChatResponse.tool_calls` carries the
  model's function-call requests back. Mock and `OpenAiClient` both
  honour the round trip.
- **R-08**: `BudgetGuard` middleware. Enforces three orthogonal caps —
  dollars (via per-model `Pricing` table), tokens (cumulative), and RPM
  (sliding 60s window). Pre-flight rejection emits a clear
  `LlmError::Other("budget exceeded …")` and the rejected counter ticks
  even when the inner call would have succeeded.
- **R-09**: real XPath selector support in `ChromiumBackend`. `Selector::XPath`
  now resolves via an in-page `document.evaluate` shim that walks
  ancestors to construct a unique CSS path; the rest of the click /
  input / scroll machinery is unchanged.
- **R-10**: `ToolRegistry::load_dir(path)` for MCP auto-discovery. Walks
  a tree (skipping `target/`, `node_modules/`, etc.), parses every
  `mcp.json` file emitted by `oxide-gen`, registers each declared tool
  as a `CliTool` resolved against the sibling binary
  (`target/release/<bin>` → `target/debug/<bin>` → `$PATH`).

Plus the pre-existing items from the previous bootstrap:

- CI workflow (`.github/workflows/ci.yml`): fmt, clippy, check, test, WASM build.
- Release workflow (`.github/workflows/release.yml`): tag-triggered cross-platform binary builds + crates.io publish.
- `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, dual MIT/Apache-2.0 license files.
- `oxide-k`: `wasmtime`-backed `WasmExecutor` (feature `wasmtime-runtime`) for executing real `.wasm` plugins.
- `oxide-browser-sh`: real CDP `Accessibility.getFullAXTree` ingestion path; synthesised tree retained as fallback.
- `oxide-mesh`: CRDT primitives (`GSet`, `LwwRegister`, `PnCounter`) for eventual-consistency federation.

### Changed
- `oxide-gen`: GraphQL `Subscription` and gRPC `stream` requests/responses now propagate through `StreamingMode` enum into the emitted Rust client.
- Workspace `reqwest` feature set widened to include `stream` (needed by
  `OpenAiClient::complete_stream`).

### Verification

- `cargo test --workspace`: **155/155 pass** across 22 suites; transport tests run via `--features sse,websocket` (was 150 prior
  to R-06/07/08/09/10).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo fmt --all -- --check`: clean.

### Roadmap

See [`docs/ROADMAP.md`](./docs/ROADMAP.md). Phase 0 (R-01..R-04) is fully
closed once `v0.1.0` is tagged (R-01) and GitHub Code/Secret Scanning is
enabled in the repo settings (R-03, manual step). Phase 1 (R-05..R-11) is
fully closed. Phase 2 (R-12..R-14) is next — see `BACKLOG.md`.

## [0.1.0] — bootstrap series

Initial seven-phase bootstrap. See commit history `c63be9e..1abfba1` for the per-phase split.
