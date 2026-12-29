-- No stored value fails a statement in the database's arithmetic. A text that only looks like a
-- number (out of a double's range, or with a space a cast doesn't take) is no number, and so is one
-- of more than 1000 characters. A distance and a map index are worked out so that no coordinate
-- underflows or overflows in them. (The map indexes are made again at the start that follows,
-- with coordinate() in place of to_num().)

-- (the digits and the exponent are kept far below numeric's limits, so that the second look, and
-- the casts, can't fail; the spaces are the ones a cast takes)
CREATE OR REPLACE FUNCTION _slonbase.to_num(v TEXT) RETURNS DOUBLE PRECISION
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE
        -- far inside a double's range, whatever the digits
        WHEN length(v) <= 200
             AND v COLLATE "C" ~ '^[ \t\n\r\f\v]*[-+]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][-+]?[0-9]{1,2})?[ \t\n\r\f\v]*$'
        THEN v::double precision
        -- zero, whatever its exponent
        WHEN length(v) <= 1000
             AND v COLLATE "C" ~ '^[ \t\n\r\f\v]*[-+]?(0+(\.0*)?|\.0+)([eE][-+]?[0-9]+)?[ \t\n\r\f\v]*$'
        THEN v::double precision
        -- near its ends, or beyond: looked at as an exact number first
        WHEN length(v) <= 1000
             AND v COLLATE "C" ~ '^[ \t\n\r\f\v]*[-+]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][-+]?0*[0-9]{1,3})?[ \t\n\r\f\v]*$'
        THEN CASE
            WHEN v::numeric = 0
                 OR abs(v::numeric) BETWEEN 2.4703282292062328e-324 AND 1.7976931348623158e308
            THEN v::double precision
        END
    END
$$;

-- strftime()'s reading of a number. No time or amount comes near 1e300, and what is larger could
-- overflow in the arithmetic on it.
CREATE OR REPLACE FUNCTION _slonbase.sqlite_number(z text) RETURNS double precision
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE
        WHEN abs(_slonbase.to_num(z)) <= 1e300 THEN _slonbase.to_num(z)
    END
$$;

-- parseHhMmSs
CREATE OR REPLACE FUNCTION _slonbase.sqlite_parse_hms(z text, p _slonbase.sqlite_time) RETURNS _slonbase.sqlite_time
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
DECLARE
    t text[];
    zone text[];
    ms double precision := 0;
BEGIN
    t := regexp_match(z, '^([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?(.*)$');
    IF t IS NULL OR t[1]::int > 24 OR t[2]::int > 59 OR coalesce(t[3]::int, 0) > 59 THEN
        RETURN NULL;
    END IF;
    IF t[4] IS NOT NULL THEN
        -- (more digits change nothing, and thousands of zeros are too small for a double)
        ms := least(('0.' || left(t[4], 30))::double precision, 0.999);
    END IF;
    -- parseTimezone
    zone := regexp_match(t[5], '^[[:space:]]*(?:([Zz])|([+-])([0-9]{2}):([0-9]{2}))?[[:space:]]*$');
    IF zone IS NULL OR (zone[2] IS NOT NULL AND (zone[3]::int > 14 OR zone[4]::int > 59)) THEN
        RETURN NULL;
    END IF;
    p.tz := 0;
    IF zone[1] IS NOT NULL THEN
        p.is_local := false;
        p.is_utc := true;
    ELSIF zone[2] IS NOT NULL THEN
        p.tz := (CASE zone[2] WHEN '-' THEN -1 ELSE 1 END) * (zone[4]::int + zone[3]::int * 60);
    END IF;
    p.valid_jd := false;
    p.raw_s := false;
    p.valid_hms := true;
    p.h := t[1]::int;
    p.mi := t[2]::int;
    p.s := coalesce(t[3]::int, 0) + ms;
    RETURN p;
END
$$;

-- geoDistance() and @nearest: the great-circle distance in kilometers between two places given in
-- degrees, NULL when a coordinate is. PostgreSQL's float arithmetic raises on underflow and
-- overflow, so a coordinate too close to 0 to tell apart from it is 0, and one too large to
-- subtract (or not a number) is none.
CREATE OR REPLACE FUNCTION _slonbase.distance_km(
    lon1 double precision, lat1 double precision, lon2 double precision, lat2 double precision,
    radius double precision
) RETURNS double precision
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
DECLARE
    c double precision[] := ARRAY[lon1, lat1, lon2, lat2];
BEGIN
    FOR i IN 1..4 LOOP
        IF c[i] IS NULL OR NOT abs(c[i]) <= 1e150 THEN
            RETURN NULL;
        ELSIF abs(c[i]) < 1e-12 THEN
            c[i] := 0;
        END IF;
    END LOOP;
    -- (a number's latitude can be beyond 90, where the sum of the same place named the other way
    -- round can be a little under 0)
    RETURN 2 * radius * asin(least(1, sqrt(greatest(0,
        power(sin(radians(c[4] - c[2]) / 2), 2)
        + cos(radians(c[2])) * cos(radians(c[4])) * power(sin(radians(c[3] - c[1]) / 2), 2)))));
END
$$;

-- A coordinate of a point, as a map index and the filters that use it read it. The index measures
-- the boxes around its points, and PostgreSQL's float arithmetic raises when such a size
-- underflows or overflows: a coordinate too close to 0 to tell apart from it is 0 here, and one
-- too large to subtract is none. The stored value stays as it was given.
CREATE OR REPLACE FUNCTION _slonbase.coordinate(v text) RETURNS double precision
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
DECLARE
    n double precision := _slonbase.to_num(v);
BEGIN
    IF abs(n) < 1e-12 THEN
        RETURN 0;
    ELSIF abs(n) <= 1e150 THEN
        RETURN n;
    END IF;
    RETURN NULL;
END
$$;

-- jsonPath() with a method, such as .datetime(): like @?, but times with and without a zone are
-- compared, and a value the method can't take makes no match instead of failing the statement.
CREATE OR REPLACE FUNCTION _slonbase.path_exists(target jsonb, path jsonpath) RETURNS boolean
LANGUAGE plpgsql STABLE AS $$
BEGIN
    RETURN jsonb_path_exists_tz(target, path, '{}', true);
EXCEPTION WHEN data_exception OR feature_not_supported THEN
    RETURN NULL;
END
$$;
