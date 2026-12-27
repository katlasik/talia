//! Outbox of e-mails and text messages, and the worker that sends them.

use std::{
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
};
use chrono::{DateTime, Datelike, Duration, Utc};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
};
use rust_i18n::t;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    admin::same_secret,
    bookings::{Booking, By},
    config::Config,
    error::{ApiError, ApiResult},
    store::{Notification, Store},
};

/// The e-mail goes out while the visit can still be moved online, the SMS a day before.
const EMAIL_REMINDER_HOURS: i64 = 48;
const SMS_REMINDER_HOURS: i64 = 24;
const MAX_ATTEMPTS: i32 = 6;
/// One delivery can take 20 seconds and the scheduler waits 60 for an answer, so no new one starts after this.
const SEND_DUE_LIMIT: StdDuration = StdDuration::from_secs(30);

fn message(booking: &Booking, (recipient, channel, kind): (&str, &str, &str), send_at: DateTime<Utc>) -> Notification {
    Notification {
        id: Uuid::new_v4(),
        booking_id: booking.id,
        recipient: recipient.into(),
        channel: channel.into(),
        kind: kind.into(),
        send_at,
        status: "pending".into(),
        attempts: 0,
        last_error: None,
        sent_at: None,
    }
}

/// Messages about a change, to send at once.
pub fn change_messages(booking: &Booking, kind: &str, by: By) -> Vec<Notification> {
    let now = Utc::now();
    let mut messages = vec![];
    if !booking.client_email.is_empty() {
        messages.push(message(booking, ("client", "email", kind), now));
    }
    if by == By::Client {
        messages.push(message(booking, ("practice", "email", kind), now));
    }
    messages
}

/// Reminders whose moment has already passed are left out: the confirmation covers them.
pub fn reminder_messages(booking: &Booking) -> Vec<Notification> {
    let now = Utc::now();
    let mut messages = vec![];
    let email_at = booking.starts_at - Duration::hours(EMAIL_REMINDER_HOURS);
    if !booking.client_email.is_empty() && email_at > now {
        messages.push(message(booking, ("client", "email", "reminder"), email_at));
    }
    let sms_at = booking.starts_at - Duration::hours(SMS_REMINDER_HOURS);
    if booking.sms_reminder && sms_at > now {
        messages.push(message(booking, ("client", "sms", "reminder"), sms_at));
    }
    messages
}

pub struct Notifier {
    cfg: Arc<Config>,
    mail: Option<(AsyncSmtpTransport<Tokio1Executor>, Mailbox)>,
    http: reqwest::Client,
}

enum Outcome {
    Sent,
    Skipped(&'static str),
}

impl Notifier {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        let mail = match &cfg.smtp {
            Some(smtp) => Some((
                AsyncSmtpTransport::<Tokio1Executor>::from_url(&smtp.url)
                    .context("SMTP_URL")?
                    .timeout(Some(StdDuration::from_secs(20)))
                    .build(),
                smtp.from.parse().context("MAIL_FROM")?,
            )),
            None => None,
        };
        let http = reqwest::Client::builder().timeout(StdDuration::from_secs(20)).build()?;
        Ok(Self { cfg, mail, http })
    }

    async fn send_mail(&self, to: Mailbox, reply_to: Option<Mailbox>, subject: &str, body: String) -> Result<()> {
        let (transport, from) = self.mail.as_ref().context("SMTP is not configured")?;
        let mut message = Message::builder().from(from.clone()).to(to).subject(subject);
        if let Some(reply_to) = reply_to {
            message = message.reply_to(reply_to);
        }
        transport.send(message.header(ContentType::TEXT_PLAIN).body(body)?).await?;
        Ok(())
    }

    pub async fn send_contact(&self, name: &str, email: &str, message: &str) -> Result<()> {
        let to = self.cfg.practice_email.as_deref().context("PRACTICE_EMAIL is not configured")?.parse()?;
        let reply_to = Mailbox::new(Some(name.to_owned()), email.parse()?);
        let body = format!("{message}\n\n{name}\n{email}\n");
        self.send_mail(to, Some(reply_to), &t!("practice_mail.contact_subject"), body).await
    }

    async fn send_sms(&self, to: &str, text: &str) -> Result<()> {
        let sms = self.cfg.sms.as_ref().context("SMS is not configured")?;
        let mut form =
            vec![("to", to.trim_start_matches('+')), ("message", text), ("encoding", "utf-8"), ("format", "json")];
        if let Some(sender) = &sms.sender {
            form.push(("from", sender));
        }
        let response = self.http.post(&sms.url).bearer_auth(&sms.token).form(&form).send().await?;
        let status = response.status();
        let body: Value = response.json().await.context("SMSAPI: unreadable response")?;
        // SMSAPI reports most failures inside the JSON body.
        if let Some(code) = body.get("error").filter(|e| !e.is_null()) {
            bail!("SMSAPI error {code}: {}", body["message"].as_str().unwrap_or(""));
        }
        let item_error = body["list"][0]["error"].clone();
        if !item_error.is_null() {
            bail!("SMSAPI rejected the message: {item_error}");
        }
        if !status.is_success() || body["count"].as_i64().unwrap_or(0) < 1 {
            bail!("SMSAPI: unexpected response, HTTP {status}");
        }
        Ok(())
    }

    async fn deliver(&self, store: &Store, due: &Notification) -> Result<Outcome> {
        let Some(booking) = store.booking(due.booking_id).await? else {
            return Ok(Outcome::Skipped("visit deleted"));
        };
        if due.kind != "cancelled" && booking.status == "cancelled" {
            return Ok(Outcome::Skipped("visit cancelled"));
        }
        if due.kind == "reminder" && booking.starts_at <= Utc::now() {
            return Ok(Outcome::Skipped("visit already started"));
        }
        if due.channel == "sms" {
            if self.cfg.sms.is_none() {
                return Ok(Outcome::Skipped("SMS is not configured"));
            }
            self.send_sms(&booking.client_phone, &sms_text(&self.cfg, &booking)).await?;
            return Ok(Outcome::Sent);
        }
        if self.mail.is_none() {
            return Ok(Outcome::Skipped("SMTP is not configured"));
        }
        let (to, (subject, body)) = if due.recipient == "practice" {
            let Some(email) = &self.cfg.practice_email else {
                return Ok(Outcome::Skipped("PRACTICE_EMAIL is not configured"));
            };
            (email.parse()?, practice_mail(&self.cfg, &booking, &due.kind))
        } else {
            let to = Mailbox::new(Some(booking.client_name.clone()), booking.client_email.parse()?);
            (to, client_mail(&self.cfg, &booking, &due.kind))
        };
        self.send_mail(to, None, &subject, body).await?;
        Ok(Outcome::Sent)
    }

    /// Sends one due message. Returns false when there is nothing to do.
    pub async fn send_next(&self, store: &Store) -> Result<bool> {
        let Some(mut due) = store.claim_due().await? else { return Ok(false) };
        due.last_error = None;
        match self.deliver(store, &due).await {
            Ok(Outcome::Sent) => {
                due.status = "sent".into();
                due.sent_at = Some(Utc::now());
            }
            Ok(Outcome::Skipped(why)) => {
                due.status = "skipped".into();
                due.last_error = Some(why.to_owned());
            }
            Err(error) => {
                let error = format!("{error:#}");
                tracing::warn!(id = %due.id, attempts = due.attempts, %error, "notification not sent");
                due.status = if due.attempts >= MAX_ATTEMPTS { "failed" } else { "pending" }.into();
                due.last_error = Some(error);
                due.send_at = Utc::now() + Duration::minutes(1 << due.attempts.min(MAX_ATTEMPTS));
            }
        }
        store.finish(&due).await?;
        Ok(true)
    }

    pub async fn run(&self, store: Store) {
        loop {
            match self.send_next(&store).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::error!(%error, "notification worker"),
            }
            tokio::time::sleep(StdDuration::from_secs(10)).await;
        }
    }
}

/// Called every minute by Cloud Scheduler.
pub async fn send_due(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let Some(expected) = &state.cfg.worker_token else { return Err(ApiError::not_found(t!("errors.no_such_address"))) };
    let given =
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if !given.is_some_and(|given| same_secret(given, expected)) {
        return Err(ApiError::unauthorized(t!("errors.no_access")));
    }
    let started = Instant::now();
    let mut processed = 0;
    while started.elapsed() < SEND_DUE_LIMIT {
        match state.notifier.send_next(&state.store).await {
            Ok(true) => processed += 1,
            Ok(false) => break,
            Err(error) => {
                tracing::error!(%error, "sending due messages");
                return Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", t!("errors.sending_failed")));
            }
        }
    }
    Ok(Json(json!({ "processed": processed })))
}

fn long_date(cfg: &Config, at: DateTime<Utc>) -> String {
    let at = at.with_timezone(&cfg.tz);
    t!(
        "dates.full",
        weekday = t!(format!("dates.weekdays.{}", at.weekday().number_from_monday())),
        day = at.day(),
        month = t!(format!("dates.months.{}", at.month())),
        year = at.year(),
        time = at.format("%H:%M")
    )
    .into()
}

/// No Polish letters (fits one SMS) and no mention of what the visit is for:
/// the text can show up on a locked screen.
fn sms_text(cfg: &Config, booking: &Booking) -> String {
    let at = booking.starts_at.with_timezone(&cfg.tz);
    let place = if booking.mode == "online" { t!("sms.online") } else { cfg.site.street.as_str().into() };
    plain(&t!(
        "sms.reminder",
        date = at.format("%d.%m"),
        time = at.format("%H:%M"),
        place = place,
        practice = cfg.site.practice,
        phone = cfg.site.phone.replace(' ', "")
    ))
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            'Ą' => 'A',
            'Ć' => 'C',
            'Ę' => 'E',
            'Ł' => 'L',
            'Ń' => 'N',
            'Ó' => 'O',
            'Ś' => 'S',
            'Ź' | 'Ż' => 'Z',
            other => other,
        })
        .collect()
}

fn details(cfg: &Config, booking: &Booking) -> String {
    let site = &cfg.site;
    let place = match &booking.meeting_url {
        Some(url) => t!("visit.online", url = url).into(),
        None => format!("{}, {} {}", site.street, site.postcode, site.city),
    };
    t!(
        "visit.details",
        when = long_date(cfg, booking.starts_at),
        service = booking.service_name,
        place = place,
        price = booking.price_pln
    )
    .into()
}

fn client_mail(cfg: &Config, booking: &Booking, kind: &str) -> (String, String) {
    let when = long_date(cfg, booking.starts_at);
    let (practice, phone) = (&cfg.site.practice, &cfg.site.phone);
    if kind == "cancelled" {
        let intro = if booking.cancelled_by.as_deref() == Some("practice") {
            t!("client_mail.cancelled.by_practice")
        } else {
            t!("client_mail.cancelled.by_client")
        };
        let link = format!("{}/rezerwacja/", cfg.public_url);
        return (
            t!("client_mail.cancelled.subject", when = when).into(),
            t!(
                "client_mail.cancelled.body",
                intro = intro,
                when = when,
                link = link,
                practice = practice,
                phone = phone
            )
            .into(),
        );
    }
    let (subject, intro) = match kind {
        "rescheduled" => (t!("client_mail.rescheduled.subject", when = when), t!("client_mail.rescheduled.intro")),
        "reminder" => (t!("client_mail.reminder.subject", when = when), t!("client_mail.reminder.intro")),
        _ => (t!("client_mail.confirmed.subject", when = when), t!("client_mail.confirmed.intro")),
    };
    let body = t!(
        "client_mail.body",
        intro = intro,
        details = details(cfg, booking),
        hours = cfg.change_limit.num_hours(),
        link = format!("{}/wizyta/#{}", cfg.public_url, booking.manage_token),
        practice = practice,
        phone = phone
    );
    (subject.into(), body.into())
}

/// Visits added in the panel may lack contact details.
fn or_dash(text: &str) -> String {
    if text.is_empty() { t!("practice_mail.no_contact").into() } else { text.to_owned() }
}

fn practice_mail(cfg: &Config, booking: &Booking, kind: &str) -> (String, String) {
    let label = match kind {
        "cancelled" => t!("practice_mail.cancelled"),
        "rescheduled" => t!("practice_mail.rescheduled"),
        _ => t!("practice_mail.confirmed"),
    };
    // The client's note stays in the panel, so it is not copied into a mailbox.
    let note =
        if booking.client_note.is_empty() { String::new() } else { format!("\n{}\n", t!("practice_mail.has_note")) };
    let body = t!(
        "practice_mail.body",
        label = label,
        details = details(cfg, booking),
        name = booking.client_name,
        phone = or_dash(&booking.client_phone),
        email = or_dash(&booking.client_email),
        note = note,
        link = format!("{}/panel/", cfg.public_url)
    );
    (t!("practice_mail.subject", label = label, when = long_date(cfg, booking.starts_at)).into(), body.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let (site, services) = Config::content().unwrap();
        Config {
            site,
            services,
            public_url: "https://talia.example".into(),
            tz: chrono_tz::Europe::Warsaw,
            buffer: Duration::minutes(10),
            min_notice: Duration::hours(12),
            change_limit: Duration::hours(24),
            horizon_days: 60,
            meeting_base_url: "https://meet.example/".into(),
            admin_password: "secret".into(),
            practice_email: None,
            smtp: None,
            sms: None,
            trust_proxy: false,
            worker_token: None,
        }
    }

    fn visit() -> Booking {
        let starts_at: DateTime<Utc> = "2027-01-05T08:00:00Z".parse().unwrap();
        Booking {
            id: Uuid::nil(),
            manage_token: Uuid::nil(),
            service_slug: "pierwsza-konsultacja".into(),
            service_name: "Pierwsza konsultacja".into(),
            price_pln: 200,
            mode: "onsite".into(),
            starts_at,
            ends_at: starts_at + Duration::minutes(50),
            blocked_until: starts_at + Duration::minutes(60),
            status: "confirmed".into(),
            cancelled_by: None,
            client_name: "Anna Nowak".into(),
            client_email: "anna@example.com".into(),
            email_key: "anna@example.com".into(),
            client_phone: String::new(),
            client_note: "a private matter".into(),
            sms_reminder: true,
            meeting_url: None,
        }
    }

    // The wording belongs to content/text/api, so these tests look only at the facts in it.

    fn assert_has(text: &str, facts: &[&str]) {
        for fact in facts {
            assert!(text.contains(fact), "no {fact:?} in: {text}");
        }
        assert!(!text.contains("%{"), "unfilled: {text}");
    }

    #[test]
    fn client_mails_tell_when_where_and_how_to_change() {
        let cfg = config();
        let mut subjects = std::collections::HashSet::new();
        for kind in ["confirmed", "rescheduled", "reminder"] {
            let (subject, body) = client_mail(&cfg, &visit(), kind);
            assert_has(&subject, &["5", "2027", "09:00"]);
            let link = "https://talia.example/wizyta/#00000000-0000-0000-0000-000000000000";
            assert_has(&body, &["09:00", "Pierwsza konsultacja", "200", "24", link]);
            assert_has(&body, &[&cfg.site.street, &cfg.site.practice, &cfg.site.phone]);
            subjects.insert(subject);
        }
        assert_eq!(subjects.len(), 3, "each kind has its own subject");
        let online = Booking { meeting_url: Some("https://meet.example/x".into()), ..visit() };
        assert_has(&client_mail(&cfg, &online, "confirmed").1, &["https://meet.example/x"]);
    }

    #[test]
    fn cancellation_mail_tells_who_cancelled() {
        let cfg = config();
        let by = |who: &str| client_mail(&cfg, &Booking { cancelled_by: Some(who.into()), ..visit() }, "cancelled");
        let (subject, body) = by("practice");
        assert_has(&subject, &["5", "2027", "09:00"]);
        assert_has(&body, &["09:00", "https://talia.example/rezerwacja/", &cfg.site.phone]);
        assert_ne!(body, by("client").1);
    }

    #[test]
    fn practice_mail_leaves_the_note_out() {
        let (subject, body) = practice_mail(&config(), &visit(), "confirmed");
        assert_has(&subject, &["5", "2027", "09:00"]);
        assert_has(&body, &["Anna Nowak", "anna@example.com", "https://talia.example/panel/"]);
        assert!(!body.contains(&visit().client_note), "{body}");
        let quiet = Booking { client_note: String::new(), ..visit() };
        assert_ne!(body, practice_mail(&config(), &quiet, "confirmed").1, "says that there is a note");
    }

    #[test]
    fn sms_has_no_polish_letters() {
        for mode in ["onsite", "online"] {
            let text = sms_text(&config(), &Booking { mode: mode.into(), ..visit() });
            assert_has(&text, &["05.01", "09:00", "+48000000000"]);
            assert!(text.is_ascii(), "{text}");
        }
    }
}
