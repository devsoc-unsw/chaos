-- Interview scheduling: director availability (weekly rules + date overrides),
-- applicant bookings with holds, and per-booking panels.
-- See docs/interview-director-assignment-plan.html, Phase 1.
--
-- Every foreign key cascades: children of SpiceDB-owned parents must use
-- ON DELETE CASCADE (AGENTS.md). None of these tables are replicated to SpiceDB.

-- Old per-slot tables: never wired to handlers, INT ids, replaced below.
-- Refuse to drop them if anything was ever written to them.
DO $$
DECLARE
  t TEXT;
  has_rows BOOLEAN;
BEGIN
  FOREACH t IN ARRAY ARRAY['interview_timeslot_users', 'interview_timeslots', 'availability',
                           'availability_slots', 'user_campaign_availabilities'] LOOP
    IF to_regclass(t) IS NOT NULL THEN
      EXECUTE format('SELECT EXISTS (SELECT 1 FROM %I)', t) INTO has_rows;
      IF has_rows THEN
        RAISE EXCEPTION 'refusing to drop %: it has rows', t;
      END IF;
    END IF;
  END LOOP;
END $$;

DROP TABLE IF EXISTS interview_timeslot_users, interview_timeslots, availability,
                     availability_slots, user_campaign_availabilities;

-- Needed for the EXCLUDE constraint on interview_booking_panel.
CREATE EXTENSION IF NOT EXISTS btree_gist;

ALTER TABLE campaigns
  ADD COLUMN interview_duration_minutes INT
    CHECK (interview_duration_minutes > 0 AND interview_duration_minutes % 15 = 0),
  ADD COLUMN max_roles_per_interview INT CHECK (max_roles_per_interview >= 1),
  ADD COLUMN interview_booking_closes_hours_before INT NOT NULL DEFAULT 24
    CHECK (interview_booking_closes_hours_before >= 0),
  ADD COLUMN interview_timezone TEXT,
  ADD COLUMN interview_location TEXT,
  ADD COLUMN interview_min_times_offered INT NOT NULL DEFAULT 5
    CHECK (interview_min_times_offered >= 1),
  ADD COLUMN interview_followup_minutes INT NOT NULL DEFAULT 15
    CHECK (interview_followup_minutes > 0 AND interview_followup_minutes % 15 = 0);

-- 'one': one free director is enough; 'all': every director always attends.
ALTER TABLE campaign_roles
  ADD COLUMN interview_directors_attend TEXT NOT NULL DEFAULT 'one'
    CHECK (interview_directors_attend IN ('one', 'all'));

CREATE TABLE campaign_role_directors (
  campaign_role_id BIGINT NOT NULL REFERENCES campaign_roles(id) ON DELETE CASCADE,
  user_id          BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  PRIMARY KEY (campaign_role_id, user_id)
);
CREATE INDEX ON campaign_role_directors (user_id);

-- Weekly hours, in the campaign's time zone. Minutes since local midnight.
-- weekday: 0 = Monday ... 6 = Sunday.
CREATE TABLE interview_availability_rules (
  campaign_id  BIGINT   NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  user_id      BIGINT   NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  weekday      SMALLINT NOT NULL CHECK (weekday BETWEEN 0 AND 6),
  start_minute SMALLINT NOT NULL CHECK (start_minute >= 0 AND start_minute % 15 = 0),
  end_minute   SMALLINT NOT NULL
    CHECK (end_minute % 15 = 0 AND end_minute > start_minute AND end_minute <= 1440)
);
CREATE INDEX ON interview_availability_rules (campaign_id, user_id);

-- Date overrides replace the weekly rules for that date. Several rows per date
-- give several ranges; a single row with a NULL pair means unavailable all day.
CREATE TABLE interview_availability_overrides (
  campaign_id  BIGINT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  user_id      BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  on_date      DATE   NOT NULL,
  start_minute SMALLINT,
  end_minute   SMALLINT,
  CHECK ((start_minute IS NULL) = (end_minute IS NULL)),
  CHECK (start_minute IS NULL OR (
    start_minute >= 0 AND start_minute % 15 = 0 AND end_minute % 15 = 0
    AND end_minute > start_minute AND end_minute <= 1440
  ))
);
CREATE INDEX ON interview_availability_overrides (campaign_id, user_id);

-- A booking is 'held' (like a cinema seat, until hold_expires_at) or 'confirmed'.
CREATE TABLE interview_bookings (
  id              BIGINT PRIMARY KEY,  -- snowflake
  campaign_id     BIGINT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  application_id  BIGINT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
  during          TSTZRANGE NOT NULL,
  status          TEXT NOT NULL CHECK (status IN ('held', 'confirmed')),
  hold_expires_at TIMESTAMPTZ,
  booked_by       TEXT NOT NULL CHECK (booked_by IN ('applicant', 'admin')),
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK ((status = 'held') = (hold_expires_at IS NOT NULL)),
  -- An empty range overlaps nothing, so it would slip past the EXCLUDE below.
  CHECK (NOT isempty(during) AND NOT lower_inf(during) AND NOT upper_inf(during)),
  -- Targets for the composite foreign keys that keep child copies in step.
  UNIQUE (id, during),
  UNIQUE (id, application_id, status),
  -- An applicant is never in two interviews (or holds) at once.
  EXCLUDE USING gist (application_id WITH =, during WITH &&)
);
CREATE INDEX ON interview_bookings (campaign_id);
CREATE INDEX ON interview_bookings (campaign_id, hold_expires_at) WHERE status = 'held';
-- At most one hold per application.
CREATE UNIQUE INDEX ON interview_bookings (application_id) WHERE status = 'held';

-- Which ports (roles) each booking covers. application_id and status copy the
-- booking's, kept in step by the composite foreign key (ON UPDATE CASCADE), so
-- confirming a booking confirms its ports and a port has at most one confirmed
-- booking.
CREATE TABLE interview_booking_roles (
  booking_id       BIGINT NOT NULL,
  application_id   BIGINT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
  campaign_role_id BIGINT NOT NULL REFERENCES campaign_roles(id) ON DELETE CASCADE,
  status           TEXT NOT NULL CHECK (status IN ('held', 'confirmed')),
  PRIMARY KEY (booking_id, campaign_role_id),
  FOREIGN KEY (booking_id, application_id, status)
    REFERENCES interview_bookings (id, application_id, status)
    ON UPDATE CASCADE ON DELETE CASCADE
);
CREATE UNIQUE INDEX ON interview_booking_roles (application_id, campaign_role_id)
  WHERE status = 'confirmed';

-- The interviewers of each booking. during copies the booking's, kept in step by
-- the composite foreign key (ON UPDATE CASCADE), so the EXCLUDE constraint can
-- guarantee no interviewer is ever double-booked. The foreign key also means
-- during is never empty or unbounded, by the booking's CHECK. Each member sits
-- for one of the ports the booking covers.
CREATE TABLE interview_booking_panel (
  booking_id       BIGINT NOT NULL,
  user_id          BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  campaign_role_id BIGINT NOT NULL REFERENCES campaign_roles(id) ON DELETE CASCADE,
  during           TSTZRANGE NOT NULL,
  PRIMARY KEY (booking_id, user_id),
  FOREIGN KEY (booking_id, during) REFERENCES interview_bookings (id, during)
    ON UPDATE CASCADE ON DELETE CASCADE,
  FOREIGN KEY (booking_id, campaign_role_id)
    REFERENCES interview_booking_roles (booking_id, campaign_role_id) ON DELETE CASCADE,
  EXCLUDE USING gist (user_id WITH =, during WITH &&)
);
