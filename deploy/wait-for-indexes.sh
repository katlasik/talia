#!/usr/bin/env bash
# Waits until Firestore has built every index from firestore.indexes.json: deploy/wait-for-indexes.sh <project>
# Until then booking, the panel and sending messages fail, and the emulator used in tests does not notice.
set -euo pipefail

project=${1:?usage: deploy/wait-for-indexes.sh <project>}
limit=${INDEX_WAIT_SECONDS:-900}
wanted=$(jq '.indexes | length' "$(dirname "$0")/../firestore.indexes.json")

while true; do
  states=$(gcloud firestore indexes composite list --project="$project" --format='value(state)')
  ready=$(grep -cx READY <<<"$states" || true)
  total=$(grep -c . <<<"$states" || true)
  if ((ready >= wanted && ready == total)); then
    echo "All $ready indexes are ready."
    exit 0
  fi
  if ((SECONDS >= limit)); then
    echo "Only $ready of $wanted indexes are ready after $limit seconds." >&2
    exit 1
  fi
  echo "$ready of $wanted indexes are ready, waiting..."
  sleep "${INDEX_POLL_SECONDS:-10}"
done
