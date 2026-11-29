-- DAV URI segment of each calendar / address book.
--
-- MKCALENDAR and CardDAV extended MKCOL create a collection AT the
-- Request-URI (RFC 4918 §9.3, RFC 4791 §5.3.1). Collections were keyed
-- by a server UUID only, so one created at `/caldav/{user}/work/` was not
-- reachable there afterwards. `dav_uri` holds the last path segment the
-- collection was created at (percent-encoded, as it appears in a URI):
-- named lookups go through `(owner_id, dav_uri)`, and the owner's home
-- listing emits it as the href.
--
-- Invariant: a UUID-shaped `dav_uri` parses to `id`. Existing rows are
-- backfilled with their id, which keeps every href they already serve.

ALTER TABLE caldav.calendars ADD COLUMN IF NOT EXISTS dav_uri TEXT;
UPDATE caldav.calendars SET dav_uri = id::text WHERE dav_uri IS NULL;
ALTER TABLE caldav.calendars ALTER COLUMN dav_uri SET NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_calendars_owner_dav_uri
    ON caldav.calendars (owner_id, dav_uri);

ALTER TABLE carddav.address_books ADD COLUMN IF NOT EXISTS dav_uri TEXT;
UPDATE carddav.address_books SET dav_uri = id::text WHERE dav_uri IS NULL;
ALTER TABLE carddav.address_books ALTER COLUMN dav_uri SET NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_address_books_owner_dav_uri
    ON carddav.address_books (owner_id, dav_uri);

-- `(owner_id, dav_uri)` leads with owner_id, so it serves every
-- owner-equality query the single-column indexes did.
DROP INDEX IF EXISTS caldav.idx_calendars_owner_id;
DROP INDEX IF EXISTS carddav.idx_address_books_owner_id;
