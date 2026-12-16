# Lean toolset: token budget

`oxide-toolset` serves a generated API as three MCP tools (`search_tools`,
`describe_tool`, `call_tool`) instead of one tool per operation. This page
records what that saves on a real spec.

## GitHub REST API

- Spec: `github/rest-api-description` at commit `0c949b6`
  (`descriptions/api.github.com/api.github.com.json`, the same pin as
  `scripts/real-specs.sh`), generated with `oxide-gen` on 2026-12-15.
- Tools: 1,295 operations.
- Measured: the JSON `tools/list` reply an MCP server sends, counted with
  `tiktoken-rs` (`examples/token_budget.rs`).

| `tools/list` | o200k_base | cl100k_base | bytes |
|---|---:|---:|---:|
| Every operation as a tool | 188,864 | 182,969 | 861,610 |
| Lean toolset (3 tools) | 312 | 300 | 1,366 |

One lookup costs extra turns instead: for "list issues for a repository" the
`search_tools` reply was 175 tokens and the `describe_tool` reply for the top
match was 706 tokens, so the lean list plus one search and one describe came
to 1,193 tokens.

Top search result for sample queries (BM25 over names, descriptions and
parameter names, with a bonus for matching the whole tool name):

| Query | Top result | Expected tool's rank |
|---|---|---:|
| list issues for a repository | `issues_list_for_repo` | 1 |
| create a pull request | `pulls_create` | 1 |
| get the authenticated user | `users_get_authenticated` | 1 |
| delete a branch protection rule | `repos_delete_branch_protection` | 1 |
| search code | `search_code` | 1 |
| list workflow runs | `actions_list_workflow_runs` | 1 |
| star a repository | `gists_star` | 2 (`activity_star_repo_for_authenticated_user`) |

Reproduce:

```bash
./target/debug/oxide-gen --spec api.github.com.json --output /tmp/gh/github
cargo run -p oxide-toolset --example token_budget -- /tmp/gh/github/mcp.json "list issues for a repository"
```

Limits: search is keyword-based (no embeddings), so a query in words the
API's descriptions don't use can miss. The agent pays one or two extra tool
calls per new operation; for an API with a handful of operations, serving
them directly with `oxide-mcp-server --tools-dir` is simpler.
