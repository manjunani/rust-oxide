# Rust Oxide — Open Backlog

What is still open. Feature history and definitions of done are in [`docs/ROADMAP.md`](./docs/ROADMAP.md).
Roadmap items R-02 to R-25 are implemented; R-26 (federated learning) is dropped.

The focus now is depth, not new features: make what exists true, safe and proven.

## 1. Repo health

| Id | Item | Effort |
|----|------|--------|
| H-01 | Get CI green on `main` again (check, clippy, test and audit jobs have failed since 2026-05-22) | S-M |
| H-02 | Merge or close the open Dependabot PRs once CI is green | S |
| H-03 | Release workflow: drop `--no-verify`, fail the job on a real publish error (skip only "already published") | S |

## 2. Security gaps (docs now state these; the code still has them)

| Id | Item | Crate | Effort |
|----|------|-------|--------|
| S-01 | Derive the registry key with a salted KDF (Argon2 or HKDF) instead of plain SHA-256 | `oxide-k` | S |
| S-02 | Encrypt module metadata and the XAI log, or document why not | `oxide-k` | M |
| S-03 | Make capability checks the default on the bus; unguarded publish becomes an explicit opt-out | `oxide-k` | M |
| S-04 | `CliTool`: environment allowlist and working-directory restriction; document that there is no OS sandbox | `oxide-mcp-server` | M |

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

*Last updated: 2026-12-09.*
