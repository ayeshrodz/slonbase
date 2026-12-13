-- Publishes a message to the realtime topic `custom/<topic>`: written to the events the
-- realtime delivery reads, so it goes out when the transaction commits, and not at all if it
-- is rolled back.
CREATE OR REPLACE FUNCTION _slonbase.publish(topic text, data jsonb DEFAULT 'null')
RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF topic IS NULL OR topic !~ '^[A-Za-z0-9_.:-]{1,100}$' THEN
        RAISE EXCEPTION 'a topic is 1 to 100 letters, digits, "_", ".", ":" or "-"'
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    IF octet_length(data::text) > 65536 THEN
        RAISE EXCEPTION 'a published message is at most 64 KiB'
            USING ERRCODE = 'program_limit_exceeded';
    END IF;
    INSERT INTO _slonbase.events (collection_id, action, record)
    VALUES ('@topic', 'publish',
            jsonb_build_object('topic', topic, 'data', coalesce(data, 'null'::jsonb)));
    -- (whatever slonbase.notify says: nothing else announces it)
    PERFORM pg_notify('slonbase', 'changed');
END
$$;
