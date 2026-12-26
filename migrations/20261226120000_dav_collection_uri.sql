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

-- A collection can now be recreated at the UUID of a deleted one
-- (`MKCALENDAR /caldav/{user}/{uuid}/`). The sync logs assumed that never
-- happens: deleting a whole collection skips the per-member tombstones
-- (see the depth guard in `20261126000001_calendar_sync_changes.sql`),
-- because its URL 404s from then on. Recreated, the URL answers again, and
-- a token minted for the OLD collection passed every check: its client
-- received only the new collection's members and kept the deleted ones
-- forever.
--
-- Deleting a collection therefore raises its watermark above every seq
-- handed out so far, so any token from before the delete is expired
-- (DAV:valid-sync-token, the client does a full sync). A token minted for
-- the new collection is not affected: `current_cursor` starts at the
-- watermark. Not guarded by `pg_trigger_depth()`: a collection deleted by
-- a cascade (its owner deleted) must expire its tokens all the same.

CREATE OR REPLACE FUNCTION caldav.expire_calendar_sync_tokens()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO caldav.calendar_sync_watermark (collection_calendar_id, low_water_seq)
    SELECT d.id,
           (SELECT COALESCE(MAX(seq), 0) + 1 FROM caldav.calendar_sync_changes)
      FROM deleted_rows d
    ON CONFLICT (collection_calendar_id) DO UPDATE
        SET low_water_seq = GREATEST(caldav.calendar_sync_watermark.low_water_seq,
                                     EXCLUDED.low_water_seq);
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS calendars_expire_sync_tokens ON caldav.calendars;
CREATE TRIGGER calendars_expire_sync_tokens
    AFTER DELETE ON caldav.calendars
    REFERENCING OLD TABLE AS deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION caldav.expire_calendar_sync_tokens();

CREATE OR REPLACE FUNCTION carddav.expire_address_book_sync_tokens()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO carddav.contact_sync_watermark (collection_address_book_id, low_water_seq)
    SELECT d.id,
           (SELECT COALESCE(MAX(seq), 0) + 1 FROM carddav.contact_sync_changes)
      FROM deleted_rows d
    ON CONFLICT (collection_address_book_id) DO UPDATE
        SET low_water_seq = GREATEST(carddav.contact_sync_watermark.low_water_seq,
                                     EXCLUDED.low_water_seq);
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS address_books_expire_sync_tokens ON carddav.address_books;
CREATE TRIGGER address_books_expire_sync_tokens
    AFTER DELETE ON carddav.address_books
    REFERENCING OLD TABLE AS deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION carddav.expire_address_book_sync_tokens();
