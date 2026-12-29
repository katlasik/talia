# Talia

Website and booking for the psychology practice ARCHE: Astro in `web/`, a Rust API in `api/`, shared text and data in
`content/`. README describes how it runs, how booking works and how it is deployed.

This file is the single source of instructions for coding agents. `CLAUDE.md` only imports it.

## Rules

- **Text people see** lives in `content/`, never in code: `content/text/web/pl.json` for the site, `content/text/api/pl.yml`
  for errors, e-mails and SMS. It is in Polish. Everything else (code, comments, docs, commits) is in English.
- **Bookings:** only `api/src/store.rs` may write `state/calendar`; that is what makes double booking impossible.
- **Clients' data** is sensitive. Never log it, never put it in an issue, PR or test, and never write in an SMS or an
  e-mail subject what a visit is about.
- **Headers:** the ones in `api/src/lib.rs` and `firebase.json` must stay the same. No inline scripts.
- **Style** follows the business card: colours are the variables at the top of `web/src/styles/global.css`.
- Leave code you touch cleaner than you found it: remove what your change made dead and fix comments it made wrong.
  Cleanup elsewhere belongs in a separate PR.

## Checks

- `make lint`: rustfmt, clippy and eslint; warnings are errors.
- `make test`: API tests, which need the Firestore emulator (`make services`), then the site's type check and build.

New or changed behaviour in the API needs a test. In Claude Code, `.claude/hooks/pr-gate.sh` runs `make lint` and the
quick tests before `git push`, and everything before `gh pr ready`.

## Working through GitHub issues

Plans and decisions are discussed in GitHub issues. Before acting on one, read the whole thread
(`gh issue view <n> --json title,body,comments`; `--comments` needs a scope the bot's token doesn't have). Answers in an
issue are not a go-ahead: implement only when the maintainer explicitly asks for it (e.g. "implement this"). Until
then, reply in the issue: summarize, point out what is still open, ask questions.

The repo is public: never put secrets, keys, IP addresses or clients' data in issues, PRs or commits.

Branches are named `<type>/<description>`, for an issue `<type>/issue-<n>-<slug>`, with type `feature`, `fix`, `docs` or
`ci`. The bot finds its branch for an issue by the `issue-<n>` part.

A PR that finishes an issue says "Closes #<n>" in its body. A PR that is one step of a larger issue says "Part of #<n>"
and must not have a closing keyword (close, fix, resolve and their forms) directly before `#<n>` anywhere, not even
negated: GitHub would close the issue on merge.

Never add attribution to commits, PRs, issues or comments: no "Generated with Claude Code" line and no `Co-Authored-By`
trailer.
