-- The files a write removes once it has committed, recorded in the write's own transaction (so
-- they are there exactly when the write is): the files of a deleted record (`name` is null: the
-- record's whole folder) and the files a record no longer names. The write removes them right
-- after its commit and deletes the rows; the rows of a write that was cut short (the client
-- left, the process stopped) are taken by the periodic cleanup once they are a minute old.
-- `batch` names the write. `created` is when the row was inserted, not when the write
-- committed: a write that runs longer than the cleanup's grace may have its rows taken by
-- another instance while it removes the files itself, which does no harm (a file that is
-- gone counts as removed, the names of replaced files carry a random part that no record can
-- name again, and the cleanup checks the record under its lock).
CREATE TABLE IF NOT EXISTS _slonbase.file_removals (
    id            BIGSERIAL PRIMARY KEY,
    batch         TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    record_id     TEXT NOT NULL,
    name          TEXT,
    created       TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX IF NOT EXISTS file_removals_batch ON _slonbase.file_removals (batch);
