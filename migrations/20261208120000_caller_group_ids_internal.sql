-- storage.caller_group_ids ignored the implicit Internal group, which
-- PgAclEngine::expand_user adds for every non-external user. Grants to
-- Internal passed authz but were missing from every SQL listing
-- (GET /api/drives, folders, trash, search, photos, recent changes).
-- Unknown caller (no auth.users row) fails closed, as in Rust.

CREATE OR REPLACE FUNCTION storage.caller_group_ids(caller UUID)
RETURNS SETOF UUID
LANGUAGE sql
STABLE
AS $$
    WITH RECURSIVE user_groups AS (
        SELECT group_id
          FROM auth.subject_group_members
         WHERE member_user_id = caller

        UNION

        SELECT m.group_id
          FROM auth.subject_group_members m
          JOIN user_groups ug ON m.member_group_id = ug.group_id
    )
    SELECT group_id FROM user_groups
    UNION
    -- INTERNAL_GROUP_ID (src/domain/entities/subject_group.rs)
    SELECT '00000000-0000-0000-0000-000000000001'::uuid
     WHERE EXISTS (SELECT 1 FROM auth.users
                    WHERE id = caller AND NOT is_external);
$$;
