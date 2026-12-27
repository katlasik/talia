# Firestore, Firebase and CI/CD Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Run talia on Firebase Hosting, Cloud Run and Firestore, with every push to `main` checked and deployed to a test environment.

**Architecture:** A new `Store` type is the only code that talks to Firestore; handlers and the notifier call it instead of SQL. All booking changes go through one transaction on `state/calendar`. GitHub Actions calls the same `make` targets developers use, then deploys the API image and Hosting.

**Tech Stack:** Rust 1.92, Axum, community `firestore` crate, Firestore emulator, Astro, GitHub Actions, gcloud, firebase-tools.

**Spec:** `docs/superpowers/specs/2026-12-27-firebase-firestore-design.md`

## Global Constraints

- API paths, JSON fields, status codes, error codes and Polish messages stay as they are. One exception: time-off `id` becomes a UUID string.
- Region `europe-central2` for Firestore, Cloud Run, Artifact Registry and Cloud Scheduler.
- Cloud Run: 0-1 instances, 1 vCPU, 512 MiB, request-based billing.
- Only `Store::create_booking` and `Store::change_booking` may write a booking's time or status.
- Commits and PRs carry no AI attribution.
- Work directly on `main` (owner's choice). Do not push or run anything against GCP without the owner's go-ahead.

## Review Focus

- A visit starting exactly when the previous one's break ends: allowed. Test in Task 2.
- A move that overlaps the visit's own old time: allowed. Test in Task 2.
- A cancelled visit's slot: can be booked again. Test in Task 2.
- The API dies while sending a message: another run picks it up after 5 minutes, not sooner. Test in Task 3.
- Two scheduler calls overlap: each message is sent once. Test in Task 5.

---

### Task 1: Lint baseline and CI checks

**Files:**
- Create: `api/rustfmt.toml`, `web/eslint.config.js`, `.github/workflows/ci.yml`
- Modify: `Makefile`, `web/package.json`, `api/src/error.rs:38`, `api/src/limit.rs:24`, Rust files touched by formatting

**Interfaces:**
- Produces: `make lint` and `make test`, used unchanged by CI through later tasks; workflow jobs `lint`, `test`, `image`.

- [ ] **Step 1:** On `main`, commit the existing, still uncommitted app as is: `feat: website and booking API`. Check that `.env` is not staged.
- [ ] **Step 2:** `api/rustfmt.toml`: `max_width = 120`, `use_small_heuristics = "Max"`. Run `cargo fmt`. Commit separately as `style: format Rust code`.
- [ ] **Step 3:** Fix the two Clippy errors: collapse the nested `if`; add `type Hits = HashMap<(&'static str, String), (Instant, u32)>;`.
- [ ] **Step 4:** Add ESLint with `typescript-eslint` and `eslint-plugin-astro` recommended configs, and script `"lint": "eslint ."`. Fix what it reports without changing behaviour.
- [ ] **Step 5:** Add `make lint`: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, `npm run lint`. Run `make lint`; expected: exit 0.
- [ ] **Step 6:** Write `ci.yml`, triggered by `pull_request` and push to `main`, with `permissions: contents: read`:
  - `lint`: Rust 1.92 with rustfmt and clippy, Node 22, `npm ci`, `make lint`, then actionlint, and shellcheck on `deploy/*.sh` if present.
  - `test`: `docker compose up -d --wait db`, `npm ci`, `make test`.
  - `image`: `docker build .`
  - Cache cargo and npm. Cancel superseded runs on pull requests only.
- [ ] **Step 7:** Run `make services`, `make test` and actionlint locally; expected: all pass. Commit `ci: lint, test and build`.

### Task 2: Firestore store and the no-overlap guarantee

This is the risky part. **Stop and tell the owner if neither approach in Step 4 passes.**

**Files:**
- Create: `api/src/store.rs`, `api/tests/store.rs`
- Modify: `api/Cargo.toml`, `api/src/lib.rs`, `api/src/bookings.rs` (`Booking` gains `blocked_until` and serde), `docker-compose.yml` (add `firestore` emulator on `127.0.0.1:8085` with a health check, next to `db` for now), `Makefile`, `ci.yml`

**Interfaces:**
- Produces:

```rust
#[derive(Clone)]
pub struct Store { /* FirestoreDb */ }

pub struct Busy { pub booking_id: Uuid, pub starts_at: DateTime<Utc>, pub blocked_until: DateTime<Utc> }

pub struct Notification {
    pub id: Uuid, pub booking_id: Uuid,
    pub recipient: String, pub channel: String, pub kind: String,
    pub send_at: DateTime<Utc>, pub status: String, pub attempts: i32,
    pub last_error: Option<String>, pub sent_at: Option<DateTime<Utc>>,
}

impl Store {
    pub async fn connect(project_id: &str) -> anyhow::Result<Self>;
    pub async fn calendar(&self) -> ApiResult<Vec<Busy>>;
    pub async fn booking(&self, id: Uuid) -> ApiResult<Option<Booking>>;
    pub async fn create_booking(&self, booking: &Booking, messages: Vec<Notification>) -> ApiResult<()>;
    /// `change` sees the current booking and returns the new one plus its messages. It may run more than once.
    /// Pending messages of the booking are deleted in the same transaction.
    pub async fn change_booking<F>(&self, id: Uuid, change: F) -> ApiResult<Booking>
    where F: Fn(Booking) -> ApiResult<(Booking, Vec<Notification>)> + Send + Sync;
}
```

- [ ] **Step 1:** Add the latest `firestore` crate and pin it in `Cargo.lock`. Tests use `FIRESTORE_EMULATOR_HOST=localhost:8085` and a new project id per test, `test-<uuid>`.
- [ ] **Step 2:** Write failing tests in `api/tests/store.rs`:
  - `simultaneous_creates_have_one_winner`: 8 parallel creates with start times staggered by 5 minutes; exactly 1 `Ok`, 7 errors with code `slot_taken`; the calendar has 1 entry; 1 booking document exists. Repeat 20 times.
  - `simultaneous_moves_to_one_slot_have_one_winner`: 2 bookings moved to the same time; 1 succeeds, the other keeps its old time.
  - `move_racing_cancel_stays_consistent`: whichever wins, the calendar contains the booking exactly when its status is `confirmed`, at the booking's own time.
  - `visit_across_midnight_blocks_both_days`: 23:30-00:20 exists; 00:10 next day is refused.
  - `touching_visits_are_allowed`: the new `starts_at` equals the other's `blocked_until`; `Ok`.
  - `move_may_overlap_own_old_time`: moved by 30 minutes; `Ok`.
  - `cancelled_slot_can_be_booked_again`; `Ok`.
  - `change_replaces_pending_messages`: a pending message is gone, a `sent` one remains, new ones exist.
  - `finished_visits_leave_the_calendar`: an entry with `blocked_until` in the past is dropped by the next write.
- [ ] **Step 3:** Run `cargo test --test store`; expected: does not compile, `Store` missing.
- [ ] **Step 4:** Implement. One private function does the transaction for both public ones: read `state/calendar`, read the booking, apply, check `a.starts_at < b.blocked_until && b.starts_at < a.blocked_until` against other entries, write everything. Retry contention at most 10 times with jitter, then return the existing `internal` error. If the crate's transactions fail these tests, use a single atomic commit with an `updateTime` precondition on `state/calendar` (`exists: false` when it is new) and retry when it fails.
- [ ] **Step 5:** Run `cargo test --test store` 5 times; expected: PASS every time. Commit `feat: Firestore booking store`.

### Task 3: The rest of the store

**Files:** Modify `api/src/store.rs`, `api/tests/store.rs`, `api/src/admin.rs` (`Hours` gains `Clone` and public fields). Create `firestore.indexes.json`, `firestore.rules`.

**Interfaces:**
- Produces, all on `Store` and returning `ApiResult`:

```rust
booking_by_token(token: Uuid) -> Option<Booking>
upcoming_for_email(email: &str) -> usize            // confirmed, future, case-insensitive
upcoming_bookings() -> Vec<Booking>                 // confirmed, ends_at > now, by starts_at
hours() -> Vec<Hours>                               // by weekday, start_time; defaults if the document is missing
put_hours(hours: Vec<Hours>) -> ()
time_off() -> Vec<TimeOff>                          // TimeOff { id: Uuid, starts_at, ends_at, note }
add_time_off(entry: TimeOff) -> ()
delete_time_off(id: Uuid) -> ()
add_session(token_hash: &[u8], expires_at: DateTime<Utc>) -> ()   // also deletes expired sessions
session_valid(token_hash: &[u8]) -> bool
delete_session(token_hash: &[u8]) -> ()
claim_due() -> Option<Notification>                 // oldest due; sets sending, attempts + 1, send_at = now + 5 min
finish(message: &Notification) -> ()
bookings_with_failed_client_messages() -> Vec<Uuid>
```

- [ ] **Step 1:** Write failing tests:
  - `fresh_database_has_default_hours`: the five rows from `0001_init.sql`, in order.
  - `saved_empty_hours_stay_empty`: `put_hours(vec![])` does not bring the defaults back.
  - `email_limit_ignores_case_past_and_cancelled`.
  - `simultaneous_time_off_entries_are_all_kept`: 5 parallel adds; 5 entries.
  - `expired_session_is_invalid`.
  - `claimed_message_is_leased`: the second claim returns `None`; after setting `send_at` to the past it is claimed again with `attempts == 2`.
  - `parallel_claims_do_not_share_a_message`: 4 claims, 2 due messages; 2 distinct results and 2 `None`.
- [ ] **Step 2:** Run; expected: FAIL. Implement. Editing `state/time_off` uses a transaction.
- [ ] **Step 3:** Declare the composite indexes these queries need, including `notifications (status, send_at)`. The emulator does not enforce indexes, so compare every multi-field query with the file by hand.
- [ ] **Step 4:** `firestore.rules`: `allow read, write: if false` for all documents.
- [ ] **Step 5:** Run `cargo test --test store`; expected: PASS. Commit `feat: store hours, time off, sessions and messages`.

### Task 4: Switch the API to Firestore and remove Postgres

**Files:**
- Modify: `api/src/{lib,main,bookings,admin,notify,error,config}.rs`, `api/tests/booking_flow.rs`, `api/Cargo.toml`, `docker-compose.yml`, `Makefile`, `.env.example`, `web/src/pages/panel.astro:85`, `ci.yml`
- Delete: `api/migrations/`

**Interfaces:**
- Consumes: all of `Store`.
- Produces: `AppState { store: Store, cfg, notifier, limiter }`, `AppState::new(store: Store, cfg: Config)`, `Notifier::send_next(&self, store: &Store) -> Result<bool>`, and pure functions in `notify.rs`:

```rust
pub fn change_messages(booking: &Booking, kind: &str, by: By) -> Vec<Notification>;
pub fn reminder_messages(booking: &Booking) -> Vec<Notification>;
```

- [ ] **Step 1:** Port `booking_flow.rs` to `Store`, keeping every test and assertion. Where a test used SQL to change data, write the document directly from the test.
- [ ] **Step 2:** Run; expected: does not compile. Then switch the handlers. `find_service` reads `cfg.services`; `sync_services` goes away. A move passes the old `starts_at` into its `change` closure and returns code `changed` if it differs. A cancel returns `not_active` unless the visit is confirmed and in the future.
- [ ] **Step 3:** Config: `GCP_PROJECT_ID` replaces `DATABASE_URL`; local value `talia-local`.
- [ ] **Step 4:** Remove sqlx, migrations and the `db` service. `make services` starts `firestore` and `mailpit`. Set the panel's `TimeOff.id` type to `string`.
- [ ] **Step 5:** Run `make lint` and `make test`; expected: PASS. Run `rg -i "sqlx|postgres|DATABASE_URL" --glob '!docs/**' --glob '!README.md'`; expected: no matches.
- [ ] **Step 6:** `docker compose up --build`, then book, move and cancel a visit in the browser and see the e-mails in Mailpit. Commit `feat: store data in Firestore`.

### Task 5: Scheduled sending and the login cookie

**Files:** Modify `api/src/{lib,main,config,notify,admin}.rs`, `.env.example`, `api/tests/booking_flow.rs`

**Interfaces:**
- Produces: `POST /api/internal/send-due` with header `Authorization: Bearer <WORKER_TOKEN>`; answers 200 `{"processed": n}`.
- Produces: `Config.worker_token: Option<String>`, at least 32 characters when set.

- [ ] **Step 1:** Write failing tests:
  - `send_due_requires_the_secret`: missing or wrong token gives 401 and sends nothing; no configured token gives 404.
  - `send_due_sends_everything_due`: 3 due messages; `processed == 3`, and 0 on the next call.
  - `overlapping_send_due_calls_send_once`: 2 parallel calls, 1 due SMS; the fake SMSAPI receives 1 request.
  - Extend `login()`: the cookie name is `__session`.
- [ ] **Step 2:** Implement. Compare hashes in constant time, as login does. Stop claiming after 30 seconds: one delivery can take 20, and the request must end within Cloud Scheduler's 60-second deadline. Start the background loop only when `worker_token` is `None`.
- [ ] **Step 3:** Run `make lint` and `make test`; expected: PASS. Commit `feat: send messages on a schedule`.

### Task 6: Hosting configuration and the API-only image

**Files:** Create `firebase.json`. Modify `Dockerfile`, `docker-compose.yml`, `ci.yml`, `api/src/lib.rs`, `api/src/main.rs`

**Interfaces:**
- Produces: Docker targets `api` (no site) and `full` (API and site, the default); Cloud Run service name `talia-api`.

- [ ] **Step 1:** `firebase.json`: `public` is `web/dist`; `trailingSlash: true`; rewrite `/api/**` to `run` `{ serviceId: "talia-api", region: "europe-central2", pinTag: true }`; the CSP, nosniff and referrer headers copied exactly from `lib.rs`; long caching for `/_astro/**`; the Firestore rules and indexes files.
- [ ] **Step 2:** Split the Dockerfile. Without `WEB_DIR` the API serves only `/api`. Keep `make api` working with the Astro dev server.
- [ ] **Step 3:** Add a Rust test, `hosting_headers_match_the_api`, that reads `firebase.json` and compares the three security headers with those `app()` returns.
- [ ] **Step 4:** Build both targets and run them. Expected: `full` serves `/` and `/api/health`; `api` serves `/api/health` and gives 404 for `/`. CI builds both. Commit `feat: Firebase Hosting configuration`.

### Task 7: One-time setup script for an environment

**Files:** Create `deploy/setup.sh`

**Interfaces:**
- Consumes: `PROJECT_ID`, `GITHUB_REPO=katlasik/talia`.
- Produces: everything Task 8 needs, and prints the GitHub variables to set: `TEST_GCP_PROJECT_ID`, `TEST_WIF_PROVIDER`, `TEST_DEPLOY_SA`.

- [ ] **Step 1:** Write the script. It prints the project and asks for confirmation, is safe to run again, and creates:
  - required APIs, and Firebase on the project;
  - Firestore Standard, Native mode, `europe-central2`, delete protection, daily backups kept 7 days;
  - Artifact Registry repository `talia`, keeping the newest 3 images;
  - secrets `ADMIN_PASSWORD` and `WORKER_TOKEN`, randomly generated if missing and never printed;
  - service account `talia-api`: `roles/datastore.user`, and secret access to those secrets only;
  - service account `talia-deploy`: `run.developer`, `artifactregistry.writer`, `firebasehosting.admin`, `firebaserules.admin`, `datastore.indexAdmin`, `serviceusage.serviceUsageConsumer`, and `iam.serviceAccountUser` on `talia-api` only;
  - a Workload Identity pool and provider that accept only `assertion.repository == 'katlasik/talia' && assertion.ref == 'refs/heads/main'`;
  - Cloud Run service `talia-api` from Google's sample image, public, with the Global Constraints' limits;
  - a Cloud Scheduler job, every minute, `POST` to the service's `run.app` address with the token, 60-second deadline.
- [ ] **Step 2:** Run shellcheck and `bash -n`; expected: clean. Do not run the script. Commit `feat: environment setup script`.

### Task 8: Deploy to the test environment from main

**Files:** Create `.github/workflows/deploy.yml` (reusable, `workflow_call`), `deploy/smoke.sh`. Modify `ci.yml`.

**Interfaces:**
- Consumes: Task 7's variables; Docker target `api`.
- Produces: `deploy.yml` inputs `environment`, `project_id`, `wif_provider`, `deploy_sa`, `noindex`; production can call it later.

- [ ] **Step 1:** `ci.yml` job `deploy-test`: `needs: [lint, test, image]`, only for a push to `main` and only when `vars.TEST_GCP_PROJECT_ID` is set. `id-token: write` on this job only. One deploy at a time, never cancelled midway.
- [ ] **Step 2:** `deploy.yml` steps, in this order:
  1. Sign in with `google-github-actions/auth`, using federation and the deploy service account.
  2. Build and push the image, tagged with the commit SHA.
  3. Deploy Firestore rules and indexes with a pinned `firebase-tools` version.
  4. Deploy Cloud Run by image digest: secrets from Secret Manager, `PUBLIC_URL=https://<project>.web.app`, `TRUST_PROXY=true`.
  5. Build the site; when `noindex` is set, add `X-Robots-Tag: noindex` to `firebase.json` with `jq`. Deploy Hosting.
  6. Run `deploy/smoke.sh`.
- [ ] **Step 3:** `smoke.sh <base-url>` retries for up to 60 seconds and requires: `/` 200; `/api/health` returns `ok`; `/api/availability?service=pierwsza-konsultacja&mode=online` 200 with a `days` array; `/api/admin/hours` 401; `POST /api/internal/send-due` without a token 401.
- [ ] **Step 4:** Run actionlint and shellcheck, then `smoke.sh` against a local `full` container with `WORKER_TOKEN` set; expected: PASS. Stop the container and expect FAIL. Commit `ci: deploy main to the test environment`.

### Task 9: README and first deploy

**Files:** Modify `README.md`, `web/src/pages/polityka-prywatnosci.astro` only if the owner supplies text

- [ ] **Step 1:** Update the README: running locally, how booking works (the calendar document instead of the Postgres constraint, and never editing bookings in the Firebase console), environment setup, pipeline, go-live list. Commit `docs: Firebase setup and deployment`.
- [ ] **Step 2 (owner's go-ahead needed):** Run `deploy/setup.sh` for the test project, set the three GitHub variables, set a budget alert, push `main`, which deploys.
- [ ] **Step 3:** Confirm `firebase-tools` accepts the federated credentials. This is not confirmed by the docs we found; if it fails, call the Hosting and Rules REST APIs with an access token from the auth step instead of storing a key.
- [ ] **Step 4:** On the test site: log in to the panel, book with made-up data, and check that the scheduler marks the message `skipped` (no SMTP there). Fire 8 simultaneous bookings for one slot; expected: 1 success.
- [ ] **Step 5:** Find which header carries the visitor's IP by temporarily logging header names and values for one request of our own. Fix `ClientIp` in `limit.rs` with a test using the observed format, then remove the logging.

### Task 10: Translation files for all text (added by the owner; done after Task 5)

**Files:**
- Create: `content/text/web/pl.json`, `content/text/api/pl.yml`, `web/project.inlang/settings.json`
- Modify: `web/astro.config.mjs`, `web/package.json`, `web/eslint.config.js`, `.gitignore`, all pages, layout and scripts in `web/src`, `api/Cargo.toml`, `api/src/{lib,bookings,admin,notify,error,limit}.rs`

**Interfaces:**
- Produces: `m.<key>()` in the site (Paraglide JS, typed messages compiled at build time) and `t!("<key>", name = value)` in the API (`rust-i18n`, compiled in).
- Polish is the only and base language. Services, practice details and gallery captions stay in `content/*.json`.

- [ ] **Step 1:** Save the built site's HTML as a reference before changing anything.
- [ ] **Step 2:** Move every visible text of the site and panel, `aria-label`s included, to `web/pl.json`, with keys grouped by page. Weekday and month names come from `Intl`.
- [ ] **Step 3:** Compare the new HTML with the reference; expected: the same text on every page.
- [ ] **Step 4:** Move API error messages, e-mails and SMS texts to `api/pl.yml`. Write tests first that pin the full text of one client e-mail, one practice e-mail and the SMS.
- [ ] **Step 5:** Checks that fail the build: a key used but missing (typed in the site; a test for the API) and Polish letters left in `web/src` or `api/src` outside tests and comments.
- [ ] **Step 6:** Run `make lint` and `make test`; expected: PASS. Commit `feat: keep all text in translation files`.
