//! Outbox of e-mails and text messages, and the worker that sends them.

use std::{sync::Arc, time::Duration as StdDuration};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Utc};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{
    bookings::{Booking, By},
    config::Config,
};

/// The e-mail goes out while the visit can still be moved online, the SMS a day before.
const EMAIL_REMINDER_HOURS: i64 = 48;
const SMS_REMINDER_HOURS: i64 = 24;
const MAX_ATTEMPTS: i32 = 6;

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

type Tx<'a> = Transaction<'a, Postgres>;

async fn enqueue(
    tx: &mut Tx<'_>,
    booking: Uuid,
    (recipient, channel, kind): (&str, &str, &str),
    send_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO notifications (booking_id, recipient, channel, kind, send_at) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(booking)
    .bind(recipient)
    .bind(channel)
    .bind(kind)
    .bind(send_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn enqueue_change(tx: &mut Tx<'_>, booking: &Booking, kind: &str, by: By) -> sqlx::Result<()> {
    let now = Utc::now();
    if !booking.client_email.is_empty() {
        enqueue(tx, booking.id, ("client", "email", kind), now).await?;
    }
    if by == By::Client {
        enqueue(tx, booking.id, ("practice", "email", kind), now).await?;
    }
    Ok(())
}

/// Reminders whose moment has already passed are left out: the confirmation covers them.
pub async fn enqueue_reminders(tx: &mut Tx<'_>, booking: &Booking) -> sqlx::Result<()> {
    let now = Utc::now();
    let email_at = booking.starts_at - Duration::hours(EMAIL_REMINDER_HOURS);
    if !booking.client_email.is_empty() && email_at > now {
        enqueue(tx, booking.id, ("client", "email", "reminder"), email_at).await?;
    }
    let sms_at = booking.starts_at - Duration::hours(SMS_REMINDER_HOURS);
    if booking.sms_reminder && sms_at > now {
        enqueue(tx, booking.id, ("client", "sms", "reminder"), sms_at).await?;
    }
    Ok(())
}

/// After a change, anything not sent yet describes the old state.
pub async fn drop_pending(tx: &mut Tx<'_>, booking: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM notifications WHERE booking_id = $1 AND status = 'pending'")
        .bind(booking)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub struct Notifier {
    cfg: Arc<Config>,
    mail: Option<(AsyncSmtpTransport<Tokio1Executor>, Mailbox)>,
    http: reqwest::Client,
}

#[derive(sqlx::FromRow)]
struct Due {
    id: i64,
    booking_id: Uuid,
    recipient: String,
    channel: String,
    kind: String,
    attempts: i32,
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

    async fn deliver(&self, pool: &PgPool, due: &Due) -> Result<Outcome> {
        let booking: Booking =
            sqlx::query_as("SELECT * FROM bookings WHERE id = $1").bind(due.booking_id).fetch_one(pool).await?;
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
    pub async fn send_next(&self, pool: &PgPool) -> Result<bool> {
        // Pushing send_at forward leases the row: if we crash, it is retried later.
        let due: Option<Due> = sqlx::query_as(
            "UPDATE notifications SET status = 'sending', attempts = attempts + 1,
                    send_at = now() + interval '5 minutes'
              WHERE id = (SELECT id FROM notifications
                           WHERE status IN ('pending', 'sending') AND send_at <= now()
                           ORDER BY send_at LIMIT 1 FOR UPDATE SKIP LOCKED)
              RETURNING id, booking_id, recipient, channel, kind, attempts",
        )
        .fetch_optional(pool)
        .await?;
        let Some(due) = due else { return Ok(false) };

        let (status, error, retry_min) = match self.deliver(pool, &due).await {
            Ok(Outcome::Sent) => ("sent", None, 0),
            Ok(Outcome::Skipped(why)) => ("skipped", Some(why.to_owned()), 0),
            Err(error) => {
                let error = format!("{error:#}");
                tracing::warn!(id = due.id, attempts = due.attempts, %error, "notification not sent");
                let status = if due.attempts >= MAX_ATTEMPTS { "failed" } else { "pending" };
                (status, Some(error), 1 << due.attempts.min(MAX_ATTEMPTS))
            }
        };
        sqlx::query(
            "UPDATE notifications SET status = $2, last_error = $3,
                    sent_at = CASE WHEN $2 = 'sent' THEN now() END,
                    send_at = now() + make_interval(mins => $4)
              WHERE id = $1",
        )
        .bind(due.id)
        .bind(status)
        .bind(error)
        .bind(retry_min)
        .execute(pool)
        .await?;
        Ok(true)
    }

    pub async fn run(&self, pool: PgPool) {
        loop {
            match self.send_next(&pool).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::error!(%error, "notification worker"),
            }
            tokio::time::sleep(StdDuration::from_secs(10)).await;
        }
    }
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
