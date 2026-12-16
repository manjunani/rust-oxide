# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed — `oxide-graph` re-ingest duplicates and false references (2026-12-16)

- `ingest_record` gives each reference edge a deterministic id (`ingest_edge_id(from, label, to)`), so re-ingesting a record is idempotent, and it removes the edges an earlier ingest of that record made that it no longer has (changed or dropped foreign keys). A string is a reference only in the form `<resource>:<id>` with a known resource: one listed in the new `ingest_record_with` / `IngestOptions::resources` (also the `resources` field of the bus `ingest` method), or, by default, only when it names a non-placeholder node already in the graph. `"Error: timeout"`, `"12:34"` and `"mailto:x"` now stay properties, and every field, references included, is kept in the node's properties. `add_edge` with an existing id now replaces the edge in every index (in-memory, SQLite and Neo4j stores); new `GraphStore::remove_edge`. Graphs ingested by earlier versions keep their old random-id edges until rebuilt.

### Fixed — browser selector matching (2026-12-16)

- `oxide-browser-sh`: role/text selectors prefer an exact (case- and whitespace-insensitive) accessible name, use a substring only when it names one element, and return the new `BrowserError::AmbiguousSelector` instead of the first of several matches. CSS hints are escaped and unique (structural `:nth-of-type` path as a fallback), so "Delete" no longer clicks a plain "Save" button. `DefaultHealing` matches whole id/class words of the same kind and tag (`.btn` no longer heals to `#submit-btn`), and `BrowserSession` runs `verify_healed_selector` on every healed selector.

### Fixed — mesh delivery to remote peers (2026-12-16)

- `oxide-mesh`: remote TCP/TLS peers now receive the messages routed to them (written back as JSON lines; `TcpClient::recv` reads them) instead of having them dropped once their channel filled. `MeshHandle::publish` rejects a `from` other than the handle's id (`MeshError::SenderMismatch`) and reports a full or closed recipient for `Direct` (and for a `Task` nobody could take) as `MeshError::Undeliverable`; other fan-out stays best effort and is counted in `LocalMesh::dropped_messages`. A closing connection no longer evicts a newer connection that reused its id (`MeshHandle::leave`).

### Fixed — `BudgetGuard` overshoot under concurrency (2026-12-16)

- `BudgetGuard` now reserves each call's worst case (prompt estimate + `max_tokens`, or `DEFAULT_COMPLETION_RESERVE` = 16,000 when unset; change with `with_completion_reserve`) under one lock before sending, so concurrent calls can no longer all pass the check and overshoot the dollar or token cap. After the call the reservation is released and actual usage charged; failed calls are charged nothing, cancelled calls their full reservation. `BudgetState` gains `dollars_reserved` and `tokens_reserved`. Requests whose worst case does not fit the remaining budget are now refused up front, so small token caps need `max_tokens` or a smaller reserve.

### Changed — release safety (2026-12-16)

- The release workflow refuses a tag that is not `v<version>` of every published crate (`scripts/check-release-version.sh`) or that points at a commit not on `main`, and `cargo publish` now waits for the binaries, the WASM build and the GitHub release instead of only the binaries.

### Added — `oxide-toolset` (2026-12-15)

- New crate and binary: serves a tool registry as three MCP tools, `search_tools` (BM25 over names, descriptions and parameters, with API word aliases such as repository → repo), `describe_tool` and `call_tool` (keeps chosen `fields`, drops nulls, caps the reply at `max_chars`). On the GitHub REST spec (1,295 tools) the `tools/list` reply drops from 188,864 to 312 tokens (o200k); see `docs/toolset-benchmarks.md`.

### Fixed — generated clients (2026-12-15)

- Path parameters are percent-encoded as one segment, and `""`, `.` and `..` are refused, so a value like `../../admin?x=1` can no longer reach another endpoint or add a query.
- An empty response body (204 No Content) is a success: `()` and `Option<T>` return types read it as `null`. A non-2xx response is an error that keeps the status and up to 4 KiB of the body.
- GraphQL: a field that comes back `null` next to `errors` is an error with those errors, not `None`.
- The CLI takes enum and string-alias flag values plainly (`--view=full`), as well as JSON.

### Added — auth and OpenAPI 3.1 (2026-12-15)

- `securitySchemes` are parsed: API keys (header, query, cookie), HTTP bearer and basic, OAuth 2 and OpenID Connect (as bearer). Generated clients gain `with_credential` and `with_env_credentials`; the CLI reads each credential from `<API>_<SCHEME>` in its environment, never from flags.
- `mcp.json` lists the environment variables the CLI reads (`env`), and `ToolRegistry::load_manifest` passes exactly those through to the tool. `mcp.json` is documented as Ferroagent's own manifest, not a Claude Code config file.
- OpenAPI 3.1 documents are rewritten to the 3.0 shape before parsing (`type` lists with `null`, `const`, numeric exclusive bounds, schema `examples`, 3.1-only top-level keys).

### Changed — project name (2026-12-15)

- The project is now called Ferroagent (was Rust Oxide) in docs, crate descriptions and authors. Crate names (`oxide-*`) and the repository URL are unchanged.

### Added — spec-to-MCP quickstart (2026-12-15)

- `oxide-mcp-server` binary: `--tools-dir <DIR>` (repeatable) loads every `oxide-gen` `mcp.json` under `DIR` through `ToolRegistry::load_dir`, so generated crates can be served without writing a launcher. `--pass-env <NAME>` (repeatable) passes a variable such as `OXIDE_BASE_URL` or an API token through to the loaded tools. With no flags the binary behaves as before (empty registry).
- `ToolRegistry::pass_env` applies inherited variables to tools loaded from manifests.
- README: one-line pitch and a three-command quickstart from an API spec to MCP tools, including `claude mcp add`. USAGE recipe E updated to match.
- crates.io metadata for the published crates: `readme`, `homepage`, `documentation`, `keywords`, `categories`. `oxide-wasm` is marked `publish = false`.
- `LICENSE-APACHE` now holds the full Apache 2.0 text (it held only the short notice, so GitHub detected the MIT license alone).

### Changed — wasmtime 51 (2026-12-15)

- `oxide-k`'s optional `wasmtime-runtime` feature moves from `wasmtime` 48.0.11 to 51.0.1 (H-05). Building with that feature now needs rustc 1.97 or newer; the workspace MSRV (1.85) is unchanged for every other build.
- Removed dependencies Cargo 1.100 reports as unused: `serde` from `oxide-compress`, `serde` and `wasm-bindgen` from the `oxide-wasm` placeholder.

### Changed — dependencies and proof runs (2026-12-15)

- Major dependency bumps (H-02): `thiserror` 2, `axum` 0.8, `scraper` 0.29, `chromiumoxide` 0.9 (its `tokio-runtime` feature no longer exists; tokio is the only runtime), `tokio-tungstenite` 0.30 (WebSocket text frames are `Utf8Bytes`), `rcgen` 0.14 (tests only). `oxide-k`'s `encrypted` feature now takes the KDF salt from `getrandom` instead of `rand`. Generated crates still pin `tokio-tungstenite` 0.23 and are unchanged.
- GitHub Actions pinned to newer releases by commit SHA: `actions/checkout` v7.0.1, `actions/upload-artifact` v7.0.2, `actions/download-artifact` v8.0.2, `softprops/action-gh-release` v3.0.6.
- Removed the unused `workspace.package.description` field (Cargo warned about it on every build).
- `Real specs` workflow ran in full for the first time (P-08): all 10 specs, GitHub REST included, generate and pass `cargo check`. Results in `docs/real-specs.md`.
- New `token_count` example in `oxide-compress` (P-07) counts tokens with the `cl100k_base` and `o200k_base` BPE tokenizers via `tiktoken-rs` (dev-dependency only). Default modes save 85.0% on the seven samples; results in `docs/compress-benchmarks.md`.

### Changed — docs build and CI (2026-12-14)

- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` now passes, with default features and with the optional features on (H-08). Fixed broken and redundant intra-doc links in `oxide-graph`, `oxide-mirror` and `oxide-k`. Crates whose docs link to items behind an optional feature (`oxide-k`, `oxide-mesh`, `oxide-browser-sh`) allow broken links only when that feature is off.
- CI `docs` job: fails on any rustdoc warning and runs a second doc build with the optional features on. The `features` job also tests `oxide-mcp-server` with `streamable-http,tls`, tests `oxide-browser-sh` with `chromium`, and runs clippy on the feature builds of `oxide-k`, `oxide-mesh` and `oxide-mcp-server`.

### Security — bus and kernel (2026-12-14)

Closes backlog items S-20, S-21, S-22, S-23 and S-30.

**Guarded bus by default (S-20)**

- `Kernel::in_memory()`, `Kernel::with_registry()` and the new `Kernel::with_state_registry()` build a **guarded**
  bus. The kernel keeps the `BusAuthority`; its module manager (`ModuleManager::with_authority`) hands every
  module, in `init`, a bus scoped to the module's id that may emit events as that id and nothing else, and
  revokes those tokens on `unload`. The bundled modules (mirror, graph, mesh, LLM, browser) work unchanged on it.
- New: `BusAuthority::scoped_bus`, `module_bus`, `subscribe_all`; `Capability::event_for`, `invoke`, `monitor`;
  `MessageBus::holder`, `subscribe_all`, `emit_reply`; `Kernel::client_bus`, `subscribe_all`, `authority`,
  `in_memory_unguarded`. Plain `publish` / `send_command` / `emit_event` on a scoped bus use its tokens.
- **Breaking:** code that published on `kernel.bus()` must now use `kernel.client_bus(holder, capabilities)`
  (or `Kernel::in_memory_unguarded()` for the old behaviour); on a guarded kernel `kernel.bus().subscribe()`
  sees events only, use `kernel.subscribe_all()` to see commands. `Kernel::in_memory_guarded()` still returns
  `(Kernel, BusAuthority)`. A bare `MessageBus::new()` / `Default` stays **unguarded** (unchanged).

**Per-module routing (S-21)**

- Commands are routed: `subscribe()` on a bus scoped to module `m` receives the `Invoke` / `Start` / `Stop`
  commands addressed to `m`, every `Ping` and every event. Events stay broadcast. On a guarded bus, reading
  every command needs the `@monitor` capability.
- **Breaking:** a module initialised by the module manager no longer sees commands addressed to other modules,
  also on an unguarded bus. An unscoped `subscribe()` on an unguarded bus still sees everything.

**Encrypted module metadata and XAI log (S-22)**

- On a registry opened with `StateRegistry::open_encrypted` (feature `encrypted`), the `modules` columns
  `name`, `version`, `kind`, `state`, `description` and the `xai_decisions` columns `action`, `rationale`,
  `inputs`, `output` are AES-256-GCM ciphertext, each bound to its row id and column. Ids, config key names,
  XAI actors, confidences and timestamps stay plain (they are used in SQL lookups). Rows written as plain text
  before this change must be sealed once with `migrate_plain_rows()` (see the fixes after review below). New: `StateRegistry::is_encrypted`.

**Correlation ids on replies (S-23)**

- Every bundled module answers a command with an event carrying the command's correlation id
  (`Envelope::reply_correlation_id`: the command's `correlation_id`, or its envelope id when none was set).
- `BusTool` (`oxide-mcp-server`) matches a reply only by correlation id and target module, no longer
  serialises calls to the same method, and never takes a late reply for a later call. Its command `source`
  is the bus's holder id (`"mcp-server"` on an unscoped bus).
- **Breaking:** a third-party module that replies without echoing the correlation id is no longer matched by
  `BusTool` (the call times out).

**Async WASM calls (S-30)**

- `WasmExecutor::call_json_async` and `call_i32_to_i32_async` (on an `Arc<WasmExecutor>`, feature
  `wasmtime-runtime`) run the guest on Tokio's blocking thread pool, so a long guest call cannot block a
  runtime thread. The fuel budget still bounds the call.

**Fixes after review**

- Encrypted registry: a `modules` / `xai_decisions` column value without the `v2:` prefix was accepted as
  authentic, so anyone with write access to the file could forge e.g. `modules.state` or an XAI `rationale`,
  bypassing the row / column binding. Such plain values are now refused on read, with an error that names the
  new `StateRegistry::migrate_plain_rows()`: run it once after upgrading to seal rows written before 0.4 (or
  through a plain `connect`) in one transaction; it returns a `PlainRowMigration` with the row counts. Run it
  before anyone untrusted could have written to the file: it cannot tell old rows from forged ones.
  **Breaking:** pre-0.4 plain module and XAI rows on an encrypted registry no longer read until migrated.
- Capability names: `Capability::invoke("a:b", "c")` gave `"a:b:c"`, which also allowed method `b:c` of module
  `a`. Module ids may no longer contain `:` or start with `@` (new `bus::validate_module_id`;
  `ModuleManager::register_native` / `register_wasm` refuse such ids with `KernelError::Module`).
  `Capability::invoke` / `event_for` given such an id return a capability that permits nothing, and
  `Capability::permits` never allows a message addressed to, or emitted as, such an id. Valid ids are unchanged;
  a method may still contain `:`. **Breaking** only for modules whose id contains `:` or starts with `@`.

### Security and added — MCP server and mesh (2026-12-14)

Closes backlog items S-24, S-27, S-28 and G-03.

**Mesh: peer identity and connection limits (S-24, `oxide-mesh`)**

- Under mutual TLS, the `Hello` peer id must be a name the client certificate is valid for (a DNS subject
  alternative name, wildcards allowed, or an IP address SAN; the CN is not used; spelled exactly as in the
  certificate, see the fixes after review below), checked with `rustls-webpki`.
  Any other id gets `MeshError::PeerIdMismatch` and the connection is dropped. Peer ids that are not valid DNS
  names cannot be used under mutual TLS.
- New `ConnectionLimits` (`TcpMesh::with_limits`, `with_handshake_timeout`, `with_idle_timeout`,
  `with_max_connections`): TLS handshake, secret line and `Hello` must arrive within 10 s, a silent connection is
  dropped after 5 min, at most 256 connections are served (extra ones are closed on accept). New
  `MeshError::Timeout`.
- Bus bridge: `BusBridge::serve_tls_with_limits` applies the same limits (`serve_tls` uses the defaults).
- Bus bridge on a guarded kernel: pass a scoped bus, e.g. `kernel.client_bus("bus-bridge",
  policy.capabilities())` (new `BridgePolicy::capabilities`). On a scoped bus each relayed envelope's `source` is
  rewritten to the bus's holder id (id, correlation id, timestamp and message are kept; the remote's claimed
  source is logged). `serve_tls` refuses an unscoped clone of a guarded bus at start. On an unguarded bus
  nothing changes.

**MCP network transports: `Host` check and TLS (S-27, `oxide-mcp-server`)**

- Every request on the SSE, WebSocket and Streamable HTTP transports must carry a `Host` naming `localhost`,
  `127.0.0.1`, `[::1]`, the bind host or a name added with `TransportOptions::allow_host`; otherwise 403
  (DNS rebinding protection). The `Origin` check is unchanged.
- New feature `tls`: `TransportOptions::tls(rustls::ServerConfig)`, `TransportOptions::tls_pem_files(cert, key)`
  and `transports::tls_server_config(cert_pem, key_pem)` serve all three transports over TLS (HTTP/1.1, `wss://`),
  with a 10 s handshake limit.
- **Behaviour change:** a client that reaches the server under another name (a LAN address, a public name, a
  proxy that rewrites `Host`) is now refused until the name is added with `allow_host`.

**`CliTool` flags in kebab-case (S-28, `oxide-mcp-server`)**

- Generated CLIs declare `#[arg(long)]` on snake_case fields, so clap expects `--pet-id`; `CliTool` sent
  `--pet_id`, which clap rejects. Flags are now the key in kebab-case as clap derives it (a raw `r#` prefix is
  dropped; `heck`, as in clap_derive). Two keys that give the same flag fail the call.
- **Behaviour change:** for programs that expect the key spelled as is, use
  `CliTool::with_flag_case(FlagCase::AsIs)`.

**Streamable HTTP, cancellation and progress (G-03, `oxide-mcp-server`)**

- New feature `streamable-http`: `McpServer::run_streamable_http(_with)`. One endpoint `/mcp`: POST answers
  JSON or an SSE stream (progress notifications, then the response), 202 for notifications; `Mcp-Session-Id` is
  assigned on `initialize` (400 without it, 404 for an unknown one, at most 1024 sessions); DELETE ends a session;
  GET is 405; an unsupported `MCP-Protocol-Version` is 400; `Accept` without JSON or SSE is 406.
- `notifications/cancelled` stops a running `tools/call` (its future is dropped, no response is sent), on stdio and
  Streamable HTTP. The stdio loop now keeps reading while a request runs; requests are still answered in order.
- Progress: new `ToolContext` passed to the new `Tool::invoke_with` (default calls `invoke`); with a
  `progressToken`, `ToolContext::progress` sends `notifications/progress` (non-increasing values are dropped).
- New public `Session`, `ToolContext`, `Notifier`, `McpServer::handle_line_in`. Not breaking: `Tool` gains a
  method with a default.
- `docs/mcp-conformance.md` lists the new requirements and what is still missing (SSE resumption, GET stream,
  per-session revision).

**Fixes after review**

- Streamable HTTP sessions never expired, so 1024 `initialize` calls without DELETE locked every new client out
  (503). Sessions now expire after an idle timeout (new `TransportOptions::session_idle_timeout`, default
  `transports::DEFAULT_SESSION_IDLE_TIMEOUT`, 30 minutes; a session with a request running does not expire),
  swept whenever a session is looked up or created. At the cap an `initialize` ends the least recently used
  session with no request running; 503 only when every session is busy.
- A `notifications/cancelled` for a request still queued (stdio: behind a running request) found nothing running
  and was lost, and the request then ran. The session now remembers such ids (at most 1024, new
  `session::MAX_EARLY_CANCELS`) and the request is skipped with no response when its turn comes (`initialize`
  always runs). `Session::cancel` still returns whether the request was running.
- Mesh: the peer id check used TLS name matching, which ignores case, while mesh ids are case-sensitive, so a
  certificate for `alice` could join as `ALICE` or `Alice`. The id must now equal a DNS SAN byte for byte (no
  trailing dot), or be one lowercase label under a wildcard SAN, or the canonical text of an IP SAN.
  **Behaviour change:** ids that differ from the certificate's spelling are refused.

### Added and fixed — generator and compression (2026-12-14)

Closes backlog items S-29, P-09, P-10 and G-04.

**Form and multipart request bodies (P-09, `oxide-gen`)**

- An OpenAPI request body is sent as JSON when the operation offers it (unchanged), otherwise as
  `application/x-www-form-urlencoded`, otherwise as `multipart/form-data`. Before, form and multipart bodies were
  left out of the generated method (every Stripe operation). Raw binary and other media types are still left out.
- Form bodies flatten nested values with bracket keys (`metadata[order_id]=6735`, `expand[0]=customer`), the form
  Stripe and `qs` use; `null` is left out. Multipart bodies send properties with `format: binary` as file parts
  and everything else as text parts with the same keys. The generated CLI reads `"@path"` in a file field from
  disk. The generated `Cargo.toml` turns on reqwest's `multipart` feature only when needed.
- New IR: `Operation::body_encoding` (`BodyEncoding::{Json, Form, Multipart { binary_fields }}`, serde default
  `Json`). **Breaking** for code that builds `Operation` as a struct literal (add `body_encoding` and
  `graphql_document`, or `..`); serialized IR without the fields still reads.

**GraphQL documents (P-10, `oxide-gen`)**

- Each GraphQL operation carries a full document (`Operation::graphql_document`): variables declared with the
  argument's GraphQL type (`$id: ID!`, `$ids: [ID!]!`; nullable when the argument has a default) and a default
  selection set of scalar and enum fields, two object levels deep, skipping fields with required arguments; a
  union selects `__typename`. Before, the client sent no selection set and used Rust type names as GraphQL types,
  and only operations named `create…` were sent as mutations.
- Root types come from a `schema { … }` block when there is one. A nullable root field returns `Option<T>`.
  Object-typed fields and fields with required arguments are `Option` in generated structs, since a default
  selection may leave them out. Argument descriptions now reach the IR.
- Checked against the schema with `apollo-parser` (`tests/graphql_documents.rs`) and with a generated client
  against a mock server (`tests/generated_crates.rs`); not yet against a live GraphQL server.

**Name clashes and `SKILL.md` (S-29, `oxide-gen`)**

- Component schemas and GraphQL types whose names give the same Rust name (`Pet`, `pet`) get `Pet`, `Pet2`, and
  every `$ref` follows the right one; names the generated code defines (`Client`, `Option`, …) are skipped at
  parse time. Parameters whose CLI flags would clash (`type` and `type_` both give `--type`) or take `--help`, and
  operations whose subcommand would clash or be `help`, get a number. `SKILL.md` and `mcp.json` name the
  subcommand clap actually derives (`get-pet2`, not the operation id). A generated test crate with clashing
  fields, variants, parameters, operations and types compiles and keeps every wire name.
- `SKILL.md` no longer copies the spec description into the frontmatter: the description is generated wording.
  Spec text in the body sits on lines marked *untrusted spec text*, with HTML tags and comments, control and
  invisible (bidi, zero-width) characters removed, Markdown escaped and length capped, and the file states that
  such text is data, not instructions. Arguments list the real CLI flags. `mcp.json` descriptions are unchanged.

**Placeholders survive `strip_metadata` (G-04, `oxide-compress`)**

- A `<name>` is removed as a tag only when `name` is an HTML, SVG or MathML element, or when it has an attribute,
  closes itself, or its matching opening or closing tag is also in the input. Placeholders such as
  `<service-name>`, `<user>@<host>` and `Vec<String>` are kept; custom elements in real HTML still go. The HTML
  samples give the same output as before; `KNOWN_LOSSES` in `tests/token_report.rs` is empty and
  `docs/compress-benchmarks.md` is regenerated. Still removed: a placeholder that is an element name (`<a>`,
  `<code>`) or appears both opened and closed.

**Fixed after review (`oxide-gen`, `oxide-compress`)**

- **Security:** the generated CLI no longer reads any local file named by `"@path"` in a multipart file field.
  Through `oxide-mcp-server`'s `CliTool` an MCP client or a prompt-injected model could upload `~/.ssh/id_rsa`.
  Reading is now off unless `OXIDE_ALLOW_FILE_ARGS=1` is set (`CliTool` drops unknown variables, so it stays off
  there unless the variable is passed on with `inherit_env`/`with_env`); without it, `"@…"` is an error that says
  how to turn it on. With `OXIDE_FILE_ARGS_DIR` set, only regular files inside that folder are read (symlinks and
  `..` resolved first). File bytes can always be passed as a JSON array. `SKILL.md` says so.
- Bool parameters: optional ones are emitted as `#[arg(long, num_args = 0..=1, default_missing_value = "true")]`,
  so the bare `--verbose` that `CliTool` sends for `true` works (before, clap asked for a value and the call
  failed), and `--x true` / `--x=false` still work. A required bool takes the same forms and is `false` when left
  out, which is what `CliTool` sends for `false` (nothing); before, it was a plain switch that rejected
  `--x=false`.
- `mcp.json` advertises `Vec<T>` parameters as `"type": "array"` with `items` (before, the item type such as
  `"integer"`, and a struct whose name starts with `i`/`u`/`f` as `integer`/`number`). `CliTool` sends an array as
  one compact JSON value (`--ids=[1,2]`, `--tags=["a","b"]`), which the CLI parses as JSON. Tested in a generated crate (`flags.json` fixture): bare, `=value`
  and spaced bool forms, `CliTool`-style arguments round-trip, and `mcp.json` types and `--help` agree.
- `strip_metadata` is linear again: on input such as `<a<a<a…` with no `>`, unclosed `<!--` or `<script`, a long
  whitespace run before the only `>`, or many distinct unknown tag names, each `<` used to search to the end of
  the input. Searches are now cached and partner tag names collected in one pass; output is unchanged
  (`token_report` and all compress tests pass), and a ~1 MB hostile-input test runs each case in well under 2 s
  in a debug build.

### Security — browser and LLM (2026-12-14)

Closes backlog items S-25, S-26, H-09 and G-02.

**LLM healing sees the accessibility tree, not the HTML (S-25)**

- `LlmHealing` sends an outline of the accessibility tree synthesized from the page (`AxNode::render_compact`:
  role, accessible name, CSS hint per line; no input values, comments, scripts or other attributes) instead of a
  raw HTML excerpt.
- The model's selector must pass the new `oxide_browser_sh::verify_healed_selector` against the page snapshot:
  exactly one element, the same role as the original target (the failed role selector's role, or the role of the
  element a stale CSS / text selector still matches), never a password field. Otherwise the rule-based fallback
  runs.
- `BrowserSession` never heals a selector that targets a password field (`input type=password`, `autocomplete`
  `current-password` / `new-password` / `one-time-code`, or selector text naming a password) and refuses a
  healed selector that does, whatever the strategy. New: `oxide_browser_sh::targets_password_field`.
- **Breaking:** `HealingPromptInput::html_excerpt` is now `page_tree`; `UNTRUSTED_HTML_BEGIN` / `_END` /
  `MAX_HTML_EXCERPT_CHARS` are now `UNTRUSTED_PAGE_BEGIN` / `_END` / `MAX_PAGE_TREE_CHARS`;
  `LlmHealing::with_html_limit` and `DEFAULT_HTML_LIMIT_CHARS` are now `with_tree_limit` and
  `DEFAULT_TREE_LIMIT_CHARS` (6,000 characters).

**`navigate` refuses non-public hosts (S-26)**

- `BrowserSession::navigate` refuses loopback, private, link-local (including `169.254.169.254`), carrier-grade
  NAT, unique-local and link-local IPv6, IPv4-in-IPv6 forms of these, `localhost` / `*.localhost`, and host names
  that resolve to any such address (new `netguard` module, `HostResolver`, `SystemResolver`; a lookup slower than
  5 s refuses). Hosts are read with WHATWG URL rules (`url` crate), so `http://0x7f.1/` counts as `127.0.0.1`.
- After the page loads, its final URL is checked again: a redirect to a refused host fails the call and the page
  is replaced with `about:blank`.
- Opt out for local test servers with `BrowserSession::with_private_hosts_allowed(true)`; swap the resolver with
  `with_host_resolver`. `file` URLs stay governed by the scheme opt-in alone.
- Not covered: intermediate redirect hops (requested before the final check), sub-resources, links a click
  follows, DNS rebinding between this check and the browser's own lookup.
- **Behaviour change:** code that navigated a session to a local server must now opt in.
- `MockBackend::register_redirect` simulates a redirect in tests.

**Profile folders are removed (H-09)**

- New `ChromiumBackend::close()`: closes the browser over CDP, waits for it to exit (kills it after 5 s), then
  removes the profile folder. Dropping a backend that was not closed kills Chrome, waits up to 2 s for it to exit
  and then removes the folder (the drop blocks the thread meanwhile). `launch` sweeps
  `oxide-browser-sh-<pid>-<n>` folders whose process no longer runs (Unix; `libc` is a new optional dependency of
  the `chromium` feature). A `live-browser` test checks that no folder remains after `close` or drop.

**Tool results go back to the model (G-02)**

- `ChatMessage` has two new optional fields: `tool_calls` (on an assistant message) and `tool_call_id` (on a
  `Tool` message), with helpers `ChatMessage::assistant_with_tool_calls` and `ChatMessage::tool_result`. Both are
  `serde(default)` and skipped when empty, so old JSON reads and plain messages serialize as before.
- `AnthropicClient` sends them as `tool_use` blocks (arguments parsed back into `input`; non-object arguments are
  an error) and `tool_result` blocks with `tool_use_id`, placed ahead of any text in the user turn.
  `OpenAiClient` sends `tool_calls: [{id, type: "function", function}]` (with `content: null` when there is no
  text) and `{role: "tool", tool_call_id, content}`. A `Tool` message without an id goes out as user text on both.
- **Breaking:** code that builds `ChatMessage { role, content }` as a struct literal must add the new fields (or
  use the constructors).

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
