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

const WEEKDAYS: [&str; 7] = ["poniedziałek", "wtorek", "środa", "czwartek", "piątek", "sobota", "niedziela"];
const MONTHS: [&str; 12] = [
    "stycznia",
    "lutego",
    "marca",
    "kwietnia",
    "maja",
    "czerwca",
    "lipca",
    "sierpnia",
    "września",
    "października",
    "listopada",
    "grudnia",
];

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
        self.send_mail(to, Some(reply_to), "Wiadomość ze strony", body).await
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
    let Some(expected) = &state.cfg.worker_token else { return Err(ApiError::not_found("Nie ma takiego adresu.")) };
    let given =
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if !given.is_some_and(|given| same_secret(given, expected)) {
        return Err(ApiError::unauthorized("Brak dostępu."));
    }
    let started = Instant::now();
    let mut processed = 0;
    while started.elapsed() < SEND_DUE_LIMIT {
        match state.notifier.send_next(&state.store).await {
            Ok(true) => processed += 1,
            Ok(false) => break,
            Err(error) => {
                tracing::error!(%error, "sending due messages");
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "Nie udało się wysłać wiadomości.",
                ));
            }
        }
    }
    Ok(Json(json!({ "processed": processed })))
}

fn long_date(cfg: &Config, at: DateTime<Utc>) -> String {
    let at = at.with_timezone(&cfg.tz);
    format!(
        "{}, {} {} {}, godz. {}",
        WEEKDAYS[at.weekday().num_days_from_monday() as usize],
        at.day(),
        MONTHS[at.month0() as usize],
        at.year(),
        at.format("%H:%M")
    )
}

/// No Polish letters (fits one SMS) and no mention of what the visit is for:
/// the text can show up on a locked screen.
fn sms_text(cfg: &Config, booking: &Booking) -> String {
    let at = booking.starts_at.with_timezone(&cfg.tz);
    let place = if booking.mode == "online" { "online, link w e-mailu".to_owned() } else { plain(&cfg.site.street) };
    format!(
        "Przypomnienie: wizyta {} o {}, {}. {}, tel. {}",
        at.format("%d.%m"),
        at.format("%H:%M"),
        place,
        plain(&cfg.site.practice),
        cfg.site.phone.replace(' ', "")
    )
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
        Some(url) => format!("online, link do rozmowy: {url}"),
        None => format!("{}, {} {}", site.street, site.postcode, site.city),
    };
    format!(
        "Termin: {}\nRodzaj: {}\nMiejsce: {}\nCena: {} zł",
        long_date(cfg, booking.starts_at),
        booking.service_name,
        place,
        booking.price_pln
    )
}

fn client_mail(cfg: &Config, booking: &Booking, kind: &str) -> (String, String) {
    let when = long_date(cfg, booking.starts_at);
    let practice = &cfg.site.practice;
    let signature = format!("{practice}\ntel. {}", cfg.site.phone);
    if kind == "cancelled" {
        let intro = if booking.cancelled_by.as_deref() == Some("practice") {
            "Gabinet musiał odwołać Twoją wizytę:"
        } else {
            "Potwierdzamy odwołanie wizyty:"
        };
        return (
            format!("Wizyta odwołana: {when}"),
            format!(
                "Dzień dobry,\n\n{intro}\n{when}\n\nNowy termin możesz wybrać tutaj:\n{}/rezerwacja/\n\n{signature}\n",
                cfg.public_url
            ),
        );
    }
    let (subject, intro) = match kind {
        "rescheduled" => (format!("Nowy termin wizyty: {when}"), "Termin Twojej wizyty został zmieniony."),
        "reminder" => (format!("Przypomnienie o wizycie: {when}"), "Przypominamy o zbliżającej się wizycie."),
        _ => (format!("Wizyta potwierdzona: {when}"), "Twoja wizyta jest umówiona."),
    };
    let body = format!(
        "Dzień dobry,\n\n{intro}\n\n{}\n\nTermin możesz zmienić lub odwołać najpóźniej {} godz. przed wizytą:\n{}/wizyta/#{}\n\n{signature}\n",
        details(cfg, booking),
        cfg.change_limit.num_hours(),
        cfg.public_url,
        booking.manage_token
    );
    (subject, body)
}

/// Visits added in the panel may lack contact details.
fn or_dash(text: &str) -> &str {
    if text.is_empty() { "brak" } else { text }
}

fn practice_mail(cfg: &Config, booking: &Booking, kind: &str) -> (String, String) {
    let when = long_date(cfg, booking.starts_at);
    let label = match kind {
        "cancelled" => "Odwołana wizyta",
        "rescheduled" => "Zmiana terminu",
        _ => "Nowa wizyta",
    };
    // The client's note stays in the panel, so it is not copied into a mailbox.
    let note =
        if booking.client_note.is_empty() { "" } else { "\nKlient zostawił wiadomość, przeczytasz ją w panelu.\n" };
    let body = format!(
        "{label}\n\n{}\n\nKlient: {}\nTelefon: {}\nE-mail: {}\n{note}\nPanel: {}/panel/\n",
        details(cfg, booking),
        booking.client_name,
        or_dash(&booking.client_phone),
        or_dash(&booking.client_email),
        cfg.public_url
    );
    (format!("{label}: {when}"), body)
}
