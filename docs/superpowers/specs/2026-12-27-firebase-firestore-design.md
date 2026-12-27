# Talia on Firebase and Firestore: design

Status: approved 2026-12-27, with CI/CD added at the owner's request. Nothing created in GCP yet.

## Intent

Put the practice's website and booking system online for close to $0 a month, on Google's infrastructure,
without a server to look after. Chosen by the owner over a $10/month version that kept Postgres.

Assumption: this is for the live practice, taking real bookings.

## Goals

- Everything the site and panel do today keeps working, with the same API responses and Polish messages.
- Two visits can never overlap, including with simultaneous requests.
- Fits the free allowances of Hosting, Cloud Run, Cloud Scheduler and Firestore at this practice's traffic.
- Booking data is stored in Warsaw (`europe-central2`).

Non-goals: new features, client accounts, Firebase Authentication, reading Firestore from the browser,
migrating data (there is no production data yet).

Failure would be: a double booking, a lost booking, or client data readable without the private link or panel login.

## Approaches considered

| Approach | Trade-off |
|---|---|
| **A. Keep the Rust API, replace Postgres with Firestore (picked)** | Keeps slot calculation, holidays, messages and validation. Depends on a community Firestore library, as we found no official Rust one. |
| B. Keep Postgres on Cloud SQL, use Firebase Hosting | Smallest change, about $10/month. Rejected by the owner on cost. |
| C. Rewrite the API in TypeScript on Cloud Functions | Official Firestore library, but rewrites working, tested code that has nothing to do with the database. |

The owner picked Firestore. Keeping Rust (A over C) is a proposal.

## How it fits together

    browser -> Firebase Hosting -- static site
                    |
                    +-- /api/** -> Cloud Run (Rust API, 0-1 instances) -> Firestore
                                       ^                               -> SMTP, SMSAPI
    Cloud Scheduler, every minute -----+

## Data in Firestore

| Document | Contents |
|---|---|
| `state/calendar` | list of confirmed, not yet finished visits: booking id, `starts_at`, `blocked_until` |
| `state/hours` | the weekly hours; if missing, the defaults from today's migration apply |
| `state/time_off` | list of time-off periods, with UUIDs as ids |
| `bookings/{id}` | same fields as today's table, plus a lowercase e-mail for the per-client limit |
| `notifications/{id}` | same fields as today's table |
| `admin_sessions/{token hash}` | expiry time |

The `services` table goes away: services already come from `content/services.json`, compiled into the API.

### No double bookings

Every create, move and cancel runs in one transaction that:

1. reads `state/calendar`,
2. for a create or move, fails with `slot_taken` if the new time overlaps another entry (its break included),
3. writes the calendar, the booking and its messages together.

All changes go through that one document, so two simultaneous requests cannot both succeed: the second one
retries, sees the first and is refused. This also covers visits crossing midnight. Finished visits are removed
from the list on each write, so it stays far below the 1 MiB document limit.

Moves and cancels re-check the booking's status and old time inside the transaction, as the SQL does today.

This replaces a guarantee the database enforced with one our code enforces. **No code may write a booking's time
or status outside this one function**, and nobody should edit bookings by hand in the Firebase console.

### Access

Firestore security rules deny all direct access. Only the API's own service account can read and write.

## Sending messages

- `POST /api/internal/send-due` sends due messages until none are left or about 50 seconds have passed.
- Cloud Scheduler calls it every minute on the Cloud Run address, with a secret (`WORKER_TOKEN`) that the API
  compares in constant time. The service must be public for Hosting to reach it, so the API does this check itself.
- Claiming a message is a transaction with a 5-minute lease. Retries and the 6-attempt limit stay as today.
- Without `WORKER_TOKEN` (local development) the current 10-second loop runs instead.

Confirmations go out within about a minute instead of about 10 seconds.

## What Firebase Hosting changes

- **Login cookie:** Hosting strips all cookies except one named `__session`, so `talia_session` is renamed to that.
- **Security headers:** the site is no longer served by the API, so the same headers go into `firebase.json`.
- **Client IP:** Firebase's docs do not say which header carries the visitor's address. We check the real headers on
  the first deploy and then set the rule in `limit.rs`. The Cloud Run address stays reachable directly, where such
  headers could be forged, so the limit is best effort and the panel password must be long and random.
- **Rate limits** live in memory: one instance at most, and they reset when it restarts.

## Text and translations (added at the owner's request)

- All text people see lives in `content/text/`: `web/pl.json` for the site and panel, `api/pl.yml` for error messages,
  e-mails and SMS. Changing wording means editing these files and deploying; no code changes.
- The site uses Paraglide JS and the API uses `rust-i18n`. Both compile the text in, so a missing text fails the checks.
- Polish is the only language. Adding one later means a second file in each folder, plus choosing a language in the
  address and in messages, which is not built now.

## Local development and tests

- The Firestore emulator replaces Postgres in `docker-compose.yml`.
- `docker compose up --build` still runs the whole site. The deployed image contains only the API.
- All existing API tests are ported, each with its own emulator project so they stay isolated.
- New tests: overlapping visits with different start times, two simultaneous moves to one slot, a move racing a
  cancel, a visit crossing midnight, and the worker endpoint refusing a wrong secret.

## Order of work

1. **Prove the risky part first:** the community `firestore` crate, running the simultaneous-booking test on the
   emulator. If its transactions are not reliable, call Firestore's API directly and make each write conditional on
   the calendar being unchanged. If that fails too, stop and come back to the owner.
2. Move bookings, then the panel, then messages; remove Postgres and sqlx.
3. Hosting configuration, API-only image, README and `.env.example`.
4. CI/CD and a one-time setup script for the test environment. Running the script is a separate decision by the owner.
5. After the first deploy: check client IP headers, login, a test booking, a message, and simultaneous bookings
   against the real Firestore.

## CI/CD (GitHub Actions)

- **Every pull request and every push to `main`:** formatting, linters (Clippy, ESLint, astro check, actionlint,
  shellcheck), API tests on the Firestore emulator, site build, API image build.
- **Push to `main`, only after all of that passes:** deploy to the test environment, then smoke-test it.
- The test environment is its own Google Cloud project, so test and real client data never share a database. It is
  hidden from search engines, sends no e-mail or SMS by default, and must only hold made-up bookings.
- GitHub signs in with short-lived credentials (Workload Identity Federation), limited to this repository's `main`.
  No Google key is stored in GitHub.
- Production is not deployed by this pipeline. It comes later, as a manually started run of the same deploy steps.

## Running it

- Blaze plan with a budget alert. Firestore Standard edition; its location cannot be changed later.
- Daily Firestore backups kept 7 days, and delete protection. Backups are billed, at pennies for this size.
- Secrets in Secret Manager: `ADMIN_PASSWORD`, `SMTP_URL`, `SMSAPI_TOKEN`, `WORKER_TOKEN`.

## Needed from the owner before going live

- A Google Cloud project with billing, and the domain name (a free `*.web.app` address works until then).
- An e-mail (SMTP) provider, and an SMSAPI account if SMS is wanted.
- How long bookings are kept, and a reviewed privacy policy naming Google. Data is stored in Warsaw, but
  requests pass through Hosting's global network.
- The README's remaining go-live items: placeholder text, prices, video provider.

## Left to the builder

Module layout, field encoding, index definitions, and library versions.
