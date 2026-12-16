-- Record history: what a collection with `history` turned on had before and after each change,
-- and who made it. Written by a trigger of its own, so that it records what realtime doesn't
-- (a bulk import) and whoever writes (another program, too).
CREATE TABLE IF NOT EXISTS _slonbase.history (
    id            BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    collection_id TEXT NOT NULL,
    record_id     TEXT NOT NULL,
    action        TEXT NOT NULL,
    before        JSONB,
    after         JSONB,
    actor         JSONB,
    created       TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX IF NOT EXISTS history_record ON _slonbase.history (collection_id, record_id, id);
CREATE INDEX IF NOT EXISTS history_created ON _slonbase.history (collection_id, created);

-- A row as the API writes it: without secrets, dates in its format, decimals as text.
CREATE OR REPLACE FUNCTION _slonbase.history_row(
    row_json jsonb, secrets text[], dates text[], decimals text[]
) RETURNS jsonb
LANGUAGE plpgsql AS $$
DECLARE
    result jsonb := row_json - '_seq' - secrets;
    col text;
BEGIN
    FOREACH col IN ARRAY dates LOOP
        result := jsonb_set(result, ARRAY[col], to_jsonb(coalesce(
            to_char((result->>col)::timestamptz AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS"Z"'),
            ''
        )));
    END LOOP;
    FOREACH col IN ARRAY decimals LOOP
        result := jsonb_set(result, ARRAY[col], to_jsonb(result->>col));
    END LOOP;
    RETURN result;
END
$$;

-- A recorded row with its fields renamed (`{"old": "new"}`) or removed (`{"old": null}`).
CREATE OR REPLACE FUNCTION _slonbase.history_fields(row_json jsonb, changes jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT coalesce(jsonb_object_agg(
        CASE WHEN changes ? key THEN changes ->> key ELSE key END, value), '{}')
    FROM jsonb_each(row_json)
    WHERE NOT changes ? key OR changes ->> key IS NOT NULL
$$;

CREATE OR REPLACE FUNCTION _slonbase.record_history() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    old_row jsonb;
    new_row jsonb;
BEGIN
    IF current_setting('slonbase.history', true) = 'off' THEN
        RETURN NULL;
    END IF;
    IF TG_OP <> 'INSERT' THEN
        old_row := _slonbase.history_row(
            to_jsonb(OLD), TG_ARGV[1]::text[], TG_ARGV[2]::text[], TG_ARGV[3]::text[]);
    END IF;
    IF TG_OP <> 'DELETE' THEN
        new_row := _slonbase.history_row(
            to_jsonb(NEW), TG_ARGV[1]::text[], TG_ARGV[2]::text[], TG_ARGV[3]::text[]);
    END IF;
    -- nothing that is recorded changed (secrets only, or the same values written again)
    IF TG_OP = 'UPDATE' AND old_row = new_row THEN
        RETURN NULL;
    END IF;
    INSERT INTO _slonbase.history (collection_id, record_id, action, before, after, actor)
    VALUES (
        TG_ARGV[0],
        coalesce(new_row, old_row) ->> 'id',
        CASE TG_OP WHEN 'INSERT' THEN 'create' WHEN 'UPDATE' THEN 'update' ELSE 'delete' END,
        old_row,
        new_row,
        nullif(current_setting('slonbase.actor', true), '')::jsonb
    );
    RETURN NULL;
END
$$;
