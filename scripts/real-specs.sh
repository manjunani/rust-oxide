#!/usr/bin/env bash
# Prove `oxide-gen` on real public API specs (backlog item P-01).
#
# For every spec below: download it (pinned to a commit), run the generator,
# then `cargo check` the generated crate. Prints a pass/fail table and exits
# non-zero if a spec that must pass fails.
#
# Downloaded specs are untrusted data: they are only ever passed to the
# generator as input files, never executed or sourced.
#
# Environment:
#   REAL_SPECS_WORK_DIR  where downloads and generated crates go
#                        (default: a new temp dir, removed on exit)
#   CARGO_TARGET_DIR     one shared build dir for the generator and every
#                        generated crate (default: $REAL_SPECS_WORK_DIR/target)
#   REAL_SPECS_JOBS      parallel rustc jobs per build (default: 2)
#   REAL_SPECS_TIMEOUT   seconds allowed for one `cargo check` (default: 1800);
#                        needs the `timeout` command, otherwise no limit
#
# Specs are built one at a time, at the lowest CPU priority, so a run does
# not take over the machine. The largest crates (Stripe, GitHub) still take
# many minutes each.
#
# Results as last observed are recorded in docs/real-specs.md.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIXTURES="${REPO_ROOT}/crates/oxide-gen/tests/fixtures"

if [[ -n "${REAL_SPECS_WORK_DIR:-}" ]]; then
  WORK="${REAL_SPECS_WORK_DIR}"
  mkdir -p "${WORK}"
else
  WORK="$(mktemp -d "${TMPDIR:-/tmp}/oxide-real-specs.XXXXXX")"
  trap 'rm -rf "${WORK}"' EXIT
fi
SPECS="${WORK}/specs"
OUT="${WORK}/out"
LOGS="${WORK}/logs"
mkdir -p "${SPECS}" "${OUT}" "${LOGS}"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${WORK}/target}"
JOBS="${REAL_SPECS_JOBS:-2}"
CHECK_TIMEOUT="${REAL_SPECS_TIMEOUT:-1800}"

# Prefix for every build: lowest priority, plus a time limit where the
# `timeout` command exists (GNU coreutils; not on stock macOS).
LIMITED=(nice -n 19)
if command -v timeout >/dev/null 2>&1; then
  LIMITED+=(timeout "${CHECK_TIMEOUT}")
fi

# Pinned commits of the repositories the specs come from.
PETSTORE_REF="5cb909fc7780bc708151bce0014939acba8b212a"   # swagger-api/swagger-petstore
GITHUB_REST_REF="0c949b6ae5e662b4f8bbb697f0a73bb543e400fc" # github/rest-api-description
STRIPE_REF="7d19ec6c85c678e9f812b7188cea3fc5fe79970e"      # stripe/openapi
TWILIO_REF="67eef840d6932e4cb5f6f43db59cda2bbfcd82bf"      # twilio/twilio-oai
GITHUB_GQL_REF="35101cbbe5e9d8aaf38d8436a0d2db11c8e93c9e"  # octokit/graphql-schema
GOOGLEAPIS_REF="b958589b4265234f5052c120077ca729f9e372e7"  # googleapis/googleapis
RAW="https://raw.githubusercontent.com"

# The googleapis specs import these files; the well-known
# `google/protobuf/*.proto` files are built into the generator.
GOOGLEAPIS_FILES=(
  "google/pubsub/v1/pubsub.proto"
  "google/pubsub/v1/schema.proto"
  "google/longrunning/operations.proto"
  "google/rpc/status.proto"
  "google/api/annotations.proto"
  "google/api/client.proto"
  "google/api/field_behavior.proto"
  "google/api/http.proto"
  "google/api/launch_stage.proto"
  "google/api/resource.proto"
)

fetch() {
  local url="$1" dest="$2"
  mkdir -p "$(dirname "${dest}")"
  curl --fail --location --silent --show-error --retry 3 --output "${dest}" "${url}"
}

RESULT_NAMES=()
RESULT_GENERATE=()
RESULT_CHECK=()
RESULT_REQUIRED=()
FAILED=0

# run_spec NAME REQUIRED SPEC_PATH [extra oxide-gen args...]
#   REQUIRED is "must-pass" or "known-failing".
run_spec() {
  local name="$1" required="$2" spec="$3"
  shift 3
  local crate_dir="${OUT}/${name}"
  local generate="FAIL" check="skipped"

  rm -rf "${crate_dir}"
  echo "==> ${name}: generate"
  if nice -n 19 cargo run --quiet --jobs "${JOBS}" \
    --manifest-path "${REPO_ROOT}/Cargo.toml" -p oxide-gen -- \
    --spec "${spec}" --output "${crate_dir}" --name "${name}" "$@" \
    >"${LOGS}/${name}.generate.log" 2>&1; then
    generate="ok"
    echo "==> ${name}: cargo check"
    local status=0
    "${LIMITED[@]}" cargo check --quiet --jobs "${JOBS}" \
      --manifest-path "${crate_dir}/Cargo.toml" \
      >"${LOGS}/${name}.check.log" 2>&1 || status=$?
    if [[ "${status}" -eq 0 ]]; then
      check="ok"
    elif [[ "${status}" -eq 124 ]]; then
      check="TIMEOUT"
      echo "${name}: cargo check did not finish in ${CHECK_TIMEOUT}s"
    else
      check="FAIL"
      tail -n 30 "${LOGS}/${name}.check.log" || true
    fi
  else
    tail -n 30 "${LOGS}/${name}.generate.log" || true
  fi

  RESULT_NAMES+=("${name}")
  RESULT_GENERATE+=("${generate}")
  RESULT_CHECK+=("${check}")
  RESULT_REQUIRED+=("${required}")
  if [[ "${required}" == "must-pass" && ( "${generate}" != "ok" || "${check}" != "ok" ) ]]; then
    FAILED=1
  fi
  # A generated crate's sources are small; its build output lives in the
  # shared target dir.
  return 0
}

echo "==> downloading specs into ${SPECS}"
fetch "${RAW}/swagger-api/swagger-petstore/${PETSTORE_REF}/src/main/resources/openapi.yaml" \
  "${SPECS}/petstore/openapi.yaml"
fetch "${RAW}/github/rest-api-description/${GITHUB_REST_REF}/descriptions/api.github.com/api.github.com.json" \
  "${SPECS}/github-rest/api.github.com.json"
fetch "${RAW}/stripe/openapi/${STRIPE_REF}/openapi/spec3.json" \
  "${SPECS}/stripe/spec3.json"
fetch "${RAW}/twilio/twilio-oai/${TWILIO_REF}/spec/json/twilio_api_v2010.json" \
  "${SPECS}/twilio/twilio_api_v2010.json"
fetch "${RAW}/octokit/graphql-schema/${GITHUB_GQL_REF}/schema.graphql" \
  "${SPECS}/github-graphql/schema.graphql"
for file in "${GOOGLEAPIS_FILES[@]}"; do
  fetch "${RAW}/googleapis/googleapis/${GOOGLEAPIS_REF}/${file}" "${SPECS}/googleapis/${file}"
done

echo "==> building oxide-gen"
nice -n 19 cargo build --quiet --jobs "${JOBS}" \
  --manifest-path "${REPO_ROOT}/Cargo.toml" -p oxide-gen

# --- Public specs ----------------------------------------------------------
run_spec real_petstore must-pass "${SPECS}/petstore/openapi.yaml"
run_spec real_twilio must-pass "${SPECS}/twilio/twilio_api_v2010.json"
run_spec real_stripe must-pass "${SPECS}/stripe/spec3.json"
run_spec real_github_rest must-pass "${SPECS}/github-rest/api.github.com.json"
run_spec real_github_graphql must-pass "${SPECS}/github-graphql/schema.graphql"
run_spec real_pubsub must-pass "${SPECS}/googleapis/google/pubsub/v1/pubsub.proto" \
  --proto-include "${SPECS}/googleapis"
run_spec real_longrunning must-pass "${SPECS}/googleapis/google/longrunning/operations.proto" \
  --proto-include "${SPECS}/googleapis"

# --- Repository fixtures that only a real build can prove -------------------
# (oneof, map, nested types, imports, proto2, Rust keywords as names)
run_spec fixture_shapes must-pass "${FIXTURES}/shapes.proto"
run_spec fixture_legacy_proto2 must-pass "${FIXTURES}/legacy.proto"
run_spec fixture_keywords must-pass "${FIXTURES}/keywords.proto"

# A spec that still fails after reasonable effort goes here as
# `known-failing` (with the reason) so it stays visible in the table without
# failing the run. There is none at the moment.

echo
printf '%-24s %-10s %-12s %s\n' "SPEC" "GENERATE" "CARGO CHECK" "REQUIRED"
printf '%-24s %-10s %-12s %s\n' "----" "--------" "-----------" "--------"
for i in "${!RESULT_NAMES[@]}"; do
  printf '%-24s %-10s %-12s %s\n' \
    "${RESULT_NAMES[$i]}" "${RESULT_GENERATE[$i]}" "${RESULT_CHECK[$i]}" "${RESULT_REQUIRED[$i]}"
done
echo

if [[ "${FAILED}" -ne 0 ]]; then
  echo "real-specs: FAILED (logs in ${LOGS})"
  exit 1
fi
echo "real-specs: all required specs passed"
