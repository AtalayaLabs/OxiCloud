-- Listing sorted by size or modified date (#921): the paged file branch of
-- list_resources_paged runs `WHERE folder_id = $1 AND NOT is_trashed ORDER BY
-- <col>, id LIMIT n` with a `(<col>, id)` keyset cursor. Only folder_id was
-- indexed, so each page sorted the whole folder. Siblings of idx_files_folder_lname.

CREATE INDEX IF NOT EXISTS idx_files_folder_size
    ON storage.files (folder_id, size, id)
    WHERE NOT is_trashed;

CREATE INDEX IF NOT EXISTS idx_files_folder_modified
    ON storage.files (folder_id, content_modified_at, id)
    WHERE NOT is_trashed;
