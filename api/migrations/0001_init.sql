CREATE EXTENSION IF NOT EXISTS btree_gist;

-- Synchronised from content/services.json on every start.
CREATE TABLE services (
    slug         TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    duration_min INT  NOT NULL CHECK (duration_min > 0),
    price_pln    INT  NOT NULL CHECK (price_pln >= 0),
    onsite       BOOL NOT NULL,
    online       BOOL NOT NULL,
    active       BOOL NOT NULL DEFAULT TRUE
);

-- Weekly opening hours, in the practice's local time. weekday: 1 = Monday.
CREATE TABLE availability_rules (
    id         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    weekday    SMALLINT NOT NULL CHECK (weekday BETWEEN 1 AND 7),
    start_time TIME NOT NULL,
    end_time   TIME NOT NULL,
    mode       TEXT NOT NULL CHECK (mode IN ('onsite', 'online', 'any')),
    CHECK (start_time < end_time)
);

INSERT INTO availability_rules (weekday, start_time, end_time, mode) VALUES
    (1, '09:00', '15:00', 'any'),
    (2, '12:00', '19:00', 'any'),
    (3, '09:00', '15:00', 'any'),
    (4, '12:00', '19:00', 'any'),
    (5, '09:00', '13:00', 'online');

CREATE TABLE time_off (
    id        BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    starts_at TIMESTAMPTZ NOT NULL,
    ends_at   TIMESTAMPTZ NOT NULL,
    note      TEXT NOT NULL DEFAULT '',
    CHECK (starts_at < ends_at)
);

CREATE TABLE bookings (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- Lets the client open, move or cancel the visit without an account.
    manage_token  UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    service_slug  TEXT NOT NULL REFERENCES services (slug),
    service_name  TEXT NOT NULL,
    price_pln     INT  NOT NULL,
    mode          TEXT NOT NULL CHECK (mode IN ('onsite', 'online')),
    starts_at     TIMESTAMPTZ NOT NULL,
    ends_at       TIMESTAMPTZ NOT NULL,
    -- ends_at plus the break between visits
    blocked_until TIMESTAMPTZ NOT NULL,
    status        TEXT NOT NULL DEFAULT 'confirmed' CHECK (status IN ('confirmed', 'cancelled')),
    cancelled_by  TEXT CHECK (cancelled_by IN ('client', 'practice')),
    client_name   TEXT NOT NULL,
    client_email  TEXT NOT NULL,
    client_phone  TEXT NOT NULL,
    client_note   TEXT NOT NULL DEFAULT '',
    sms_reminder  BOOL NOT NULL,
    meeting_url   TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (starts_at < ends_at AND ends_at <= blocked_until),
    -- The database itself refuses double bookings, whatever the application does.
    CONSTRAINT bookings_no_overlap EXCLUDE USING gist (
        tstzrange(starts_at, blocked_until) WITH &&
    ) WHERE (status = 'confirmed')
);
CREATE INDEX bookings_starts_at ON bookings (starts_at);

-- Outbox: rows are written together with the booking and sent by the worker.
CREATE TABLE notifications (
    id         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    booking_id UUID NOT NULL REFERENCES bookings (id) ON DELETE CASCADE,
    recipient  TEXT NOT NULL CHECK (recipient IN ('client', 'practice')),
    channel    TEXT NOT NULL CHECK (channel IN ('email', 'sms')),
    kind       TEXT NOT NULL CHECK (kind IN ('confirmed', 'rescheduled', 'cancelled', 'reminder')),
    send_at    TIMESTAMPTZ NOT NULL,
    status     TEXT NOT NULL DEFAULT 'pending'
               CHECK (status IN ('pending', 'sending', 'sent', 'skipped', 'failed')),
    attempts   INT NOT NULL DEFAULT 0,
    last_error TEXT,
    sent_at    TIMESTAMPTZ
);
CREATE INDEX notifications_due ON notifications (send_at) WHERE status IN ('pending', 'sending');
CREATE INDEX notifications_booking ON notifications (booking_id);

CREATE TABLE admin_sessions (
    token_hash BYTEA PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);
