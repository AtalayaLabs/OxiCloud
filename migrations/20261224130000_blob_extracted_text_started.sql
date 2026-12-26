-- 'started' marks a text extraction in progress, so one that takes the process
-- down is recognised on the next start instead of being retried forever.
--
-- Cost: metadata only plus one sequential scan of storage.blob_extracted_text
-- to validate the constraint (one row per indexed blob; the text is TOASTed
-- and not read). Runs at boot before the content-index worker starts.
ALTER TABLE storage.blob_extracted_text
    DROP CONSTRAINT IF EXISTS blob_extracted_text_status_check;
ALTER TABLE storage.blob_extracted_text
    ADD CONSTRAINT blob_extracted_text_status_check
    CHECK (status IN ('ok', 'empty', 'failed', 'too_large', 'started'));
