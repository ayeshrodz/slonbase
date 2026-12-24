-- The newest transaction whose realtime events have been removed: a stream can't be resumed
-- from before it, as what it missed may be among them.
CREATE TABLE IF NOT EXISTS _slonbase.event_horizon (
    pruned xid8 NOT NULL
);
INSERT INTO _slonbase.event_horizon
SELECT '0'::xid8 WHERE NOT EXISTS (SELECT 1 FROM _slonbase.event_horizon);
