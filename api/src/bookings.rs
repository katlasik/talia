//! Public API: availability, booking, and managing a visit through its private link.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use lettre::Address;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    config::{Config, Service},
    error::{ApiError, ApiResult},
    holidays::is_holiday,
    limit::ClientIp,
    notify,
    slots::{Rules, Span, Window, day_slots},
    store::timestamp,
};

const MAX_UPCOMING_PER_EMAIL: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Onsite,
    Online,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Onsite => "onsite",
            Mode::Online => "online",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Booking {
    pub id: Uuid,
    pub manage_token: Uuid,
    pub service_slug: String,
    pub service_name: String,
    pub price_pln: i32,
    pub mode: String,
    #[serde(with = "timestamp")]
    pub starts_at: DateTime<Utc>,
    #[serde(with = "timestamp")]
    pub ends_at: DateTime<Utc>,
    /// ends_at plus the break between visits
    #[serde(with = "timestamp")]
    pub blocked_until: DateTime<Utc>,
    /// confirmed, cancelled
    pub status: String,
    pub cancelled_by: Option<String>,
    pub client_name: String,
    pub client_email: String,
    /// Lowercase client_email, for counting one client's visits.
    pub email_key: String,
    pub client_phone: String,
    pub client_note: String,
    pub sms_reminder: bool,
    pub meeting_url: Option<String>,
}

/// RFC 3339 in the practice's time zone: the browser shows the hour as written.
pub fn local_time(cfg: &Config, at: DateTime<Utc>) -> String {
    at.with_timezone(&cfg.tz).to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn find_service<'a>(cfg: &'a Config, slug: &str, mode: Mode) -> ApiResult<&'a Service> {
    let service =
        cfg.services.iter().find(|s| s.slug == slug).ok_or_else(|| ApiError::not_found("Nie ma takiej usługi."))?;
    let offered = match mode {
        Mode::Onsite => service.onsite,
        Mode::Online => service.online,
    };
    if !offered {
        return Err(ApiError::invalid("Ta usługa nie jest dostępna w wybranej formie."));
    }
    Ok(service)
}

struct Day {
    date: NaiveDate,
    free: Vec<String>,
    taken: Vec<String>,
}

/// Free and taken slots per day. `moving` is a booking whose own time counts as free.
async fn open_days(
    state: &AppState,
    duration_min: i32,
    mode: Mode,
    from: NaiveDate,
    to: NaiveDate,
    moving: Option<Uuid>,
) -> ApiResult<Vec<Day>> {
    let cfg = &state.cfg;
    let now = Utc::now();
    let today = now.with_timezone(&cfg.tz).date_naive();
    let from = from.max(today);
    let to = to.min(today + Duration::days(cfg.horizon_days));
    if from > to {
        return Ok(vec![]);
    }

    let (hours, calendar, time_off) =
        tokio::try_join!(state.store.hours(), state.store.calendar(), state.store.time_off())?;
    let booked: Vec<Span> =
        calendar.iter().filter(|v| Some(v.booking_id) != moving).map(|v| (v.starts_at, v.blocked_until)).collect();
    let closed: Vec<Span> = time_off.iter().map(|t| (t.starts_at, t.ends_at)).collect();

    let rules = Rules {
        tz: cfg.tz,
        duration: Duration::minutes(duration_min.into()),
        buffer: cfg.buffer,
        earliest: now + cfg.min_notice,
        booked: &booked,
        closed: &closed,
    };
    Ok(from
        .iter_days()
        .take_while(|day| *day <= to)
        .filter(|day| !is_holiday(*day))
        .map(|day| {
            use chrono::Datelike;
            let weekday = day.weekday().number_from_monday() as i16;
            let today: Vec<Window> = hours
                .iter()
                .filter(|h| h.weekday == weekday && (h.mode == "any" || h.mode == mode.as_str()))
                .map(|h| Window { start: h.start_time, end: h.end_time })
                .collect();
            let slots = day_slots(day, &today, &rules);
            let text = |list: Vec<DateTime<chrono_tz::Tz>>| {
                list.iter().map(|s| s.to_rfc3339_opts(SecondsFormat::Secs, false)).collect()
            };
            Day { date: day, free: text(slots.free), taken: text(slots.taken) }
        })
        .collect())
}

/// Checks the requested time against the same calculation the calendar uses.
async fn ensure_open(
    state: &AppState,
    duration_min: i32,
    mode: Mode,
    starts_at: DateTime<Utc>,
    moving: Option<Uuid>,
) -> ApiResult<()> {
    let day = starts_at.with_timezone(&state.cfg.tz).date_naive();
    let wanted = local_time(&state.cfg, starts_at);
    let days = open_days(state, duration_min, mode, day, day, moving).await?;
    if days.iter().any(|day| day.free.contains(&wanted)) { Ok(()) } else { Err(ApiError::slot_taken()) }
}

#[derive(Deserialize)]
pub struct AvailabilityQuery {
    service: String,
    mode: Mode,
    /// Manage token of a visit being moved.
    moving: Option<Uuid>,
}

pub async fn availability(
    State(state): State<AppState>,
    Query(query): Query<AvailabilityQuery>,
) -> ApiResult<Json<Value>> {
    let (duration, moving) = match query.moving {
        Some(token) => {
            let booking = by_token(&state, token).await?;
            ((booking.ends_at - booking.starts_at).num_minutes() as i32, Some(booking.id))
        }
        None => (find_service(&state.cfg, &query.service, query.mode)?.duration_min, None),
    };
    let today = Utc::now().with_timezone(&state.cfg.tz).date_naive();
    let last = today + Duration::days(state.cfg.horizon_days);
    let days: Vec<Value> = open_days(&state, duration, query.mode, today, last, moving)
        .await?
        .into_iter()
        .filter(|day| !day.free.is_empty() || !day.taken.is_empty())
        .map(|day| json!({ "date": day.date, "slots": day.free, "taken": day.taken }))
        .collect();
    Ok(Json(json!({ "from": today, "to": last, "days": days })))
}

#[derive(Deserialize)]
pub struct NewBooking {
    service: String,
    mode: Mode,
    starts_at: DateTime<Utc>,
    name: String,
    email: String,
    phone: String,
    #[serde(default)]
    note: String,
    sms_reminder: bool,
    consent: bool,
    /// Hidden from people; only bots fill it in.
    #[serde(default)]
    website: String,
}

pub fn clean_name(name: &str) -> ApiResult<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if !(2..=100).contains(&name.chars().count()) {
        return Err(ApiError::invalid("Podaj imię i nazwisko."));
    }
    Ok(name)
}

pub fn clean_email(email: &str) -> ApiResult<String> {
    let email = email.trim();
    match email.parse::<Address>() {
        Ok(address) if email.len() <= 254 && address.domain().contains('.') => Ok(email.to_owned()),
        _ => Err(ApiError::invalid("Sprawdź adres e-mail, np. anna@example.com.")),
    }
}

/// Stores numbers as +48123123123; nine digits alone are taken as Polish.
pub fn clean_phone(phone: &str) -> ApiResult<String> {
    let error = || ApiError::invalid("Sprawdź numer telefonu, np. 600 700 800.");
    let compact: String = phone.chars().filter(|c| !c.is_whitespace() && !"-()".contains(*c)).collect();
    let (international, digits) = match compact.strip_prefix('+').or_else(|| compact.strip_prefix("00")) {
        Some(rest) => (true, rest),
        None => (false, compact.as_str()),
    };
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(error());
    }
    match (international, digits.len()) {
        (false, 9) => Ok(format!("+48{digits}")),
        (false, 11) if digits.starts_with("48") => Ok(format!("+{digits}")),
        (true, 8..=15) => Ok(format!("+{digits}")),
        _ => Err(error()),
    }
}

pub async fn create(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Json(input): Json<NewBooking>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.limiter.check("booking", &ip, 10)?;
    if !input.website.is_empty() {
        return Err(ApiError::invalid("Nie udało się wysłać formularza."));
    }
    let name = clean_name(&input.name)?;
    let email = clean_email(&input.email)?;
    let phone = clean_phone(&input.phone)?;
    let note = input.note.trim();
    if note.chars().count() > 1000 {
        return Err(ApiError::invalid("Wiadomość może mieć najwyżej 1000 znaków."));
    }
    if !input.consent {
        return Err(ApiError::invalid("Potwierdź zapoznanie się z polityką prywatności."));
    }

    let service = find_service(&state.cfg, &input.service, input.mode)?;
    let upcoming = state.store.upcoming_for_email(&email).await?;
    if upcoming >= MAX_UPCOMING_PER_EMAIL {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "too_many",
            "Na ten adres jest już zapisanych kilka wizyt. Kolejną umów telefonicznie.",
        ));
    }
    ensure_open(&state, service.duration_min, input.mode, input.starts_at, None).await?;

    let client = Client { name, email, phone, note: note.to_owned(), sms_reminder: input.sms_reminder };
    let booking = insert_booking(&state, service, input.mode, input.starts_at, client, By::Client).await?;
    Ok((StatusCode::CREATED, Json(json!({ "token": booking.manage_token }))))
}

/// Who makes a change. The practice gets no e-mail about its own changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Client,
    Practice,
}

/// Cleaned contact details. E-mail and phone are empty when the practice did not enter them.
pub struct Client {
    pub name: String,
    pub email: String,
    pub phone: String,
    pub note: String,
    pub sms_reminder: bool,
}

/// Saves a visit with its messages. The store refuses one that overlaps another.
pub async fn insert_booking(
    state: &AppState,
    service: &Service,
    mode: Mode,
    starts_at: DateTime<Utc>,
    client: Client,
    by: By,
) -> ApiResult<Booking> {
    let ends_at = starts_at + Duration::minutes(service.duration_min.into());
    let meeting_url =
        (mode == Mode::Online).then(|| format!("{}{}", state.cfg.meeting_base_url, Uuid::new_v4().simple()));

    let booking = Booking {
        id: Uuid::new_v4(),
        manage_token: Uuid::new_v4(),
        service_slug: service.slug.clone(),
        service_name: service.name.clone(),
        price_pln: service.price_pln,
        mode: mode.as_str().into(),
        starts_at,
        ends_at,
        blocked_until: ends_at + state.cfg.buffer,
        status: "confirmed".into(),
        cancelled_by: None,
        email_key: client.email.to_lowercase(),
        client_name: client.name,
        client_email: client.email,
        client_phone: client.phone,
        client_note: client.note,
        sms_reminder: client.sms_reminder,
        meeting_url,
    };
    let mut messages = notify::change_messages(&booking, "confirmed", by);
    messages.extend(notify::reminder_messages(&booking));
    state.store.create_booking(&booking, messages).await?;
    Ok(booking)
}

async fn by_token(state: &AppState, token: Uuid) -> ApiResult<Booking> {
    state
        .store
        .booking_by_token(token)
        .await?
        .ok_or_else(|| ApiError::not_found("Nie znaleźliśmy tej wizyty. Sprawdź, czy link jest pełny."))
}

fn visit_json(cfg: &Config, booking: &Booking) -> Value {
    json!({
        "service": booking.service_slug,
        "service_name": booking.service_name,
        "price_pln": booking.price_pln,
        "mode": booking.mode,
        "starts_at": local_time(cfg, booking.starts_at),
        "ends_at": local_time(cfg, booking.ends_at),
        "status": booking.status,
        "cancelled_by": booking.cancelled_by,
        "meeting_url": booking.meeting_url,
        "sms_reminder": booking.sms_reminder,
        "can_change": can_change(cfg, booking),
        "change_limit_hours": cfg.change_limit.num_hours(),
    })
}

fn can_change(cfg: &Config, booking: &Booking) -> bool {
    booking.status == "confirmed" && Utc::now() + cfg.change_limit <= booking.starts_at
}

fn ensure_changeable(cfg: &Config, booking: &Booking) -> ApiResult<()> {
    if can_change(cfg, booking) {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::CONFLICT,
        "too_late",
        "Tej wizyty nie można już zmienić online. Zadzwoń do gabinetu.",
    ))
}

pub async fn visit(State(state): State<AppState>, Path(token): Path<Uuid>) -> ApiResult<Json<Value>> {
    Ok(Json(visit_json(&state.cfg, &by_token(&state, token).await?)))
}

pub async fn cancel(State(state): State<AppState>, Path(token): Path<Uuid>) -> ApiResult<Json<Value>> {
    let booking = by_token(&state, token).await?;
    ensure_changeable(&state.cfg, &booking)?;
    let booking = cancel_booking(&state, booking.id, By::Client).await?;
    Ok(Json(visit_json(&state.cfg, &booking)))
}

pub async fn cancel_booking(state: &AppState, id: Uuid, by: By) -> ApiResult<Booking> {
    let cancel = |mut booking: Booking| {
        if booking.status != "confirmed" || booking.starts_at <= Utc::now() {
            return Err(ApiError::not_active());
        }
        booking.status = "cancelled".into();
        booking.cancelled_by = Some(if by == By::Client { "client" } else { "practice" }.into());
        let messages = notify::change_messages(&booking, "cancelled", by);
        Ok((booking, messages))
    };
    state.store.change_booking(id, cancel).await
}

#[derive(Deserialize)]
pub struct Move {
    starts_at: DateTime<Utc>,
}

pub async fn reschedule(
    State(state): State<AppState>,
    Path(token): Path<Uuid>,
    Json(input): Json<Move>,
) -> ApiResult<Json<Value>> {
    let booking = by_token(&state, token).await?;
    ensure_changeable(&state.cfg, &booking)?;
    if booking.starts_at == input.starts_at {
        return Err(ApiError::invalid("To jest obecny termin wizyty. Wybierz inny."));
    }
    let duration = booking.ends_at - booking.starts_at;
    let mode = if booking.mode == "online" { Mode::Online } else { Mode::Onsite };
    ensure_open(&state, duration.num_minutes() as i32, mode, input.starts_at, Some(booking.id)).await?;
    let booking = move_booking(&state, &booking, input.starts_at, By::Client).await?;
    Ok(Json(visit_json(&state.cfg, &booking)))
}

/// Changes the time, keeping the length, and replaces messages that describe the old time.
pub async fn move_booking(state: &AppState, booking: &Booking, starts_at: DateTime<Utc>, by: By) -> ApiResult<Booking> {
    let old_start = booking.starts_at;
    let change = |mut booking: Booking| {
        // Matching the old time as well makes two simultaneous moves safe.
        if booking.status != "confirmed" || booking.starts_at != old_start {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "changed",
                "Ta wizyta właśnie się zmieniła. Odśwież stronę.",
            ));
        }
        booking.ends_at = starts_at + (booking.ends_at - booking.starts_at);
        booking.starts_at = starts_at;
        booking.blocked_until = booking.ends_at + state.cfg.buffer;
        let mut messages = notify::change_messages(&booking, "rescheduled", by);
        messages.extend(notify::reminder_messages(&booking));
        Ok((booking, messages))
    };
    state.store.change_booking(booking.id, change).await
}

pub async fn calendar_file(State(state): State<AppState>, Path(token): Path<Uuid>) -> ApiResult<impl IntoResponse> {
    let booking = by_token(&state, token).await?;
    let site = &state.cfg.site;
    let escape = |s: &str| s.replace('\\', "\\\\").replace(',', "\\,").replace(';', "\\;");
    let place = match &booking.meeting_url {
        Some(url) => url.clone(),
        None => format!("{}, {} {}", site.street, site.postcode, site.city),
    };
    let stamp = |at: DateTime<Utc>| at.format("%Y%m%dT%H%M%SZ").to_string();
    let status = if booking.status == "confirmed" { "CONFIRMED" } else { "CANCELLED" };
    let body = [
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//Talia//Wizyty//PL".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", booking.id),
        format!("DTSTAMP:{}", stamp(Utc::now())),
        format!("DTSTART:{}", stamp(booking.starts_at)),
        format!("DTEND:{}", stamp(booking.ends_at)),
        format!("SUMMARY:{}", escape(&site.practice)),
        format!("LOCATION:{}", escape(&place)),
        format!("STATUS:{status}"),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR\r\n".to_owned(),
    ]
    .join("\r\n");
    Ok((
        [
            (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"wizyta.ics\""),
        ],
        body,
    ))
}

#[derive(Deserialize)]
pub struct ContactMessage {
    name: String,
    email: String,
    message: String,
    consent: bool,
    #[serde(default)]
    website: String,
}

pub async fn contact(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Json(input): Json<ContactMessage>,
) -> ApiResult<StatusCode> {
    state.limiter.check("contact", &ip, 5)?;
    let name = clean_name(&input.name)?;
    let email = clean_email(&input.email)?;
    let message = input.message.trim();
    if !(5..=3000).contains(&message.chars().count()) {
        return Err(ApiError::invalid("Napisz wiadomość (od 5 do 3000 znaków)."));
    }
    if !input.consent {
        return Err(ApiError::invalid("Potwierdź zapoznanie się z polityką prywatności."));
    }
    if !input.website.is_empty() {
        return Err(ApiError::invalid("Nie udało się wysłać formularza."));
    }
    let sent = state.notifier.send_contact(&name, &email, message).await;
    if let Err(error) = sent {
        tracing::error!(%error, "contact message not sent");
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_unavailable",
            format!("Wiadomość nie została wysłana. Zadzwoń: {}.", state.cfg.site.phone),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_phone_numbers() {
        assert_eq!(clean_phone("600 700 800").unwrap(), "+48600700800");
        assert_eq!(clean_phone("48600700800").unwrap(), "+48600700800");
        assert_eq!(clean_phone("0044 (20) 7946-0000").unwrap(), "+442079460000");
        for bad in ["", "12345", "600700800x", "+", "600700800700"] {
            assert!(clean_phone(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_broken_emails() {
        assert!(clean_email(" anna@example.com ").is_ok());
        for bad in ["anna", "anna@", "anna@localhost", "a@b.pl\r\nBcc: x@y.pl"] {
            assert!(clean_email(bad).is_err(), "{bad}");
        }
    }
}
