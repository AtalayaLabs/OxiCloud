-- App-password lifecycle: provenance, device identity, idle collection.
--
-- Plan: docs/plan/app-password-lifecycle.md
--
-- `expires_at` is deliberately NOT touched. Expiry is by IDLENESS — see the
-- plan's § Why each one — so the column keeps meaning "an explicit deadline
-- the user asked for" and stays NULL on every existing row. A backfill of
-- `created_at + 1 year` was considered and rejected: it would retroactively
-- expire every credential already older than a year, the moment this runs.

-- ── Provenance ──────────────────────────────────────────────────────────
--
-- Shaped exactly like `auth.sessions.origin`
-- (20261013000000_sessions_origin.sql), which already means "how this row
-- was minted" on the sibling entity: TEXT with a CHECK and a COMMENT rather
-- than VARCHAR(n), so the constraint documents the vocabulary and a bad
-- write fails loudly instead of being truncated.
--
-- `unknown` is the default for the same reason it is there: a writer that
-- does not say must not have a provenance invented for it. After the
-- backfill below no existing row is `unknown`, so the value means "written
-- by a path that did not declare itself" — a signal worth keeping rather
-- than defaulting to `user` and asserting something false.

ALTER TABLE auth.app_passwords
    ADD COLUMN IF NOT EXISTS origin TEXT NOT NULL DEFAULT 'unknown';

ALTER TABLE auth.app_passwords
    DROP CONSTRAINT IF EXISTS app_passwords_origin_known;

ALTER TABLE auth.app_passwords
    ADD CONSTRAINT app_passwords_origin_known
    CHECK (origin IN ('user', 'nextcloud', 'unknown'));

COMMENT ON COLUMN auth.app_passwords.origin IS
    'How this credential was minted: user (REST, the owner asked for it) | nextcloud (Login Flow v2, a client paired) | unknown (a path that did not declare itself).';

-- The one legitimate use of the label match that the frontend has been
-- doing at render time. Classifying history is a migration's job; a
-- permanent heuristic in the UI is not, and `AUTO_LABELS` is deleted with
-- this change. It also misfiled a user who happened to name a credential
-- exactly `Nextcloud` — those rows are reclassified here too, which is a
-- behaviour change in the honest direction: the column cannot know better
-- than the label for historical rows, but every row minted from now on
-- records the truth at its source.
UPDATE auth.app_passwords
   SET origin = 'nextcloud'
 WHERE label IN ('Nextcloud', 'Nextcloud (OIDC)');

UPDATE auth.app_passwords
   SET origin = 'user'
 WHERE origin = 'unknown';

-- ── Device identity ─────────────────────────────────────────────────────
--
-- Both nullable: a credential has neither before its first use.
--
-- These are written by `touch_last_used`, which sits inside the UNCACHED
-- Basic-auth path, so a write happens at most once per 300 s per credential
-- and needs no throttling of its own. They are therefore a SAMPLE, not an
-- access log: two addresses inside one cache window leave one unrecorded.
--
-- The UA is bounded and truncated at write rather than rejected — the touch
-- is fire-and-forget, so a write that failed on an over-long header would
-- silently record nothing at all. It is client-controlled input and is
-- treated as untrusted text on display.
--
-- TEXT, not INET, matching `auth.sessions.ip_address` on the sibling entity
-- (and sqlx is built without the `ipnetwork` feature). These are display
-- columns; nothing does subnet arithmetic on them.
--
-- The IP comes from `trusted_proxy::client_ip`, never the raw socket: behind
-- a reverse proxy the socket is the proxy, and an untrusted X-Forwarded-For
-- must not be believed. It must also never join the auth cache KEY, which
-- would fragment the cache per source address and destroy the 300 s window.

ALTER TABLE auth.app_passwords
    ADD COLUMN IF NOT EXISTS last_used_ip TEXT;

ALTER TABLE auth.app_passwords
    ADD COLUMN IF NOT EXISTS last_used_ua VARCHAR(256);

COMMENT ON COLUMN auth.app_passwords.last_used_ip IS
    'Source address at the last UNCACHED verification, via trusted_proxy::client_ip. A sample taken at most once per auth-cache TTL, not an access log.';

COMMENT ON COLUMN auth.app_passwords.last_used_ua IS
    'User agent at the last UNCACHED verification, truncated to 256 chars. Client-controlled; untrusted text. This is what distinguishes five identically labelled NextCloud rows.';

-- ── Collection ──────────────────────────────────────────────────────────
--
-- Supports the janitor's never-used rule. The existing indexes are both
-- `WHERE active = TRUE`, and neither helps here: the janitor must NOT key on
-- `active` at all, because a disabled credential is a user's deliberate
-- choice and collecting it would discard something they meant to keep.

CREATE INDEX IF NOT EXISTS idx_app_passwords_never_used
    ON auth.app_passwords(created_at) WHERE last_used_at IS NULL;
