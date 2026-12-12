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
| H-07 | `tests/frame_and_spa.rs` in `oxide-browser-sh` does not compile with `--features live-browser` (calls `launch_headless` and `.frame`, which do not exist) | S |
| H-08 | `cargo doc` with `-D warnings` fails on a few intra-doc links (`oxide-mcp-server/src/lib.rs`, `oxide-mesh/src/crdt.rs`) | S |

Done 2026-12-12: H-01 (CI green), H-03 (release no longer uses `--no-verify` and fails on a real publish error), H-04 (CI job for feature flags).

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
| P-01 | CI job that runs `oxide-gen` on 5 to 10 large public specs and `cargo check`s the output | `oxide-gen` | M |
| P-02 | Replace the hand-written proto parser with descriptor-based parsing (`protox` or `prost-build`) | `oxide-gen` | M |
| P-03 | Run the MCP server against the official MCP inspector / conformance checks | `oxide-mcp-server` | S |
| P-04 | Publish before/after token counts for `oxide-compress` on sample pages | `oxide-compress` | S |

## 4. Gaps

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| G-01 | Native Anthropic Messages API client behind the existing `LlmClient` trait | `oxide-llm-orchestrator` | M |

## Not planned

- **R-26 `oxide-fed` (federated learning).** Dropped 2026-12-09: no use case, and it adds surface without fixing any weakness above.
- New crates, transports or adapters until sections 1 to 3 are closed.

## Manual / repo-settings tasks

| Item | Who |
|------|-----|
| Set `LIB_DEPS_PAT` secret in the `rust-oxide-lib` repo for CI | maintainer |

---

*Last updated: 2026-12-12.*
