-- To change this function again: the trigger on every collection table (made by
-- `realtime_trigger` in src/collections/schema.rs) passes it its configuration by position
-- (TG_ARGV[n]). A new argument is added to `trigger_arguments` there and read here with
-- coalesce(TG_ARGV[n], ...), so that the triggers made before it keep working until the
-- start of the server makes them again (`reconcile_realtime_triggers_with`). The test
-- `the_trigger_gives_the_arguments_the_function_reads` fails when the two disagree.
-- The same function as in 0033, with `geography` columns (geography fields) recorded as GeoJSON,
-- with every digit of their coordinates, rather than as their binary form: so that what is read
-- later needn't know which fields were geographies when the change was made. (PostGIS is found
-- by its schema, and only when a collection has geography columns: it may not be installed, nor
-- on the writer's search path.)
CREATE OR REPLACE FUNCTION _slonbase.record_change() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    record jsonb;
    old_record jsonb;
    col text;
    changed text[];
    postgis name;
    shape jsonb;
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
        old_record := to_jsonb(OLD);
        IF old_record IS DISTINCT FROM record
           AND (old_record - '_seq' - TG_ARGV[1]::text[]) = (record - '_seq' - TG_ARGV[1]::text[])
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
              AND n.value IS DISTINCT FROM old_record -> n.key;
        END IF;
    END IF;
    record := record - '_seq' - TG_ARGV[1]::text[];
    FOREACH col IN ARRAY TG_ARGV[2]::text[] LOOP
        record := jsonb_set(record, ARRAY[col], to_jsonb(coalesce(
            to_char((record->>col)::timestamptz AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS"Z"'),
            ''
        )));
    END LOOP;
    -- (a JSON number would be read as a float on the way out; the argument is only given for
    -- collections with decimal columns)
    FOREACH col IN ARRAY coalesce(TG_ARGV[3]::text[], '{}') LOOP
        record := jsonb_set(record, ARRAY[col], to_jsonb(record->>col));
    END LOOP;
    -- (a vector's text is a JSON list; the argument is only given for collections with vector
    -- columns)
    FOREACH col IN ARRAY coalesce(TG_ARGV[4]::text[], '{}') LOOP
        IF record->>col IS NOT NULL THEN
            record := jsonb_set(record, ARRAY[col], (record->>col)::jsonb);
        END IF;
    END LOOP;
    -- (the argument is only given for collections with geography columns; 30 decimals write any
    -- coordinate as stored)
    FOREACH col IN ARRAY coalesce(TG_ARGV[5]::text[], '{}') LOOP
        IF record->>col IS NOT NULL THEN
            IF postgis IS NULL THEN
                SELECT n.nspname INTO postgis
                FROM pg_catalog.pg_extension e
                JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
                WHERE e.extname = 'postgis';
            END IF;
            EXECUTE format('SELECT %1$I.st_asgeojson($1::%1$I.geography, 30)::jsonb', postgis)
                INTO shape USING record->>col;
            record := jsonb_set(record, ARRAY[col], shape);
        END IF;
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
