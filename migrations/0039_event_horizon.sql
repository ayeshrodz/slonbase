-- The newest transaction whose realtime events have been removed: a stream can't be resumed
-- from before it, as what it missed may be among them. Triggers keep it, whatever removes the
-- events (an instance not yet upgraded included).
CREATE TABLE IF NOT EXISTS _slonbase.event_horizon (
    pruned xid8 NOT NULL
);
INSERT INTO _slonbase.event_horizon
SELECT '0'::xid8 WHERE NOT EXISTS (SELECT 1 FROM _slonbase.event_horizon);

CREATE OR REPLACE FUNCTION _slonbase.events_removed() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'TRUNCATE' THEN
        UPDATE _slonbase.event_horizon SET pruned = pg_current_xact_id();
    ELSE
        -- (a horizon from past the present was carried here from another server: it goes)
        UPDATE _slonbase.event_horizon h SET pruned = g.xid
        FROM (SELECT xid FROM gone ORDER BY xid DESC LIMIT 1) g
        WHERE g.xid > h.pruned OR h.pruned >= pg_snapshot_xmax(pg_current_snapshot());
    END IF;
    RETURN NULL;
END
$$;

DROP TRIGGER IF EXISTS events_removed ON _slonbase.events;
CREATE TRIGGER events_removed AFTER DELETE ON _slonbase.events
REFERENCING OLD TABLE AS gone
FOR EACH STATEMENT EXECUTE FUNCTION _slonbase.events_removed();

DROP TRIGGER IF EXISTS events_emptied ON _slonbase.events;
CREATE TRIGGER events_emptied AFTER TRUNCATE ON _slonbase.events
FOR EACH STATEMENT EXECUTE FUNCTION _slonbase.events_removed();
