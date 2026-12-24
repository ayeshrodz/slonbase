-- A counter of a rate limit is kept until its window ends, however long the window is (the
-- cleanup removed every counter that began more than an hour before). The default is for rows
-- written by an instance that hasn't been upgraded yet.
ALTER TABLE _slonbase.rate_limits
    ADD COLUMN IF NOT EXISTS expires TIMESTAMPTZ NOT NULL DEFAULT now() + interval '1 hour';
DROP INDEX IF EXISTS _slonbase.rate_limits_started;
CREATE INDEX IF NOT EXISTS rate_limits_expires ON _slonbase.rate_limits (expires);
