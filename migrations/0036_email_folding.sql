-- Addresses are the same when they differ only in the case of ASCII letters, whatever the
-- database's locale folds (as in PocketBase): lower(email COLLATE "C"). The unique email
-- index of each auth collection is made again on that expression.
DO $$
DECLARE
    i record;
    duplicated text;
BEGIN
    FOR i IN
        SELECT t.relname AS table_name, x.relname AS index_name, c.id AS collection_id
        FROM _slonbase.collections c
        -- (as PostgreSQL cuts a long name)
        JOIN pg_class x ON x.relname = ('_email_' || c.id)::name
            AND x.relnamespace = 'slonbase'::regnamespace
        JOIN pg_index ON pg_index.indexrelid = x.oid
        JOIN pg_class t ON t.oid = pg_index.indrelid
    LOOP
        -- only a database whose lower() didn't fold some ASCII letter (a Turkish locale)
        -- can hold two of these
        EXECUTE format(
            'SELECT string_agg(ids, ''; '') FROM (
                 SELECT string_agg(id, '', '') AS ids FROM slonbase.%I WHERE email <> ''''
                 GROUP BY lower(email COLLATE "C") HAVING count(*) > 1 LIMIT 10
             ) d',
            i.table_name)
        INTO duplicated;
        IF duplicated IS NOT NULL THEN
            RAISE EXCEPTION 'collection % has records whose email addresses differ only in the case of letters (record ids: %); change or remove all but one of each, then start again',
                i.table_name, duplicated;
        END IF;
        EXECUTE format('DROP INDEX slonbase.%I', i.index_name);
        EXECUTE format(
            'CREATE UNIQUE INDEX %I ON slonbase.%I (lower(email COLLATE "C")) WHERE email <> ''''',
            i.index_name, i.table_name);
    END LOOP;
END
$$;
