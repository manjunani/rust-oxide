# Rust Oxide — Open Backlog

What is still open. Feature history and definitions of done are in [`docs/ROADMAP.md`](./docs/ROADMAP.md).
Roadmap items R-02 to R-25 are implemented; R-26 (federated learning) is dropped.

The focus now is depth, not new features: make what exists true, safe and proven.

## 1. Repo health

| Id | Item | Effort |
|----|------|--------|
| H-06 | crates.io trusted publishing instead of the long-lived `CRATES_IO_TOKEN` | S |

Done 2026-12-12: H-01 (CI green), H-03 (release no longer uses `--no-verify` and fails on a real publish error), H-04 (CI job for feature flags). Done 2026-12-14: H-07 (`live-browser` tests compile and pass against a real Chrome); H-09 (`ChromiumBackend::close` and drop wait for Chrome to exit before removing the profile folder; stale folders of dead processes are swept on launch); H-08 (`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passes with default features and with the optional features on; CI runs both). Done 2026-12-15: H-02 (major bumps taken: thiserror 2, axum 0.8, scraper 0.29, chromiumoxide 0.9, tokio-tungstenite 0.30, rcgen 0.14; `rand` replaced by `getrandom`; pinned actions moved to checkout v7, upload-artifact v7, download-artifact v8, action-gh-release v3; the Dependabot PRs these replace, and the ones already made obsolete, are closed); H-05 (wasmtime 48.0.11 to 51.0.1 behind the `wasmtime-runtime` feature, which now needs rustc 1.97 or newer; the workspace MSRV stays 1.85).

## 2. Security: what is left

The 2026-12-12 hardening batch fixed the four high findings and most medium findings of the independent review in [`docs/reviews/2026-12-12-fit-review.md`](./docs/reviews/2026-12-12-fit-review.md); see `CHANGELOG.md`. Finding ids below are the review's ids. What is still open:

Nothing open.

Done 2026-12-14: S-20 (the kernel's bus is guarded by default; every module gets a bus scoped to its id with a token for its own events, outside code uses `Kernel::client_bus`), S-21 (commands reach only their target module; events stay broadcast), S-22 (module metadata and the XAI log encrypted at rest on an encrypted registry, except ids, actors and timestamps), S-23 (bundled modules echo `correlation_id`; `BusTool` matches by it and runs calls concurrently), S-30 (`WasmExecutor::call_json_async` / `call_i32_to_i32_async` on the blocking pool), S-25 (LLM healing sends an accessibility-tree outline instead of raw HTML; the healed selector must resolve to one element of the original target's role; password and one-time-code fields are never healed), S-26 (`navigate` refuses private, loopback, link-local and unique-local hosts, names resolving to them and a final URL after redirects; opt out with `with_private_hosts_allowed`), S-29 (`oxide-gen`: component schemas, CLI flags and subcommands that clash after conversion get a number and keep their wire names, `$ref`s follow the right type, clap's `help` is never taken; `SKILL.md` has a generated frontmatter description, marks spec text as untrusted and strips HTML, control and invisible characters, escapes Markdown and caps its length), S-24 (under mutual TLS the mesh `Hello` peer id must be a DNS or IP name of the client certificate; handshake and idle timeouts and a connection cap via `ConnectionLimits`, also on the bus bridge; the bridge works on a guarded kernel through a scoped bus), S-27 (MCP network transports check the `Host` header against loopback names, the bind host and `allow_host`; feature `tls` serves them over rustls), S-28 (`CliTool` sends flags in clap's kebab-case, `--pet-id`, as `oxide-gen` CLIs expect; `FlagCase::AsIs` keeps the old spelling).

Fixed after the 2026-12-14 review (bus, kernel, MCP server, mesh): plain module / XAI values on an encrypted registry are refused (one-off `StateRegistry::migrate_plain_rows()`); module ids may not contain `:` or start with `@`, so capability names are unambiguous; Streamable HTTP sessions expire when idle and the least recently used idle one is ended at the cap; a cancellation for a queued request skips it; the mesh peer id must match the certificate's spelling exactly.

The review's keep / freeze / cut proposal per crate is not decided yet.

## 3. Proof on real inputs

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| P-05 | Run the MCP server against the official MCP inspector (requirement-by-requirement check is done, see `docs/mcp-conformance.md`) | `oxide-mcp-server` | S |
| P-06 | Run `AnthropicClient` once against the real API (only a mock server so far) | `oxide-llm-orchestrator` | S |

Done 2026-12-14: P-01 (`scripts/real-specs.sh`, weekly `Real specs` workflow, `docs/real-specs.md`), P-02 (`protox` descriptor parsing), P-03 (MCP conformance pass, `docs/mcp-conformance.md`), P-04 (`docs/compress-benchmarks.md`), P-09 (form-urlencoded bodies with `a[b]` / `a[0]` keys and `multipart/form-data` bodies with file parts, in the IR, client and CLI; tested against a mock server, Stripe not yet regenerated), P-10 (GraphQL documents with schema-typed variables and a default selection set two object levels deep, checked against the schema with `apollo-parser` and against a mock server; no live server run).

Done 2026-12-15: P-08 (first full `Real specs` CI run: all 10 specs, GitHub REST included, generate and pass `cargo check` in under 4 minutes; see `docs/real-specs.md`), P-07 (`token_count` example measures with the `cl100k_base` and `o200k_base` BPE tokenizers: 85.0% saved on the default modes, slightly more than the chars/4 estimate; Claude's own tokenizer is not published; see `docs/compress-benchmarks.md`).

## 4. Gaps

Nothing open.

Done 2026-12-14: G-03 (Streamable HTTP transport, feature `streamable-http`; `notifications/cancelled` and `notifications/progress` on stdio and Streamable HTTP), G-01 (`AnthropicClient`), G-02 (`ChatMessage::tool_calls` / `tool_call_id`; `tool_use` / `tool_result` blocks for Anthropic, `tool_calls` / `role: "tool"` for OpenAI), G-04 (`strip_metadata` keeps placeholders such as `<service-name>`, `<host>` and `Vec<String>`; HTML, SVG and MathML elements and custom elements with attributes or a matching tag are still removed; `KNOWN_LOSSES` is empty).

## Not planned

- **R-26 `oxide-fed` (federated learning).** Dropped 2026-12-09: no use case, and it adds surface without fixing any weakness above.
- New crates, transports or adapters until sections 1 to 3 are closed.

## Manual / repo-settings tasks

| Item | Who |
|------|-----|
| Set `LIB_DEPS_PAT` secret in the `rust-oxide-lib` repo for CI | maintainer |

---

*Last updated: 2026-12-14.*
