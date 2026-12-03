-- Where a user's avatar came from, so an OIDC account whose IdP sends no
-- `picture` claim can set its own.
--
-- The rule this column exists to express: **if the IdP supplies a picture it
-- is the source of truth and the user cannot change it; if it does not, the
-- user owns the avatar.** Deciding that needs one bit the row did not carry —
-- without it, `image IS NOT NULL` cannot tell an IdP-provided avatar from one
-- the user uploaded, so the login sync had to assume the IdP owned it.
--
-- That assumption is also a data-loss bug waiting to happen: the OIDC login
-- path writes `image = claims.picture` unconditionally, so the moment an OIDC
-- user could set an avatar, their next sign-in would wipe it (the claim is
-- NULL, the stored value is theirs, the guarded UPDATE fires). The guard now
-- keys off this column instead and only clears an avatar the IdP itself put
-- there.
--
-- A total two-state enum, as a CHECK rather than a PG enum type: adding a
-- value to a PG enum cannot be done in a transaction before PG 12 and still
-- cannot be removed, while this reads the same in `\d` and is alterable.
ALTER TABLE auth.users
    ADD COLUMN IF NOT EXISTS image_source TEXT NOT NULL DEFAULT 'user';

-- Backfill: an existing federated account's stored avatar can only have come
-- from its IdP, because the service refused `PUT /me/image` for every OIDC
-- user until now. Rows with no avatar stay 'user' — they have nothing the IdP
-- owns, and that is exactly the state in which the user may now set one.
UPDATE auth.users
   SET image_source = 'idp'
 WHERE federation_issuer IS NOT NULL
   AND image IS NOT NULL;

-- Separate statement so the backfill above has already made every row valid.
-- `IF NOT EXISTS` is not available for ADD CONSTRAINT, so this is guarded the
-- long way round to stay re-runnable.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'users_image_source_check'
    ) THEN
        ALTER TABLE auth.users
            ADD CONSTRAINT users_image_source_check
            CHECK (image_source IN ('user', 'idp'));
    END IF;
END $$;
