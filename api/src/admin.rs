//! The psychologist's panel: visits, weekly hours and time off.

use axum::{
    Json,
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::IntoResponse,
};
use chrono::{DateTime, Duration, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::{
    AppState,
    bookings::{
        Booking, By, Client, Mode, cancel_booking, clean_email, clean_name, clean_phone, find_service, insert_booking,
        local_time, move_booking,
    },
    error::{ApiError, ApiResult},
    limit::ClientIp,
};

const COOKIE: &str = "talia_session";
const SESSION_HOURS: i64 = 12;

fn hash(value: &str) -> Vec<u8> {
    Sha256::digest(value.as_bytes()).to_vec()
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

fn cookie(state: &AppState, value: &str, max_age: i64) -> String {
    let secure = if state.cfg.public_url.starts_with("https://") { "; Secure" } else { "" };
    format!("{COOKIE}={value}; Path=/api/admin; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}")
}

/// Extractor that lets only a signed-in psychologist through.
pub struct Admin;

impl FromRequestParts<AppState> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let denied = || ApiError::unauthorized("Zaloguj się, aby korzystać z panelu.");
        let token = session_token(&parts.headers).ok_or_else(denied)?;
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_sessions WHERE token_hash = $1 AND expires_at > now())",
        )
        .bind(hash(token))
        .fetch_one(&state.pool)
        .await?;
        if valid { Ok(Admin) } else { Err(denied()) }
    }
}

#[derive(Deserialize)]
pub struct Login {
    password: String,
}

pub async fn login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Json(input): Json<Login>,
) -> ApiResult<impl IntoResponse> {
    state.limiter.check("login", &ip, 10)?;
    let matches: bool = hash(&input.password).ct_eq(&hash(&state.cfg.admin_password)).into();
    if !matches {
        return Err(ApiError::unauthorized("Nieprawidłowe hasło."));
    }
    // Two v4 UUIDs: 244 random bits from the operating system.
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    sqlx::query("DELETE FROM admin_sessions WHERE expires_at <= now()").execute(&state.pool).await?;
    sqlx::query("INSERT INTO admin_sessions (token_hash, expires_at) VALUES ($1, $2)")
        .bind(hash(&token))
        .bind(Utc::now() + Duration::hours(SESSION_HOURS))
        .execute(&state.pool)
        .await?;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie(&state, &token, SESSION_HOURS * 3600))]))
}

pub async fn logout(_: Admin, State(state): State<AppState>, headers: HeaderMap) -> ApiResult<impl IntoResponse> {
    if let Some(token) = session_token(&headers) {
        sqlx::query("DELETE FROM admin_sessions WHERE token_hash = $1").bind(hash(token)).execute(&state.pool).await?;
    }
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie(&state, "", 0))]))
}

pub async fn list_bookings(_: Admin, State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let bookings: Vec<Booking> =
        sqlx::query_as("SELECT * FROM bookings WHERE status = 'confirmed' AND ends_at > now() ORDER BY starts_at")
            .fetch_all(&state.pool)
            .await?;
    let failed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT booking_id FROM notifications WHERE status = 'failed' AND recipient = 'client'",
    )
    .fetch_all(&state.pool)
    .await?;
    let bookings: Vec<Value> = bookings
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "service_name": b.service_name,
                "price_pln": b.price_pln,
                "mode": b.mode,
                "starts_at": local_time(&state.cfg, b.starts_at),
                "ends_at": local_time(&state.cfg, b.ends_at),
                "name": b.client_name,
                "email": b.client_email,
                "phone": b.client_phone,
                "note": b.client_note,
                "meeting_url": b.meeting_url,
                "message_failed": failed.contains(&b.id),
            })
        })
        .collect();
    Ok(Json(json!({
        "bookings": bookings,
        "mail_enabled": state.cfg.smtp.is_some(),
        "sms_enabled": state.cfg.sms.is_some(),
    })))
}

pub async fn cancel(_: Admin, State(state): State<AppState>, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    cancel_booking(&state.pool, id, By::Practice).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Local time as typed in the panel, e.g. 2027-01-04T09:00
fn parse_local(state: &AppState, value: &str) -> ApiResult<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .ok()
        .and_then(|local| state.cfg.tz.from_local_datetime(&local).earliest())
        .map(|at| at.with_timezone(&Utc))
        .ok_or_else(|| ApiError::invalid("Podaj datę i godzinę."))
}

/// The practice may pick any future time, also outside opening hours and during time off.
fn visit_time(state: &AppState, value: &str) -> ApiResult<DateTime<Utc>> {
    let at = parse_local(state, value)?;
    if at <= Utc::now() {
        return Err(ApiError::invalid("Ten termin już minął. Wybierz późniejszy."));
    }
    Ok(at)
}

fn explain_overlap(state: &AppState, error: ApiError) -> ApiError {
    if error.code != "slot_taken" {
        return error;
    }
    let message = format!(
        "Ten termin nachodzi na inną wizytę albo na {} min przerwy między wizytami. Wybierz inny.",
        state.cfg.buffer.num_minutes()
    );
    ApiError { message, ..error }
}

#[derive(Deserialize)]
pub struct NewVisit {
    service: String,
    mode: Mode,
    starts_at: String,
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    sms_reminder: bool,
}

pub async fn create(
    _: Admin,
    State(state): State<AppState>,
    Json(input): Json<NewVisit>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let starts_at = visit_time(&state, &input.starts_at)?;
    let optional = |value: &str, clean: fn(&str) -> ApiResult<String>| match value.trim() {
        "" => Ok(String::new()),
        value => clean(value),
    };
    let client = Client {
        name: clean_name(&input.name)?,
        email: optional(&input.email, clean_email)?,
        phone: optional(&input.phone, clean_phone)?,
        note: input.note.trim().to_owned(),
        sms_reminder: input.sms_reminder,
    };
    if client.note.chars().count() > 1000 {
        return Err(ApiError::invalid("Notatka może mieć najwyżej 1000 znaków."));
    }
    if client.sms_reminder && client.phone.is_empty() {
        return Err(ApiError::invalid("Podaj telefon, żeby wysłać przypomnienie SMS-em."));
    }
    let service = find_service(&state.pool, &input.service, input.mode).await?;
    let booking = insert_booking(&state, &service, input.mode, starts_at, client, By::Practice)
        .await
        .map_err(|e| explain_overlap(&state, e))?;
    Ok((StatusCode::CREATED, Json(json!({ "id": booking.id }))))
}

#[derive(Deserialize)]
pub struct MoveVisit {
    starts_at: String,
}

pub async fn reschedule(
    _: Admin,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(input): Json<MoveVisit>,
) -> ApiResult<StatusCode> {
    let starts_at = visit_time(&state, &input.starts_at)?;
    let booking: Booking =
        sqlx::query_as("SELECT * FROM bookings WHERE id = $1 AND status = 'confirmed' AND starts_at > now()")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| {
                ApiError::new(StatusCode::CONFLICT, "not_active", "Ta wizyta już się zaczęła lub jest odwołana.")
            })?;
    if booking.starts_at == starts_at {
        return Err(ApiError::invalid("To jest obecny termin wizyty. Wybierz inny."));
    }
    move_booking(&state, &booking, starts_at, By::Practice).await.map_err(|e| explain_overlap(&state, e))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Weekly opening hours, in the practice's local time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Hours {
    /// 1 = Monday
    pub weekday: i16,
    #[serde(with = "hhmm")]
    pub start_time: NaiveTime,
    #[serde(with = "hhmm")]
    pub end_time: NaiveTime,
    /// onsite, online, any
    pub mode: String,
}

mod hhmm {
    use chrono::NaiveTime;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(time: &NaiveTime, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&time.format("%H:%M").to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveTime, D::Error> {
        NaiveTime::parse_from_str(&String::deserialize(d)?, "%H:%M").map_err(D::Error::custom)
    }
}

pub async fn get_hours(_: Admin, State(state): State<AppState>) -> ApiResult<Json<Vec<Hours>>> {
    let hours = sqlx::query_as(
        "SELECT weekday, start_time, end_time, mode FROM availability_rules ORDER BY weekday, start_time",
    )
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(hours))
}

/// Replaces the whole week. Existing bookings stay as they are.
pub async fn put_hours(
    _: Admin,
    State(state): State<AppState>,
    Json(hours): Json<Vec<Hours>>,
) -> ApiResult<StatusCode> {
    if hours.len() > 50 {
        return Err(ApiError::invalid("Zbyt wiele przedziałów godzin."));
    }
    for h in &hours {
        if !(1..=7).contains(&h.weekday) || !["onsite", "online", "any"].contains(&h.mode.as_str()) {
            return Err(ApiError::invalid("Nieprawidłowy dzień lub forma wizyty."));
        }
        if h.start_time >= h.end_time {
            return Err(ApiError::invalid("Godzina zakończenia musi być późniejsza niż rozpoczęcia."));
        }
    }
    let mut tx = state.pool.begin().await?;
    sqlx::query("DELETE FROM availability_rules").execute(&mut *tx).await?;
    for h in &hours {
        sqlx::query("INSERT INTO availability_rules (weekday, start_time, end_time, mode) VALUES ($1, $2, $3, $4)")
            .bind(h.weekday)
            .bind(h.start_time)
            .bind(h.end_time)
            .bind(&h.mode)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_time_off(_: Admin, State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let rows: Vec<(i64, DateTime<Utc>, DateTime<Utc>, String)> =
        sqlx::query_as("SELECT id, starts_at, ends_at, note FROM time_off WHERE ends_at > now() ORDER BY starts_at")
            .fetch_all(&state.pool)
            .await?;
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|(id, from, to, note)| {
            json!({ "id": id, "starts_at": local_time(&state.cfg, from), "ends_at": local_time(&state.cfg, to), "note": note })
        })
        .collect();
    Ok(Json(json!(rows)))
}

#[derive(Deserialize)]
pub struct NewTimeOff {
    starts_at: String,
    ends_at: String,
    #[serde(default)]
    note: String,
}

pub async fn add_time_off(
    _: Admin,
    State(state): State<AppState>,
    Json(input): Json<NewTimeOff>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (from, to) = (parse_local(&state, &input.starts_at)?, parse_local(&state, &input.ends_at)?);
    if from >= to {
        return Err(ApiError::invalid("Koniec przerwy musi być późniejszy niż początek."));
    }
    let note: String = input.note.trim().chars().take(200).collect();
    sqlx::query("INSERT INTO time_off (starts_at, ends_at, note) VALUES ($1, $2, $3)")
        .bind(from)
        .bind(to)
        .bind(note)
        .execute(&state.pool)
        .await?;
    // Booked visits are never cancelled silently; the panel warns about them instead.
    let conflicts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bookings WHERE status = 'confirmed' AND starts_at < $2 AND ends_at > $1",
    )
    .bind(from)
    .bind(to)
    .fetch_one(&state.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "conflicts": conflicts }))))
}

pub async fn delete_time_off(_: Admin, State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM time_off WHERE id = $1").bind(id).execute(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}
