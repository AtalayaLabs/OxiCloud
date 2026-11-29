-- Repair credential rows the NextCloud mint kept writing as `all`.
--
-- `20261127090000_repair_legacy_all_scope.sql` fixed the rows that existed
-- when it ran, and asserted that "No current code emits it, so it predates
-- the documented default." **That was wrong**, and the mistake is the
-- interesting part: `AppPasswordService::create_nc` still wrote the literal
-- `"all"`, so the repair cleaned up behind a mint that went on producing the
-- same unparseable value. The reference instance was back to one such row
-- within two days of the repair.
--
-- The code is fixed in the same change as this migration: `create_nc` now
-- takes its scopes from `CredentialKind::AppPassword.effective(None)`, the
-- same path `create` uses, so the two mints cannot drift again. This
-- migration cleans up the rows written between the two.
--
-- Those rows are NextCloud Login Flow v2 pairings — every desktop and
-- mobile client that paired through a browser. `all` does not parse (no
-- `oxicloud:` prefix, not one of the three legacy aliases), so
-- `ScopeSet::from_credential` fails CLOSED and the credential reaches
-- NOTHING: 403 on every request, with one `authz.scope_unparseable` line as
-- the only explanation. Because `create_nc` is called unconditionally per
-- flow, re-pairing to fix the sync failure minted another dead credential
-- rather than a working one.
--
-- Same target value and same word-boundary regex as the earlier repair, for
-- the same reason: `all` meant unrestricted, and the app-password ceiling is
-- what an unrestricted app password can actually do now that the ceiling is
-- enforced, so capability is preserved exactly.
--
-- Separate migration rather than an edit to `20261127090000_…`: its
-- checksum is already recorded wherever it ran, and editing it would stop
-- those instances booting. Idempotent, and a no-op on any instance that
-- took the `create_nc` fix before ever running the broken mint.

UPDATE auth.app_passwords
   SET scopes = 'oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro'
 WHERE scopes ~ '(^|,)\s*all\s*(,|$)';

UPDATE auth.device_codes
   SET scopes = 'oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro'
 WHERE scopes ~ '(^|,)\s*all\s*(,|$)';
