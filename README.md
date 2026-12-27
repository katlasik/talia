# talia

Website for a psychologist's practice: profile, price list, gallery, contact, and online booking of
on-site and video visits.

- `web/`: Astro, built to static files. The calendar is our own (`web/src/scripts/calendar.ts`).
- `api/`: Rust (Axum, sqlx). Serves the API and the built site, and sends e-mails and SMS.
- `content/`: practice details, price list and gallery captions, shared by both.

## Run it

    docker compose up --build

Site: http://localhost:8080, panel: http://localhost:8080/panel/ (password `zmien-to-haslo`),
outgoing e-mail: http://localhost:8025.

For development, use three terminals and open http://localhost:4321:

    cp .env.example .env
    make services
    make api
    make web

`make test` runs the API tests (against the Postgres from `make services`) and type-checks and builds the site.

## Change the content

| What | Where |
|------|-------|
| Name, address, phone, qualifications, link to reviews | `content/site.json` |
| Services, prices, durations | `content/services.json` |
| Photos | add files to `web/src/assets/gallery/`, list them in `content/gallery.json` |
| Opening hours, holidays | the panel |

`content/` is compiled into both parts, so rebuild after a change. Text still to be written is marked with
square brackets: `grep -rn "\[" content web/src/pages | grep -i "uzupełnij\|\[nazwa\|\[uczelnia"`.

## How booking works

- Free slots = weekly hours, minus bookings (plus a 10-minute break), time off and Polish public holidays.
- Hours booked by someone else are shown crossed out. Closed days, time off and hours that are too soon are not shown.
- In the panel the psychologist can add a visit (e.g. arranged by phone), move it or cancel it. Any future time is
  allowed, also outside opening hours, as long as it does not overlap another visit or its break. E-mail and phone are
  optional; without them the client gets no messages. The practice is not e-mailed about its own changes.
- A Postgres exclusion constraint makes double booking impossible, even for simultaneous requests.
- Clients have no accounts. A private link lets them move or cancel a visit up to 24 hours before.
- Messages go through the `notifications` table and are retried on failure. Clients get a confirmation at once,
  an e-mail reminder 48 hours before and, if they chose it, an SMS 24 hours before.
- Without `SMTP_URL` or `SMSAPI_TOKEN` that channel is skipped, and the panel says so.

## Before going live

- Replace the bracketed text, the sample prices and hours, and the gallery illustrations.
- Have the privacy policy reviewed; it is a draft. Decide how long bookings are kept: nothing is deleted automatically.
- Set `PUBLIC_URL` (https), a strong `ADMIN_PASSWORD`, a real `SMTP_URL`, and `SMSAPI_TOKEN` for SMS.
- Choose the video service. The default, meet.jit.si, is free but asks the host to sign in, and there is no
  data processing agreement; for health-related calls consider your own Jitsi or a paid provider (`MEETING_BASE_URL`).
- Run it behind an HTTPS reverse proxy with `TRUST_PROXY=true`, and back up the database.
