#!/usr/bin/env bash
# Refuse a release whose tag does not match the crates it would publish.
#
# Usage: scripts/check-release-version.sh <tag>   (for example v0.4.0)
#
# Checks that the tag is `v<version>` and that every crate cargo would
# publish (every workspace member whose `publish` is not false) has exactly
# that version. Prints the crates and exits non-zero on any mismatch.
set -euo pipefail

tag="${1:?usage: check-release-version.sh <tag>}"
if [[ ! "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?)$ ]]; then
  echo "error: tag '${tag}' is not v<major>.<minor>.<patch>" >&2
  exit 1
fi
want="${BASH_REMATCH[1]}"

# Workspace members that would be published, as "name version".
crates="$(cargo metadata --no-deps --format-version 1 \
  | jq -r '.workspace_members as $m
           | .packages[]
           | select(.id as $id | $m | index($id))
           | select(.publish != [])
           | "\(.name) \(.version)"' | sort)"

if [[ -z "${crates}" ]]; then
  echo "error: no publishable workspace crates found" >&2
  exit 1
fi

bad=0
while read -r name version; do
  if [[ "${version}" == "${want}" ]]; then
    echo "ok    ${name} ${version}"
  else
    echo "error: ${name} is ${version}, but the tag is ${tag}" >&2
    bad=1
  fi
done <<< "${crates}"
exit "${bad}"
