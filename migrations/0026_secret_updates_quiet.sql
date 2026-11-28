-- An update that changes only a record's secret columns (its password, its token key) wrote an
-- event like any other: subscribers allowed to see the record were told it had been updated
-- (which tells when a user reset their password or signed out everywhere), and `record.updated`
-- automations ran with nothing changed. The same function as in 0024, without an event for
-- those updates. An update that changes nothing at all still writes one, as before.
CREATE OR REPLACE FUNCTION _slonbase.record_change() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    record jsonb;
    col text;
    changed text[];
BEGIN
    IF current_setting('slonbase.realtime', true) = 'off' THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'DELETE' THEN
        record := to_jsonb(OLD);
    ELSE
        record := to_jsonb(NEW);
    END IF;
    -- an update of the secret columns only (a password reset, signing out everywhere) changes
    -- nothing that is seen: no event, so nobody is told it happened
    IF TG_OP = 'UPDATE' THEN
        IF to_jsonb(OLD) IS DISTINCT FROM record
           AND (to_jsonb(OLD) - '_seq' - TG_ARGV[1]::text[]) = (record - '_seq' - TG_ARGV[1]::text[])
        THEN
            RETURN NULL;
        END IF;
    END IF;
    -- (nested: in one condition the lookup would run for every write, not only updates)
    IF TG_OP = 'UPDATE' THEN
        IF EXISTS (
            SELECT 1 FROM _slonbase.event_watchers w WHERE w.collection_id = TG_ARGV[0]
        ) THEN
            SELECT coalesce(array_agg(n.key ORDER BY n.key), '{}') INTO changed
            FROM jsonb_each(record) n
            WHERE n.key <> '_seq' AND n.key <> ALL (TG_ARGV[1]::text[])
              AND n.value IS DISTINCT FROM to_jsonb(OLD) -> n.key;
        END IF;
    END IF;
    record := record - '_seq' - TG_ARGV[1]::text[];
    FOREACH col IN ARRAY TG_ARGV[2]::text[] LOOP
        record := jsonb_set(record, ARRAY[col], to_jsonb(coalesce(
            to_char((record->>col)::timestamptz AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS"Z"'),
            ''
        )));
    END LOOP;
    INSERT INTO _slonbase.events (collection_id, action, record, changed, origin)
    VALUES (
        TG_ARGV[0],
        CASE TG_OP WHEN 'INSERT' THEN 'create' WHEN 'UPDATE' THEN 'update' ELSE 'delete' END,
        record,
        changed,
        nullif(current_setting('slonbase.origin', true), '')
    );
    IF current_setting('slonbase.notify', true) IS DISTINCT FROM 'off' THEN
        PERFORM pg_notify('slonbase', 'changed');
    END IF;
    RETURN NULL;
END
$$;
