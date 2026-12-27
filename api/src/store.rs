//! All Firestore access. Nothing else reads or writes the database.
//!
//! Every change to a booking's time or status goes through `save_booking`, which also updates the single
//! `state/calendar` document in the same transaction. That document is what makes double booking impossible:
//! simultaneous changes conflict on it, so one of them runs again and sees the other.

use std::time::Duration as StdDuration;

use chrono::{DateTime, Utc};
use firestore::{
    FirestoreConsistencySelector, FirestoreDb, FirestoreDbOptions, FirestoreResult, FirestoreTransaction,
    FirestoreTransactionMode, FirestoreTransactionOptions, errors::FirestoreError, path,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    bookings::Booking,
    error::{ApiError, ApiResult},
};

const STATE: &str = "state";
const CALENDAR: &str = "calendar";
const BOOKINGS: &str = "bookings";
const NOTIFICATIONS: &str = "notifications";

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
    async fn transaction<T>(
        &self,
        work: impl AsyncFn(&FirestoreDb, &mut FirestoreTransaction<'_>) -> Result<T, Stop>,
    ) -> ApiResult<T> {
        let mut options = FirestoreTransactionOptions::new();
        let mut attempt = 1;
        loop {
            let mut tx = self.db.begin_transaction_with_options(options).await?;
            let id = tx.transaction_id().clone();
            let reads = self.db.clone_with_consistency_selector(FirestoreConsistencySelector::Transaction(id.clone()));
            let error = match work(&reads, &mut tx).await {
                Ok(value) => match tx.commit().await {
                    Ok(_) => return Ok(value),
                    Err(error) => error,
                },
                Err(stop) => {
                    // Releases the locks at once; if it fails, they expire on their own.
                    if let Err(error) = tx.rollback().await {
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
        self.transaction(async |db, tx| save_booking(db, tx, booking, &messages).await).await
    }

    /// Changes a visit. `change` gets its current state and returns the new one with its messages; it may run more
    /// than once. Messages not sent yet describe the old state, so they are deleted.
    pub async fn change_booking<F>(&self, id: Uuid, change: F) -> ApiResult<Booking>
    where
        F: Fn(Booking) -> ApiResult<(Booking, Vec<Notification>)> + Send + Sync,
    {
        self.transaction(async |db, tx| {
            let current = get(db, BOOKINGS, &id.to_string()).await?.ok_or_else(ApiError::not_active)?;
            let (booking, new_messages) = change(current)?;
            for old in messages(db, id).await?.iter().filter(|m| m.status == "pending") {
                db.fluent().delete().from(NOTIFICATIONS).document_id(old.id.to_string()).add_to_transaction(tx)?;
            }
            save_booking(db, tx, &booking, &new_messages).await?;
            Ok(booking)
        })
        .await
    }
}

async fn get<T: DeserializeOwned + Send>(db: &FirestoreDb, collection: &str, id: &str) -> FirestoreResult<Option<T>> {
    db.fluent().select().by_id_in(collection).obj().one(id).await
}

fn put<T: Serialize + DeserializeOwned + Sync + Send>(
    db: &FirestoreDb,
    tx: &mut FirestoreTransaction<'_>,
    collection: &str,
    id: &str,
    value: &T,
) -> FirestoreResult<()> {
    db.fluent().update().in_col(collection).document_id(id).object(value).add_to_transaction(tx)?;
    Ok(())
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

/// The only place that writes a booking's time or status.
async fn save_booking(
    db: &FirestoreDb,
    tx: &mut FirestoreTransaction<'_>,
    booking: &Booking,
    messages: &[Notification],
) -> Result<(), Stop> {
    let mut calendar = calendar(db).await?;
    reserve(&mut calendar.visits, booking, Utc::now())?;
    put(db, tx, STATE, CALENDAR, &calendar)?;
    put(db, tx, BOOKINGS, &booking.id.to_string(), booking)?;
    for message in messages {
        put(db, tx, NOTIFICATIONS, &message.id.to_string(), message)?;
    }
    Ok(())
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
