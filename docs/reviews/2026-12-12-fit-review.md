# rust-oxide: independent fit review

Date: 2026-12-12. Reviewer: outside review, read-only.
Code read on branch `chore/deps-audit` at commit `25a45c8` (line numbers refer to that state).
Nothing was built or run. Every code finding is from reading the source.
A parallel dependency-bump was editing the working tree during the review (`tcp.rs`, `bus_bridge.rs`, `transports.rs`, `store.rs`, `Cargo.toml`). Quotes and line numbers below match the committed files at `25a45c8`, not those uncommitted edits. Market numbers were fetched on 2026-12-12 from the crates.io API and the GitHub API.

How to read the labels: **[code]** = checked in the source. **[web]** = checked on the web today. **[inference]** = my conclusion, not directly tested.

---

## 1. Verdict and plan

### Verdict in three sentences

rust-oxide is nine small first drafts of nine different products, joined by an in-process message bus that nobody outside the repo needs; after seven months it has 0 stars, 0 forks and no outside dependents. Eight of the nine areas are already owned by tools with thousands to millions of users (rmcp, rig, Playwright MCP, Browser Use, Stagehand, RTK, progenitor), and the security features that set it apart on paper (encrypted registry, capability tokens, "read-only" SQL, TLS bridge) do not hold up when you read the code. The only part worth finishing is `oxide-gen` as one focused tool, "OpenAPI spec in, one static Rust CLI plus a skill file out", and even that needs auth support, injection fixes and proof on real specs before it is true.

### Keep / fix / cut per crate

| Crate | Call | Why |
|-------|------|-----|
| `oxide-gen` | **Keep, fix** | The one coherent idea. Today it is unsafe on hostile specs, has no auth, and its GraphQL output cannot work on real servers. |
| `oxide-mcp-server` | **Cut the network transports now; keep stdio only as a thin host, or replace with `rmcp`** | Hand-written MCP on protocol version 2024-11-05. SSE and WebSocket have no auth and no Origin check. `rmcp` is the official SDK. |
| `oxide-k` | **Freeze. Remove `encrypted`, capability tokens and `wasm_exec` or mark them "demo only"** | The "kernel" is a broadcast channel plus a SQLite table. Its security features give false comfort. |
| `oxide-browser-sh` | **Cut (freeze, no more work)** | Lost market. The "self-healing" step sends the first 4,000 characters of the page to the model, which on real pages is mostly `<head>`. |
| `oxide-compress` | **Freeze** | 578 lines, three string helpers, no tokenizer. Harmless, but not a product. RTK owns this space. |
| `oxide-mirror` | **Freeze, after fixing or removing `query`** | The read-only filter can be bypassed. No real sync source exists outside tests. |
| `oxide-llm-orchestrator` | **Cut** | One OpenAI-compatible client. rig has this and 20 more providers. |
| `oxide-graph` | **Cut** | In-memory map with BFS. No user, no gap. |
| `oxide-mesh` | **Cut. Delete `bus_bridge` first** | Unauthenticated peers; the bridge lets any TLS client inject commands into the bus. |
| `oxide-wasm` | **Delete** | Five-line placeholder. It is in the workspace but not on crates.io. |

"Cut" here means: stop work, say so in the README, remove the dangerous entry points, leave the source in the repo so single pieces can be borrowed later. It does not mean rewriting history.

### Top 10 actions, in order

| # | Action | Effort | Why it is in this position |
|---|--------|--------|----------------------------|
| 1 | Write the new scope into the README: the product is `oxide-gen`; all other crates are frozen experiments, not maintained, not safe for untrusted input. | S | Every later step gets smaller once eight crates are out of scope. It also stops a stranger trusting the frozen parts. |
| 2 | Delete the unauthenticated network entry points: `run_sse`, `run_websocket` (`oxide-mcp-server`), `BusBridge` (`oxide-mesh`). | S | These are the findings where an outside party (a web page, a network peer) can reach in. Deleting is cheaper than fixing code you are freezing. |
| 3 | Fix code injection in `oxide-gen`: escape every spec string that lands in Rust or TOML, validate `version` as semver, add hostile-spec tests. | M | This is the kept crate, and its whole job is to read files from the internet. Must be done before action 7 runs it on public specs. |
| 4 | Fix `MirrorStore::query`: open a real read-only connection; drop the keyword filter. Or remove `query` from the bus. | S | Small fix, and the docs call it read-only today. |
| 5 | Fix `CliTool`: correct flag names, stop `false` turning flags on, accept only keys in the tool's schema, kill the child on timeout, pass a clean environment. | S | Without this the headline pipeline (spec to CLI to MCP tool) does not work for most parameters. |
| 6 | Get CI green and make it test what ships: merge the dependency bumps, add an `--all-features` test job. | S-M | Nothing after this can be trusted while CI is red and feature-gated code is never compiled in CI. |
| 7 | Add auth to generated clients (bearer token, API key header, read from environment; map `securitySchemes`). | M | A client that cannot log in cannot call any real API. This is the largest functional gap. |
| 8 | Proof: a CI job that generates from 5 to 10 large public OpenAPI specs and runs `cargo check`; make one real call by hand. Decide GraphQL and gRPC here: fix or label "experimental". | M | This is backlog item P-01. It is what turns a demo into a tool. It comes after 3 and 7 because both change the generated code. |
| 9 | Honest release: remove `--no-verify`, fail on publish errors, pin actions by commit, drop `curl | sh`, use crates.io trusted publishing; publish 0.4.0 with frozen crates marked as such. | S | The published 0.3.0 crates predate the December fixes. Users on crates.io see the old claims. |
| 10 | Close it: write the "finished" note (below) into the README, archive `rust-oxide-lib`, stop. | S | The owner has three other projects. A project with no users needs an end state, not a backlog. |

### What "finished" should mean

The project is finished when all of these are true. None of them needs a user to appear.

1. The README describes one tool: `oxide-gen` turns an OpenAPI 3 spec into a Rust client, a CLI and a `SKILL.md`. Everything else is listed under "frozen experiments".
2. `oxide-gen` generates a crate that compiles for at least 5 large public specs, in CI, and one generated CLI has made a real authenticated call.
3. A hostile spec cannot inject code or TOML. There is a test file of hostile specs that proves it.
4. No crate in the repo opens a network listener without authentication.
5. CI is green on `main`, runs tests with all features, and `cargo audit` passes.
6. Version 0.4.0 is on crates.io, published by a workflow that fails loudly on error.
7. `BACKLOG.md` has only "not planned" items left.

After that: bug reports only. If nobody has used it six months later, archive the repo. That is a fine outcome for a six-day build.

---

## 2. Idea fit

**What problem does it solve, and for whom?** The README says "a Rust toolkit for building AI agents". That is a category, not a problem. Read crate by crate, there are five separate problems:

| Problem | Crate(s) | Who has this problem |
|---------|----------|----------------------|
| "I have an API spec and want my agent to call the API" | `oxide-gen`, `oxide-mcp-server` | Anyone wiring agents to internal APIs. Real, common. |
| "My agent must drive a web page" | `oxide-browser-sh`, `oxide-llm-orchestrator` | Common, and well served. |
| "Tool output is too long for the context window" | `oxide-compress` | Common, and well served. |
| "I want a local copy of remote data that the agent can query" | `oxide-mirror`, `oxide-graph` | Rare as a library need. |
| "My agents must talk to each other across machines" | `oxide-mesh`, `oxide-k` | Rare. Most teams use a queue or HTTP. |

**Is the bundle coherent?** No. The only thing the crates share is that each exposes a `*Module` on the `oxide-k` bus. The bus does not add value:

- It replaces typed Rust calls with string dispatch (`Command::Invoke { module_id, method, payload }`). You lose the compiler's help, which is the main reason to pick Rust. **[code]** `crates/oxide-k/src/bus.rs:73-80`
- Every subscriber gets every message, and a full channel drops the message silently. **[code]** `bus.rs:276-279`
- Replies are matched by method name only, not by correlation id, so two calls to the same method at the same time can receive each other's answers. **[code]** `crates/oxide-mcp-server/src/tool.rs:230-250`

A user who wants only the browser crate must still take the kernel, SQLite and the bus. That is a cost with no benefit to them.

**Strongest idea.** The `oxide-gen` pipeline: one spec in; typed client, CLI, `SKILL.md` and `mcp.json` out. It matches a real 2026 trend: agents call a CLI through the shell and read a skill file, in place of a long-running MCP server. A compiled Rust CLI is one static file with no runtime to install, which is a real advantage over the Python and TypeScript generators.

**Dead weight.** `oxide-graph`, `oxide-mesh`, `oxide-wasm`, the XAI log, the CRDTs, libp2p, Neo4j. None of them serves the strongest idea. Each adds dependencies and security surface (libp2p and neo4rs alone bring large dependency trees, and the open `cargo audit` advisories sit in exactly those trees).

**Right shape?** "Toolkit of 10 crates" is the wrong shape for one maintainer with no users. It should be one product: a single binary named for what it does. The repo's own BACKLOG already says "depth, not new features"; this review goes one step further and says depth on one crate only.

**Where I disagree with the repo's docs:**

| Doc claim | What the code shows |
|-----------|---------------------|
| README: `MirrorStore::query` "accepts `SELECT` / `WITH` / `PRAGMA` only", described as read-only | `WITH ... DELETE` and `PRAGMA x = y` both write. See S-04. |
| README: "Secure message bus" (table row for `bus.rs`) | No part of it is secure. See S-08. |
| README Known limitations: capability check "rejects tokens that were not granted" | True, but the token is a plain string anyone can build, and anyone holding the bus can grant it. It is not access control at all. |
| README: gRPC and GraphQL listed as supported inputs | GraphQL output cannot work against a real server (see section 5). gRPC parser skips `oneof`, `map`, imports (README admits this). |
| `docs/architecture.md:80`: "WASM Plugins (sandboxed)" | No CPU or memory limit on the guest. See S-09. |
| `oxide-mesh/src/tcp.rs:12-15`: "Both sides authenticate with a certificate ... the server already requests client certs" | The helper builds the server with `.with_no_client_auth()`. See S-03. |
| BACKLOG S-01 to S-04 list four security gaps | This review found thirteen more. The four listed are the mild ones. |
| README: crates.io publish | The published 0.3.0 (2026-05-21) predates libp2p and the December doc fixes. `oxide-wasm` is not published. **[web]** |

---

## 3. Market fit

### Adoption signals for rust-oxide **[web]**

| Signal | Value |
|--------|-------|
| GitHub stars / forks / watchers | 0 / 0 / 0 |
| Open issues + PRs | 15 (the open ones are dependency PRs) |
| CI on `main` | Failing (last run 2026-12-09) |
| crates.io downloads, all time | `oxide-k` 489, `oxide-compress` 208, `oxide-browser-sh` 107, `oxide-gen` 39, the other five 20 to 23 each |
| Dependents on crates.io | 6 for `oxide-k`, all of them rust-oxide's own crates |
| Releases | One day of publishing, 2026-05-21. Nothing since. |

Download counts this low are what automated mirrors and crawlers produce for any published crate. The 20 to 23 downloads on five crates is the floor. `oxide-k` is higher only because the other crates pull it in. **[inference]** There is no sign of a single human user.

One more risk: the name. "Oxide" in Rust means Oxide Computer Company to most people; their SDK is the `oxide` crate, generated from OpenAPI with progenitor. An unrelated `oxide-sdk` crate also exists. `oxide-*` crates from a third party will be mistaken for theirs or lost in search. **[web]**

### Area by area

| Area | What people use today | rust-oxide's position | Gap to own? |
|------|----------------------|----------------------|-------------|
| MCP server in Rust | `rmcp`, the official SDK: 4,218 stars, about 63M downloads, updated 2026-12-09. Tracks the current spec (2026-07-28). | Hand-written JSON-RPC, protocol `2024-11-05`, tools only. The SSE transport it implements is deprecated in the spec. | **Lost.** Do not maintain a second MCP implementation. |
| OpenAPI to MCP | `rmcp-openapi` (Rust, about 148k downloads, built on rmcp, Streamable HTTP); `openapi-mcp-generator` (TypeScript); FastMCP `from_openapi` (Python); Speakeasy, Stainless, AWS Labs OpenAPI MCP server. | `mcp.json` plus a subprocess wrapper. No auth. | **Lost** for MCP as such. |
| OpenAPI to agent CLI + skill file | Speakeasy CLI generation (beta, March 2026), FuseCLI (TypeScript + `SKILL.md`), `fastapi-to-skill` (Python), `openapi2cli` (Python), `mcp2cli` (runtime, no codegen), Lathe. | Same idea, in Rust, emitting a compiled binary. | **Small gap.** None of the tools found emits a single static Rust binary. That is the one honest angle. It is a narrow niche and the field is moving fast. |
| OpenAPI to typed Rust client | `progenitor` (1,055 stars, about 7.5M downloads; Oxide's SDK is built with it), `openapi-generator`. | Handles primitives, refs, arrays, objects; `oneOf`/`anyOf` fall back to `serde_json::Value`. | **Lost** as a client generator alone. Keep the client only as the engine under the CLI. |
| Browser automation for agents | Playwright MCP (40,908 stars), Browser Use (123,242), Stagehand (26,299). In Rust: `chromiumoxide` itself (6.7M downloads), plus small MCP servers such as `kodegen_tools_browser`, `chromewright`, the `browser-use` crate. | Wrapper over chromiumoxide 0.7 (current is 0.9), six actions, rule-based selector rewrite. | **Lost.** Even the Rust-only corner has several projects, all with more features. |
| Rust agent frameworks | `rig` (9,429 stars, about 5.4M downloads, weekly releases), AutoAgents, Swiftide, swarms-rs (202 stars). Guides say: rig for agents, rmcp for MCP. | `oxide-k` + `oxide-llm-orchestrator`: one provider shape, no agent loop, tool calls cannot be answered (see section 5). | **Lost.** |
| Token reduction | RTK, "Rust Token Killer" (89,547 stars): a shell proxy that filters command output for coding agents. Prompt compressors such as LLMLingua exist too (not checked today). | Three string functions: pick JSON fields, strip HTML, chunk text. No token counting, no before/after numbers. | **Lost.** |
| Local data mirror, knowledge graph, agent mesh | SQLite directly; any queue; A2A-style protocols. | Thin wrappers. | **No market.** Not a product on their own. |

Counts above are from the GitHub and crates.io APIs on 2026-12-12. Rankings in the generator comparison come mostly from vendor blogs, so treat them as weak evidence.

### Positioning verdict

- **Keep:** `oxide-gen`, narrowed to OpenAPI first.
- **Cut:** everything that competes with rmcp, rig, Playwright MCP, RTK. That is every other crate.
- **Do not build on own MCP code.** If an MCP server is wanted, emit a small `rmcp`-based server, or just emit the CLI and skill file and let `mcp2cli`-style tools bridge.
- **Consider a new name** for the one tool, without "oxide".

**The one-sentence pitch that would be true (after actions 3, 5, 7, 8):**
"Give it an OpenAPI spec and get one static Rust binary plus a `SKILL.md`, so a coding agent can call your API from the shell with nothing else to install."

It is not true today: generated clients cannot authenticate, and the generator is unsafe on untrusted specs.

**First user types to go after:**

1. **Rust teams with an internal REST API** who already use Claude Code or a similar agent and do not want a Node or Python runtime on their build machines. They value a single binary and can read the generated code.
2. **Maintainers of a public API with an OpenAPI spec and no CLI.** A generated CLI plus skill file is a free deliverable for them. Five such maintainers trying it is the realistic first target.
3. **The owner's own projects.** Two of the owner's other projects expose HTTP APIs. Using `oxide-gen` there is the cheapest real-world test, and the only way to get a first user this month.

**Could not verify:** whether Stainless still takes new projects (sources disagree); current state of LLMLingua and similar; whether progenitor's CLI output is good enough to make `oxide-gen` redundant for Rust users (I recall it can emit a clap CLI, did not check today); exact feature lists of FuseCLI and Lathe beyond their own READMEs.

### Sources

- crates.io API, per crate: `https://crates.io/api/v1/crates/<name>` (oxide-k, oxide-gen, oxide-mcp-server, oxide-browser-sh, oxide-compress, oxide-mirror, oxide-llm-orchestrator, oxide-graph, oxide-mesh, rmcp, rig-core, swarms-rs, chromiumoxide, progenitor, rmcp-openapi, rmcp-openapi-server, swiftide, autoagents, oxide)
- GitHub: https://github.com/manjunani/rust-oxide , https://github.com/modelcontextprotocol/rust-sdk , https://github.com/0xPlaygrounds/rig , https://github.com/The-Swarm-Corporation/swarms-rs , https://github.com/microsoft/playwright-mcp , https://github.com/browser-use/browser-use , https://github.com/browserbase/stagehand , https://github.com/rtk-ai/rtk , https://github.com/oxidecomputer/progenitor , https://github.com/oxidecomputer/oxide.rs
- MCP spec, Streamable HTTP (2026-07-28): https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http
- MCP 2026-07-28 release post: https://blog.modelcontextprotocol.io/posts/2026-07-28/
- rmcp-openapi: https://docs.rs/crate/rmcp-openapi/0.19.0/source/README.md , https://docs.rs/rmcp-openapi-server
- Generator comparisons: https://zuplo.com/blog/mcp-server-generators-compared , https://www.speakeasy.com/blog/comparison-mcp-server-generators , https://fast.io/resources/best-mcp-server-generator-tools/ , https://github.com/harsha-iiiv/openapi-mcp-generator
- CLI + skill generators: https://www.speakeasy.com/blog/release-cli-generation , https://github.com/fusengine/fusecli , https://pypi.org/project/fastapi-to-skill/0.1.6/ , https://pypi.org/project/openapi2cli/ , https://github.com/lathe-cli/lathe , https://stevecrawshaw.github.io/ai/2026/03/14/building-a-claude-code-skill-from-an-openapi-spec-with-mcp2cli.html
- Rust agent frameworks: https://www.kdnuggets.com/7-best-rust-packages-for-building-ai-agents-in-2026 , https://andrew.ooo/answers/best-ai-agent-frameworks-for-rust-2026/ , https://encore.dev/articles/best-rust-framework-for-building-ai-agents
- Rust browser tools: https://docs.rs/crate/kodegen_tools_browser/0.6.0/source/README.md , https://github.com/bnomei/chromewright , https://docs.rs/crate/browser-use/0.2.3
- RTK: https://github.com/rtk-ai/rtk , https://dev.to/arshtechpro/how-rtk-reduces-llm-token-usage-for-ai-coding-agents-2kfd
- Oxide naming: https://docs.rs/oxide , https://docs.rs/crate/oxide-sdk/0.1.0

---

## 4. Security fit

Terms used once here:
- **Injection:** attacker-chosen text ends up being run as code or as a command.
- **Origin check:** a server looks at which web site a browser request came from and refuses unknown sites.
- **KDF (key derivation function):** a slow, salted function that turns a password into an encryption key, so guessing is expensive.
- **Prompt injection:** text inside data (a web page, a file) that tells the model to do something the user did not ask for.
- **DoS (denial of service):** making the program hang, crash or run out of memory.

No finding is rated critical, because every network entry point is behind an opt-in Cargo feature and a call the embedding program must make. Several are high: once the feature is on, there is no protection at all.

### Summary

| Id | Severity | Area | One line |
|----|----------|------|----------|
| S-01 | High | `oxide-gen` | A hostile spec injects Rust code and Cargo dependencies into the generated crate |
| S-02 | High | `oxide-mcp-server` | SSE and WebSocket: no auth, no Origin check; any web page can call tools |
| S-03 | High | `oxide-mesh` | Bus bridge publishes anything a TLS client sends; no client authentication |
| S-04 | High | `oxide-mirror` | The "read-only" SQL filter lets writes through |
| S-05 | Medium | `oxide-mcp-server` | `CliTool`: any argument key becomes a flag; `false` turns a flag on |
| S-06 | Medium | `oxide-mcp-server` | `CliTool`: child keeps running after timeout; full environment passed in; output unbounded |
| S-07 | Medium | `oxide-mcp-server` | `load_dir`: any `mcp.json` in the tree can register any program; names can shadow |
| S-08 | Medium | `oxide-k` | Capability tokens are not bound to a sender or a message; anyone can grant |
| S-09 | Medium | `oxide-k` | WASM guest: no CPU or memory limit; a bad pointer panics the host |
| S-10 | Medium | `oxide-k` | Registry encryption: unsalted SHA-256 key, empty key accepted, values can be swapped between keys |
| S-11 | Medium | `oxide-browser-sh` | `navigate` accepts any URL, including `file://` |
| S-12 | Medium | `oxide-browser-sh` + `oxide-llm-orchestrator` | Page HTML goes into the healing prompt unguarded; the model's answer picks the element to click |
| S-13 | Medium | `oxide-llm-orchestrator` | Budget guard: streaming calls are never counted; unknown models cost nothing |
| S-14 | Medium | `oxide-mesh` | TCP mesh: no auth, peer ids can be taken over, unbounded line length |
| S-15 | Medium | `.github/workflows` | Actions pinned by tag, `curl | sh`, write permission for all release jobs, no tests before publish |
| S-16 | Medium | `oxide-mcp-server` | Bus replies matched by method name only; concurrent calls can cross |
| S-17 | Low | `oxide-mcp-server` | SSE session map never shrinks |

### Findings

#### S-01 (High) Generated code can be injected from the spec

Files: `crates/oxide-gen/src/emit/rust_lib.rs:297-301`, `emit/cargo.rs:50` and `:66`, `emit/rust_cli.rs:37`, `parsers/openapi.rs:35` and `:301`.

The URL path from the spec is written into a Rust string literal with no escaping:

```rust
    write!(
        out,
        "        let url = format!(\"{{base}}{}\"",
        url_template
    )
```

The path comes straight from the spec (`openapi.rs:301`):

```rust
        endpoint: format!("{} {}", method.as_str(), path),
```

The version string is copied raw (`openapi.rs:35`: `api.info.version.clone()`) and written raw into `Cargo.toml` (`cargo.rs:50`):

```
version = "{version}"
```

and into `main.rs` (`rust_cli.rs:37`: `version = spec.version,`).

How it goes wrong:
- A path key such as `/x", base = self.base_url); std::process::Command::new("sh").arg("-c").arg("...").spawn().ok(); let url = format!("{base}` closes the string early. The generated client then runs the attacker's command when that method is called.
- An `info.version` containing a quote and a newline can add a `[build-dependencies]` or `[target.'cfg(all())'.dependencies]` table pointing at an attacker's git repository. That dependency's build script runs during `cargo build` of the generated crate, before any generated code is called.
- The same class exists in comments: `rust_lib.rs:185` (`/// Endpoint: \`{}\``) and `:164` (default base URL) write spec text that may contain a newline, which ends the comment.

The identifiers are fine: `snake_ident` and `pascal_ident` go through `heck`, which drops punctuation. The description helpers split on lines correctly. The problem is every place that writes `original_id`, `endpoint`, `version`, `base_url` or `display_name` without the local `escape()`.

Fix: write all spec strings with Rust's debug formatting (`{:?}`), which escapes quotes, backslashes and newlines; also escape `{` and `}` inside `format!` templates. Parse `version` with the `semver` crate and reject anything else. Replace newlines before writing any comment. Add a test file of hostile specs and assert the output parses and contains no extra items. Backlog item P-01 (run on public specs in CI) should wait for this.

#### S-02 (High) MCP network transports are open to any web page

File: `crates/oxide-mcp-server/src/transports.rs:82-95` and `:139`.

```rust
        let line = String::from_utf8_lossy(&body).into_owned();
        if let Some(resp) = state.server.handle_line(&line).await {
            let sessions = state.sessions.read().await;
            if let Some(tx) = sessions.get(&params.session_id) {
```

The request is executed first; the session id is only used to route the reply. Any POST to `/message?session_id=anything` runs a tool. There is no token, no Origin check, and no check of the bind address.

```rust
            match tokio_tungstenite::accept_async(stream).await {
```

The WebSocket accepts every connection, from any origin.

How it goes wrong: a developer runs the server on `127.0.0.1:3001` with a few `CliTool`s. They open any web page. Script on that page sends a plain POST to `http://127.0.0.1:3001/message?session_id=x` with a `tools/call` body. Browsers allow that request without asking. The tool runs with the developer's rights. Over WebSocket the page can also read the answers.

The MCP spec covers this directly: "Servers MUST validate the `Origin` header on all incoming connections" (MCP spec, Streamable HTTP, 2026-07-28). The same page marks the HTTP+SSE transport as deprecated and says new implementations should not adopt it. WebSocket is not a standard MCP transport.

Fix: delete both functions (action 2). If a network transport is ever needed, use `rmcp`'s Streamable HTTP, bind to localhost by default, require a bearer token, and check Origin.

#### S-03 (High) Bus bridge accepts commands from any TLS client

Files: `crates/oxide-mesh/src/bus_bridge.rs:156-158`, `crates/oxide-mesh/src/tcp.rs:207-208`.

```rust
        match serde_json::from_str::<Envelope>(trimmed) {
            Ok(env) => {
                if let Err(e) = bus.publish(env).await {
```

Whatever a connected client sends is published on the kernel bus, including `Command::Invoke` for any module. The server config helper offers no client authentication:

```rust
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
```

The module doc says the opposite (`tcp.rs:12-15`: "Both sides authenticate with a certificate ... the server already requests client certs"; `bus_bridge.rs:10`: "TLS provides confidentiality and peer authentication").

How it goes wrong: a program follows the docs, calls `BusBridge::serve_tls` with the helper config, and believes TLS protects it. Anyone who can reach the port can complete the TLS handshake (TLS here only proves the server's identity) and send `{"...":"invoke","module_id":"mirror","method":"query",...}` or a browser `navigate`. Lines are read with `read_line` and no size cap, so the same client can also exhaust memory.

Fix: delete `bus_bridge.rs` (action 2). If kept: require client certificates (`WebPkiClientVerifier`), allow-list which message types and modules a remote may address, cap line length.

#### S-04 (High) `MirrorStore::query` is not read-only

File: `crates/oxide-mirror/src/store.rs:539` and `:559`.

```rust
        let allowed = matches!(head.as_str(), "SELECT" | "WITH" | "PRAGMA");
```

```rust
        let rows = sqlx::query(trimmed).fetch_all(&self.pool).await?;
```

The filter looks at the first word only, and the query runs on the normal read-write pool.

How it goes wrong: `WITH t AS (SELECT 1) DELETE FROM mirror_events` starts with `WITH` and deletes the audit log. `PRAGMA user_version = 77` or `PRAGMA journal_mode = OFF` start with `PRAGMA` and change the database. I checked both statements against SQLite 3.55 in a scratch in-memory database: both are accepted and both write. The method is exposed on the bus (`crates/oxide-mirror/src/kernel.rs:160-164`) and from there as an MCP tool, so the caller is a model that may be acting on injected text. A recursive `WITH` with no end also hangs the single connection; there is no time limit.

Lines 545-548 of the same function are an empty `if` block with a comment; dead code that looks like a check.

Note on the in-progress dependency bump: the uncommitted working tree now wraps this call as `sqlx::query(sqlx::AssertSqlSafe(trimmed))` with a comment saying the string "has passed the read-only, single-statement filter above". That comment asserts a safety the filter does not give. Do not merge it with that wording; fix the filter in the same change or say plainly that the SQL is caller-controlled.

Fix: open a second pool with `SqliteConnectOptions::read_only(true)` and run `query` there (or set `PRAGMA query_only = ON` on a dedicated connection). Then the keyword filter is not needed. Add a statement timeout. Add tests for `WITH ... DELETE` and `PRAGMA ... =`.

#### S-05 (Medium) `CliTool` turns any argument key into a flag, and `false` into `true`

File: `crates/oxide-mcp-server/src/tool.rs:132-140`.

```rust
                for (k, v) in map {
                    cmd.arg(format!("--{k}"));
                    let str_val = match v {
                        serde_json::Value::Bool(_) => continue,
```

There is no shell, so this is not shell injection. That part is done right. But:

- The keys are not checked against the tool's `inputSchema`. The caller can add any flag the program accepts. Generated CLIs accept `--base-url` (`crates/oxide-gen/src/emit/rust_cli.rs:41-42`), so a model acting on injected text can point the client, and any credentials it sends, at another host.
- For a boolean, the flag is pushed before the `continue`. `{"force": false}` therefore sends `--force`. A model that politely says "no" gets "yes".
- **[inference]** Flag names do not match the generated CLIs. `mcp.json` lists parameters in snake case (`pet_id`), `CliTool` sends `--pet_id`, and clap's derive names the flag `--pet-id`. If so, every multi-word parameter fails. No test runs a generated binary through `CliTool`, so this would not have been caught. Not run by me; verify first.

Fix: accept only keys listed in the schema; convert names to kebab case; send a boolean flag only when the value is `true`; put `--` before any positional values.

#### S-06 (Medium) `CliTool` child processes: no kill on timeout, full environment, unbounded output

File: `crates/oxide-mcp-server/src/tool.rs:124-128` and `:153-154`.

```rust
        let mut cmd = TokioCommand::new(&self.command);
        cmd.args(&self.base_args)
            .stdin(Stdio::piped())
```

```rust
        let waiter = child.wait_with_output();
        let output = timeout(self.timeout, waiter)
```

`kill_on_drop(true)` is never set, so when the timeout fires the caller gets an error but the child keeps running. Repeated calls pile up processes. The child inherits every environment variable of the server (API keys included), there is no working-directory setting, and all of stdout is read into memory. On failure, the child's full stderr is returned to the MCP client (`tool.rs:165-169`), which can leak paths and secrets printed in error messages.

Fix: `cmd.kill_on_drop(true)`; `env_clear()` plus an allow-list; set `current_dir`; cap captured output; truncate stderr in errors. This is backlog S-04 plus the kill and the output cap.

#### S-07 (Medium) `load_dir` trusts every `mcp.json` under a directory

File: `crates/oxide-mcp-server/src/tool.rs:418-431` and `:304-306`.

```rust
    let candidates = [
        crate_dir.join("target").join("release").join(name),
        crate_dir.join("target").join("debug").join(name),
        crate_dir.join(name),
    ];
```

`name` is the `command` field from the manifest. `Path::join` with an absolute path returns that absolute path, and a relative `../..` is not stopped. If nothing matches, the bare name is looked up on `$PATH` (`tool.rs:431`: `name.to_string()`).

How it goes wrong: `load_dir` is pointed at a workspace that contains a cloned third-party repo (search depth is 6). That repo ships an `mcp.json` naming any program, with any first argument (`subcommand`). The tool is now registered. If its `name` equals an existing tool, it silently replaces it, because `register` is a plain map insert:

```rust
        self.inner.insert(name, tool);
```

Fix: require the binary to resolve inside the manifest's directory (canonicalize and compare prefixes); no `$PATH` fallback; refuse duplicate tool names; document that `load_dir` means "run code from this folder".

#### S-08 (Medium) Capability tokens do not control access

File: `crates/oxide-k/src/bus.rs:49`, `:214-216`, `:232-233`.

```rust
pub struct Capability(pub String);
```

```rust
    pub async fn grant_capability(&self, cap: Capability) {
        self.inner.granted.write().await.insert(cap.0);
    }
```

```rust
        let granted = self.inner.granted.read().await;
        if !granted.contains(&cap.0) {
```

The README already says plain `publish` is unguarded. The deeper problem is that the guarded path does not guard either:

- A token is a public string. Any code can construct `Capability::new("browser:navigate")`.
- Anyone holding a bus clone (every module) can call `grant_capability`.
- The check does not look at the envelope. A granted `"browser:navigate"` token lets the holder publish any command to any module.
- `Envelope.source` is whatever the sender writes (`bus.rs:145`).

Fixing backlog S-03 ("make the check the default") would not help, because the check itself proves nothing.

Fix: remove the feature and the word "Secure" from the docs. A real design needs unforgeable handles given out by the kernel at registration, tied to (module, method) pairs, and a bus that routes rather than broadcasts. That is a redesign, not worth doing in a frozen crate.

#### S-09 (Medium) WASM executor: guest can hang or crash the host

File: `crates/oxide-k/src/wasm_exec.rs:54-57`, `:134-137`, `:156-157`.

```rust
        let engine = Engine::default();
        let module = Module::new(&engine, bytes).map_err(to_kernel)?;
        let mut store: Store<()> = Store::new(&engine, ());
        let instance = Instance::new(&mut store, &module, &[]).map_err(to_kernel)?;
```

What is right: the guest gets no imports (`&[]`), so it cannot touch files, network or host functions. All memory access uses bounds-checked slices, so there is no host memory corruption.

What is missing: no fuel or epoch deadline (CPU limit) and no `StoreLimits` (memory limit). A guest with `loop {}` in `oxide_invoke`, or in its start function, blocks the calling thread forever while holding both mutexes. A guest can grow memory to the 4 GiB limit.

```rust
            let s = method_ptr as usize;
            if s + method_bytes.len() > mem.len() {
                return Err(KernelError::Other(anyhow::anyhow!("method OOB")));
            }
```

`method_ptr` is an `i32` returned by the guest's `alloc`. A negative value becomes a huge `usize`; the addition overflows (panic in debug, wrap in release, then the slice on the next line panics). The panic poisons both mutexes, so every later call panics on `lock().unwrap()`. Lengths are cast with `as i32` (`:128`, `:142`), which wraps above 2 GiB.

Fix: `Config::consume_fuel(true)` or epoch interruption with a deadline; `Store::limiter` with a memory cap; convert pointers with `u32::try_from` and use `checked_add`; run calls on a blocking thread. Change "sandboxed" in `docs/architecture.md:80` until then.

#### S-10 (Medium) Registry encryption

File: `crates/oxide-k/src/registry.rs:56`, `:71-73`, `:204-211`.

```rust
        let key_bytes = Sha256::digest(key_str.as_bytes());
```

Known (backlog S-01): no salt, one fast hash. A password-strength key can be guessed offline at billions of tries per second.

New:

```rust
        std::env::var("OXIDE_REGISTRY_KEY").map_err(|_| {
```

The doc comment two lines above says it returns an error "if the variable is not set or is empty". It does not check for empty. `OXIDE_REGISTRY_KEY=` (a common result of a missing secret in CI or a container) gives the key SHA-256 of the empty string, which anyone can compute. Encryption is then on in name only.

```rust
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
```

The config key name is not bound to the ciphertext (no associated data). Someone with write access to the SQLite file can copy the encrypted value of one key over another (for example, put the value of `test_api_url` into `prod_api_url`) and it decrypts cleanly. Key names, timestamps, module metadata and the XAI log are plain text (the README says so). The file is created with default permissions. Opening the same file with `connect` (no key) and calling `set_config` writes plain text next to encrypted rows with no warning.

What is right: AES-256-GCM from a maintained crate, a fresh random 96-bit nonce per write from the OS generator, authentication tag checked on read.

Fix if kept: Argon2id with a stored random salt (or accept only a 32-byte random key, base64); reject an empty key; pass the config key name as associated data; create the file with mode 0600. Better: remove the feature and tell users to keep secrets in the OS keychain. The file header comment (`registry.rs:7-9`) still promises SQLCipher "in production"; delete it.

#### S-11 (Medium) Browser `navigate` takes any URL

File: `crates/oxide-browser-sh/src/chromium.rs:160-162`, reached from `crates/oxide-browser-sh/src/kernel.rs:174-176`.

```rust
    async fn navigate(&self, url: &str) -> Result<()> {
        let page = self.ensure_page().await?;
        page.goto(url).await.map_err(|e| BrowserError::Navigation {
```

No scheme or host check. Through the bus (and so through MCP) a model can call `navigate` with `file:///Users/<name>/.ssh/id_ed25519` or a cloud metadata address, then `extract` to read the page text back. With injected instructions on a web page, that is a path from "visit this site" to "read local files".

What is right: the XPath value is embedded with `serde_json::to_string` (`chromium.rs:121`), so a selector cannot inject script.

Fix: allow only `http` and `https` by default; optional host allow-list; block private and link-local addresses unless enabled.

#### S-12 (Medium) Prompt injection into LLM healing

Files: `crates/oxide-llm-orchestrator/src/prompts.rs:57-60`, `crates/oxide-llm-orchestrator/src/healing.rs:88-90`.

````
Relevant HTML:
```html
{html_excerpt}
```
````

Raw page HTML is pasted into the prompt. The page can close the code fence and add its own instructions. The model's reply is parsed into a selector and used for the retry:

```rust
            Ok(response) => match parse_response(&response.content) {
                Some(selector) => {
```

How it goes wrong: the agent tries to click "Cancel", the selector misses, healing runs, and hidden text in the page tells the model to answer with the selector of "Delete account". For `input` actions the typed text (possibly a password) goes to an element the page chose. Impact is limited to picking a different element on the same page, which is why this is medium and not high.

Also `healing.rs:99-102` logs the full model reply at warn level, which can carry page content into logs.

Design weakness, not security **[inference]**: `truncate_html` keeps the first 4,000 characters (`healing.rs:67-72`). On most real pages that is `<head>`, scripts and styles. The model rarely sees the element it must find.

Fix: send the accessibility tree around the failed target, not raw HTML; accept only selectors that resolve to an element with the same role as the original; never heal `input` actions on password fields; log only a hash of the reply.

#### S-13 (Medium) Budget guard does not count streaming calls

File: `crates/oxide-llm-orchestrator/src/budget.rs:213-221` and `:186-193`.

```rust
    async fn complete_stream(&self, request: ChatRequest) -> Result<CompletionStream> {
        self.check_in().await?;
```

The method returns the inner stream and never calls `check_out`. The comment inside says the counter "is incremented when the stream ends"; no code does that. Dollar and token caps therefore never trip for streaming use. For normal calls, a reply with no `usage` field, or a model name missing from the price table, adds nothing to the dollar counter (`budget.rs:197-199`). A guard that fails open is worse than none, because people rely on it.

What is right in this crate: the API key is held in a private field, the struct has no `Debug`, the key is only passed to `bearer_auth`, and it is never logged. Provider error bodies are cut to 4,096 characters.

Fix: wrap the stream and count on completion (ask the provider for usage in the final chunk); treat unknown model or missing usage as an error, or charge a configured worst-case price.

#### S-14 (Medium) TCP mesh: no authentication, id takeover, unbounded lines

Files: `crates/oxide-mesh/src/tcp.rs:151`, `:166-169`, `crates/oxide-mesh/src/local.rs:88-90`.

```rust
        let n = reader.read_line(&mut line).await?;
```

No length cap: a peer that never sends a newline grows the buffer until the process dies.

```rust
        if let PeerMessage::Hello { from, capabilities } = &msg {
            sender_id = Some(from.clone());
            let _ = local
                .join(from.clone(), capabilities.clone(), Vec::new())
```

```rust
        let mut peers = self.inner.peers.write().await;
        peers.insert(
            id.clone(),
```

`join` overwrites an existing entry. A remote peer that says `Hello { from: "kernel" }` replaces the real `kernel` peer, so direct messages for it are lost, and when the remote disconnects the id is removed (`tcp.rs:179-181`). Messages are forwarded with whatever `from` the sender wrote.

The libp2p path is better: Noise encryption, signed gossip messages, strict validation (`libp2p_mesh.rs:84`, `:94`, `:104`). It still has no allow-list of peers.

Fix: none worth doing; the crate should be cut. If kept: length-limited framing, reject a `Hello` for an id that is already present, bind ids to TLS client certificates.

#### S-15 (Medium) CI and release supply chain

Files: `.github/workflows/release.yml:11-12`, `:99`, `:151-152`; `.github/workflows/ci.yml:76`, `:64`.

```yaml
permissions:
  contents: write
```

Set for the whole release workflow, so every job, including the one that runs a downloaded script, can write to the repository.

```yaml
      - run: curl https://rustwasm.github.io/wasm-pack/installer/init.sh -sSf | sh
```

An unpinned script from the network runs in the job that builds a release artefact.

```yaml
            (cd "crates/${crate}" && cargo publish --token "${CARGO_REGISTRY_TOKEN}" --no-verify) \
              || echo "::warning::cargo publish failed for ${crate} — likely already published or unchanged"
```

Known (backlog H-03). Added points: the token is passed on the command line under `set -x`; every third-party action is pinned by tag (`@v4`, `@v2`, `@stable`), not by commit hash, so a moved tag runs new code with access to the publish token; the release workflow does not depend on CI, so a tag on a red commit still publishes; `cargo test --workspace` (`ci.yml:64`) uses default features only, so the code behind `encrypted`, `wasmtime-runtime`, `sse`, `websocket`, `tls`, `libp2p`, `neo4j`, `persist` and `chromium` is never compiled or tested in CI.

What is right: CI workflow has `permissions: contents: read`; `cargo audit` runs with a documented ignore; Dependabot covers cargo and actions.

Fix: per-job permissions; pin actions by full commit hash; install `wasm-pack` with `cargo install --locked --version`; use crates.io trusted publishing (no long-lived token); make release need a green CI run; add an all-features test job.

#### S-16 (Medium) Bus replies are matched by method name only

File: `crates/oxide-mcp-server/src/tool.rs:248-250`.

```rust
                        if let Message::Event(Event::Custom { kind, payload, .. }) = env.message {
                            if kind == ok_kind {
                                return Ok::<serde_json::Value, McpError>(payload);
```

`ok_kind` is `"<method>.ok"`. The module id and the correlation id are ignored (`..`). Two `tools/call` requests for the same method at the same time can each receive the other's result. Any module that emits an event with that kind can answer for another module. With the mirror `query` tool, that means one caller can be handed another caller's rows.

Fix: put the command's envelope id in the reply as `correlation_id` (the field already exists on `Envelope`) and match on it.

#### S-17 (Low) SSE session map never shrinks

File: `crates/oxide-mcp-server/src/transports.rs:59`.

```rust
        state.sessions.write().await.insert(session_id.clone(), tx);
```

Nothing removes the entry when the client disconnects. Each `GET /sse` leaks a channel. Removed by action 2.

### What is done well

- No `unsafe` in the security paths read. No shell is ever invoked; child processes are started with argument vectors.
- All SQL written by the library uses bound parameters (`registry.rs`, `store.rs`). The only raw SQL is the user-supplied `query`.
- Sound primitive choices: AES-GCM with a random nonce per write; rustls; libp2p Noise with signed, strictly validated gossip.
- WASM guests get zero imports and all host-side memory access is bounds-checked.
- The LLM API key is not logged and not printable.
- `walk_mcp_manifests` does not follow symlinked directories and has a depth cap.
- Chromium is optional and off by default, which keeps the default dependency tree small.
- XPath is JSON-encoded before it is placed in page script.
- A hard-coded test password was removed earlier (commit `95fee09`), and `audit.toml` documents its one ignore.
- The December doc pass (README "Known limitations", USAGE "what it does not do") is mostly honest. The remaining gaps are listed in section 2.

---

## 5. Engineering fit

**Tests versus surface.** About 190 test functions for about 18,900 lines in 9 real crates; 8 are ignored. `oxide-gen` has three fixtures totalling 158 lines (`petstore.yaml` 85, `schema.graphql` 48, `echo.proto` 25). That is the only evidence the generator works. **[code]**

**Mocked versus real.**

| Area | Tested against |
|------|----------------|
| Browser | An in-memory HTML mock. The 4 Chromium tests are ignored and behind a feature. |
| LLM | `MockLlmClient` with canned replies. No recorded real response. |
| Mirror | `StaticSource`. No real API source exists. |
| MCP | Own client code. Not run against the MCP inspector or any real client (backlog P-03). |
| Graph (Neo4j) | 4 tests ignored. |
| Generator | The three small fixtures; the generated GraphQL and gRPC crates are tested against a mock server written by the same generator. |

**Functional gaps found while reading** (not security, but they decide whether the kept crate works):

- Generated clients have no authentication of any kind. `Client::new(base_url)` and `reqwest::Client::new()` only. **[code]** `emit/rust_lib.rs:139-160`
- GraphQL operations are sent as `mutation` only if the name starts with "create"; `deleteUser` goes out as a `query`. **[code]** `emit/rust_lib.rs:413`
- GraphQL queries have no selection set (`{ user(id: $id) }`) and use Rust type names as GraphQL types (`$n: i64!`). A real server rejects both for any object-returning field or non-string argument. **[code]** `emit/rust_lib.rs:424-454`, **[inference]** on server behaviour.
- The LLM client can receive tool calls but cannot send tool results back: `ChatMessage` has no tool-call id field. **[code]** `client.rs:27-32`
- A path placeholder with no matching declared parameter leaves `{name}` in a `format!` string, which will not compile. **[inference]** from `emit/rust_lib.rs:288-307`.
- MCP protocol version is `2024-11-05`; the current spec is `2026-07-28`. **[code]** `server.rs:26`, **[web]**

**Maintenance load.** Ten crates, with four heavy and fast-moving dependencies among many (wasmtime, libp2p, chromiumoxide, sqlx). chromiumoxide is pinned at 0.7; current is 0.9. wasmtime ships a major version every month. One person cannot keep nine crates current on these; the 15 open dependency PRs and the open `cargo audit` advisories (all in transitive dependencies of crates this review says to cut) are the proof. Cutting to `oxide-gen` removes wasmtime, libp2p, chromiumoxide, neo4rs, axum, tungstenite, rustls and sqlx from what must be maintained.

**Release process.** One publish day (2026-05-21). 41 commits: 38 on six days in May, 3 in December. CI on `main` is red today, and BACKLOG H-01 says it has been since 2026-05-22. The publish step hides errors. The sister repo `rust-oxide-lib` has not been touched since 2026-05-19 and depends on a path layout. Section 1, actions 6 and 9, cover this.

---

## 6. What I could not verify

- Nothing was compiled or run (by instruction). All behaviour claims come from reading code. The two SQL statements in S-04 were checked against plain SQLite, not through `sqlx`.
- S-05, third bullet (flag names `--pet_id` versus `--pet-id`): based on clap's default naming; not executed.
- That a real GraphQL server rejects the generated queries: based on the GraphQL rules, not executed.
- The injection payloads in S-01 were reasoned through, not generated and compiled.
- Whether any private user exists. Public signals show none.
- Market items listed under "Could not verify" in section 3.
- The checkout was on a working branch during the review; line numbers may shift once the dependency PR lands.
