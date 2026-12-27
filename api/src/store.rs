//! All Firestore access. Nothing else reads or writes the database.
//!
//! Every change to a booking's time or status goes through `Tx::save_booking`, which also updates the single
//! `state/calendar` document in the same transaction. That document is what makes double booking impossible:
//! simultaneous changes conflict on it, so one of them runs again and sees the other.

use std::{
    future::Future,
    time::{Duration as StdDuration, SystemTime},
};

use chrono::{DateTime, Duration, NaiveTime, Utc};
use firestore::{
    FirestoreConsistencySelector, FirestoreDb, FirestoreDbOptions, FirestoreResult, FirestoreTimestamp,
    FirestoreTransaction, FirestoreTransactionData, FirestoreTransactionMode, FirestoreTransactionOptions,
    errors::FirestoreError, path,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    admin::Hours,
    bookings::Booking,
    error::{ApiError, ApiResult},
};

const STATE: &str = "state";
const CALENDAR: &str = "calendar";
const HOURS: &str = "hours";
const TIME_OFF: &str = "time_off";
const BOOKINGS: &str = "bookings";
const NOTIFICATIONS: &str = "notifications";
const SESSIONS: &str = "admin_sessions";

/// How long one sender has for a message before another may try.
const LEASE_MINUTES: i64 = 5;

const MAX_TRANSACTION_ATTEMPTS: u32 = 10;

/// Stores chrono times as native Firestore timestamps, which compare and sort correctly in queries.
pub mod timestamp {
    use std::time::SystemTime;

    use chrono::{DateTime, Utc};
    use firestore::FirestoreTimestamp;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

    pub fn serialize<S: Serializer>(at: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        FirestoreTimestamp::try_from(SystemTime::from(*at)).map_err(ser::Error::custom)?.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let at = FirestoreTimestamp::deserialize(d)?;
        Ok(SystemTime::try_from(at).map_err(de::Error::custom)?.into())
    }

    pub mod option {
        use super::*;

        #[derive(Serialize, Deserialize)]
        struct Wrapped(#[serde(with = "super")] DateTime<Utc>);

        pub fn serialize<S: Serializer>(at: &Option<DateTime<Utc>>, s: S) -> Result<S::Ok, S::Error> {
            match at {
                Some(at) => super::serialize(at, s),
                None => s.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
            Ok(Option::<Wrapped>::deserialize(d)?.map(|at| at.0))
        }
    }
}

/// Time a confirmed visit takes up, its break included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Busy {
    pub booking_id: Uuid,
    #[serde(with = "timestamp")]
    pub starts_at: DateTime<Utc>,
    #[serde(with = "timestamp")]
    pub blocked_until: DateTime<Utc>,
}

#[derive(Default, Serialize, Deserialize)]
struct Calendar {
    visits: Vec<Busy>,
}

#[derive(Serialize, Deserialize)]
struct Week {
    hours: Vec<Hours>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeOff {
    pub id: Uuid,
    #[serde(with = "timestamp")]
    pub starts_at: DateTime<Utc>,
    #[serde(with = "timestamp")]
    pub ends_at: DateTime<Utc>,
    pub note: String,
}

#[derive(Default, Serialize, Deserialize)]
struct TimeOffList {
    entries: Vec<TimeOff>,
}

#[derive(Serialize, Deserialize)]
struct Session {
    #[serde(with = "timestamp")]
    expires_at: DateTime<Utc>,
}

/// An e-mail or SMS to send, saved together with the booking change it describes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub id: Uuid,
    pub booking_id: Uuid,
    /// client, practice
    pub recipient: String,
    /// email, sms
    pub channel: String,
    /// confirmed, rescheduled, cancelled, reminder
    pub kind: String,
    #[serde(with = "timestamp")]
    pub send_at: DateTime<Utc>,
    /// pending, sending, sent, skipped, failed
    pub status: String,
    pub attempts: i32,
    pub last_error: Option<String>,
    #[serde(with = "timestamp::option", default)]
    pub sent_at: Option<DateTime<Utc>>,
}

/// Why a transaction stopped: our own refusal, or the database.
enum Stop {
    Refused(ApiError),
    Database(FirestoreError),
}

impl From<ApiError> for Stop {
    fn from(error: ApiError) -> Self {
        Self::Refused(error)
    }
}

impl From<FirestoreError> for Stop {
    fn from(error: FirestoreError) -> Self {
        Self::Database(error)
    }
}

fn can_retry(error: &FirestoreError) -> bool {
    matches!(error, FirestoreError::DatabaseError(e) if e.retry_possible)
}

/// An open transaction: `db` reads inside it, writes wait in `data` until the commit.
struct Tx {
    db: FirestoreDb,
    data: FirestoreTransactionData,
}

impl Tx {
    fn put<T: Serialize + DeserializeOwned + Sync + Send>(
        &mut self,
        collection: &str,
        id: &str,
        value: &T,
    ) -> FirestoreResult<()> {
        let update = self.db.fluent().update().in_col(collection).document_id(id).object(value);
        update.add_to_transaction(&mut self.data)?;
        Ok(())
    }

    fn delete(&mut self, collection: &str, id: &str) -> FirestoreResult<()> {
        self.db.fluent().delete().from(collection).document_id(id).add_to_transaction(&mut self.data)?;
        Ok(())
    }

    /// The only place that writes a booking's time or status.
    async fn save_booking(&mut self, booking: &Booking, messages: &[Notification]) -> Result<(), Stop> {
        let mut calendar = calendar(&self.db).await?;
        reserve(&mut calendar.visits, booking, Utc::now())?;
        self.put(STATE, CALENDAR, &calendar)?;
        self.put(BOOKINGS, &booking.id.to_string(), booking)?;
        for message in messages {
            self.put(NOTIFICATIONS, &message.id.to_string(), message)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Store {
    db: FirestoreDb,
}

impl Store {
    /// Uses the emulator when FIRESTORE_EMULATOR_HOST is set.
    pub async fn connect(project_id: &str) -> anyhow::Result<Self> {
        let options = FirestoreDbOptions::new(project_id.to_owned()).with_request_timeout(StdDuration::from_secs(20));
        Ok(Self { db: FirestoreDb::with_options(options).await? })
    }

    /// Runs `work` and commits its writes, starting over when another change got in the way.
    async fn transaction<T, W>(&self, work: impl Fn(Tx) -> W) -> ApiResult<T>
    where
        W: Future<Output = Result<(T, Tx), Stop>>,
    {
        let mut options = FirestoreTransactionOptions::new();
        let mut attempt = 1;
        loop {
            let data = self.db.begin_transaction_with_options(options).await?.into_data();
            let id = data.transaction_id().clone();
            let reads = self.db.clone_with_consistency_selector(FirestoreConsistencySelector::Transaction(id.clone()));
            let error = match work(Tx { db: reads, data: data.clone() }).await {
                Ok((value, tx)) => match FirestoreTransaction::from_data(&self.db, tx.data).commit().await {
                    Ok(_) => return Ok(value),
                    Err(error) => error,
                },
                Err(stop) => {
                    // Releases the locks at once; if it fails, they expire on their own.
                    if let Err(error) = FirestoreTransaction::from_data(&self.db, data).rollback().await {
                        tracing::debug!(%error, "rollback");
                    }
                    match stop {
                        Stop::Refused(error) => return Err(error),
                        Stop::Database(error) => error,
                    }
                }
            };
            if !can_retry(&error) || attempt == MAX_TRANSACTION_ATTEMPTS {
                return Err(error.into());
            }
            // 20 ms doubling up to 640 ms, plus up to as much again at random.
            let base = 20 << (attempt - 1).min(5);
            let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) * base / 256;
            tokio::time::sleep(StdDuration::from_millis(base + jitter)).await;
            options = FirestoreTransactionOptions::new().with_mode(FirestoreTransactionMode::ReadWriteRetry(id));
            attempt += 1;
        }
    }

    pub async fn calendar(&self) -> ApiResult<Vec<Busy>> {
        Ok(calendar(&self.db).await?.visits)
    }

    pub async fn booking(&self, id: Uuid) -> ApiResult<Option<Booking>> {
        Ok(get(&self.db, BOOKINGS, &id.to_string()).await?)
    }

    pub async fn messages(&self, booking_id: Uuid) -> ApiResult<Vec<Notification>> {
        Ok(messages(&self.db, booking_id).await?)
    }

    /// Saves a new visit with its messages. Refuses one that overlaps another.
    pub async fn create_booking(&self, booking: &Booking, messages: Vec<Notification>) -> ApiResult<()> {
        let messages = &messages;
        self.transaction(|mut tx| async move {
            tx.save_booking(booking, messages).await?;
            Ok(((), tx))
        })
        .await
    }

    /// Changes a visit. `change` gets its current state and returns the new one with its messages; it may run more
    /// than once. Messages not sent yet describe the old state, so they are deleted.
    pub async fn change_booking<F>(&self, id: Uuid, change: F) -> ApiResult<Booking>
    where
        F: Fn(Booking) -> ApiResult<(Booking, Vec<Notification>)> + Send + Sync,
    {
        let change = &change;
        self.transaction(|mut tx| async move {
            let current = get(&tx.db, BOOKINGS, &id.to_string()).await?.ok_or_else(ApiError::not_active)?;
            let (booking, new_messages) = change(current)?;
            for old in messages(&tx.db, id).await?.iter().filter(|m| m.status == "pending") {
                tx.delete(NOTIFICATIONS, &old.id.to_string())?;
            }
            tx.save_booking(&booking, &new_messages).await?;
            Ok((booking, tx))
        })
        .await
    }

    pub async fn booking_by_token(&self, token: Uuid) -> ApiResult<Option<Booking>> {
        let found: Vec<Booking> = self
            .db
            .fluent()
            .select()
            .from(BOOKINGS)
            .filter(|q| q.field(path!(Booking::manage_token)).eq(token.to_string()))
            .limit(1)
            .obj()
            .query()
            .await?;
        Ok(found.into_iter().next())
    }

    /// Confirmed future visits of one client.
    pub async fn upcoming_for_email(&self, email: &str) -> ApiResult<usize> {
        let found: Vec<Booking> = self
            .db
            .fluent()
            .select()
            .from(BOOKINGS)
            .filter(|q| {
                q.for_all([
                    q.field(path!(Booking::email_key)).eq(email.to_lowercase()),
                    q.field(path!(Booking::status)).eq("confirmed"),
                    q.field(path!(Booking::starts_at)).greater_than(stamp(Utc::now())?),
                ])
            })
            .obj()
            .query()
            .await?;
        Ok(found.len())
    }

    /// Confirmed visits that are not over yet, the nearest first.
    pub async fn upcoming_bookings(&self) -> ApiResult<Vec<Booking>> {
        let mut found: Vec<Booking> = self
            .db
            .fluent()
            .select()
            .from(BOOKINGS)
            .filter(|q| {
                q.for_all([
                    q.field(path!(Booking::status)).eq("confirmed"),
                    q.field(path!(Booking::ends_at)).greater_than(stamp(Utc::now())?),
                ])
            })
            .obj()
            .query()
            .await?;
        found.sort_by_key(|b| b.starts_at);
        Ok(found)
    }

    /// Weekly opening hours by day and time; the defaults until the practice saves its own.
    pub async fn hours(&self) -> ApiResult<Vec<Hours>> {
        let mut hours = match get::<Week>(&self.db, STATE, HOURS).await? {
            Some(week) => week.hours,
            None => default_hours(),
        };
        hours.sort_by_key(|h| (h.weekday, h.start_time));
        Ok(hours)
    }

    pub async fn put_hours(&self, hours: Vec<Hours>) -> ApiResult<()> {
        self.set(STATE, HOURS, &Week { hours }).await
    }

    /// All time off, the earliest first.
    pub async fn time_off(&self) -> ApiResult<Vec<TimeOff>> {
        let mut entries = time_off(&self.db).await?.entries;
        entries.sort_by_key(|e| e.starts_at);
        Ok(entries)
    }

    pub async fn add_time_off(&self, entry: TimeOff) -> ApiResult<()> {
        let entry = &entry;
        self.transaction(|mut tx| async move {
            let mut list = time_off(&tx.db).await?;
            list.entries.push(entry.clone());
            tx.put(STATE, TIME_OFF, &list)?;
            Ok(((), tx))
        })
        .await
    }

    pub async fn delete_time_off(&self, id: Uuid) -> ApiResult<()> {
        self.transaction(|mut tx| async move {
            let mut list = time_off(&tx.db).await?;
            list.entries.retain(|e| e.id != id);
            tx.put(STATE, TIME_OFF, &list)?;
            Ok(((), tx))
        })
        .await
    }

    /// Also deletes expired sessions.
    pub async fn add_session(&self, token_hash: &[u8], expires_at: DateTime<Utc>) -> ApiResult<()> {
        let expired = self
            .db
            .fluent()
            .select()
            .from(SESSIONS)
            .filter(|q| q.field(path!(Session::expires_at)).less_than_or_equal(stamp(Utc::now())?))
            .query()
            .await?;
        for session in expired {
            if let Some((_, id)) = session.name.rsplit_once('/') {
                self.db.fluent().delete().from(SESSIONS).document_id(id).execute().await?;
            }
        }
        self.set(SESSIONS, &hex(token_hash), &Session { expires_at }).await
    }

    pub async fn session_valid(&self, token_hash: &[u8]) -> ApiResult<bool> {
        let session: Option<Session> = get(&self.db, SESSIONS, &hex(token_hash)).await?;
        Ok(session.is_some_and(|s| s.expires_at > Utc::now()))
    }

    pub async fn delete_session(&self, token_hash: &[u8]) -> ApiResult<()> {
        Ok(self.db.fluent().delete().from(SESSIONS).document_id(hex(token_hash)).execute().await?)
    }

    /// Takes the oldest due message for sending. If the sender dies, it is due again after the lease.
    pub async fn claim_due(&self) -> ApiResult<Option<Notification>> {
        // Looking first without a transaction keeps the usual case, nothing to send, at one cheap query.
        let candidates: Vec<Notification> = self
            .db
            .fluent()
            .select()
            .from(NOTIFICATIONS)
            .filter(|q| {
                q.for_all([
                    q.field(path!(Notification::status)).is_in(["pending", "sending"]),
                    q.field(path!(Notification::send_at)).less_than_or_equal(stamp(Utc::now())?),
                ])
            })
            .order(|o| o.fields([o.field(path!(Notification::send_at)).asc()]))
            .limit(10)
            .obj()
            .query()
            .await?;
        for candidate in candidates {
            let id = &candidate.id.to_string();
            let claimed = self
                .transaction(|mut tx| async move {
                    let now = Utc::now();
                    let Some(mut message) = get::<Notification>(&tx.db, NOTIFICATIONS, id).await? else {
                        return Ok((None, tx));
                    };
                    if !["pending", "sending"].contains(&message.status.as_str()) || message.send_at > now {
                        return Ok((None, tx));
                    }
                    message.status = "sending".into();
                    message.attempts += 1;
                    message.send_at = now + Duration::minutes(LEASE_MINUTES);
                    tx.put(NOTIFICATIONS, id, &message)?;
                    Ok((Some(message), tx))
                })
                .await?;
            if claimed.is_some() {
                return Ok(claimed);
            }
        }
        Ok(None)
    }

    /// Saves the result of sending a claimed message.
    pub async fn finish(&self, message: &Notification) -> ApiResult<()> {
        self.set(NOTIFICATIONS, &message.id.to_string(), message).await
    }

    pub async fn bookings_with_failed_client_messages(&self) -> ApiResult<Vec<Uuid>> {
        let failed: Vec<Notification> = self
            .db
            .fluent()
            .select()
            .from(NOTIFICATIONS)
            .filter(|q| {
                q.for_all([
                    q.field(path!(Notification::status)).eq("failed"),
                    q.field(path!(Notification::recipient)).eq("client"),
                ])
            })
            .obj()
            .query()
            .await?;
        let mut ids: Vec<Uuid> = failed.iter().map(|m| m.booking_id).collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    async fn set<T: Serialize + DeserializeOwned + Sync + Send>(
        &self,
        collection: &str,
        id: &str,
        value: &T,
    ) -> ApiResult<()> {
        self.db.fluent().update().in_col(collection).document_id(id).object(value).execute::<T>().await?;
        Ok(())
    }
}

/// A query value; None only for times Firestore cannot represent.
fn stamp(at: DateTime<Utc>) -> Option<FirestoreTimestamp> {
    FirestoreTimestamp::try_from(SystemTime::from(at)).ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn default_hours() -> Vec<Hours> {
    let time = |hour| NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or_default();
    [(1, 9, 15, "any"), (2, 12, 19, "any"), (3, 9, 15, "any"), (4, 12, 19, "any"), (5, 9, 13, "online")]
        .map(|(weekday, from, to, mode)| Hours {
            weekday,
            start_time: time(from),
            end_time: time(to),
            mode: mode.into(),
        })
        .into()
}

async fn time_off(db: &FirestoreDb) -> FirestoreResult<TimeOffList> {
    Ok(get(db, STATE, TIME_OFF).await?.unwrap_or_default())
}

async fn get<T: DeserializeOwned + Send>(db: &FirestoreDb, collection: &str, id: &str) -> FirestoreResult<Option<T>> {
    db.fluent().select().by_id_in(collection).obj().one(id).await
}

async fn calendar(db: &FirestoreDb) -> FirestoreResult<Calendar> {
    Ok(get(db, STATE, CALENDAR).await?.unwrap_or_default())
}

async fn messages(db: &FirestoreDb, booking_id: Uuid) -> FirestoreResult<Vec<Notification>> {
    db.fluent()
        .select()
        .from(NOTIFICATIONS)
        .filter(|q| q.field(path!(Notification::booking_id)).eq(booking_id.to_string()))
        .obj()
        .query()
        .await
}

/// Replaces the booking's entry and drops finished visits, so the document stays small.
fn reserve(visits: &mut Vec<Busy>, booking: &Booking, now: DateTime<Utc>) -> ApiResult<()> {
    visits.retain(|v| v.booking_id != booking.id && v.blocked_until > now);
    if booking.status != "confirmed" || booking.blocked_until <= now {
        return Ok(());
    }
    if visits.iter().any(|v| v.starts_at < booking.blocked_until && booking.starts_at < v.blocked_until) {
        return Err(ApiError::slot_taken());
    }
    visits.push(Busy { booking_id: booking.id, starts_at: booking.starts_at, blocked_until: booking.blocked_until });
    Ok(())
}
