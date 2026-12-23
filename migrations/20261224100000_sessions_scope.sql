-- The scope a session's credential was granted, so a refresh cannot widen it.
-- NULL = unrestricted (interactive logins).
--
-- Existing device-flow sessions never recorded the approved scope and it
-- cannot be recovered, so they are revoked: each device pairs once more.
--
-- Cost: ADD COLUMN is metadata only. The UPDATE is one O(sessions) scan that
-- writes only live device rows; auth.sessions has no triggers.
ALTER TABLE auth.sessions ADD COLUMN IF NOT EXISTS scope TEXT;

UPDATE auth.sessions
   SET revoked = TRUE, revoked_at = NOW()
 WHERE origin = 'device' AND NOT revoked AND scope IS NULL;

COMMENT ON COLUMN auth.sessions.scope IS
    'Scope set granted to this session, carried over on refresh. NULL = unrestricted.';
