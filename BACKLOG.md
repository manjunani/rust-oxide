# Rust Oxide — Open Backlog

What is still open. Feature history and definitions of done are in [`docs/ROADMAP.md`](./docs/ROADMAP.md).
Roadmap items R-02 to R-25 are implemented; R-26 (federated learning) is dropped.

The focus now is depth, not new features: make what exists true, safe and proven.

## 1. Repo health

| Id | Item | Effort |
|----|------|--------|
| H-02 | Close the Dependabot PRs made obsolete by the 2026-12-12 dependency bump; review the remaining major bumps (axum, scraper, chromiumoxide, thiserror, rand, rcgen, tokio-tungstenite) | S |
| H-05 | wasmtime is pinned to 48.0.x because 51 needs rustc 1.97; move up when the toolchain allows | S |
| H-06 | crates.io trusted publishing instead of the long-lived `CRATES_IO_TOKEN` | S |
| H-08 | Make `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` pass for every crate (fixed so far: `oxide-mcp-server`, `oxide-compress`, the `oxide-mesh` CRDT link) and add it to CI | S |
| H-09 | Remove the `oxide-browser-sh` profile folders that stay in the temp folder when Chrome still holds them at drop (close the browser first, then remove) | S |

Done 2026-12-12: H-01 (CI green), H-03 (release no longer uses `--no-verify` and fails on a real publish error), H-04 (CI job for feature flags). Done 2026-12-14: H-07 (`live-browser` tests compile and pass against a real Chrome).

## 2. Security: what is left

The 2026-12-12 hardening batch fixed the four high findings and most medium findings of the independent review in [`docs/reviews/2026-12-12-fit-review.md`](./docs/reviews/2026-12-12-fit-review.md); see `CHANGELOG.md`. Finding ids below are the review's ids. What is still open:

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| S-20 | Make the guarded bus the default: the bundled modules call plain `emit_event`, so on a guarded bus their replies are dropped. Give each module a token, then flip `Kernel::in_memory()` | all `*Module`s | M |
| S-21 | Bus delivery is broadcast: every subscriber reads every message. Add per-module routing | `oxide-k` | M |
| S-22 | Encrypt module metadata and the XAI log (today documented as plain text) | `oxide-k` | M |
| S-23 | Bundled modules should echo `correlation_id` so `BusTool` can stop serialising calls and a late reply can never be taken for the next call | all `*Module`s | S |
| S-24 | Bind the mesh peer id to the mTLS client certificate; add handshake and idle timeouts and a connection limit | `oxide-mesh` | S-M |
| S-25 | LLM healing: send the accessibility tree instead of raw HTML, check that the healed selector resolves to an element of the same role, never heal password fields | `oxide-browser-sh`, `oxide-llm-orchestrator` | M |
| S-26 | Browser `navigate`: block private and link-local hosts and check redirects | `oxide-browser-sh` | S-M |
| S-27 | MCP network transports: `Host` header check (DNS rebinding) and TLS | `oxide-mcp-server` | S |
| S-28 | `CliTool` flag names: generated CLIs use kebab-case (`--pet-id`) but the tool sends the schema key as is (`--pet_id`); confirm against a generated binary and fix | `oxide-mcp-server`, `oxide-gen` | S |
| S-29 | `oxide-gen`: two spec names that sanitise to the same identifier give a crate that does not compile; `SKILL.md` text from the spec is still read by agents (prompt injection through wording) | `oxide-gen` | S |
| S-30 | WASM calls are synchronous; offer an async entry point so a long guest call cannot block a runtime thread | `oxide-k` | S |

The review's keep / freeze / cut proposal per crate is not decided yet.

## 3. Proof on real inputs

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| P-08 | Run the `Real specs` workflow once; if GitHub REST fails or passes its 30-minute limit, mark it `known-failing` in `scripts/real-specs.sh` and in `docs/real-specs.md` | `oxide-gen` | S |
| P-09 | Non-JSON request bodies (form, multipart) are dropped from generated clients; this covers every Stripe operation | `oxide-gen` | M |
| P-10 | GraphQL clients send no selection set and use Rust type names as GraphQL types; check against a live GraphQL server | `oxide-gen` | M |
| P-05 | Run the MCP server against the official MCP inspector (requirement-by-requirement check is done, see `docs/mcp-conformance.md`) | `oxide-mcp-server` | S |
| P-06 | Run `AnthropicClient` once against the real API (only a mock server so far) | `oxide-llm-orchestrator` | S |
| P-07 | Measure `oxide-compress` with a real tokenizer instead of the character estimate | `oxide-compress` | S |

Done 2026-12-14: P-01 (`scripts/real-specs.sh`, weekly `Real specs` workflow, `docs/real-specs.md`), P-02 (`protox` descriptor parsing), P-03 (MCP conformance pass, `docs/mcp-conformance.md`), P-04 (`docs/compress-benchmarks.md`).

## 4. Gaps

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| G-02 | Send a tool result back to the model: `ChatMessage` has no tool-call id, so `AnthropicClient` cannot build a `tool_result` block | `oxide-llm-orchestrator` | S-M |
| G-03 | MCP: Streamable HTTP transport, cancellation and progress (see the gap list in `docs/mcp-conformance.md`) | `oxide-mcp-server` | M |
| G-04 | `oxide-compress::strip_metadata` removes angle-bracket placeholders such as `<service-name>` from plain text | `oxide-compress` | S |

Done 2026-12-14: G-01 (`AnthropicClient`).

## Not planned

- **R-26 `oxide-fed` (federated learning).** Dropped 2026-12-09: no use case, and it adds surface without fixing any weakness above.
- New crates, transports or adapters until sections 1 to 3 are closed.

## Manual / repo-settings tasks

| Item | Who |
|------|-----|
| Set `LIB_DEPS_PAT` secret in the `rust-oxide-lib` repo for CI | maintainer |

---

*Last updated: 2026-12-14.*
