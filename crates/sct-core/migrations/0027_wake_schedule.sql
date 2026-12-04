-- Wake schedule: a single row. With a window, the storage gateway lets deferrable
-- requests (scheduled backups) wake the storage only during that daily UTC
-- period; without one, every request may wake it. The row is created on first
-- use, not here: checkpoint recovery requires a freshly migrated catalog to be empty.
CREATE TABLE wake_schedule (
 singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
 revision text NOT NULL,
 start_minute_utc integer CHECK (start_minute_utc BETWEEN 0 AND 1439),
 duration_minutes integer CHECK (duration_minutes BETWEEN 1 AND 1440),
 CHECK ((start_minute_utc IS NULL) = (duration_minutes IS NULL))
);
