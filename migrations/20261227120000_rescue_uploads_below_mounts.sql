-- #919: uploads below an external mount were stored as native rows under the
-- mount root. No listing shows them, and the row can be the only copy. Move
-- them into a folder next to the mount. INSERTs and moves refuse new ones.
--
-- Cost: O(rows below a mount), about 0.1 ms per file; subfolders cost more
-- (per-row path triggers). Measured: 400,000 files in 35 s, over the app's 30 s
-- statement_timeout, which would keep the server from booting.
SET LOCAL statement_timeout = 0;

DO $$
DECLARE
    m record;
    v_parent uuid;
    v_rescue uuid;
    v_name text;
BEGIN
    -- Waits for uploads still being written below a mount. By id, like the
    -- ETag flusher, or the two could deadlock.
    PERFORM 1 FROM storage.folders
      WHERE id IN (SELECT mount_folder_id FROM storage.external_mounts)
      ORDER BY id FOR UPDATE;

    -- Deepest first, so a rescue folder inside another mount moves on with it.
    FOR m IN
        SELECT fo.id, fo.name, fo.drive_id, fo.created_by,
               fo.is_trashed, fo.trashed_at, fo.original_parent_id
          FROM storage.external_mounts em
          JOIN storage.folders fo ON fo.id = em.mount_folder_id
         WHERE fo.parent_id IS NOT NULL
         ORDER BY nlevel(fo.lpath) DESC
    LOOP
        CONTINUE WHEN NOT EXISTS (SELECT 1 FROM storage.files WHERE folder_id = m.id)
                  AND NOT EXISTS (SELECT 1 FROM storage.folders WHERE parent_id = m.id);
        SELECT parent_id INTO v_parent FROM storage.folders WHERE id = m.id;
        v_name := left(m.name, 40) || ' (recovered uploads)';
        IF EXISTS (SELECT 1 FROM storage.folders
                    WHERE parent_id = v_parent AND drive_id = m.drive_id
                      AND name = v_name AND NOT is_trashed) THEN
            v_name := v_name || ' ' || m.id;
        END IF;
        -- In the trash with the mount, or both are visible.
        INSERT INTO storage.folders
            (name, parent_id, drive_id, created_by, updated_by,
             is_trashed, trashed_at, original_parent_id)
        VALUES (v_name, v_parent, m.drive_id, m.created_by, m.created_by,
                m.is_trashed, m.trashed_at, m.original_parent_id)
        RETURNING id INTO v_rescue;
        -- Whoever reached the rows through a grant on the mount root keeps them,
        -- with the same role. Not public links: their folder never listed these rows.
        INSERT INTO storage.role_grants
            (subject_type, subject_id, resource_type, resource_id, role,
             granted_by, granted_at, expires_at)
        SELECT subject_type, subject_id, resource_type, v_rescue, role,
               granted_by, granted_at, expires_at
          FROM storage.role_grants
         WHERE resource_type = 'folder' AND resource_id = m.id
           AND subject_type <> 'token';
        -- A trashed row's original parent is its parent.
        UPDATE storage.files
           SET folder_id = v_rescue,
               original_folder_id = CASE WHEN original_folder_id = m.id THEN v_rescue
                                         ELSE original_folder_id END
         WHERE folder_id = m.id;
        UPDATE storage.folders
           SET parent_id = v_rescue,
               original_parent_id = CASE WHEN original_parent_id = m.id THEN v_rescue
                                         ELSE original_parent_id END
         WHERE parent_id = m.id;
        -- The triggers logged each row as deleted from the mount root. A sync
        -- client would apply that to the real file of the same name there, so
        -- drop the log and expire the old tokens: clients list again.
        WITH gone AS (
            DELETE FROM storage.folder_sync_changes
             WHERE collection_folder_id = m.id
            RETURNING seq, xid
        )
        INSERT INTO storage.folder_sync_watermark AS w
            (collection_folder_id, low_water_seq, low_water_xid, purged_by_xid)
        SELECT m.id, max(seq), max(xid), pg_current_xact_id()::text::bigint
          FROM gone
        HAVING count(*) > 0
        ON CONFLICT (collection_folder_id) DO UPDATE
            SET low_water_seq = GREATEST(w.low_water_seq, EXCLUDED.low_water_seq),
                low_water_xid = GREATEST(w.low_water_xid, EXCLUDED.low_water_xid),
                purged_by_xid = GREATEST(w.purged_by_xid, EXCLUDED.purged_by_xid);
    END LOOP;
END $$;
