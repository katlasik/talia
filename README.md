# talia

Website for a psychologist's practice: profile, price list, gallery, contact, and online booking of
on-site and video visits.

- `web/`: Astro, built to static files. The calendar is our own (`web/src/scripts/calendar.ts`).
- `api/`: Rust (Axum). The API, stored in Firestore, and sending of e-mails and SMS.
- `content/`: all text, practice details, price list and gallery captions, shared by both.
- `deploy/`, `firebase.json`, `.github/workflows/`: Firebase Hosting for the site, Cloud Run for the API.

## Run it

    docker compose up --build

Site: http://localhost:8080, panel: http://localhost:8080/panel/ (password `zmien-to-haslo`),
outgoing e-mail: http://localhost:8025.

For development, use three terminals and open http://localhost:4321:

    cp .env.example .env
    make services
    make api
    make web

`make test` runs the API tests (against the Firestore emulator from `make services`) and type-checks and builds the
site. `make lint` runs the formatters and linters. The emulator keeps data in memory: a restart empties it.

## Change the content

| What | Where |
|------|-------|
| Text on the site and in the panel | `content/text/web/pl.json` |
| E-mails, SMS and error messages | `content/text/api/pl.yml` |
| Name, address, phone, qualifications, link to reviews | `content/site.json` |
| Services, prices, durations | `content/services.json` |
| Photos | add files to `web/src/assets/gallery/`, list them in `content/gallery.json` |
| Opening hours, holidays | the panel |

`content/` is compiled into both parts, so rebuild (or push to `main`) after a change. Text still to be written is
marked with square brackets: `grep -rnE "\[[^]\"{]*[a-zż]" content`.

In the text files, reword anything, but keep the parts in curly brackets: they are filled in with data (`{phone}` on
the site, `%{phone}` in the API). `{#link to=|/cennik/|}cennik{/link}` makes a link. The checks fail on a missing text,
a wrong name in brackets, or text typed straight into the code. The site uses
[Paraglide JS](https://paraglidejs.com) and the API [rust-i18n](https://github.com/longbridge/rust-i18n).

## How booking works

- Free slots = weekly hours, minus bookings (plus a 10-minute break), time off and Polish public holidays.
- Hours booked by someone else are shown crossed out. Closed days, time off and hours that are too soon are not shown.
- In the panel the psychologist can add a visit (e.g. arranged by phone), move it or cancel it. Any future time is
  allowed, also outside opening hours, as long as it does not overlap another visit or its break. E-mail and phone are
  optional; without them the client gets no messages. The practice is not e-mailed about its own changes.
- Double booking is impossible, even for simultaneous requests: every booking, move and cancellation is one Firestore
  transaction on a single document, `state/calendar`. Only `api/src/store.rs` may write it.
  **Never edit bookings in the Firebase console**: that skips this check. Use the panel.
- Clients have no accounts. A private link lets them move or cancel a visit up to 24 hours before.
- Messages go through the `notifications` collection and are retried on failure. Clients get a confirmation at once,
  an e-mail reminder 48 hours before and, if they chose it, an SMS 24 hours before.
- Without `SMTP_URL` or `SMSAPI_TOKEN` that channel is skipped, and the panel says so.

## Deployment

    browser -> Firebase Hosting (site) -- /api/** --> Cloud Run (API) --> Firestore
                                    Cloud Scheduler, every minute --^

Every pull request and push to `main` is linted, tested and built. A push to `main` that passes is then deployed to the
test environment and smoke-tested. The test site is hidden from search engines and sends no e-mail or SMS. Its address
is public, so enter only made-up bookings there.

To set up the test environment, once:

1. Create a Google Cloud project with billing and set a budget alert.
2. If you have never used Firebase, sign in at https://console.firebase.google.com and accept its terms. This can't
   be done from a script.
3. Run `PROJECT_ID=<project> deploy/setup.sh`. It needs a current `gcloud` (`gcloud components update`), signed in as the
   project's owner.
4. Set the three GitHub variables it prints. Until then the deploy step is skipped.
5. Push to `main`. The site appears at `https://<project>.web.app`.

After the first deploy, check which header carries the visitor's address behind Firebase Hosting, which Google does not
document, and adjust `ClientIp` in `api/src/limit.rs`. Until then all visitors may share one limit of attempts.

After changing a secret (`ADMIN_PASSWORD`, `WORKER_TOKEN`), run the last deploy again in GitHub Actions. The running
API keeps the old value until then: the old password still works, and with a new token messages stop. After a new
`WORKER_TOKEN`, run `deploy/setup.sh` again too.

Production is not set up yet. It needs its own project, `deploy/setup.sh`, and a workflow that calls `deploy.yml` with
e-mail and SMS settings added.

## The bot

Claude works on issues and pull requests here as [@mnemozyne-bot](https://github.com/mnemozyne-bot), the account shared
with the mnemozyne repository. How it is asked to work is in `AGENTS.md`.

- Open an issue: it answers with questions and a plan. Mention it in a comment to answer, and tell it to implement when
  you agree. Only the repository's owner can start it.
- It opens a draft PR and marks it ready when done. A second Claude reviews every ready PR; the bot fixes what that
  review or the checks find, up to 3 rounds.
- Approve the bot's PR and it is updated, merged and deployed to test by itself. On your own PRs the bot's approval is
  the one that counts, and you merge.
- Work cut off by a usage limit is picked up again on a schedule. The label on the issue shows its state.

| Workflow | Does |
|---|---|
| `bot.yml` | answers and implements, resumes interrupted work, resolves merge conflicts |
| `ci.yml` | the checks, the review and the start of a fix |
| `bot-pr-upkeep.yml` | updates the bot's PRs and merges approved ones |
| `bot-cleanup.yml` | removes the state labels from closed issues and PRs |

To set it up, once, with everything pushed to `main`:

1. Invite the bot, then accept as the bot at https://github.com/katlasik/talia/invitations:
   `gh api -X PUT repos/katlasik/talia/collaborators/mnemozyne-bot -f permission=push`
2. As the bot, create a classic token (https://github.com/settings/tokens) with the scopes `repo` and `workflow`. A
   fine-grained one can't reach repositories the bot doesn't own. Store it: `gh secret set BOT_TOKEN -R katlasik/talia`
3. Run `claude setup-token` and store the result: `gh secret set CLAUDE_CODE_OAUTH_TOKEN -R katlasik/talia`
4. Protect `main`: `gh api -X POST repos/katlasik/talia/rulesets --input .github/ruleset-main.json`
5. Switch it on: `gh variable set BOT_USER -R katlasik/talia --body mnemozyne-bot`

To switch it off, delete the variable `BOT_USER`. When a token expires, repeat step 2 or 3.

## Before going live

- Replace the bracketed text, the sample prices and hours, and the gallery illustrations.
- Have the privacy policy reviewed; it is a draft. Decide how long bookings are kept: nothing is deleted automatically.
- Set `PUBLIC_URL` (https), a strong `ADMIN_PASSWORD`, a real `SMTP_URL`, and `SMSAPI_TOKEN` for SMS.
- Choose the video service. The default, meet.jit.si, is free but asks the host to sign in, and there is no
  data processing agreement; for health-related calls consider your own Jitsi or a paid provider (`MEETING_BASE_URL`).
- Name Google (hosting and database, stored in Warsaw) in the privacy policy.
