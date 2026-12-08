-- `auth.users.last_seen_at` / `last_seen_ip` — the admin users list's
-- "last connection", fed by the same batched flush that stamps sessions.
--
-- Why a column rather than deriving `max(last_seen_at)` over the user's
-- sessions: `delete_expired_sessions` REMOVES rows whose `expires_at` has
-- passed, so a derived value would go blank exactly for the users who have
-- been away longest — the opposite of what the column is for. This is the
-- durable "when did this account last do anything" fact; sessions hold the
-- per-device detail while they live.
--
-- Nullable with no backfill: every existing row predates the observation,
-- and NULL says that honestly. Inventing a value from `last_login_at`
-- would assert activity we never saw.
--
-- `last_seen_ip` is TEXT to match `auth.sessions.last_seen_ip` — the same
-- observation, stored the same way, so one is comparable with the other.
-- INET would be tidier and is a change for both columns or neither.
ALTER TABLE auth.users
    ADD COLUMN IF NOT EXISTS last_seen_at TIMESTAMP WITH TIME ZONE,
    ADD COLUMN IF NOT EXISTS last_seen_ip TEXT;

COMMENT ON COLUMN auth.users.last_seen_at IS
    'Last observed request from this user, from any session. Written by LastSeenTracker''s batched flush (app clock, ~30 s granularity), NOT by the login path — compare with last_login_at only knowing that one is a DB clock and this is not.';

COMMENT ON COLUMN auth.users.last_seen_ip IS
    'Address of that last observed request. TEXT to match auth.sessions.last_seen_ip.';
