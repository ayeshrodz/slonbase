-- Wrong guesses of a one-time password are counted by who makes them: the address that asked
-- for the code has its own, everyone else shares a larger count in `attempts`. A code also
-- records the token key it was made under, and ends with it.
ALTER TABLE _slonbase.otps
    ADD COLUMN requester TEXT,
    ADD COLUMN callers   JSONB NOT NULL DEFAULT '{}',
    ADD COLUMN token_key TEXT;
