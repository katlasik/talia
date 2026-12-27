//! Store tests against the Firestore emulator (needs FIRESTORE_EMULATOR_HOST). Each test uses its own project.

use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::future::join_all;
use talia_api::{
    admin::Hours,
    bookings::Booking,
    error::ApiError,
    store::{Notification, Store, TimeOff},
};
use uuid::Uuid;

async fn store() -> Store {
    assert!(std::env::var("FIRESTORE_EMULATOR_HOST").is_ok(), "set FIRESTORE_EMULATOR_HOST (see `make test`)");
    Store::connect(&format!("test-{}", Uuid::new_v4().simple())).await.unwrap()
}

/// 10 January 2090, a fixed future day.
fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2090, 1, 10, hour, minute, 0).unwrap()
}

/// A 50-minute visit with a 10-minute break after it.
fn visit(starts_at: DateTime<Utc>) -> Booking {
    let ends_at = starts_at + Duration::minutes(50);
    Booking {
        id: Uuid::new_v4(),
        manage_token: Uuid::new_v4(),
        service_slug: "pierwsza-konsultacja".into(),
        service_name: "Pierwsza konsultacja".into(),
        price_pln: 200,
        mode: "online".into(),
        starts_at,
        ends_at,
        blocked_until: ends_at + Duration::minutes(10),
        status: "confirmed".into(),
        cancelled_by: None,
        client_name: "Anna Nowak".into(),
        client_email: "Anna@example.com".into(),
        email_key: "anna@example.com".into(),
        client_phone: "+48600700800".into(),
        client_note: String::new(),
        sms_reminder: false,
        meeting_url: None,
    }
}

fn moved(mut booking: Booking, starts_at: DateTime<Utc>) -> Booking {
    booking.starts_at = starts_at;
    booking.ends_at = starts_at + Duration::minutes(50);
    booking.blocked_until = starts_at + Duration::minutes(60);
    booking
}

fn message(booking: &Booking, kind: &str, status: &str) -> Notification {
    Notification {
        id: Uuid::new_v4(),
        booking_id: booking.id,
        recipient: "client".into(),
        channel: "email".into(),
        kind: kind.into(),
        send_at: Utc::now(),
        status: status.into(),
        attempts: 0,
        last_error: None,
        sent_at: None,
    }
}

fn code<T>(result: &Result<T, ApiError>) -> &'static str {
    result.as_ref().err().map_or("ok", |e| e.code)
}

#[tokio::test]
async fn saved_booking_reads_back_unchanged() {
    let store = store().await;
    let mut booking = visit(at(9, 0));
    booking.meeting_url = Some("https://meet.example/x".into());
    store.create_booking(&booking, vec![]).await.unwrap();
    assert_eq!(store.booking(booking.id).await.unwrap(), Some(booking));
    assert_eq!(store.booking(Uuid::new_v4()).await.unwrap(), None);
}

async fn eight_people_want_one_hour() {
    let store = store().await;
    let bookings: Vec<_> = (0..8).map(|i| visit(at(9, i * 5))).collect();
    let results = join_all(bookings.iter().map(|b| store.create_booking(b, vec![]))).await;
    let mut codes: Vec<_> = results.iter().map(code).collect();
    codes.sort();
    assert_eq!(codes, [&["ok"][..], &["slot_taken"; 7][..]].concat());
    let calendar = store.calendar().await.unwrap();
    assert_eq!(calendar.len(), 1);
    for (booking, result) in bookings.iter().zip(&results) {
        assert_eq!(store.booking(booking.id).await.unwrap().is_some(), result.is_ok());
        assert_eq!(calendar[0].booking_id == booking.id, result.is_ok());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_creates_have_one_winner() {
    // 20 rounds, each in its own project. They mostly wait for retries, so many can share the emulator.
    for _ in 0..2 {
        join_all((0..10).map(|_| eight_people_want_one_hour())).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_moves_to_one_slot_have_one_winner() {
    let store = store().await;
    let (a, b) = (visit(at(9, 0)), visit(at(11, 0)));
    store.create_booking(&a, vec![]).await.unwrap();
    store.create_booking(&b, vec![]).await.unwrap();
    let go = |id| store.change_booking(id, |current| Ok((moved(current, at(14, 0)), vec![])));
    let (ra, rb) = tokio::join!(go(a.id), go(b.id));
    let mut codes = [code(&ra), code(&rb)];
    codes.sort();
    assert_eq!(codes, ["ok", "slot_taken"]);
    let loser = if ra.is_ok() { &b } else { &a };
    assert_eq!(store.booking(loser.id).await.unwrap().unwrap().starts_at, loser.starts_at);
}

#[tokio::test(flavor = "multi_thread")]
async fn move_racing_cancel_stays_consistent() {
    for _ in 0..5 {
        let store = store().await;
        let booking = visit(at(9, 0));
        store.create_booking(&booking, vec![]).await.unwrap();
        let move_if_active = |b: Booking| match b.status.as_str() {
            "confirmed" => Ok((moved(b, at(14, 0)), vec![])),
            _ => Err(ApiError::invalid("cancelled")),
        };
        let cancel = |mut b: Booking| {
            b.status = "cancelled".into();
            Ok((b, vec![]))
        };
        let (_, cancelled) =
            tokio::join!(store.change_booking(booking.id, move_if_active), store.change_booking(booking.id, cancel),);
        cancelled.unwrap();
        assert_eq!(store.booking(booking.id).await.unwrap().unwrap().status, "cancelled");
        assert!(store.calendar().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn visit_across_midnight_blocks_both_days() {
    let store = store().await;
    store.create_booking(&visit(at(23, 30)), vec![]).await.unwrap();
    let next_day = visit(at(0, 10) + Duration::days(1));
    assert_eq!(code(&store.create_booking(&next_day, vec![]).await), "slot_taken");
}

#[tokio::test]
async fn touching_visits_are_allowed() {
    let store = store().await;
    store.create_booking(&visit(at(9, 0)), vec![]).await.unwrap();
    store.create_booking(&visit(at(10, 0)), vec![]).await.unwrap();
    store.create_booking(&visit(at(8, 0)), vec![]).await.unwrap();
    assert_eq!(code(&store.create_booking(&visit(at(10, 59)), vec![]).await), "slot_taken");
}

#[tokio::test]
async fn move_may_overlap_own_old_time() {
    let store = store().await;
    let booking = visit(at(9, 0));
    store.create_booking(&booking, vec![]).await.unwrap();
    let after = store.change_booking(booking.id, |b| Ok((moved(b, at(9, 30)), vec![]))).await.unwrap();
    assert_eq!(after.starts_at, at(9, 30));
    let calendar = store.calendar().await.unwrap();
    assert_eq!((calendar.len(), calendar[0].starts_at, calendar[0].blocked_until), (1, at(9, 30), at(10, 30)));
}

#[tokio::test]
async fn cancelled_slot_can_be_booked_again() {
    let store = store().await;
    let booking = visit(at(9, 0));
    store.create_booking(&booking, vec![]).await.unwrap();
    let cancel = |mut b: Booking| {
        b.status = "cancelled".into();
        Ok((b, vec![]))
    };
    store.change_booking(booking.id, cancel).await.unwrap();
    store.create_booking(&visit(at(9, 0)), vec![]).await.unwrap();
}

#[tokio::test]
async fn change_replaces_pending_messages() {
    let store = store().await;
    let (booking, other) = (visit(at(9, 0)), visit(at(12, 0)));
    let first = vec![message(&booking, "confirmed", "sent"), message(&booking, "reminder", "pending")];
    store.create_booking(&booking, first).await.unwrap();
    store.create_booking(&other, vec![message(&other, "reminder", "pending")]).await.unwrap();
    let change = |b: Booking| {
        let new = message(&b, "rescheduled", "pending");
        Ok((moved(b, at(14, 0)), vec![new]))
    };
    store.change_booking(booking.id, change).await.unwrap();
    let left = store.messages(booking.id).await.unwrap();
    let mut left: Vec<_> = left.iter().map(|m| (m.kind.as_str(), m.status.as_str())).collect();
    left.sort();
    assert_eq!(left, [("confirmed", "sent"), ("rescheduled", "pending")]);
    assert_eq!(store.messages(other.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn refused_booking_leaves_no_messages() {
    let store = store().await;
    store.create_booking(&visit(at(9, 0)), vec![]).await.unwrap();
    let late = visit(at(9, 0));
    let result = store.create_booking(&late, vec![message(&late, "confirmed", "pending")]).await;
    assert_eq!(code(&result), "slot_taken");
    assert!(store.messages(late.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn finished_visits_leave_the_calendar() {
    let store = store().await;
    let recent = visit(Utc::now() - Duration::minutes(30));
    store.create_booking(&recent, vec![]).await.unwrap();
    assert_eq!(store.calendar().await.unwrap().len(), 1);
    store.create_booking(&visit(Utc::now() - Duration::hours(3)), vec![]).await.unwrap();
    let future = visit(at(9, 0));
    store.create_booking(&future, vec![]).await.unwrap();
    let ids: Vec<_> = store.calendar().await.unwrap().iter().map(|b| b.booking_id).collect();
    assert_eq!(ids, [recent.id, future.id]);
}

#[tokio::test]
async fn booking_is_found_by_its_private_link_only() {
    let store = store().await;
    let booking = visit(at(9, 0));
    store.create_booking(&booking, vec![]).await.unwrap();
    assert_eq!(store.booking_by_token(booking.manage_token).await.unwrap().unwrap().id, booking.id);
    assert_eq!(store.booking_by_token(booking.id).await.unwrap(), None);
}

#[tokio::test]
async fn email_limit_ignores_past_cancelled_and_other_people() {
    let store = store().await;
    let mut cancelled = visit(at(12, 0));
    cancelled.status = "cancelled".into();
    let mut other = visit(at(14, 0));
    other.email_key = "jan@example.com".into();
    let past = visit(Utc::now() - Duration::hours(5));
    for booking in [&visit(at(9, 0)), &visit(at(10, 0)), &cancelled, &other, &past] {
        store.create_booking(booking, vec![]).await.unwrap();
    }
    assert_eq!(store.upcoming_for_email("ANNA@Example.com").await.unwrap(), 2);
}

#[tokio::test]
async fn upcoming_bookings_are_confirmed_unfinished_and_in_order() {
    let store = store().await;
    let mut cancelled = visit(at(12, 0));
    cancelled.status = "cancelled".into();
    let (late, early) = (visit(at(15, 0)), visit(at(9, 0)));
    let running = visit(Utc::now() - Duration::minutes(20));
    let finished = visit(Utc::now() - Duration::hours(3));
    for booking in [&late, &early, &cancelled, &running, &finished] {
        store.create_booking(booking, vec![]).await.unwrap();
    }
    let ids: Vec<_> = store.upcoming_bookings().await.unwrap().iter().map(|b| b.id).collect();
    assert_eq!(ids, [running.id, early.id, late.id]);
}

fn hours_text(hours: &[Hours]) -> Vec<String> {
    hours
        .iter()
        .map(|h| format!("{} {}-{} {}", h.weekday, h.start_time.format("%H:%M"), h.end_time.format("%H:%M"), h.mode))
        .collect()
}

#[tokio::test]
async fn fresh_database_has_default_hours() {
    let hours = store().await.hours().await.unwrap();
    assert_eq!(
        hours_text(&hours),
        ["1 09:00-15:00 any", "2 12:00-19:00 any", "3 09:00-15:00 any", "4 12:00-19:00 any", "5 09:00-13:00 online"]
    );
}

#[tokio::test]
async fn saved_hours_replace_the_week_and_come_back_sorted() {
    let store = store().await;
    let default = store.hours().await.unwrap();
    let (monday, tuesday) = (default[0].clone(), default[1].clone());
    let morning =
        Hours { start_time: "08:00:00".parse().unwrap(), end_time: "09:00:00".parse().unwrap(), ..monday.clone() };
    store.put_hours(vec![tuesday, monday, morning]).await.unwrap();
    let hours = store.hours().await.unwrap();
    assert_eq!(hours_text(&hours), ["1 08:00-09:00 any", "1 09:00-15:00 any", "2 12:00-19:00 any"]);
}

#[tokio::test]
async fn saved_empty_hours_stay_empty() {
    let store = store().await;
    store.put_hours(vec![]).await.unwrap();
    assert!(store.hours().await.unwrap().is_empty());
}

fn time_off(starts_at: DateTime<Utc>) -> TimeOff {
    TimeOff { id: Uuid::new_v4(), starts_at, ends_at: starts_at + Duration::hours(1), note: "urlop".into() }
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_time_off_entries_are_all_kept() {
    let store = store().await;
    let entries: Vec<_> = (0..5).map(|i| time_off(at(9 + i, 0))).collect();
    for result in join_all(entries.iter().map(|e| store.add_time_off(e.clone()))).await {
        result.unwrap();
    }
    assert_eq!(store.time_off().await.unwrap(), entries);
    store.delete_time_off(entries[2].id).await.unwrap();
    let left: Vec<_> = store.time_off().await.unwrap().iter().map(|e| e.id).collect();
    assert_eq!(left, [entries[0].id, entries[1].id, entries[3].id, entries[4].id]);
}

#[tokio::test]
async fn sessions_end_on_logout_and_expiry() {
    let store = store().await;
    let later = Utc::now() + Duration::hours(1);
    store.add_session(b"one", later).await.unwrap();
    store.add_session(b"two", later).await.unwrap();
    store.add_session(b"old", Utc::now() - Duration::seconds(1)).await.unwrap();
    assert!(store.session_valid(b"one").await.unwrap());
    assert!(!store.session_valid(b"old").await.unwrap());
    assert!(!store.session_valid(b"unknown").await.unwrap());
    store.delete_session(b"one").await.unwrap();
    assert!(!store.session_valid(b"one").await.unwrap());
    assert!(store.session_valid(b"two").await.unwrap());
}

/// Saves a visit with messages due at the given times.
async fn due_at(store: &Store, times: &[DateTime<Utc>]) -> Vec<Notification> {
    let booking = visit(at(9, 0));
    let new = |at: &DateTime<Utc>| Notification { send_at: *at, ..message(&booking, "confirmed", "pending") };
    let messages: Vec<_> = times.iter().map(new).collect();
    store.create_booking(&booking, messages.clone()).await.unwrap();
    messages
}

#[tokio::test]
async fn claims_the_oldest_due_message() {
    let store = store().await;
    let now = Utc::now();
    let messages =
        due_at(&store, &[now - Duration::minutes(1), now - Duration::minutes(9), now + Duration::minutes(9)]).await;
    assert_eq!(store.claim_due().await.unwrap().unwrap().id, messages[1].id);
    assert_eq!(store.claim_due().await.unwrap().unwrap().id, messages[0].id);
    assert_eq!(store.claim_due().await.unwrap(), None);
}

#[tokio::test]
async fn claimed_message_is_leased_for_five_minutes() {
    let store = store().await;
    due_at(&store, &[Utc::now()]).await;
    let before = Utc::now();
    let mut claimed = store.claim_due().await.unwrap().unwrap();
    assert_eq!((claimed.status.as_str(), claimed.attempts), ("sending", 1));
    let lease = claimed.send_at - before;
    assert!(lease >= Duration::seconds(299) && lease < Duration::seconds(310), "{lease}");
    assert_eq!(store.claim_due().await.unwrap(), None);

    // The sender died and the lease ran out.
    claimed.send_at = Utc::now() - Duration::seconds(1);
    store.finish(&claimed).await.unwrap();
    assert_eq!(store.claim_due().await.unwrap().unwrap().attempts, 2);
}

#[tokio::test]
async fn finished_message_is_not_claimed_again() {
    let store = store().await;
    due_at(&store, &[Utc::now()]).await;
    let claimed = store.claim_due().await.unwrap().unwrap();
    let sent = Notification { status: "sent".into(), sent_at: Some(at(9, 0)), send_at: at(0, 0), ..claimed };
    store.finish(&sent).await.unwrap();
    assert_eq!(store.messages(sent.booking_id).await.unwrap(), [sent]);
    assert_eq!(store.claim_due().await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_claims_do_not_share_a_message() {
    let store = store().await;
    due_at(&store, &[Utc::now(), Utc::now()]).await;
    let claims = join_all((0..4).map(|_| store.claim_due())).await;
    let mut ids: Vec<_> = claims.into_iter().filter_map(|c| c.unwrap()).map(|m| m.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 2);
}

#[tokio::test]
async fn failed_client_messages_point_to_their_bookings() {
    let store = store().await;
    let (a, b) = (visit(at(9, 0)), visit(at(11, 0)));
    let failed = message(&a, "confirmed", "failed");
    let to_practice = Notification { recipient: "practice".into(), ..message(&b, "confirmed", "failed") };
    store.create_booking(&a, vec![failed.clone(), Notification { id: Uuid::new_v4(), ..failed }]).await.unwrap();
    store.create_booking(&b, vec![to_practice, message(&b, "confirmed", "sent")]).await.unwrap();
    assert_eq!(store.bookings_with_failed_client_messages().await.unwrap(), [a.id]);
}
