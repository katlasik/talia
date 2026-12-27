//! Store tests against the Firestore emulator (needs FIRESTORE_EMULATOR_HOST). Each test uses its own project.

use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::future::join_all;
use talia_api::{
    bookings::Booking,
    error::ApiError,
    store::{Notification, Store},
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
    // 20 rounds, 4 at a time, so the emulator's speed is not the thing being tested.
    for _ in 0..5 {
        join_all((0..4).map(|_| eight_people_want_one_hour())).await;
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
