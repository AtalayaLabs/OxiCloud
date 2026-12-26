-- A drive's root folder could be put in the trash. Purging it, by hand or when
-- its retention ends, deletes the drive with all its content. That is refused
-- now; bring back the roots that are already there. Rows the user had trashed
-- on their own before (another trashed_at) stay in the trash.
--
-- Cost: O(rows below a trashed root), none on a normal instance.
SET LOCAL statement_timeout = 0;

DO $$
DECLARE
    r record;
BEGIN
    FOR r IN
        SELECT id, lpath, trashed_at FROM storage.folders
         WHERE parent_id IS NULL AND is_trashed
    LOOP
        UPDATE storage.files fi
           SET is_trashed = FALSE, trashed_at = NULL
          FROM storage.folders f
         WHERE f.lpath <@ r.lpath AND fi.folder_id = f.id
           AND fi.is_trashed AND fi.original_folder_id IS NULL
           AND fi.trashed_at = r.trashed_at;
        UPDATE storage.folders
           SET is_trashed = FALSE, trashed_at = NULL
         WHERE lpath <@ r.lpath AND is_trashed AND original_parent_id IS NULL
           AND trashed_at = r.trashed_at;
    END LOOP;
END $$;
