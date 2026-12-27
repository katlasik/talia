#!/usr/bin/env bash
# Checks that a deployed site answers: deploy/smoke.sh https://example.web.app
# A fresh deploy can take a moment, so it keeps trying for up to 60 seconds.
set -euo pipefail

base=${1:?usage: deploy/smoke.sh <base-url>}
base=${base%/}
failure=""
body=$(mktemp)
trap 'rm -f "$body"' EXIT

# expect <status> <method> <path> [jq condition on the JSON answer]
expect() {
  local status
  status=$(curl -s -o "$body" -w '%{http_code}' --max-time 15 -X "$2" -H 'Content-Length: 0' "$base$3") || true
  if [[ $status != "$1" ]]; then
    failure="$2 $3: expected $1, got $status"
    return 1
  fi
  if [[ -n ${4:-} ]] && ! jq -e "$4" "$body" >/dev/null 2>&1; then
    failure="$2 $3: unexpected answer"
    return 1
  fi
}

healthy() {
  expect 200 GET /api/health || return 1
  if [[ $(<"$body") != ok ]]; then
    failure="GET /api/health: unexpected answer"
    return 1
  fi
}

all() {
  expect 200 GET / &&
    healthy &&
    expect 200 GET '/api/availability?service=pierwsza-konsultacja&mode=online' '.days | type == "array"' &&
    expect 401 GET /api/admin/hours &&
    expect 401 POST /api/internal/send-due
}

until all; do
  if ((SECONDS >= 60)); then
    echo "FAIL $base: $failure" >&2
    exit 1
  fi
  sleep 3
done
echo "PASS $base"
