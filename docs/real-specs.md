# oxide-gen on real public specs

`oxide-gen` is run on large public API specs and every generated crate is
type-checked with `cargo check`. This page records what was observed. It
proves that the generated crates compile. It does not prove that the
generated clients make correct calls against the live services; nothing here
talks to a real API.

## How to run

```bash
bash scripts/real-specs.sh
```

The script downloads each spec from a URL pinned to a commit, runs
`cargo run -p oxide-gen` on it, runs `cargo check` on the generated crate,
prints a pass/fail table and exits non-zero if a required spec fails. All
builds share one `CARGO_TARGET_DIR`.

- `REAL_SPECS_WORK_DIR`: where downloads, generated crates and logs go.
  Default: a new temp directory that is removed on exit.
- `CARGO_TARGET_DIR`: the shared build directory. Default:
  `$REAL_SPECS_WORK_DIR/target`.

- `REAL_SPECS_JOBS`: parallel `rustc` jobs per build. Default: 2.
- `REAL_SPECS_TIMEOUT`: seconds allowed for one `cargo check`. Default: 1800.
  Applied only where the `timeout` command exists (not on stock macOS).

Specs are built one at a time at the lowest CPU priority (`nice -n 19`).
Needs network access, `curl` and a Rust toolchain. No `protoc` is needed.

The run is heavy and is meant for CI, not a laptop: the Stripe, GitHub REST
and GitHub GraphQL crates are 25,000 to 60,000 lines each. On the
development Mac one `cargo check` of each took several minutes, and the
final GitHub REST crate was stopped after 21 minutes without finishing.

CI: `.github/workflows/real-specs.yml` runs the script on manual dispatch and
once a week. It does not run on pushes or pull requests.

## Results

### CI run, 2026-12-15

The first full run of the `Real specs` workflow
([run 49476490378](https://github.com/manjunani/rust-oxide/actions/runs/49476490378),
`ubuntu-latest`, stable Rust, commit `32a6763` on `main`) passed every
required spec, with the generator that includes form bodies, GraphQL
documents and `$ref` resolution. The script's summary table, copied without
edits:

```text
SPEC                     GENERATE   CARGO CHECK  REQUIRED
----                     --------   -----------  --------
real_petstore            ok         ok           must-pass
real_twilio              ok         ok           must-pass
real_stripe              ok         ok           must-pass
real_github_rest         ok         ok           must-pass
real_github_graphql      ok         ok           must-pass
real_pubsub              ok         ok           must-pass
real_longrunning         ok         ok           must-pass
fixture_shapes           ok         ok           must-pass
fixture_legacy_proto2    ok         ok           must-pass
fixture_keywords         ok         ok           must-pass

real-specs: all required specs passed
```

Time per spec (generate plus `cargo check`, from the log timestamps):
Petstore 15 s, Twilio 7 s, Stripe 42 s, GitHub REST 70 s, GitHub GraphQL
29 s, Pub/Sub 18 s, long-running operations 5 s, each fixture about 1 s. The
whole job took under 4 minutes, well inside the 30-minute budget, so GitHub
REST stays `must-pass`. This settles notes 1 and 2 below: every crate in the
table now compiles with the final generator, including the regenerated Stripe
and Twilio crates with form bodies.

### Local runs, 2026-12-14

Observed on 2026-12-14, macOS (Apple silicon), Rust 1.95.0. Commits are the
ones pinned in `scripts/real-specs.sh`.

| Spec | Kind | Size | Generated | `cargo check` | Generated crate |
|---|---|---|---|---|---|
| Swagger Petstore v3 (`swagger-api/swagger-petstore`) | OpenAPI 3.0 | 23 KB | yes | pass | 19 operations, 6 structs |
| Twilio API v2010 (`twilio/twilio-oai`) | OpenAPI 3.0 | 1.9 MB | yes | pass | 197 operations, 83 structs, 67 enums |
| Stripe (`stripe/openapi`, `spec3.json`) | OpenAPI 3.0 | 8.3 MB | yes | pass | 612 operations, 1,534 structs |
| GitHub REST (`github/rest-api-description`) | OpenAPI 3.0 | 14.6 MB | yes | not finished locally (see note 1) | 1,295 operations, 904 structs, 28 enums |
| GitHub GraphQL schema (`octokit/graphql-schema`) | GraphQL SDL | 1.5 MB | yes | pass (see note 2) | 317 operations, 1,532 structs, 273 enums |
| Google Pub/Sub (`googleapis`, `google/pubsub/v1/pubsub.proto`) | proto3, 9 imports | 122 KB | yes | pass (see note 2) | 25 RPCs, 108 message and enum types |
| Google long-running operations (`googleapis`, `google/longrunning/operations.proto`) | proto3, imports | 11 KB | yes | pass (see note 2) | 5 RPCs, 12 types |

The script also builds three fixtures from `crates/oxide-gen/tests/fixtures/`
that only a real build can prove: `shapes.proto` (oneof, map, nested types,
an import, well-known types, all four streaming modes), `legacy.proto`
(proto2 with a group and an extension) and `keywords.proto` (Rust keywords
and names such as `Option`, `Client`, `Self` as protobuf names). All three
generated and passed `cargo check` when built by hand (same caveat as note
2).

Notes on how each result was observed:

1. GitHub REST: generated; `cargo check` was not finished locally after 21
   minutes (the crate is too large for a laptop run) and is left to the CI
   workflow. An earlier build of the generator, from before `$ref`
   parameters, request bodies and responses were resolved, produced a
   smaller GitHub crate that passed `cargo check` in about 5 minutes. The
   crate from the final generator is **not verified** to compile.
2. These passed `cargo check` when the same generator command the script
   uses was run by hand, before the last two generator changes (`$ref`
   resolution, which only affects OpenAPI, and a fix for spec types named
   `Option`, `Vec` or `Box`). They were not rebuilt afterwards.

Petstore, Twilio and Stripe passed inside a run of `scripts/real-specs.sh`
with the final generator. The one local run was stopped during the GitHub
REST check; the CI run above is the first complete run.

No spec is known to fail, so the script has no `known-failing` entries.
If a spec starts failing or timing out in the weekly run, move it to
`known-failing` in the script with the reason and record it here.

## What was skipped or fell back

These are per kind; the numbers are from the specs above.

**OpenAPI**

- Request bodies that are not JSON were left out of the generated method in
  the runs above: every one of Stripe's 612 operations (Stripe takes
  form-encoded bodies), 62 of Twilio's 197 and 2 of GitHub's 1,295. Since
  2026-12-14 form bodies (`application/x-www-form-urlencoded`, nested values
  as `a[b]` and `a[0]`) and `multipart/form-data` bodies are sent; only raw
  binary and other media types are still left out. This was tested with
  small fixtures against a mock server (`crates/oxide-gen/tests/generated_crates.rs`);
  the Stripe and Twilio crates regenerated with it pass `cargo check` in the
  2026-12-15 CI run, but no request was sent to the real Stripe or Twilio
  API.
- `oneOf`, `anyOf`, `allOf` and inline (unnamed) object schemas become
  `serde_json::Value`. Counted as struct fields typed `serde_json::Value`:
  952 in Stripe, 604 in GitHub REST, 41 in Twilio.
- A response without a JSON schema gives a method that returns
  `serde_json::Value` (150 methods in Stripe, 508 in GitHub REST, 93 in
  Twilio, 6 in Petstore).
- A `$ref` to a schema that does not exist becomes `serde_json::Value`.
- Query, header and path parameters that are lists, enums or objects are
  turned into text through `serde_json` (a list repeats the query key; in a
  header or path the items are joined with commas). The OpenAPI `style` and
  `explode` settings are not read.
- Names that clash after conversion to Rust get a number (since 2026-12-14
  also component schemas such as `Pet` and `pet`, whose `$ref`s follow the
  right one, CLI flags such as `type` and `type_`, and anything that would
  take clap's `help`): parameters
  (`StartTime`, `StartTime<`, `StartTime>` in Twilio become `start_time`,
  `start_time_2`, `start_time_3`), struct fields (`+1` and `-1` in GitHub),
  operations, types and enum variants. A parameter named like a local
  variable of the generated method (`url`, `req`, `query`, ...) is renamed
  the same way; the name sent to the server does not change.
- OpenAPI 2.0 (Swagger) and 3.1 documents are not supported; none is in the
  list.

**GraphQL**

- Interfaces (50 in the GitHub schema) become structs with the shared fields;
  which concrete type a value has is not represented.
- Unions (49) and custom scalars (14) become `serde_json::Value` aliases.
- Fields on a reference cycle (`User` → `Repository` → `User`) are boxed.
- Directives and type extensions are ignored. A `schema` block is read for
  the names of the root types (since 2026-12-14).
- In the runs above the generated query text asked for the top-level field
  only (no selection set) and wrote Rust type names where GraphQL type names
  belong. Since 2026-12-14 each operation sends a full document: variables
  with their schema types (`$id: ID!`, `$ids: [ID!]!`) and a default
  selection set of scalar and enum fields, two object levels deep, skipping
  fields with required arguments. The documents are checked against the
  schema with `apollo-parser` in `crates/oxide-gen/tests/graphql_documents.rs`
  and the generated client against a mock server; they have not been sent to
  a live GraphQL server. The GitHub GraphQL crate regenerated with them
  passes `cargo check` in the 2026-12-15 CI run. Object-typed fields are `Option` in
  the generated structs, because a default selection can leave them out.

**Protocol Buffers**

- `oneof`: each member is an optional field in the IR. The compiled `prost`
  types in the generated crate keep the real `oneof` enum.
- Nested types are flattened in the IR (`PubsubMessage.AttributesEntry`
  style names such as `OrderLine`) and re-exported under that name.
- Custom options (`google.api.http`, resource annotations) and proto2
  extensions are not represented.
- The generated types derive `serde` traits, including the well-known types
  (`Timestamp`, `Duration`, `Struct`). Their JSON form is the plain field
  layout, not the canonical protobuf JSON mapping.
