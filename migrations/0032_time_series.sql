-- A time-series record's time says which partition holds it, and stays as written: moving a row
-- between partitions is a delete and an insert, to the triggers that tell of changes too.
CREATE OR REPLACE FUNCTION _slonbase.time_fixed() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'the time of a time-series record can''t change'
        USING ERRCODE = 'check_violation', CONSTRAINT = '_time_series_field';
END
$$;
