-- PostgreSQL13+ constant-default ADD COLUMN is metadata-only; no user backfill.
ALTER TABLE auth.users ADD COLUMN sso_pending BOOLEAN NOT NULL DEFAULT FALSE;
