use crate::application::ports::storage_ports::StorageUsagePort;
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::UserPgRepository;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, error, info};
use uuid::Uuid;

/**
 * Service for managing and updating user storage usage statistics.
 *
 * This service is responsible for calculating how much storage each user
 * is using and updating this information in the user records.
 *
 * Storage usage is calculated directly from the `storage.files` table
 * by summing file sizes for each user (using the `user_id` column).
 */
/// Quota counters of one target drive: `(drive_used, drive_quota, owner_id,
/// owner_used, owner_quota)`. The owner columns are set for personal drives only.
type WriteQuotaRow = (i64, Option<i64>, Option<Uuid>, Option<i64>, Option<i64>);

pub struct StorageUsageService {
    pool: Arc<PgPool>,
    user_repository: Arc<UserPgRepository>,
    /// Optional so DI can wire it lazily and older test constructors
    /// keep compiling. When `Some`, every write path that mutates
    /// `drives.used_bytes` or `users.storage_used_bytes` invalidates
    /// the drive lookup caches so `GET /api/drives` reflects the new
    /// usage on the next call (see the invalidation calls in the
    /// delta / sweep methods below).
    drive_repo: Option<Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>>,
}

impl StorageUsageService {
    /// Creates a new storage usage service
    pub fn new(pool: Arc<PgPool>, user_repository: Arc<UserPgRepository>) -> Self {
        Self {
            pool,
            user_repository,
            drive_repo: None,
        }
    }

    /// Wires the drive repository used for cache-invalidation-on-write.
    /// Production DI calls this in `common::di`; tests without a real
    /// drive repo leave it `None` and the invalidation calls no-op.
    pub fn with_drive_repo(
        mut self,
        drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
    ) -> Self {
        self.drive_repo = Some(drive_repo);
        self
    }

    /// Drop the per-caller readable-drive listing cache and the
    /// per-user default-drive cache so `GET /api/drives` and the
    /// WebDAV / NextCloud / WOPI drive-lookup paths re-read fresh
    /// values.
    ///
    /// **Called only from the reconciliation sweep**, not from the
    /// hot-path `add_drive_storage_usage_delta*` methods. The design
    /// (Ed's call, 2026-07-17): keep the cache useful under active
    /// upload load — per-mutation invalidation would nuke the cache
    /// on every file upload, defeating the point. `used_bytes` on
    /// `GET /api/drives` therefore lags by up to the cache TTL (30 s),
    /// which matches the sibling caches' accepted UX phantom for
    /// drive-name staleness. Tests / operators that need immediate
    /// freshness call `POST /api/admin/jobs/usage_reconcile/trigger`,
    /// which runs `update_all_drives_storage_usage` → this method.
    ///
    /// Security posture unaffected: `check_upload_quotas` reads
    /// directly from SQL, bypassing the cache entirely, so quota
    /// enforcement is honest regardless of listing staleness.
    fn invalidate_drive_lookup_caches(&self) {
        if let Some(repo) = &self.drive_repo {
            repo.invalidate_readable_all();
            repo.invalidate_default_drive_all();
        }
    }

    /// Recalculates and stores one user's usage in a single statement.
    ///
    /// The correlated `SUM(size)` over the user's non-trashed files is
    /// O(number of files) but runs as an index-only scan on the
    /// `idx_files_user_size_active` covering partial index. One round-trip
    /// (was three: user lookup + SUM + UPDATE). NOT called on the request
    /// path — only by the per-upload background update and the sweep.
    pub async fn update_user_storage_usage(&self, user_id: Uuid) -> Result<i64, DomainError> {
        // User envelope = SUM of `drives.used_bytes` across personal
        // drives owned by the user (see `docs/plan/drive.md` §7). Shared
        // drives don't count. Ownership is canonical via `role_grants`.
        let total_usage: Option<i64> = sqlx::query_scalar(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE((
                       SELECT SUM(d.used_bytes)::bigint
                         FROM storage.drives      d
                         JOIN storage.role_grants g
                           ON g.resource_type = 'drive'
                          AND g.resource_id   = d.id
                          AND g.role          = 'owner'
                          AND g.subject_type  = 'user'
                          AND g.subject_id    = u.id
                        WHERE d.kind = 'personal'), 0)
             WHERE u.id = $1
            RETURNING u.storage_used_bytes
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("Failed to update usage: {e}"))
        })?;

        let total_usage = total_usage
            .ok_or_else(|| DomainError::not_found("User", format!("User ID: {user_id}")))?;

        debug!(
            "Updated storage usage for user {} to {} bytes",
            user_id, total_usage
        );

        Ok(total_usage)
    }

    /// Same as [`Self::update_user_storage_usage`], keyed by username.
    ///
    /// Lowercases input before bind — same rule as
    /// `UserRepository::get_user_by_username`. Usernames are canonical
    /// (lowercase) in the DB post-migration; callers may pass any case.
    /// See `docs/plan/username-lowercase.md`.
    pub async fn update_user_storage_usage_by_username(
        &self,
        username: &str,
    ) -> Result<i64, DomainError> {
        let username = username.trim().to_ascii_lowercase();
        let total_usage: Option<i64> = sqlx::query_scalar(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE((
                       SELECT SUM(d.used_bytes)::bigint
                         FROM storage.drives      d
                         JOIN storage.role_grants g
                           ON g.resource_type = 'drive'
                          AND g.resource_id   = d.id
                          AND g.role          = 'owner'
                          AND g.subject_type  = 'user'
                          AND g.subject_id    = u.id
                        WHERE d.kind = 'personal'), 0)
             WHERE u.username = $1
            RETURNING u.storage_used_bytes
            "#,
        )
        .bind(&username)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("Failed to update usage: {e}"))
        })?;

        let total_usage =
            total_usage.ok_or_else(|| DomainError::not_found("User", username.to_string()))?;

        debug!(
            "Updated storage usage for username {} to {} bytes",
            username, total_usage
        );

        Ok(total_usage)
    }

    /// Incrementally adjust one user's cached usage by `delta` bytes — O(1),
    /// the per-upload counterpart to the O(N) full recompute above. An upload
    /// adds `+size` (was a full `SUM(size)` over every file the user owns, i.e.
    /// O(N) per upload and O(N²) for a bulk upload). Deletes/trash do not
    /// decrement here (they never did); the periodic reconciliation sweep
    /// ([`StorageUsagePort::update_all_users_storage_usage`]) remains the
    /// correctness backstop for every mutation. Clamped at 0 so a late or
    /// duplicate adjustment can never drive the counter negative.
    pub async fn add_user_storage_usage_delta(
        &self,
        user_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE auth.users
                SET storage_used_bytes = GREATEST(0, storage_used_bytes + $2)
              WHERE id = $1",
        )
        .bind(user_id)
        .bind(delta)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("usage delta: {e}")))?;
        Ok(())
    }

    /// Conditional user-side delta: only fires when the target folder's
    /// drive is `kind='personal'`. See `docs/plan/drive.md` §7.
    ///
    /// The new quota model: `auth.users.storage_quota_bytes` is the cap on
    /// the SUM of `used_bytes` across the user's personal drives. Shared
    /// drives never count against any user envelope. The upload hot path
    /// reads `drives.kind` from the same JOIN that already runs for the
    /// drive cap check; firing this conditional delta instead of the
    /// unconditional [`Self::add_user_storage_usage_delta`] keeps the
    /// counter aligned with that envelope semantics. Idempotent + clamped
    /// at zero, same as the unconditional sibling.
    ///
    /// Implementation note: the EXISTS subquery is two indexed PK probes
    /// (folder by id, drive by id) so the personal/shared discrimination
    /// adds no real cost vs. the unconditional update.
    pub async fn add_user_storage_usage_delta_if_personal(
        &self,
        user_id: Uuid,
        folder_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE auth.users u
                SET storage_used_bytes = GREATEST(0, u.storage_used_bytes + $2)
              WHERE u.id = $1
                AND EXISTS (
                    SELECT 1
                      FROM storage.folders f
                      JOIN storage.drives  d ON d.id = f.drive_id
                     WHERE f.id = $3
                       AND d.kind = 'personal'
                )",
        )
        .bind(user_id)
        .bind(delta)
        .bind(folder_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("usage delta if personal: {e}"))
        })?;
        Ok(())
    }

    /// Incrementally adjust one drive's cached `storage.drives.used_bytes`
    /// by `delta` bytes — same shape as
    /// [`Self::add_user_storage_usage_delta`]: single statement, no
    /// read-then-write window, `GREATEST(0, …)` clamp so a late or
    /// duplicate adjustment can never drive the counter negative.
    /// Deletes / trash do not decrement here; the periodic reconciliation
    /// sweep ([`Self::update_all_drives_storage_usage`]) remains the
    /// correctness backstop.
    pub async fn add_drive_storage_usage_delta(
        &self,
        drive_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.drives
                SET used_bytes = GREATEST(0, used_bytes + $2)
              WHERE id = $1",
        )
        .bind(drive_id)
        .bind(delta)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("drive delta: {e}")))?;
        // Deliberate no-invalidate here — see the class doc on
        // `invalidate_drive_lookup_caches`. Delta writes lag the
        // cache by up to the TTL; the sweep is the escape hatch.
        Ok(())
    }

    /// Return the size in bytes of a single non-trashed file. `None`
    /// if the file is trashed or absent. Used by cross-drive MOVE to
    /// know how many bytes will land on the destination drive so the
    /// pre-move `check_upload_quotas` call can fire.
    pub async fn file_bytes(&self, file_id: Uuid) -> Result<Option<i64>, DomainError> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT size::bigint FROM storage.files WHERE id = $1 AND NOT is_trashed",
        )
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("file_bytes: {e}")))?;
        Ok(row.map(|(s,)| s))
    }

    /// Sum the sizes of every non-trashed file whose parent folder is
    /// `folder_id` itself or a descendant of it via the `lpath` ltree.
    /// Used by cross-drive MOVE to know how many bytes would land on
    /// the destination drive — necessary for the pre-move
    /// `check_upload_quotas` call.
    ///
    /// Returns 0 for an empty subtree AND for a non-existent
    /// `folder_id` (the JOIN silently drops); callers that need to
    /// distinguish those two cases must probe the folder separately.
    pub async fn folder_subtree_bytes(&self, folder_id: Uuid) -> Result<i64, DomainError> {
        let (bytes,): (Option<i64>,) = sqlx::query_as(
            "SELECT COALESCE(SUM(f.size), 0)::bigint
               FROM storage.files f
               JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE fo.lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
                AND NOT f.is_trashed",
        )
        .bind(folder_id)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("folder_subtree_bytes: {e}"))
        })?;
        Ok(bytes.unwrap_or(0))
    }

    /// Size + folder_id of a TRASHED file. `None` when the file does
    /// not exist OR is currently live (not trashed).
    ///
    /// Used by `trash_service::restore_item` to run the quota precheck
    /// on the restore path: we need the file's `size` (the amount
    /// about to re-count against the drive / envelope) AND its
    /// `folder_id` (the folder the restored file will land under, so
    /// the shared `check_upload_quotas_by_folder` resolves the right
    /// drive). Trash doesn't move the row; `folder_id` is the
    /// pre-trash location that `restore_from_trash` reinstates
    /// (`folder_id = COALESCE(original_folder_id, folder_id)` —
    /// cascade-trashed files have `original_folder_id` NULL, so the
    /// COALESCE picks up the unchanged `folder_id`).
    pub async fn trashed_file_destination(
        &self,
        file_id: Uuid,
    ) -> Result<Option<(i64, Uuid)>, DomainError> {
        let row: Option<(i64, Uuid)> = sqlx::query_as(
            "SELECT size, folder_id FROM storage.files WHERE id = $1 AND is_trashed",
        )
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("trashed_file_destination: {e}"))
        })?;
        Ok(row)
    }

    /// Sum of file sizes that `restore_from_trash(folder_id)` would
    /// un-trash. Mirrors the WHERE clause of
    /// `folder_db_repository.rs::restore_from_trash`:
    ///
    ///   * The caller's folder, and every descendant via `lpath <@`.
    ///   * Files currently trashed (`is_trashed = TRUE`).
    ///   * Files that were cascade-trashed with the subtree
    ///     (`original_folder_id IS NULL`) — i.e. went to trash as a
    ///     side effect of their ancestor being trashed, not
    ///     independently. Independently-trashed descendants
    ///     (`original_folder_id IS NOT NULL`) stay in trash on
    ///     restore and must be excluded from the quota math so we
    ///     don't over-charge.
    ///
    /// Returns 0 for an empty subtree AND for a non-existent
    /// `folder_id` (same silent-drop semantic as
    /// [`Self::folder_subtree_bytes`]). The caller is expected to
    /// probe the folder's existence separately.
    pub async fn pending_restore_folder_subtree_bytes(
        &self,
        folder_id: Uuid,
    ) -> Result<i64, DomainError> {
        let (bytes,): (Option<i64>,) = sqlx::query_as(
            "SELECT COALESCE(SUM(f.size), 0)::bigint
               FROM storage.files f
               JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE fo.lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
                AND f.is_trashed
                AND f.original_folder_id IS NULL",
        )
        .bind(folder_id)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error(
                "StorageUsage",
                format!("pending_restore_folder_subtree_bytes: {e}"),
            )
        })?;
        Ok(bytes.unwrap_or(0))
    }

    /// Same as [`Self::add_drive_storage_usage_delta`] but resolves
    /// the drive id from a parent folder id in a single statement.
    /// Avoids a separate `SELECT drive_id FROM storage.folders` round
    /// trip at the upload hook site (where the folder id is what's
    /// naturally on the FileDto). The nested SELECT is point-lookup
    /// on the folder PK; clamp + idempotency properties are
    /// unchanged.
    pub async fn add_drive_storage_usage_delta_by_folder(
        &self,
        folder_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        // FROM-form UPDATE keeps the same join shape as
        // `check_upload_quotas_by_folder` so both methods agree on
        // how a folder maps to its drive. A subquery form would
        // silently `UPDATE … WHERE id = NULL` (matching zero rows)
        // if the lookup misses; the FROM-form simply doesn't match
        // — same outcome, more conventional SQL.
        sqlx::query(
            "UPDATE storage.drives d
                SET used_bytes = GREATEST(0, d.used_bytes + $2)
               FROM storage.folders f
              WHERE f.drive_id = d.id
                AND f.id = $1",
        )
        .bind(folder_id)
        .bind(delta)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("drive delta by folder: {e}"))
        })?;
        // See `add_drive_storage_usage_delta` — deliberate no-invalidate.
        Ok(())
    }

    /// Drive-cap verdict over already-fetched counters. A `NULL` quota is
    /// unlimited.
    fn eval_drive_cap(
        used: i64,
        quota: Option<i64>,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let Some(quota) = quota else {
            return Ok(()); // unlimited
        };
        // Saturate on the i64 + u64 sum so a hostile / corrupt counter
        // can't silently overflow into a negative comparison.
        let projected = (used as i128) + (additional_bytes as i128);
        if projected > quota as i128 {
            return Err(DomainError::new(
                crate::common::errors::ErrorKind::QuotaExceeded,
                "Drive",
                format!(
                    "Drive quota exceeded: {} + {} > {} bytes",
                    used, additional_bytes, quota
                ),
            ));
        }
        Ok(())
    }

    /// User-envelope verdict over already-fetched counters.
    fn eval_user_envelope(used: i64, quota: i64, additional_bytes: u64) -> Result<(), DomainError> {
        // Quota of 0 means unlimited
        if quota <= 0 {
            return Ok(());
        }

        // A plain cast would turn a huge size negative and pass the gate.
        let additional = i64::try_from(additional_bytes).unwrap_or(i64::MAX);

        // Case 1: the single file alone exceeds the entire quota
        if additional > quota {
            let quota_fmt = format_bytes(quota);
            let file_fmt = format_bytes(additional);
            return Err(DomainError::quota_exceeded(format!(
                "File size ({}) exceeds your total storage quota ({})",
                file_fmt, quota_fmt
            )));
        }

        // Case 2: the upload would push usage over the quota
        if used.saturating_add(additional) > quota {
            let available = (quota - used).max(0);
            let avail_fmt = format_bytes(available);
            let file_fmt = format_bytes(additional);
            return Err(DomainError::quota_exceeded(format!(
                "Not enough storage space. File size: {}, available: {}",
                file_fmt, avail_fmt
            )));
        }

        Ok(())
    }

    /// Quota gate for a write into `drive_id`, one round-trip.
    ///
    /// The envelope belongs to the owner of the target personal drive, never
    /// to the caller; a shared drive has only its own cap (#995).
    /// `caller_id` only decides how much the refusal says.
    ///
    /// Soft cap by design: the check/write window is bounded by the sweep.
    pub async fn check_upload_quotas(
        &self,
        caller_id: Uuid,
        drive_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let rows = self.write_quota_rows(Some(drive_id), None, None).await?;
        if rows.is_empty() {
            return Err(DomainError::not_found("Drive", drive_id.to_string()));
        }
        Self::eval_write_quotas(&rows, caller_id, additional_bytes)
    }

    /// [`Self::check_upload_quotas`] for a move out of `src_drive_id`. An owner
    /// of both drives gains nothing, so only the target drive's cap applies.
    pub async fn check_move_quotas(
        &self,
        caller_id: Uuid,
        src_drive_id: Uuid,
        dst_drive_id: Uuid,
        moved_bytes: u64,
    ) -> Result<(), DomainError> {
        if moved_bytes == 0 {
            return Ok(());
        }
        let rows = self
            .write_quota_rows(Some(dst_drive_id), None, Some(src_drive_id))
            .await?;
        if rows.is_empty() {
            return Err(DomainError::not_found("Drive", dst_drive_id.to_string()));
        }
        Self::eval_write_quotas(&rows, caller_id, moved_bytes)
    }

    /// [`Self::check_upload_quotas`] with the drive resolved from a folder id.
    pub async fn check_upload_quotas_by_folder(
        &self,
        caller_id: Uuid,
        folder_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let rows = self.write_quota_rows(None, Some(folder_id), None).await?;
        if rows.is_empty() {
            return Err(DomainError::not_found("Folder", folder_id.to_string()));
        }
        Self::eval_write_quotas(&rows, caller_id, additional_bytes)
    }

    /// Same ownership rule as `update_all_users_storage_usage`: one row per
    /// Owner grant of a personal drive, one row without owner otherwise.
    /// `moved_from` blanks owners whose envelope already holds the bytes.
    async fn write_quota_rows(
        &self,
        drive_id: Option<Uuid>,
        folder_id: Option<Uuid>,
        moved_from: Option<Uuid>,
    ) -> Result<Vec<WriteQuotaRow>, DomainError> {
        sqlx::query_as(
            r#"
            SELECT d.used_bytes, d.quota_bytes,
                   u.id, u.storage_used_bytes, u.storage_quota_bytes
              FROM storage.drives d
              LEFT JOIN storage.role_grants g
                ON d.kind = 'personal'
               AND g.resource_type = 'drive'
               AND g.resource_id   = d.id
               AND g.role          = 'owner'
               AND g.subject_type  = 'user'
              LEFT JOIN auth.users u
                ON u.id = g.subject_id
               AND NOT u.is_external
               AND NOT EXISTS (
                       SELECT 1
                         FROM storage.drives      src
                         JOIN storage.role_grants sg
                           ON sg.resource_type = 'drive'
                          AND sg.resource_id   = src.id
                          AND sg.role          = 'owner'
                          AND sg.subject_type  = 'user'
                          AND sg.subject_id    = u.id
                        WHERE src.id = $3::uuid
                          AND src.kind = 'personal')
             WHERE d.id = COALESCE(
                       $1::uuid,
                       (SELECT f.drive_id FROM storage.folders f WHERE f.id = $2::uuid))
            "#,
        )
        .bind(drive_id)
        .bind(folder_id)
        .bind(moved_from)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("upload quota lookup: {e}"))
        })
    }

    fn eval_write_quotas(
        rows: &[WriteQuotaRow],
        caller_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        for &(drive_used, drive_quota, owner, owner_used, owner_quota) in rows {
            let envelope = match (owner_used, owner_quota) {
                (Some(used), Some(quota)) => {
                    Self::eval_user_envelope(used, quota, additional_bytes)
                }
                _ => Ok(()),
            };
            envelope
                .and_then(|()| Self::eval_drive_cap(drive_used, drive_quota, additional_bytes))
                .map_err(|e| match owner {
                    // A grantee must not read the owner's usage or quota.
                    Some(owner) if owner != caller_id => DomainError::quota_exceeded(
                        "Not enough storage space in the destination drive",
                    ),
                    _ => e,
                })?;
        }
        Ok(())
    }

    /// Interval helper — same clamping (min 30 s) the retired
    /// `start_reconciliation_job` applied, exposed so DI can pass a
    /// sanitised `Duration` to `JobRegistry::register`.
    pub fn reconciliation_interval(interval_secs: u64) -> std::time::Duration {
        std::time::Duration::from_secs(interval_secs.max(30))
    }
}

pub const USAGE_RECONCILE_JOB_NAME: &str = "usage_reconcile";

use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs, Mutates};
use async_trait::async_trait;

impl StorageUsageService {
    /// Register self with the periodic-job scheduler and return the
    /// same `Arc<Self>` for DI-style chaining. Scheduled tenant with
    /// interval = `max(30s, interval_secs)`. See
    /// `docs/plan/job-registry.md` Part 1.
    pub async fn register(
        self: Arc<Self>,
        registry: &JobRegistry,
        interval_secs: u64,
    ) -> Arc<Self> {
        let interval = Self::reconciliation_interval(interval_secs);
        registry.register(self.clone(), Some(interval), None).await;
        self
    }
}

#[async_trait]
impl JobHandler for StorageUsageService {
    fn name(&self) -> &str {
        USAGE_RECONCILE_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Recomputes the cached storage counters from the underlying file \
         sizes — drives first, then the per-user envelope derived from \
         them — and corrects any that drifted. This is the corrective \
         counterpart to drives_consistency, which only reports the drift."
    }

    /// Rewrites the counters it finds wrong. Safe to trigger: it recomputes
    /// from the files themselves, so a run is idempotent.
    fn mutates(&self) -> Mutates {
        Mutates::Always
    }

    /// Runs both reconciliation sweeps — drives first, then users —
    /// and reports the total number of rows corrected.
    ///
    /// **Sweep order matters.** The user envelope is computed from
    /// `SUM(drives.used_bytes)` over the caller's personal drives
    /// (`docs/plan/drive.md` §7). Running the user sweep before the
    /// drive sweep would read a stale per-drive counter and freeze
    /// the user counter on the previous tick's numbers — invisible in
    /// steady state, breaks any Hurl that trashes + sweeps within one
    /// call. See memory note `bug_storage_sweep_order_drive_first`.
    ///
    /// Failure of one sub-sweep short-circuits the tick to `Err`;
    /// operators see `outcome=err, cause=handler` in the scheduler
    /// log and the individual sweep's own `error!` line above it.
    ///
    /// `args.force` is ignored — reconciliation is idempotent and has
    /// no acceleration semantics; every run does the same set-based
    /// UPDATE regardless.
    async fn run(&self, _args: &JobRunArgs) -> JobOutcome {
        let drives = match self.update_all_drives_storage_usage().await {
            Ok(n) => n,
            Err(e) => return JobOutcome::err(format!("drive reconciliation failed: {e}")),
        };
        let users = match self.update_all_users_storage_usage().await {
            Ok(n) => n,
            Err(e) => return JobOutcome::err(format!("user reconciliation failed: {e}")),
        };
        JobOutcome::ok_with(
            drives + users,
            serde_json::json!({
                "drives_corrected": drives,
                "users_corrected": users,
            }),
        )
    }
}

/**
 * Implementation of the StorageUsagePort trait to expose storage usage services
 * to the application layer.
 */
impl StorageUsagePort for StorageUsageService {
    async fn update_user_storage_usage(&self, user_id: Uuid) -> Result<i64, DomainError> {
        StorageUsageService::update_user_storage_usage(self, user_id).await
    }

    async fn update_user_storage_usage_by_username(
        &self,
        username: &str,
    ) -> Result<i64, DomainError> {
        StorageUsageService::update_user_storage_usage_by_username(self, username).await
    }

    /// Reconcile every internal user's cached usage in ONE set-based UPDATE.
    ///
    /// Replaces the previous shape (paginated user list + one spawned task
    /// per user, each issuing SUM + UPDATE — up to 2N queries and N
    /// concurrent tasks fighting for pool connections). A single GROUP BY
    /// over the covering index feeds all users at once, and the
    /// `IS DISTINCT FROM` guard skips rewriting rows whose value didn't
    /// change (no dead-tuple churn for idle users). This also removes the
    /// old `LIMIT 1000` page cap, which silently left users beyond the
    /// first thousand unreconciled.
    ///
    /// External users are excluded — they carry no storage by construction
    /// (DB CHECK `users_external_no_storage`).
    async fn update_all_users_storage_usage(&self) -> Result<u64, DomainError> {
        debug!("Starting storage-usage reconciliation sweep");

        // User envelope = SUM of `drives.used_bytes` across the user's
        // personal drives. Shared drives don't count against any user
        // (`docs/plan/drive.md` §7). The drive-side sweep runs FIRST
        // (`start_reconciliation_job`) so `drives.used_bytes` is
        // already honest by the time we read it here.
        //
        // Ownership lookup uses `role_grants` (canonical per §1) so
        // both the user's default personal AND any secondary
        // personals owned via Owner grants are summed. Secondaries
        // aren't user-creatable today, but a backfill or admin path
        // can produce them — covering that surface from day one.
        let result = sqlx::query(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE(t.total, 0)
              FROM auth.users u2
              LEFT JOIN (
                    SELECT g.subject_id      AS user_id,
                           SUM(d.used_bytes)::bigint AS total
                      FROM storage.drives      d
                      JOIN storage.role_grants g
                        ON g.resource_type = 'drive'
                       AND g.resource_id   = d.id
                       AND g.role          = 'owner'
                       AND g.subject_type  = 'user'
                     WHERE d.kind = 'personal'
                     GROUP BY g.subject_id
                   ) t ON t.user_id = u2.id
             WHERE u.id = u2.id
               AND NOT u2.is_external
               AND u.storage_used_bytes IS DISTINCT FROM COALESCE(t.total, 0)
            "#,
        )
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            error!("Storage-usage reconciliation sweep failed: {}", e);
            DomainError::internal_error("StorageUsage", format!("reconciliation sweep: {e}"))
        })?;

        let corrected = result.rows_affected();
        info!(
            "Storage-usage reconciliation corrected {} user(s)",
            corrected
        );
        Ok(corrected)
    }

    async fn get_user_storage_info(&self, user_id: Uuid) -> Result<(i64, i64), DomainError> {
        // Narrow 2-column read (avatar-free) — runs on every folder PROPFIND
        // that reports quota. See benches/QUOTA-PATH.md.
        Ok(self.user_repository.get_storage_usage(user_id).await?)
    }

    async fn add_drive_storage_usage_delta(
        &self,
        drive_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        StorageUsageService::add_drive_storage_usage_delta(self, drive_id, delta).await
    }

    /// Reconcile every drive's cached `used_bytes` in ONE set-based UPDATE.
    ///
    /// Same shape as the per-user sweep above: `LEFT JOIN` over the
    /// `storage.files` aggregate keyed on `drive_id`, `IS DISTINCT
    /// FROM` guard to skip no-op rewrites so idle drives don't churn
    /// dead tuples. Runs from the same reconciliation ticker as the
    /// user sweep; failure is logged but doesn't stop the next tick.
    ///
    /// Trashed files ARE included in the sum — matching the hot-path
    /// delta which never decrements on `move_to_trash`. Trash weight
    /// stays billed to the drive/user until permanent deletion (that's
    /// when the delta subtracts). Excluding trash here would make
    /// `used_bytes` oscillate between sweep runs and delta writes.
    async fn update_all_drives_storage_usage(&self) -> Result<u64, DomainError> {
        debug!("Starting drive storage-usage reconciliation sweep");
        let result = sqlx::query(
            r#"
            UPDATE storage.drives d
               SET used_bytes = COALESCE(t.total, 0)
              FROM storage.drives d2
              LEFT JOIN (
                    SELECT drive_id, SUM(size)::bigint AS total
                      FROM storage.files
                     GROUP BY drive_id
                   ) t ON t.drive_id = d2.id
             WHERE d.id = d2.id
               AND d.used_bytes IS DISTINCT FROM COALESCE(t.total, 0)
            "#,
        )
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            error!("Drive storage-usage reconciliation sweep failed: {}", e);
            DomainError::internal_error("StorageUsage", format!("drive reconciliation sweep: {e}"))
        })?;

        let corrected = result.rows_affected();
        info!(
            "Drive storage-usage reconciliation corrected {} drive(s)",
            corrected
        );
        // Unconditional invalidation — do NOT gate on
        // `rows_affected() > 0`. When a fire-and-forget delta has
        // already made SQL correct BEFORE the sweep runs, the sweep
        // touches zero rows but the cache may still hold the
        // pre-delta value from an earlier `GET /api/drives`. Gating
        // means the cache stays stale in exactly the case
        // `trigger-sweep` is called to fix. The invalidation cost is
        // small (moka `invalidate_all` on both caches); the
        // correctness guarantee matters. Regression avoidance:
        // drive_quota.hurl Step 6 exercises this race — 2nd upload's
        // delta lands during the 200 ms delay, sweep sees SQL is
        // already right → zero rows → without unconditional
        // invalidation, cache stays at the previous step's value.
        self.invalidate_drive_lookup_caches();
        Ok(corrected)
    }
}

// Make StorageUsageService cloneable to support spawning concurrent tasks
impl Clone for StorageUsageService {
    fn clone(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            user_repository: Arc::clone(&self.user_repository),
            drive_repo: self.drive_repo.clone(),
        }
    }
}

/// Format bytes into human-readable units for error messages.
fn format_bytes(bytes: i64) -> String {
    const KB: i64 = 1024;
    const MB: i64 = KB * 1024;
    const GB: i64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALLER: Uuid = Uuid::from_u128(1);
    const OWNER: Uuid = Uuid::from_u128(2);

    fn personal(owner: Uuid, used: i64, quota: i64) -> [WriteQuotaRow; 1] {
        [(0, None, Some(owner), Some(used), Some(quota))]
    }

    /// #995: the gate charged the caller. Now the owner's row decides, and
    /// the refusal gives a grantee none of the owner's numbers.
    #[test]
    fn a_full_owner_refuses_a_grantee_without_numbers() {
        let full = personal(OWNER, 60, 100);
        assert!(StorageUsageService::eval_write_quotas(&full, CALLER, 40).is_ok());
        let capped = [(60, Some(100), Some(OWNER), Some(60), Some(0))];
        for (rows, bytes) in [(&full, 41), (&full, 500), (&capped, 41)] {
            let err = StorageUsageService::eval_write_quotas(rows, CALLER, bytes).unwrap_err();
            assert_eq!(err.kind, crate::common::errors::ErrorKind::QuotaExceeded);
            assert!(
                !err.message.contains(|c: char| c.is_ascii_digit()),
                "leaks the owner's usage: {}",
                err.message
            );
        }
    }

    #[test]
    fn the_owner_still_sees_what_is_left() {
        let err = StorageUsageService::eval_write_quotas(&personal(OWNER, 60, 100), OWNER, 41)
            .unwrap_err();
        assert!(err.message.contains("available: 40 B"), "{}", err.message);
    }

    /// `u64 as i64` made a size above `i64::MAX` negative, so it passed.
    #[test]
    fn a_huge_size_does_not_wrap_past_the_envelope() {
        assert!(StorageUsageService::eval_user_envelope(0, 1000, u64::MAX).is_err());
        assert!(StorageUsageService::eval_user_envelope(0, i64::MAX, u64::MAX).is_ok());
        assert!(StorageUsageService::eval_user_envelope(1, i64::MAX - 1, u64::MAX).is_err());
        assert!(StorageUsageService::eval_user_envelope(400, 1000, 600).is_ok());
        assert!(StorageUsageService::eval_user_envelope(400, 1000, 601).is_err());
    }

    #[test]
    fn a_shared_drive_has_only_its_own_cap() {
        let rows = [(60, Some(100), None, None, None)];
        assert!(StorageUsageService::eval_write_quotas(&rows, CALLER, 40).is_ok());
        assert!(StorageUsageService::eval_write_quotas(&rows, CALLER, 41).is_err());
        let unlimited = [(60, None, None, None, None)];
        assert!(StorageUsageService::eval_write_quotas(&unlimited, CALLER, 1 << 40).is_ok());
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod integration_tests {
    use super::*;
    use crate::common::errors::ErrorKind;
    use crate::domain::repositories::drive_repository::DriveRepository;
    use crate::infrastructure::repositories::pg::DrivePgRepository;

    async fn test_pool() -> Arc<PgPool> {
        let url = crate::integration_test_support::test_db_url();
        Arc::new(PgPool::connect(&url).await.expect("connect to test DB"))
    }

    /// A user with 60 of 100 bytes used.
    async fn seed_user(pool: &PgPool) -> Uuid {
        let name = format!("rust-test-quota-{}", Uuid::new_v4());
        sqlx::query_scalar(
            "INSERT INTO auth.users
                 (username, email, password_hash, role, storage_used_bytes, storage_quota_bytes)
             VALUES ($1, $1 || '@example.test', 'x', 'user', 60, 100) RETURNING id",
        )
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("insert user")
    }

    /// `(drive id, root folder id)`
    async fn seed_drive(pool: &Arc<PgPool>, owner: Uuid) -> (Uuid, Uuid) {
        let drive = DrivePgRepository::new(pool.clone())
            .create_personal_drive_atomic(owner, None)
            .await
            .expect("create personal drive")
            .drive;
        // A second personal drive of the same user must not be the default one.
        sqlx::query("UPDATE storage.drives SET default_for_user = NULL WHERE id = $1")
            .bind(drive.id)
            .execute(pool.as_ref())
            .await
            .expect("clear default flag");
        (drive.id, drive.root_folder_id)
    }

    fn refused(r: Result<(), DomainError>) -> bool {
        match r {
            Ok(()) => false,
            Err(e) if e.kind == ErrorKind::QuotaExceeded => true,
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }

    /// #995: the envelope is the target owner's, whoever writes.
    #[tokio::test]
    async fn quota_rows_follow_the_target_owner() {
        let pool = test_pool().await;
        let svc =
            StorageUsageService::new(pool.clone(), Arc::new(UserPgRepository::new(pool.clone())));
        let owner = seed_user(&pool).await;
        let (a, a_root) = seed_drive(&pool, owner).await;
        // The caller owns nothing and has no account row at all.
        let guest = Uuid::new_v4();

        assert!(!refused(svc.check_upload_quotas(guest, a, 40).await));
        assert!(refused(svc.check_upload_quotas(guest, a, 41).await));
        assert!(refused(
            svc.check_upload_quotas_by_folder(guest, a_root, 41).await
        ));

        // A shared drive counts against no envelope.
        sqlx::query("UPDATE storage.drives SET kind = 'shared' WHERE id = $1")
            .bind(a)
            .execute(pool.as_ref())
            .await
            .expect("make shared");
        assert!(!refused(svc.check_upload_quotas(guest, a, 1000).await));
    }

    /// A move between two drives of one owner does not grow the envelope.
    #[tokio::test]
    async fn a_move_between_own_drives_is_free() {
        let pool = test_pool().await;
        let svc =
            StorageUsageService::new(pool.clone(), Arc::new(UserPgRepository::new(pool.clone())));
        let (owner, other) = (seed_user(&pool).await, seed_user(&pool).await);
        let (a, _) = seed_drive(&pool, owner).await;
        let (b, _) = seed_drive(&pool, owner).await;
        let (c, _) = seed_drive(&pool, other).await;

        assert!(!refused(svc.check_move_quotas(owner, a, b, 60).await));
        assert!(refused(svc.check_move_quotas(owner, a, c, 60).await));

        // A shared target has its own cap instead of an envelope.
        sqlx::query("UPDATE storage.drives SET kind = 'shared', quota_bytes = 50 WHERE id = $1")
            .bind(c)
            .execute(pool.as_ref())
            .await
            .expect("cap drive");
        assert!(refused(svc.check_move_quotas(owner, a, c, 60).await));
        assert!(!refused(svc.check_move_quotas(owner, a, c, 50).await));

        // Out of a shared drive the bytes are new to the owner.
        sqlx::query("UPDATE storage.drives SET kind = 'shared' WHERE id = $1")
            .bind(a)
            .execute(pool.as_ref())
            .await
            .expect("make shared");
        assert!(refused(svc.check_move_quotas(owner, a, b, 60).await));
    }
}
