//! Public API: availability, booking, and managing a visit through its private link.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use chrono::{DateTime, Days, Duration, NaiveDate, NaiveTime, SecondsFormat, Utc};
use lettre::Address;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    AppState,
    config::Config,
    error::{ApiError, ApiResult},
    holidays::is_holiday,
    limit::ClientIp,
    notify,
    slots::{Rules, Span, Window, day_slots},
    store::timestamp,
};

const MAX_UPCOMING_PER_EMAIL: i64 = 5;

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

#[derive(sqlx::FromRow)]
pub struct Service {
    slug: String,
    name: String,
    duration_min: i32,
    price_pln: i32,
    onsite: bool,
    online: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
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
    #[sqlx(default)]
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

pub async fn find_service(pool: &PgPool, slug: &str, mode: Mode) -> ApiResult<Service> {
    let service: Service = sqlx::query_as("SELECT * FROM services WHERE slug = $1 AND active")
        .bind(slug)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ApiError::not_found("Nie ma takiej usługi."))?;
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

    let windows: Vec<(i16, NaiveTime, NaiveTime)> =
        sqlx::query_as("SELECT weekday, start_time, end_time FROM availability_rules WHERE mode IN ('any', $1)")
            .bind(mode.as_str())
            .fetch_all(&state.pool)
            .await?;

    // One spare day on each side makes the time zone offset irrelevant here.
    let range_from = (from - Days::new(1)).and_time(NaiveTime::MIN).and_utc();
    let range_to = (to + Days::new(2)).and_time(NaiveTime::MIN).and_utc();
    let booked: Vec<Span> = sqlx::query_as(
        "SELECT starts_at, blocked_until FROM bookings
          WHERE status = 'confirmed' AND id IS DISTINCT FROM $3 AND starts_at < $2 AND blocked_until > $1",
    )
    .bind(range_from)
    .bind(range_to)
    .bind(moving)
    .fetch_all(&state.pool)
    .await?;
    let closed: Vec<Span> =
        sqlx::query_as("SELECT starts_at, ends_at FROM time_off WHERE starts_at < $2 AND ends_at > $1")
            .bind(range_from)
            .bind(range_to)
            .fetch_all(&state.pool)
            .await?;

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
            let today: Vec<Window> =
                windows.iter().filter(|(w, ..)| *w == weekday).map(|&(_, start, end)| Window { start, end }).collect();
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
            let booking = by_token(&state.pool, token).await?;
            ((booking.ends_at - booking.starts_at).num_minutes() as i32, Some(booking.id))
        }
        None => (find_service(&state.pool, &query.service, query.mode).await?.duration_min, None),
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

    let service = find_service(&state.pool, &input.service, input.mode).await?;
    let upcoming: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bookings
          WHERE lower(client_email) = lower($1) AND status = 'confirmed' AND starts_at > now()",
    )
    .bind(&email)
    .fetch_one(&state.pool)
    .await?;
    if upcoming >= MAX_UPCOMING_PER_EMAIL {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "too_many",
            "Na ten adres jest już zapisanych kilka wizyt. Kolejną umów telefonicznie.",
        ));
    }
    ensure_open(&state, service.duration_min, input.mode, input.starts_at, None).await?;

    let client = Client { name, email, phone, note: note.to_owned(), sms_reminder: input.sms_reminder };
    let booking = insert_booking(&state, &service, input.mode, input.starts_at, client, By::Client).await?;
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

/// Saves a visit with its messages. The database refuses one that overlaps another.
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

    let mut tx = state.pool.begin().await?;
    let booking: Booking = sqlx::query_as(
        "INSERT INTO bookings (service_slug, service_name, price_pln, mode, starts_at, ends_at, blocked_until,
                               client_name, client_email, client_phone, client_note, sms_reminder, meeting_url)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING *",
    )
    .bind(&service.slug)
    .bind(&service.name)
    .bind(service.price_pln)
    .bind(mode.as_str())
    .bind(starts_at)
    .bind(ends_at)
    .bind(ends_at + state.cfg.buffer)
    .bind(client.name)
    .bind(client.email)
    .bind(client.phone)
    .bind(client.note)
    .bind(client.sms_reminder)
    .bind(meeting_url)
    .fetch_one(&mut *tx)
    .await?;
    notify::enqueue_change(&mut tx, &booking, "confirmed", by).await?;
    notify::enqueue_reminders(&mut tx, &booking).await?;
    tx.commit().await?;
    Ok(booking)
}

async fn by_token(pool: &PgPool, token: Uuid) -> ApiResult<Booking> {
    sqlx::query_as("SELECT * FROM bookings WHERE manage_token = $1")
        .bind(token)
        .fetch_optional(pool)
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
    Ok(Json(visit_json(&state.cfg, &by_token(&state.pool, token).await?)))
}

pub async fn cancel(State(state): State<AppState>, Path(token): Path<Uuid>) -> ApiResult<Json<Value>> {
    let booking = by_token(&state.pool, token).await?;
    ensure_changeable(&state.cfg, &booking)?;
    let booking = cancel_booking(&state.pool, booking.id, By::Client).await?;
    Ok(Json(visit_json(&state.cfg, &booking)))
}

pub async fn cancel_booking(pool: &PgPool, id: Uuid, by: By) -> ApiResult<Booking> {
    let mut tx = pool.begin().await?;
    let booking: Booking = sqlx::query_as(
        "UPDATE bookings SET status = 'cancelled', cancelled_by = $2
          WHERE id = $1 AND status = 'confirmed' AND starts_at > now() RETURNING *",
    )
    .bind(id)
    .bind(if by == By::Client { "client" } else { "practice" })
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "not_active", "Ta wizyta już się odbyła lub jest odwołana."))?;
    notify::drop_pending(&mut tx, id).await?;
    notify::enqueue_change(&mut tx, &booking, "cancelled", by).await?;
    tx.commit().await?;
    Ok(booking)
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
    let booking = by_token(&state.pool, token).await?;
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
    let ends_at = starts_at + (booking.ends_at - booking.starts_at);
    let mut tx = state.pool.begin().await?;
    // Matching the old time as well makes two simultaneous moves safe.
    let booking: Booking = sqlx::query_as(
        "UPDATE bookings SET starts_at = $2, ends_at = $3, blocked_until = $4
          WHERE id = $1 AND status = 'confirmed' AND starts_at = $5 RETURNING *",
    )
    .bind(booking.id)
    .bind(starts_at)
    .bind(ends_at)
    .bind(ends_at + state.cfg.buffer)
    .bind(booking.starts_at)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "changed", "Ta wizyta właśnie się zmieniła. Odśwież stronę."))?;
    notify::drop_pending(&mut tx, booking.id).await?;
    notify::enqueue_change(&mut tx, &booking, "rescheduled", by).await?;
    notify::enqueue_reminders(&mut tx, &booking).await?;
    tx.commit().await?;
    Ok(booking)
}

pub async fn calendar_file(State(state): State<AppState>, Path(token): Path<Uuid>) -> ApiResult<impl IntoResponse> {
    let booking = by_token(&state.pool, token).await?;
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
