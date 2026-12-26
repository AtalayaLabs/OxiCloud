-- The blob a saved collab session belongs to. Without it a session saved
-- before an external write was loaded as if it were current, and the next
-- flush wrote the old text over the new file.
-- NULL on existing rows: attach then compares the text itself.
ALTER TABLE collab.doc_sessions ADD COLUMN blob_hash TEXT;

COMMENT ON COLUMN collab.doc_sessions.blob_hash IS
    'storage.files.blob_hash that `state` was seeded from or last flushed to. Differs from the file row = the file changed outside the session.';

-- Text that could not go into its file because the file had changed. It waits
-- here until a client has stored it as a copy; the file stays usable.
CREATE TABLE collab.unsaved_texts (
    file_id    UUID        NOT NULL REFERENCES storage.files(id) ON DELETE CASCADE,
    text_hash  TEXT        NOT NULL,
    content    BYTEA       NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (file_id, text_hash)
);
