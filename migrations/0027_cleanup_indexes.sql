-- The columns the periodic cleanup and the default log sort read, so neither scans its whole
-- table: the logs' row order (the dashboard's default sort, newest first), and the timestamps
-- the cleanup deletes by.
CREATE INDEX IF NOT EXISTS logs_seq ON _slonbase.logs (_seq);
CREATE INDEX IF NOT EXISTS rate_limits_started ON _slonbase.rate_limits (started);
CREATE INDEX IF NOT EXISTS realtime_forwards_created ON _slonbase.realtime_forwards (created);
CREATE INDEX IF NOT EXISTS mail_sent_sent_at ON _slonbase.mail_sent (sent_at);
