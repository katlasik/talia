#!/usr/bin/env bash
# PreToolUse hook on Bash: checks before Claude's work leaves the machine. Exit 2 blocks the command and shows
# Claude why, so it fixes the problem and runs the command again.
#
#   git push      `make lint`, and the API tests that need no database
#   gh pr ready   first a cleanup pass over the whole PR (asked once per branch), then `make lint` and `make test`
set -u
root="${CLAUDE_PROJECT_DIR:-$(cd "$(dirname "$0")/../.." && pwd)}"
command=$(jq -r '.tool_input.command // empty')

pushes=false
readies=false
[[ "$command" =~ (^|[^[:alnum:]_-])git[[:space:]]+push([[:space:]]|$) ]] && pushes=true
[[ "$command" =~ (^|[^[:alnum:]_-])gh[[:space:]]+pr[[:space:]]+ready([[:space:]]|$) ]] && readies=true
$pushes || $readies || exit 0

cd "$root" || exit 0

block() {
  printf '%s\n' "$@" >&2
  exit 2
}

failures=""
run() {
  local out
  if ! out=$("$@" 2>&1); then
    failures+="== $* failed ==
$(tail -n 60 <<< "$out")

"
  fi
}

if $readies; then
  marker="$(git rev-parse --git-dir)/claude-cleanup-$(git rev-parse --abbrev-ref HEAD | tr / -)"
  if [ ! -f "$marker" ]; then
    touch "$marker"
    block "Before this PR is marked ready, do a cleanup pass over the whole PR. Read \`git diff origin/main...HEAD\` and" \
      "remove what the PR made unnecessary: unused code, CSS, texts, files, dependencies and README sections; comments" \
      "the change made wrong; leftover debug output. Stay within code the PR changes. Commit and push the cleanup if" \
      "there is any, then run \`gh pr ready\` again: it will then run all the checks."
  fi
  if ! curl -fs -o /dev/null http://localhost:8085/; then
    block "The Firestore emulator isn't running on localhost:8085, so the API tests can't run. Start it with" \
      "\`make services\` and run \`gh pr ready\` again."
  fi
fi

[ -d web/node_modules ] || run npm --prefix web ci --silent
run make lint
if $readies; then
  run make test
else
  run cargo test --quiet --manifest-path api/Cargo.toml --lib --test text
fi
[ -z "$failures" ] && exit 0
block "The checks failed. Fix these, commit, then run the command again." "" "$failures"
