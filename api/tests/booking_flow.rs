//! End-to-end API tests. Each test gets its own database (needs DATABASE_URL).

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use chrono::Duration;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use talia_api::{
    AppState, api,
    config::{Config, Sms},
    sync_services,
};
use tower::ServiceExt;

const PASSWORD: &str = "test-password-123";

async fn setup(pool: &PgPool, tweak: impl FnOnce(&mut Config)) -> (Router, AppState) {
    let (site, services) = Config::content().unwrap();
    let mut cfg = Config {
        site,
        services,
        public_url: "http://localhost".into(),
        tz: chrono_tz::Europe::Warsaw,
        buffer: Duration::minutes(10),
        min_notice: Duration::hours(12),
        change_limit: Duration::hours(24),
        horizon_days: 60,
        meeting_base_url: "https://meet.example/".into(),
        admin_password: PASSWORD.into(),
        practice_email: None,
        smtp: None,
        sms: None,
        trust_proxy: false,
    };
    tweak(&mut cfg);
    sync_services(pool, &cfg).await.unwrap();
    let state = AppState::new(pool.clone(), cfg).unwrap();
    (api(state.clone()), state)
}

async fn call(app: &Router, method: &str, uri: &str, cookie: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// All free slots, skipping the first days so change limits and reminders apply.
async fn slots(app: &Router, mode: &str) -> Vec<String> {
    let uri = format!("/api/availability?service=pierwsza-konsultacja&mode={mode}");
    let (status, body) = call(app, "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK);
    body["days"]
        .as_array()
        .unwrap()
        .iter()
        .skip(5)
        .flat_map(|d| d["slots"].as_array().unwrap())
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

fn booking(starts_at: &str, mode: &str) -> Value {
    json!({
        "service": "pierwsza-konsultacja", "mode": mode, "starts_at": starts_at,
        "name": "Anna Nowak", "email": "anna@example.com", "phone": "600 700 800",
        "note": "Dzień dobry", "sms_reminder": true, "consent": true
    })
}

async fn count(pool: &PgPool, filter: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM notifications WHERE {filter}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn login(app: &Router) -> String {
    let request = Request::post("/api/admin/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "password": PASSWORD }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    cookie.split(';').next().unwrap().to_owned()
}

#[sqlx::test]
async fn book_move_and_cancel(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    let free = slots(&app, "online").await;
    let (first, second) = (&free[0], &free[1]);

    let (status, body) = call(&app, "POST", "/api/bookings", None, Some(booking(first, "online"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let visit = format!("/api/visits/{}", body["token"].as_str().unwrap());
    assert!(!slots(&app, "online").await.contains(first));
    // The same hour is gone for on-site visits as well: there is one psychologist.
    assert!(!slots(&app, "onsite").await.contains(first));
    // Confirmation to both sides, plus e-mail and SMS reminders.
    assert_eq!(count(&pool, "kind = 'confirmed'").await, 2);
    assert_eq!(count(&pool, "kind = 'reminder' AND channel = 'email'").await, 1);
    assert_eq!(count(&pool, "kind = 'reminder' AND channel = 'sms'").await, 1);

    let (status, body) = call(&app, "GET", &visit, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["starts_at"], *first);
    assert!(body["meeting_url"].as_str().unwrap().starts_with("https://meet.example/"));

    let (status, body) =
        call(&app, "POST", &format!("{visit}/reschedule"), None, Some(json!({ "starts_at": second }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["starts_at"], *second);
    let free = slots(&app, "online").await;
    assert!(free.contains(first) && !free.contains(second));
    let reminder_matches: bool = sqlx::query_scalar(
        "SELECT bool_and(n.send_at IN (b.starts_at - interval '48 hours', b.starts_at - interval '24 hours')) AND count(*) = 2
           FROM notifications n JOIN bookings b ON b.id = n.booking_id WHERE n.kind = 'reminder'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(reminder_matches, "reminders follow the new time");

    let (status, body) = call(&app, "POST", &format!("{visit}/cancel"), None, None).await;
    assert_eq!((status, &body["status"]), (StatusCode::OK, &json!("cancelled")));
    assert!(slots(&app, "online").await.contains(second));
    assert_eq!(count(&pool, "kind = 'reminder' AND status = 'pending'").await, 0);
    let (status, _) = call(&app, "POST", &format!("{visit}/cancel"), None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[sqlx::test]
async fn simultaneous_bookings_get_one_winner(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    let slot = slots(&app, "online").await.remove(0);
    let attempt = || call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "online")));
    let results = tokio::join!(attempt(), attempt(), attempt(), attempt());
    let mut statuses = [results.0.0, results.1.0, results.2.0, results.3.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT, StatusCode::CONFLICT, StatusCode::CONFLICT]);
}

#[sqlx::test]
async fn rejects_times_outside_the_calendar(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    let slot = slots(&app, "onsite").await.remove(0);
    let shifted = (chrono::DateTime::parse_from_rfc3339(&slot).unwrap() + Duration::minutes(17)).to_rfc3339();
    for time in [shifted.as_str(), "2020-01-06T09:00:00+01:00", "2099-01-05T09:00:00+01:00"] {
        let (status, _) = call(&app, "POST", "/api/bookings", None, Some(booking(time, "onsite"))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{time}");
    }
    let mut no_consent = booking(&slot, "onsite");
    no_consent["consent"] = json!(false);
    let (status, _) = call(&app, "POST", "/api/bookings", None, Some(no_consent)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn late_changes_are_refused(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    let slot = slots(&app, "onsite").await.remove(0);
    let (_, body) = call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "onsite"))).await;
    sqlx::query(
        "UPDATE bookings SET starts_at = now() + interval '3 hours', ends_at = now() + interval '4 hours',
                blocked_until = now() + interval '4 hours'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let uri = format!("/api/visits/{}/cancel", body["token"].as_str().unwrap());
    let (status, body) = call(&app, "POST", &uri, None, None).await;
    assert_eq!((status, &body["code"]), (StatusCode::CONFLICT, &json!("too_late")));
}

#[sqlx::test]
async fn panel_requires_login_and_controls_the_calendar(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    for (method, uri) in [
        ("GET", "/api/admin/bookings"),
        ("POST", "/api/admin/bookings/00000000-0000-0000-0000-000000000000/reschedule"),
        ("GET", "/api/admin/hours"),
        ("GET", "/api/admin/time-off"),
        ("DELETE", "/api/admin/time-off/1"),
        ("POST", "/api/admin/logout"),
    ] {
        assert_eq!(call(&app, method, uri, None, None).await.0, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let wrong = call(&app, "POST", "/api/admin/login", None, Some(json!({ "password": "nope" }))).await;
    assert_eq!(wrong.0, StatusCode::UNAUTHORIZED);

    let cookie = login(&app).await;
    let cookie = Some(cookie.as_str());
    let slot = slots(&app, "onsite").await.remove(0);
    call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "onsite"))).await;
    let (_, body) = call(&app, "GET", "/api/admin/bookings", cookie, None).await;
    assert_eq!(body["bookings"][0]["phone"], "+48600700800");

    let day = &slot[..10];
    let off = json!({ "starts_at": format!("{day}T00:00"), "ends_at": format!("{day}T23:59") });
    let (status, body) = call(&app, "POST", "/api/admin/time-off", cookie, Some(off)).await;
    assert_eq!((status, &body["conflicts"]), (StatusCode::CREATED, &json!(1)));
    assert!(!slots(&app, "onsite").await.iter().any(|s| s.starts_with(day)));

    let hours = json!([{ "weekday": 3, "start_time": "10:00", "end_time": "11:00", "mode": "online" }]);
    let (status, _) = call(&app, "PUT", "/api/admin/hours", cookie, Some(hours)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(slots(&app, "onsite").await.is_empty());

    assert_eq!(call(&app, "POST", "/api/admin/logout", cookie, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(call(&app, "GET", "/api/admin/hours", cookie, None).await.0, StatusCode::UNAUTHORIZED);
}

/// Hours shown crossed out in the calendar.
async fn taken(app: &Router) -> Vec<Value> {
    let (_, body) =
        call(app, "GET", "/api/availability?service=pierwsza-konsultacja&mode=onsite", None, None).await;
    body["days"].as_array().unwrap().iter().flat_map(|d| d["taken"].as_array().unwrap().clone()).collect()
}

#[sqlx::test]
async fn practice_adds_and_moves_visits(pool: PgPool) {
    let (app, _) = setup(&pool, |_| {}).await;
    let free = slots(&app, "onsite").await;
    let (first, second) = (&free[0], &free[1]);
    let visit = |starts_at: &str| {
        json!({ "service": "pierwsza-konsultacja", "mode": "onsite", "starts_at": starts_at, "name": "Jan Kowalski" })
    };
    let uri = "/api/admin/bookings";
    assert_eq!(call(&app, "POST", uri, None, Some(visit(&first[..16]))).await.0, StatusCode::UNAUTHORIZED);

    let cookie = login(&app).await;
    let cookie = Some(cookie.as_str());
    let (status, body) = call(&app, "POST", uri, cookie, Some(visit(&first[..16]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(taken(&app).await, [json!(first)]);
    assert!(!slots(&app, "onsite").await.contains(first));
    // No contact details and the practice's own change: nobody to write to.
    assert_eq!(count(&pool, "TRUE").await, 0);

    let (status, clash) = call(&app, "POST", uri, cookie, Some(visit(&first[..16]))).await;
    assert_eq!((status, &clash["code"]), (StatusCode::CONFLICT, &json!("slot_taken")));
    assert_eq!(call(&app, "POST", uri, cookie, Some(visit("2020-01-06T09:00"))).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let mut sms_without_phone = visit(&second[..16]);
    sms_without_phone["sms_reminder"] = json!(true);
    assert_eq!(call(&app, "POST", uri, cookie, Some(sms_without_phone)).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    let mv = format!("{uri}/{}/reschedule", body["id"].as_str().unwrap());
    let (status, body) = call(&app, "POST", &mv, cookie, Some(json!({ "starts_at": &second[..16] }))).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(taken(&app).await, [json!(second)]);

    // Outside opening hours, with contact details: the client gets a confirmation and reminders.
    let mut evening = visit(&format!("{}T21:30", &first[..10]));
    evening["email"] = json!("jan@example.com");
    evening["phone"] = json!("600 700 800");
    evening["sms_reminder"] = json!(true);
    let (status, body) = call(&app, "POST", uri, cookie, Some(evening)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(count(&pool, "recipient = 'client'").await, 3);
    assert_eq!(count(&pool, "recipient = 'practice'").await, 0);
}

/// Runs a fake SMSAPI that answers every request with `reply`.
async fn fake_sms(reply: Value) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let handler = move |body: String| {
        let _ = sender.send(body);
        let reply = reply.clone();
        async move { axum::Json(reply) }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sms.do", listener.local_addr().unwrap());
    let router = Router::new().route("/sms.do", axum::routing::post(handler));
    tokio::spawn(async move { axum::serve(listener, router).await });
    (url, receiver)
}

async fn booked_with_sms_due(pool: &PgPool, reply: Value) -> (AppState, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let (url, received) = fake_sms(reply).await;
    let (app, state) = setup(pool, |cfg| cfg.sms = Some(Sms { url, token: "t".into(), sender: None })).await;
    let slot = slots(&app, "onsite").await.remove(0);
    call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "onsite"))).await;
    sqlx::query("DELETE FROM notifications WHERE channel <> 'sms'").execute(pool).await.unwrap();
    sqlx::query("UPDATE notifications SET send_at = now()").execute(pool).await.unwrap();
    (state, received)
}

#[sqlx::test]
async fn sms_reminder_is_sent_once(pool: PgPool) {
    let reply = json!({ "count": 1, "list": [{ "id": "1", "error": null }] });
    let (state, mut received) = booked_with_sms_due(&pool, reply).await;
    assert!(state.notifier.send_next(&pool).await.unwrap());
    assert!(!state.notifier.send_next(&pool).await.unwrap());
    let body = received.recv().await.unwrap();
    assert!(body.contains("to=48600700800") && body.contains("Przypomnienie"), "{body}");
    assert_eq!(count(&pool, "status = 'sent' AND sent_at IS NOT NULL").await, 1);
}

#[sqlx::test]
async fn failed_sms_is_retried_later(pool: PgPool) {
    let (state, _received) = booked_with_sms_due(&pool, json!({ "error": 103, "message": "No credits" })).await;
    assert!(state.notifier.send_next(&pool).await.unwrap());
    assert_eq!(
        count(&pool, "status = 'pending' AND attempts = 1 AND send_at > now() AND last_error LIKE '%No credits%'").await,
        1
    );
    sqlx::query("UPDATE notifications SET attempts = 5, send_at = now()").execute(&pool).await.unwrap();
    state.notifier.send_next(&pool).await.unwrap();
    assert_eq!(count(&pool, "status = 'failed'").await, 1);
}
