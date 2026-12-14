# MCP conformance of `oxide-mcp-server`

Checked on 2026-12-12 (backlog item P-03). This page records what was
compared with the Model Context Protocol specification, what was changed, and
what is still missing. It only lists results that were observed.

## Specification revisions read

Read on 2026-12-12 from <https://modelcontextprotocol.io/specification/>:

| Revision | Status on that date | Pages read |
|---|---|---|
| `2026-07-28` | current | overview, base protocol (messages, error codes, `_meta`), versioning and compatibility, `server/discover`, stdio transport, tools, pagination, caching, subscriptions, key changes |
| `2025-11-25` | final | lifecycle, ping, key changes |
| `2025-06-18` | final | key changes only |
| `2025-03-26`, `2024-11-05` | final | not re-read; their rules are taken from the later change lists (batching exists only in `2025-03-26`; the HTTP+SSE transport belongs to `2024-11-05`) |

Not read: the Streamable HTTP transport page, authorization, resources,
prompts, sampling, elicitation, tasks, cancellation and progress pages.

The main finding: `2026-07-28` removed the `initialize` handshake. A request
now carries its protocol version in `params._meta`, and servers must answer
`server/discover`. Revisions up to `2025-11-25` use the handshake. The server
now serves both on the same channel.

## What the server speaks now

- **Handshake revisions** `2025-11-25`, `2025-06-18`, `2025-03-26`,
  `2024-11-05`. `initialize` answers with the revision the client asked for
  when it is one of these four, otherwise with `2025-11-25`.
- **Per-request revision** `2026-07-28`. A request whose `params._meta` has
  `io.modelcontextprotocol/protocolVersion` is served under it.
- Tools only. Capabilities are `{"tools": {"listChanged": false}}`.

## How it was checked

1. **Code reading** of `crates/oxide-mcp-server/src/` against the pages above.
2. **Automated sessions**: `crates/oxide-mcp-server/tests/conformance.rs`
   drives the stdio loop (`McpServer::run_io`) over in-memory pipes with three
   test tools. 8 tests, all pass.
3. **Scripted stdio session against the built programs**: 12 JSON-RPC lines
   piped into `target/debug/oxide-mcp-server` (empty registry) and into
   `target/debug/examples/stdio_demo` (tools `echo` and `fail`). Both wrote 11
   lines to stdout (the notification got no reply), every line parsed as
   JSON, stderr was empty, and both exited with status 0 when stdin closed.
4. **Official inspector: not run.** `npx @modelcontextprotocol/inspector` is
   not in the local npm cache, and running it means downloading and executing
   a package, which was left to the owner. To run it:
   `npx @modelcontextprotocol/inspector --cli target/debug/examples/stdio_demo --method tools/list`
   (and `--method tools/call --tool-name echo --tool-arg message=hi`).

The behaviour before this change was established by code reading and by the
existing unit tests, not by running the old binary.

## Requirements

Status: **conforms** (already right), **fixed** (wrong before, changed here),
**gap** (not met). "Check" names the methods above.

### JSON-RPC and messages

| Requirement | Status | Check |
|---|---|---|
| Text that is not JSON gets `-32700` with a `null` id | conforms | 2, 3 |
| JSON that is not a valid request (wrong `jsonrpc`, no `method`, empty batch, not an object) gets `-32600`. Before: reported as `-32700` | fixed | 2 |
| Request ids are a string or an integer, never `null`. Before: a `null` id was treated as a notification and a fractional id as a parse error; both now get `-32600` | fixed | 2 |
| A notification gets no response | conforms | 2, 3 |
| A request method sent as a notification is not run. Before: `tools/call` without an id ran the tool and dropped the result | fixed | 2 |
| A response sent by the client is ignored. Before: answered with an error | fixed | 2 |
| Unknown method gets `-32601` | conforms | 2, 3 |
| `params` that is not an object gets `-32602` | fixed | 2 |
| Batches (JSON arrays): required in `2025-03-26`, removed in `2025-06-18`. Before: a parse error. Now answered as a batch in every revision, which is more lenient than `2025-06-18` and later ask for | fixed | 2 |

### Lifecycle and versions

| Requirement | Status | Check |
|---|---|---|
| `initialize` answers the requested revision if supported, otherwise another supported one. Before: always `2024-11-05`, whatever was asked | fixed | 2, 3 |
| `initialize` result has `protocolVersion`, `capabilities`, `serverInfo` | conforms | 2, 3 |
| `notifications/initialized` is accepted without a reply | conforms | 2, 3 |
| `ping` returns an empty result `{}`. Before: `{"pong": true}` | fixed | 2, 3 |
| `2026-07-28`: `server/discover` returns `supportedVersions`, `capabilities`, server identity, `ttlMs`, `cacheScope` | fixed (new) | 2, 3 |
| `2026-07-28`: a request with an unsupported version gets `-32022` with `data.supported` and `data.requested` | fixed (new) | 2, 3 |
| `2026-07-28`: a request without the required `_meta` fields gets `-32602` (applies to `server/discover`, and to requests that send a version but no client capabilities) | fixed (new) | 2 |
| `2026-07-28`: every result has `resultType`; results carry the server identity in `_meta` | fixed (new) | 2, 3 |
| `2026-07-28`: `ping` no longer exists (`-32601`) | fixed (new) | 2 |
| `2026-07-28`: `subscriptions/listen` is acknowledged with an empty set, because the server has no change notifications; the request then stays open | fixed (new) | 2 |
| Requests before `initialize` are refused | gap (the server keeps no connection state and answers them; the spec puts this duty on the client) | 1 |

### Tools

| Requirement | Status | Check |
|---|---|---|
| `tools/list` returns `tools`, each with `name`, `description` and an `inputSchema` of type `object` | conforms | 2, 3 |
| `tools/list` order is stable (sorted by name) | conforms | 1, 2 |
| `tools/list` pagination: the list is one page and no `nextCursor` is sent; a cursor the server did not issue gets `-32602`. Before: the cursor was ignored | fixed | 2 |
| `2026-07-28`: `tools/list` has `ttlMs` (0) and `cacheScope` (`public`) | fixed (new) | 2 |
| `tools/call` result has `content` (one text block with the JSON) and `isError: false` | conforms | 2, 3 |
| A tool that fails returns a result with `isError: true` and the message as text. Before: JSON-RPC error `-32000` | fixed | 2, 3 |
| Unknown tool gets `-32602`. Before: `-32601` | fixed | 2, 3 |
| `tools/call` without a `name` gets `-32602` | conforms | 2 |
| `tools/call` with `arguments` that is not an object gets `-32602`. Before: passed to the tool as it was | fixed | 2 |
| `structuredContent` is an object before `2026-07-28`. Before: sent for any value. Now left out for non-object output on handshake revisions | fixed | 2 |

### stdio transport

| Requirement | Status | Check |
|---|---|---|
| One JSON message per line, no line breaks inside a message | conforms | 2, 3 |
| Nothing but protocol messages on stdout; logs go to stderr | conforms | 1, 3 |
| The server exits when stdin closes | conforms | 3 |

## Known gaps

- **Streamable HTTP transport: not implemented.** The `sse` feature is the
  old HTTP+SSE transport of `2024-11-05`, deprecated since `2025-03-26`. The
  `websocket` feature is not a transport the specification defines. Neither
  was checked against a specification page in this pass, and neither sends or
  checks the `MCP-Protocol-Version` header.
- **Authorization (OAuth): not implemented.** The network transports have an
  optional static bearer token only.
- **Resources, prompts, completion, logging, sampling, roots, elicitation,
  tasks: not implemented.** Their methods get `-32601`.
- **Cancellation and progress: not implemented.** `notifications/cancelled`
  is read and ignored. The stdio loop handles one line at a time, so a
  cancellation (or any other request) is only read after the running tool
  call ends. Tool calls end by their own timeout.
- **Tool list changes** are not announced (`listChanged` is false).
- **Tool metadata**: no `title`, `outputSchema`, `annotations` or `icons`.
  Tool names are not checked against the naming advice (1 to 128 characters
  from `A-Z a-z 0-9 _ - .`).
- **Input schemas** carry only `type`, `properties` and `required`. Arguments
  are not validated against the schema by the server; `CliTool` only refuses
  keys the schema does not declare.
- **Multi round-trip requests** (`input_required` results) are never used.
- **`initialize` is lenient**: a missing `protocolVersion` is answered with
  `2025-11-25` instead of an error.
- **Client behaviour is not tracked**: the server does not remember the
  negotiated revision, so a handshake client gets the same answers whichever
  of the four revisions it negotiated.
- A stdin line that is not valid UTF-8 ends the stdio loop with an error
  (code reading only, not run).
- The `oxide-mcp-server` binary starts with no tools and has no way to load
  any; tools are added by embedding the library (see
  `crates/oxide-mcp-server/examples/stdio_demo.rs`).

## Not verified

- No official client or the inspector was run against the server. The
  `2026-07-28` behaviour in particular was written from the specification
  text and checked only with the scripted sessions above.
- The SSE and WebSocket transports were not driven in this pass beyond the
  crate's existing tests.
