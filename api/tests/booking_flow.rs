//! End-to-end API tests against the Firestore emulator (needs FIRESTORE_EMULATOR_HOST). Each test uses its own project.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use talia_api::{
    AppState, api, app,
    bookings::Booking,
    config::{Config, Sms},
    store::{Notification, Store},
};
use tower::ServiceExt;
use uuid::Uuid;

const PASSWORD: &str = "test-password-123";

async fn setup(tweak: impl FnOnce(&mut Config)) -> (Router, AppState) {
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
        worker_token: None,
    };
    tweak(&mut cfg);
    assert!(std::env::var("FIRESTORE_EMULATOR_HOST").is_ok(), "set FIRESTORE_EMULATOR_HOST (see `make test`)");
    let store = Store::connect(&format!("test-{}", Uuid::new_v4().simple())).await.unwrap();
    let state = AppState::new(store, cfg).unwrap();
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

/// Id of the visit behind a private link.
async fn id_of(state: &AppState, token: &Value) -> Uuid {
    let token = token.as_str().unwrap().parse().unwrap();
    state.store.booking_by_token(token).await.unwrap().unwrap().id
}

/// A visit's messages as sorted "recipient channel kind".
async fn messages(state: &AppState, id: Uuid) -> Vec<String> {
    let messages = state.store.messages(id).await.unwrap();
    let mut list: Vec<_> = messages.iter().map(|m| format!("{} {} {}", m.recipient, m.channel, m.kind)).collect();
    list.sort();
    list
}

async fn login(app: &Router) -> String {
    let request = Request::post("/api/admin/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "password": PASSWORD }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    // Firebase Hosting passes on only a cookie with exactly this name.
    assert!(cookie.starts_with("__session="), "{cookie}");
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    cookie.split(';').next().unwrap().to_owned()
}

#[tokio::test]
async fn book_move_and_cancel() {
    let (app, state) = setup(|_| {}).await;
    let free = slots(&app, "online").await;
    let (first, second) = (&free[0], &free[1]);

    let (status, body) = call(&app, "POST", "/api/bookings", None, Some(booking(first, "online"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let visit = format!("/api/visits/{}", body["token"].as_str().unwrap());
    let id = id_of(&state, &body["token"]).await;
    assert!(!slots(&app, "online").await.contains(first));
    // The same hour is gone for on-site visits as well: there is one psychologist.
    assert!(!slots(&app, "onsite").await.contains(first));
    // Confirmation to both sides, plus e-mail and SMS reminders.
    assert_eq!(
        messages(&state, id).await,
        ["client email confirmed", "client email reminder", "client sms reminder", "practice email confirmed"]
    );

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
    assert_eq!(
        messages(&state, id).await,
        ["client email reminder", "client email rescheduled", "client sms reminder", "practice email rescheduled"]
    );
    let starts_at: DateTime<Utc> = second.parse().unwrap();
    for message in state.store.messages(id).await.unwrap().iter().filter(|m| m.kind == "reminder") {
        let hours = if message.channel == "sms" { 24 } else { 48 };
        assert_eq!(message.send_at, starts_at - Duration::hours(hours), "reminders follow the new time");
    }

    let (status, body) = call(&app, "POST", &format!("{visit}/cancel"), None, None).await;
    assert_eq!((status, &body["status"]), (StatusCode::OK, &json!("cancelled")));
    assert!(slots(&app, "online").await.contains(second));
    assert_eq!(messages(&state, id).await, ["client email cancelled", "practice email cancelled"]);
    let (status, _) = call(&app, "POST", &format!("{visit}/cancel"), None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn simultaneous_bookings_get_one_winner() {
    let (app, _) = setup(|_| {}).await;
    let slot = slots(&app, "online").await.remove(0);
    let attempt = || call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "online")));
    let results = tokio::join!(attempt(), attempt(), attempt(), attempt());
    let mut statuses = [results.0.0, results.1.0, results.2.0, results.3.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT, StatusCode::CONFLICT, StatusCode::CONFLICT]);
}

#[tokio::test]
async fn rejects_times_outside_the_calendar() {
    let (app, _) = setup(|_| {}).await;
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

#[tokio::test]
async fn late_changes_are_refused() {
    let (app, state) = setup(|_| {}).await;
    let slot = slots(&app, "onsite").await.remove(0);
    let (_, body) = call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "onsite"))).await;
    let id = id_of(&state, &body["token"]).await;
    let soon = Utc::now() + Duration::hours(3);
    let bring_forward = |mut booking: Booking| {
        booking.starts_at = soon;
        booking.ends_at = soon + Duration::hours(1);
        booking.blocked_until = booking.ends_at;
        Ok((booking, vec![]))
    };
    state.store.change_booking(id, bring_forward).await.unwrap();
    let uri = format!("/api/visits/{}/cancel", body["token"].as_str().unwrap());
    let (status, body) = call(&app, "POST", &uri, None, None).await;
    assert_eq!((status, &body["code"]), (StatusCode::CONFLICT, &json!("too_late")));
}

#[tokio::test]
async fn panel_requires_login_and_controls_the_calendar() {
    let (app, _) = setup(|_| {}).await;
    for (method, uri) in [
        ("GET", "/api/admin/bookings"),
        ("POST", "/api/admin/bookings/00000000-0000-0000-0000-000000000000/reschedule"),
        ("GET", "/api/admin/hours"),
        ("GET", "/api/admin/time-off"),
        ("DELETE", "/api/admin/time-off/00000000-0000-0000-0000-000000000000"),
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

    let (_, entries) = call(&app, "GET", "/api/admin/time-off", cookie, None).await;
    let uri = format!("/api/admin/time-off/{}", entries[0]["id"].as_str().unwrap());
    assert_eq!(call(&app, "DELETE", &uri, cookie, None).await.0, StatusCode::NO_CONTENT);
    assert!(slots(&app, "onsite").await.iter().any(|s| s.starts_with(day)));

    let hours = json!([{ "weekday": 3, "start_time": "10:00", "end_time": "11:00", "mode": "online" }]);
    let (status, _) = call(&app, "PUT", "/api/admin/hours", cookie, Some(hours)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(slots(&app, "onsite").await.is_empty());

    assert_eq!(call(&app, "POST", "/api/admin/logout", cookie, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(call(&app, "GET", "/api/admin/hours", cookie, None).await.0, StatusCode::UNAUTHORIZED);
}

/// Hours shown crossed out in the calendar.
async fn taken(app: &Router) -> Vec<Value> {
    let (_, body) = call(app, "GET", "/api/availability?service=pierwsza-konsultacja&mode=onsite", None, None).await;
    body["days"].as_array().unwrap().iter().flat_map(|d| d["taken"].as_array().unwrap().clone()).collect()
}

#[tokio::test]
async fn practice_adds_and_moves_visits() {
    let (app, state) = setup(|_| {}).await;
    let free = slots(&app, "onsite").await;
    let (first, second) = (&free[0], &free[1]);
    let visit = |starts_at: &str| json!({ "service": "pierwsza-konsultacja", "mode": "onsite", "starts_at": starts_at, "name": "Jan Kowalski" });
    let uri = "/api/admin/bookings";
    assert_eq!(call(&app, "POST", uri, None, Some(visit(&first[..16]))).await.0, StatusCode::UNAUTHORIZED);

    let cookie = login(&app).await;
    let cookie = Some(cookie.as_str());
    let (status, body) = call(&app, "POST", uri, cookie, Some(visit(&first[..16]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(taken(&app).await, [json!(first)]);
    assert!(!slots(&app, "onsite").await.contains(first));
    // No contact details and the practice's own change: nobody to write to.
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    assert!(messages(&state, id).await.is_empty());

    let (status, clash) = call(&app, "POST", uri, cookie, Some(visit(&first[..16]))).await;
    assert_eq!((status, &clash["code"]), (StatusCode::CONFLICT, &json!("slot_taken")));
    assert_eq!(
        call(&app, "POST", uri, cookie, Some(visit("2020-01-06T09:00"))).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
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
    assert_eq!(
        messages(&state, body["id"].as_str().unwrap().parse().unwrap()).await,
        ["client email confirmed", "client email reminder", "client sms reminder"]
    );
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

/// A visit whose only unsent message is an SMS due now. Returns the visit id too.
async fn booked_with_sms_due(reply: Value) -> (AppState, Uuid, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let (url, received) = fake_sms(reply).await;
    let (app, state) = setup(|cfg| cfg.sms = Some(Sms { url, token: "t".into(), sender: None })).await;
    let slot = slots(&app, "onsite").await.remove(0);
    let (_, body) = call(&app, "POST", "/api/bookings", None, Some(booking(&slot, "onsite"))).await;
    let id = id_of(&state, &body["token"]).await;
    for message in state.store.messages(id).await.unwrap() {
        let status = if message.channel == "sms" { "pending" } else { "sent" };
        let due = Notification { status: status.into(), send_at: Utc::now(), ..message };
        state.store.finish(&due).await.unwrap();
    }
    (state, id, received)
}

async fn sms(state: &AppState, id: Uuid) -> Notification {
    state.store.messages(id).await.unwrap().into_iter().find(|m| m.channel == "sms").unwrap()
}

#[tokio::test]
async fn sms_reminder_is_sent_once() {
    let reply = json!({ "count": 1, "list": [{ "id": "1", "error": null }] });
    let (state, id, mut received) = booked_with_sms_due(reply).await;
    assert!(state.notifier.send_next(&state.store).await.unwrap());
    assert!(!state.notifier.send_next(&state.store).await.unwrap());
    let body = received.recv().await.unwrap();
    assert!(body.contains("to=48600700800") && body.contains("message="), "{body}");
    let sms = sms(&state, id).await;
    assert_eq!(sms.status, "sent");
    assert!(sms.sent_at.is_some());
}

#[tokio::test]
async fn failed_sms_is_retried_later() {
    let (state, id, _received) = booked_with_sms_due(json!({ "error": 103, "message": "No credits" })).await;
    assert!(state.notifier.send_next(&state.store).await.unwrap());
    let retry = sms(&state, id).await;
    assert_eq!((retry.status.as_str(), retry.attempts), ("pending", 1));
    assert!(retry.send_at > Utc::now());
    assert!(retry.last_error.as_ref().unwrap().contains("No credits"));

    let last_try = Notification { attempts: 5, send_at: Utc::now(), ..retry };
    state.store.finish(&last_try).await.unwrap();
    state.notifier.send_next(&state.store).await.unwrap();
    assert_eq!(sms(&state, id).await.status, "failed");
}

const WORKER_TOKEN: &str = "0123456789abcdef0123456789abcdef";

async fn send_due(app: &Router, authorization: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::post("/api/internal/send-due");
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Same data, with the scheduler's secret set.
fn with_worker(state: &AppState) -> (Router, String) {
    let cfg = Config { worker_token: Some(WORKER_TOKEN.into()), ..(*state.cfg).clone() };
    (api(AppState::new(state.store.clone(), cfg).unwrap()), format!("Bearer {WORKER_TOKEN}"))
}

#[tokio::test]
async fn send_due_requires_the_secret() {
    let (state, id, _received) = booked_with_sms_due(json!({ "count": 1, "list": [{ "error": null }] })).await;
    let (app, _) = with_worker(&state);
    let short = format!("Bearer {}", &WORKER_TOKEN[1..]);
    for wrong in [None, Some("Bearer "), Some(short.as_str()), Some(WORKER_TOKEN)] {
        assert_eq!(send_due(&app, wrong).await.0, StatusCode::UNAUTHORIZED, "{wrong:?}");
    }
    assert_eq!(sms(&state, id).await.status, "pending");
    // Without a configured secret the address does not exist, whatever is sent.
    assert_eq!(send_due(&api(state), Some("Bearer ")).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn send_due_sends_everything_due() {
    let reply = json!({ "count": 1, "list": [{ "id": "1", "error": null }] });
    let (state, id, _received) = booked_with_sms_due(reply).await;
    let first = sms(&state, id).await;
    for _ in 0..2 {
        state.store.finish(&Notification { id: Uuid::new_v4(), ..first.clone() }).await.unwrap();
    }
    let (app, secret) = with_worker(&state);
    assert_eq!(send_due(&app, Some(&secret)).await, (StatusCode::OK, json!({ "processed": 3 })));
    assert!(state.store.messages(id).await.unwrap().iter().all(|m| m.status == "sent"));
    assert_eq!(send_due(&app, Some(&secret)).await, (StatusCode::OK, json!({ "processed": 0 })));
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_send_due_calls_send_once() {
    let reply = json!({ "count": 1, "list": [{ "id": "1", "error": null }] });
    let (state, _, mut received) = booked_with_sms_due(reply).await;
    let (app, secret) = with_worker(&state);
    let (a, b) = tokio::join!(send_due(&app, Some(&secret)), send_due(&app, Some(&secret)));
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    assert!(received.try_recv().is_ok());
    assert!(received.try_recv().is_err(), "sent twice");
}

/// Firebase Hosting serves the site in production, so it has to send the same headers as our own server.
#[tokio::test]
async fn hosting_headers_match_the_api() {
    let hosting: Value = serde_json::from_str(include_str!("../../firebase.json")).unwrap();
    let rules = hosting["hosting"]["headers"].as_array().unwrap();
    let everywhere = rules.iter().find(|rule| rule["source"] == "**").unwrap()["headers"].as_array().unwrap();

    let (_, state) = setup(|_| {}).await;
    // Without a folder with the site, only the API is served.
    let app = app(state, None);
    let get = |uri: &str| app.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap());
    assert_eq!(get("/").await.unwrap().status(), StatusCode::NOT_FOUND);
    let response = get("/api/health").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for name in ["Content-Security-Policy", "X-Content-Type-Options", "Referrer-Policy"] {
        let hosted = everywhere.iter().find(|h| h["key"] == name).unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(hosted["value"], response.headers()[name].to_str().unwrap(), "{name}");
    }
}
