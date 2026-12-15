//! Storage-backend migration as a recoverable-run tenant (Part 2 engine).
//!
//! Iterates `storage.blobs` and copies each byte payload from the SOURCE
//! backend (whatever the app booted with) to the TARGET backend
//! (whatever the current admin storage-settings config describes).
//! Both legacy whole-file blobs AND CDC chunk blobs are covered by the
//! single walk — they share `storage.blobs` as their physical registry
//! (see memory `project_cdc_dual_storage_registries`).
//! `storage.chunk_manifests` is pure PG state, holds no backend bytes,
//! and needs no migration.
//!
//! Retires the in-memory `Arc<RwLock<MigrationState>>` + one-shot
//! `tokio::spawn` in `migration_job.rs`. The recoverable engine
//! provides cursor persistence, cooperative cancel, boot-time crash
//! recovery, and the uniform `/api/admin/jobs/*` admin surface.
//!
//! ### Restart survival
//!
//! Cursor + per-blob failure findings are persisted after every batch.
//! On restart the boot-time sweep flips any abandoned `Running` row to
//! `Paused`; a subsequent admin trigger resumes from the persisted
//! cursor via `run_or_resume`. At most one batch of already-copied
//! blobs replays, and the `target.blob_exists` short-circuit makes
//! even that replay effectively free.
//!
//! ### Design notes
//!
//! * **Cursor.** UTF-8 hex of the last-processed blob hash (64 chars).
//!   Natural lex order matches `ORDER BY hash ASC`. Same encoding
//!   `blobs_consistency` uses.
//! * **Target resolution.** Rebuilt at the START of every fresh or
//!   resumed run via `StorageSettingsService::build_effective_backend`.
//!   Held for the duration of the run; a mid-run settings change is
//!   ignored until the next run. On resume the admin may have paused
//!   *specifically* to fix a broken target config, so we re-derive
//!   rather than pin.
//! * **Per-blob failures don't fail the run.** Each failure records a
//!   `migration_failed` finding (severity `data_loss` — the bytes
//!   didn't cross) and the walk continues. A run that completes with
//!   zero findings is proof the target has every blob.
//! * **Skip already-present blobs.** `target.blob_exists(hash)` before
//!   the copy — makes cheap re-runs safe and lets a paused run resume
//!   without redoing bytes.
//! * **No per-batch concurrency knob.** The old code buffered N copies
//!   in parallel. Sequential is easier to reason about with cooperative
//!   cancel + cursor discipline; the batch loop is I/O-bound anyway.
//!   Add concurrency later if a real throughput need appears.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use sqlx::PgPool;

use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::common::config::NamedStorageEntry;
use crate::common::errors::DomainError;
use crate::infrastructure::scheduler::{
    JobRegistry, JobRunArgs, JobStore, JobStoreProvider, Mutates, RecoverableJobHandler,
    RunOutcome, RunStatus, record_or_log,
};
use crate::infrastructure::services::encrypted_blob_backend::{EncryptedBlobBackend, HeadCheck};
use crate::infrastructure::services::entry_backend::{
    build_entry_backend_typed, persist_active_backend_name, persist_migration_readonly,
};

pub const BACKEND_MIGRATION_JOB_NAME: &str = "backend_migration";

/// The `params` JSONB key under which the run's target entry name is
/// stashed at Fresh-open time via `JobStore::set_string_param`.
/// Handlers re-read it on Resume so a paused run survives a restart
/// without the admin re-specifying the target. Exposed publicly so
/// the trigger endpoint's audit lines and the admin UI's run-detail
/// projections read the same constant.
pub const TARGET_NAME_PARAM: &str = "target_name";

/// Companion to [`TARGET_NAME_PARAM`] — records the source entry
/// name (the active backend at Fresh-open time) so a run row read
/// months later self-describes the migration direction. Without
/// this, an operator inspecting a Completed row from an old
/// deployment could see "migrated to `s3_prod`" but had to
/// cross-reference `admin_settings` history to know what it came
/// from. Stamped once on Fresh open; Resume reads it back.
pub const SOURCE_NAME_PARAM: &str = "source_name";

/// Rows per batch. Copies are I/O-bound (source read + target write);
/// larger batches amortise fewer SQL round-trips but the checkpoint
/// / cancel-poll cadence lengthens. 100 balances the two — one
/// checkpoint per ~hundred blobs is fine, and the cancel-poll comes
/// every 100 rows too. Match `blobs_consistency` for consistency.
const BATCH_SIZE: i64 = 100;

pub struct BackendMigrationService {
    pool: Arc<PgPool>,
    /// Backend the running app is bound to at handler-construction
    /// time. Refers to the hot-swap wrapper when multi-entry is
    /// active, so this read stays live across cutovers even if
    /// stored as `Arc<dyn>`. Only used to identify the source
    /// entry's `backend_type()` for audit lines; the actual copy
    /// path reads from `self.pool` and writes to the target
    /// backend built via `build_entry_backend`.
    source: Arc<dyn BlobStorageBackend>,
    /// Name of the currently-active entry. Shared `Arc<RwLock<String>>`
    /// with `CoreServices.active_backend_name` — a hot-swap-mutation
    /// on cutover is visible here without reconstructing the handler.
    /// Read via `.read().clone()` at the top of each run.
    active_backend_name: Arc<std::sync::RwLock<String>>,
    /// All entries declared in env, held as a snapshot for name
    /// lookup during migration. Immutable per-deploy — matches
    /// `AppConfig.storage_entries`.
    storage_entries: Vec<NamedStorageEntry>,
    /// Ambient `AppConfig.storage_path` used as the `root_dir`
    /// fallback for a Local target entry that doesn't declare its
    /// own `_ROOT_DIR`. Same fallback rule as boot
    /// (`build_entry_backend`).
    storage_path_fallback: PathBuf,
    /// Shared `AppState.migration_readonly` handle — the AuthZ
    /// fast-path mirror of the typed gate below. Kept here only so
    /// legacy call sites (the admin cancel path's clear-check in
    /// `admin_handler.rs`) can still read the atomic directly.
    /// Writes to it flow EXCLUSIVELY through `backend_write_gate`;
    /// callers that previously `.store(true)` or `.store(false)` on
    /// this atomic now call the gate's `try_acquire(Migration{..})`
    /// or `release()`.
    migration_readonly: Arc<AtomicBool>,
    /// Typed-reason gate. The migration service holds this with
    /// `BackendWriteLockReason::Migration { source, target }` from
    /// engage to terminal release. One-shot: a second migration
    /// cannot start while the gate is held (not even by a different
    /// holder kind), returning the current reason to the admin
    /// endpoint so the operator sees "already locked by External" /
    /// "already locked by Rotation" in the 409.
    backend_write_gate: Arc<crate::application::services::backend_write_gate::BackendWriteGate>,
    /// Typed handle to the runtime blob-backend wrapper. The
    /// migration handler calls `.swap()` on this at cutover so
    /// subsequent user writes go to the target entry without a
    /// restart. Shared with `CoreServices.blob_backend_hot_swap` —
    /// same instance the coerced `blob_backend: Arc<dyn ...>`
    /// delegates through.
    blob_backend_hot_swap:
        Arc<crate::infrastructure::services::swappable_blob_backend::SwappableBlobBackend>,
    /// Shared in-memory progress snapshot. `Some(_)` during a
    /// running/paused migration, `None` otherwise. Read by the
    /// server-status header middleware to broadcast maintenance
    /// state to every user's session without polling.
    migration_progress:
        Arc<std::sync::RwLock<Option<crate::common::migration_progress::MigrationProgress>>>,
}

impl BackendMigrationService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: Arc<PgPool>,
        source: Arc<dyn BlobStorageBackend>,
        active_backend_name: Arc<std::sync::RwLock<String>>,
        storage_entries: Vec<NamedStorageEntry>,
        storage_path_fallback: PathBuf,
        migration_readonly: Arc<AtomicBool>,
        backend_write_gate: Arc<crate::application::services::backend_write_gate::BackendWriteGate>,
        blob_backend_hot_swap: Arc<
            crate::infrastructure::services::swappable_blob_backend::SwappableBlobBackend,
        >,
        migration_progress: Arc<
            std::sync::RwLock<Option<crate::common::migration_progress::MigrationProgress>>,
        >,
    ) -> Self {
        Self {
            pool,
            source,
            active_backend_name,
            storage_entries,
            storage_path_fallback,
            migration_readonly,
            backend_write_gate,
            blob_backend_hot_swap,
            migration_progress,
        }
    }

    /// Chainable self-registration — mirrors the `*_consistency`
    /// tenants. On-demand only (no periodic tick).
    pub async fn register_recoverable_job(
        self: Arc<Self>,
        registry: &JobRegistry,
        provider: &Arc<dyn JobStoreProvider>,
    ) -> Arc<Self> {
        registry
            .register_recoverable_job(self.clone(), provider.clone(), None)
            .await;
        self
    }
}

#[async_trait]
impl RecoverableJobHandler for BackendMigrationService {
    fn name(&self) -> &str {
        BACKEND_MIGRATION_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Copies every blob payload from the backend the server booted with \
         to the one the current storage settings describe. Covers legacy \
         whole-file blobs and CDC chunks in a single walk. Resumable — a \
         paused or crashed run continues from its cursor rather than \
         restarting."
    }

    fn parameters(&self) -> &'static [crate::infrastructure::scheduler::JobParam] {
        use crate::infrastructure::scheduler::JobParam;
        // Required in practice, though the declaration cannot express
        // that: a Fresh run without it fails with a message naming the
        // proper entrypoint, while a Resume legitimately omits it and
        // reads the target back from `params.target_name`.
        const PARAMS: &[JobParam] = &[JobParam::string(
            "storage",
            "Name of the storage entry to copy blobs INTO. Required on a \
             fresh run; ignored on a resume, which reuses the recorded \
             target.",
        )];
        PARAMS
    }

    /// Writes bytes to the target backend. Source bytes are left in place —
    /// the copy is additive, so an aborted migration loses nothing.
    fn mutates(&self) -> Mutates {
        Mutates::Always
    }

    /// Definitive count — one row per blob. `SELECT COUNT(*) FROM
    /// storage.blobs` on a modern PG is a sub-second index-only scan
    /// even at millions of rows.
    async fn count_total(&self) -> Option<u64> {
        let row: Result<(i64,), sqlx::Error> = sqlx::query_as("SELECT COUNT(*) FROM storage.blobs")
            .fetch_one(self.pool.as_ref())
            .await;
        match row {
            Ok((n,)) => Some(n.max(0) as u64),
            Err(e) => {
                tracing::debug!(
                    target: "oxicloud::migration",
                    event = "backend_migration.count_total_failed",
                    error = %e,
                    "count_total failed — run will not surface a progress bar"
                );
                None
            }
        }
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        // Resolve the target entry NAME. Two paths:
        //
        // * Fresh run — `args.storage` MUST be Some (the trigger
        //   endpoint enforces this at the HTTP layer). Handler
        //   stamps it into `params.target_name` so a mid-run restart
        //   can resume without re-input.
        // * Resumed run — `args.storage` is typically None (admin
        //   just clicked Run on a Paused row). Handler reads the
        //   target from `params.target_name` written on the
        //   original Fresh open.
        //
        // A Fresh run without `args.storage` is a client bug — refuse
        // rather than default to something and quietly copy blobs
        // into the wrong entry.
        let is_fresh = resume_cursor.is_none();
        let target_name = if is_fresh {
            let Some(name) = args.get_str("storage").map(str::to_string) else {
                return RunOutcome::Failed {
                    message:
                        "backend_migration requires `target_name` on a fresh run — trigger via \
                         POST /api/admin/storage/migration/start with `{\"target_name\": \"<entry>\"}`."
                            .to_string(),
                };
            };
            if let Err(e) = store.set_string_param(TARGET_NAME_PARAM, &name).await {
                return RunOutcome::Failed {
                    message: format!("failed to persist target_name to params: {e}"),
                };
            }
            name
        } else {
            match store.get_string_param(TARGET_NAME_PARAM).await {
                Ok(Some(name)) => name,
                Ok(None) => {
                    return RunOutcome::Failed {
                        message: format!(
                            "resumed run has no {TARGET_NAME_PARAM} in params — cannot infer \
                             target. Likely a Paused row from before the multi-entry migration \
                             refactor; cancel + trigger fresh."
                        ),
                    };
                }
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("read {TARGET_NAME_PARAM} from params: {e}"),
                    };
                }
            }
        };

        // Snapshot the current active name for the rest of this
        // run. The lock is held only for the clone; every subsequent
        // reference reads from this local. A hot-swap that fires
        // mid-run (e.g., a second migration starting after this one
        // completes) doesn't reshape our decisions from underneath.
        //
        // For Fresh runs we ALSO stamp this into `params.source_name`
        // so an audit-log reader can self-describe the migration
        // direction without cross-referencing `admin_settings`
        // history. On Resume we read it back — the ORIGINAL source
        // (from when the run was opened) is what's audit-worthy,
        // not whatever the active backend happens to be at resume
        // time.
        let active_backend_name = if is_fresh {
            let snap = self
                .active_backend_name
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Err(e) = store.set_string_param(SOURCE_NAME_PARAM, &snap).await {
                return RunOutcome::Failed {
                    message: format!("failed to persist source_name to params: {e}"),
                };
            }
            snap
        } else {
            match store.get_string_param(SOURCE_NAME_PARAM).await {
                Ok(Some(name)) => name,
                Ok(None) => {
                    // Paused row predates K3.8's source-stamping.
                    // Fall back to current active name and log a
                    // note so the audit trail is at least
                    // approximately correct.
                    let fallback = self
                        .active_backend_name
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    tracing::warn!(
                        target: "oxicloud::migration",
                        event = "backend_migration.legacy_paused_row_source_defaulted",
                        run_id = %store.run_id(),
                        fallback_source = %fallback,
                        "resumed run has no source_name in params (pre-K3.8 row) — defaulting \
                         to current active backend for the audit line"
                    );
                    fallback
                }
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("read {SOURCE_NAME_PARAM} from params: {e}"),
                    };
                }
            }
        };

        // First-line guard: target name equals the currently-active
        // entry. Silent no-op if we let it through — the app would
        // walk every blob and skip because `target.blob_exists` is
        // trivially true (target = live source). Even on the same
        // local disk that's a lot of syscalls for no reason; on S3
        // it costs one HEAD per blob for zero copies.
        if target_name == active_backend_name {
            tracing::warn!(
                target: "audit",
                event = "backend_migration.refused_noop",
                run_id = %store.run_id(),
                target_name = %target_name,
                active = %active_backend_name,
                "backend_migration refused: target equals the currently-active entry"
            );
            return RunOutcome::Failed {
                message: format!(
                    "target entry `{target_name}` is the currently-active entry — nothing to \
                     migrate. Pick a different target."
                ),
            };
        }

        // Look up the target entry by name.
        let target_entry = match self.storage_entries.iter().find(|e| e.name == target_name) {
            Some(e) => e,
            None => {
                let available = if self.storage_entries.is_empty() {
                    "(none)".to_string()
                } else {
                    self.storage_entries
                        .iter()
                        .map(|e| e.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return RunOutcome::Failed {
                    message: format!(
                        "target entry `{target_name}` not found in OXICLOUD_STORAGE_ENTRIES. \
                         Available: [{available}]. If the entry was removed from .env since this \
                         run started, restore it or cancel this run."
                    ),
                };
            }
        };
        let source_entry = self
            .storage_entries
            .iter()
            .find(|e| e.name == active_backend_name);

        // Second-line guard: physical-identity check for the
        // encryption-differs case. Two entries with different names
        // can still point at the same physical bucket (only their
        // encryption key differs). That's the "in-place encryption
        // rotation" case — refused because reads during migration
        // would fail (LIVE backend uses K1, storage is being
        // overwritten with K2). See plan §Encryption "Proper
        // in-place rotation" for the deferred fix. The compare uses
        // `entry_identity` (backend + physical location, EXCLUDING
        // encryption key).
        if let Some(source) = source_entry
            && entry_identity(source) == entry_identity(target_entry)
        {
            // Compare head-pair materials — the "write key" for each
            // entry. A non-head pair difference (mid-rotation) doesn't
            // count as a key change for the purposes of this refusal.
            let key_differs = source.head_key_material() != target_entry.head_key_material();
            let hint = if key_differs {
                " (encryption key differs → this looks like an in-place key rotation; \
                 create a new entry pointing at a DIFFERENT bucket / dir, migrate to it, \
                 then move back if desired)"
            } else {
                ""
            };
            tracing::warn!(
                target: "audit",
                event = "backend_migration.refused_same_physical_storage",
                run_id = %store.run_id(),
                target_name = %target_name,
                source_name = %active_backend_name,
                encryption_differs = key_differs,
                "backend_migration refused: named target differs from source but physical storage matches"
            );
            return RunOutcome::Failed {
                message: format!(
                    "target entry `{target_name}` names a different entry than the active \
                     `{active_backend_name}`, but they point at the same physical storage{hint}."
                ),
            };
        }

        // Build target backend via the shared factory — same code
        // path boot uses, so the encryption decorator wrapping is
        // uniform.
        // Typed variant: we need the wrapper's `is_at_head_format`
        // + `put_blob_from_bytes_replace` for the smart-skip probe
        // and overwrite path (the trait-object `put_blob` silently
        // no-ops on existing target blobs — that's the bug this
        // commit fixes end-to-end). The `Arc<dyn>` coercion is free
        // for the swap-hot-swap call in `finish_completed`.
        let target = build_entry_backend_typed(target_entry, &self.storage_path_fallback);
        if let Err(e) = target.initialize().await {
            // Runs BEFORE `migration_readonly` is engaged, so pausing
            // here holds no write freeze — an operator can leave it
            // paused indefinitely and resume when the target comes back.
            // A wrong bucket or bad credentials still fails terminally.
            return RunOutcome::from_domain_error(None, "target backend init", &e);
        }

        // All guards passed. Engage the backend write-lock gate for
        // the duration of the copy so new writes can't create blobs
        // the migration walk has already stepped past, AND the
        // backend-writer jobs (reclaim/rechunk/*_import/etc.) defer
        // their next tick instead of racing the walk. Both the DB
        // bool AND the typed holder row get written in lock-step with
        // the in-memory gate.
        //
        // Idempotent under resume — the gate may already be held
        // with the same reason from the original open (survived a
        // restart via the boot seed). `try_acquire` fails on
        // already-held, so we first check for exact-reason
        // self-held and skip the engage in that case; a different
        // holder (`External` lock from the admin UI) returns 409 —
        // operator must release it first.
        //
        // A DB persist failure aborts before any copy — we won't
        // silently proceed with writes-allowed. If the gate write
        // succeeded but DB failed we'd still have writes-off in this
        // process, but a restart mid-migration would lose it. Fail
        // early instead so operators see the actual DB problem.
        use crate::application::services::backend_write_gate::BackendWriteLockReason;
        let want = BackendWriteLockReason::Migration {
            source: active_backend_name.clone(),
            target: target_name.clone(),
        };
        let already_self_held = matches!(
            self.backend_write_gate.held_by(),
            Some(BackendWriteLockReason::Migration { source, target })
                if source == active_backend_name && target == target_name
        );
        if !already_self_held && let Err(e) = self.backend_write_gate.try_acquire(want.clone()) {
            return RunOutcome::Failed {
                message: format!(
                    "cannot engage migration readonly: backend write-lock already \
                     held by {} — release it before starting a migration",
                    e.0.kind()
                ),
            };
        }
        if let Err(e) = persist_migration_readonly(self.pool.as_ref(), true).await {
            // Roll back the in-memory gate so the two don't drift.
            self.backend_write_gate.release();
            return RunOutcome::Failed {
                message: format!(
                    "engage migration_readonly (persist bool): {e} — refusing to copy without \
                     the write freeze in place"
                ),
            };
        }
        if let Err(e) =
            crate::infrastructure::services::entry_backend::persist_backend_write_lock_holder(
                self.pool.as_ref(),
                Some(&want),
            )
            .await
        {
            // Bool persisted but typed holder didn't. The AuthZ
            // short-circuit works off the bool so writes are still
            // refused, but a restart loses the specific "which
            // migration" reason and falls back to legacy. Log and
            // continue — the correctness invariant (writes refused)
            // holds, only the operator UX degrades.
            tracing::warn!(
                target: "audit",
                event = "storage.backend_write_lock.holder_persist_failed",
                error = %e,
                reason = "migration",
                "typed holder write failed after bool succeeded; a restart would reseed as \
                 Migration(legacy) instead of the real pair"
            );
        }
        self.migration_readonly.store(true, Ordering::Relaxed);
        tracing::info!(
            target: "audit",
            event = "storage.migration_readonly.engaged",
            run_id = %store.run_id(),
            target_name = %target_name,
            "🚧 migration_readonly engaged: writes across the whole app are refused until \
             cutover hot-swap completes"
        );

        // Seed the shared progress snapshot for the header
        // middleware. Total blob count is a one-shot SELECT COUNT(*)
        // — best-effort; if it fails we still push a snapshot with
        // total=0 so the banner at least shows *something* is
        // happening.
        let total_blobs: u64 = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM storage.blobs")
            .fetch_one(self.pool.as_ref())
            .await
            .map(|n| n.max(0) as u64)
            .unwrap_or(0);
        // On Resume, seed the counter with what's already been done
        // in prior sessions — else the banner shows "500 / 1536"
        // right after resuming a run that had reached 900/1536,
        // which misleads admins into thinking the migration
        // regressed. Fresh run reports 0. `stats.scanned_count`
        // was written by `checkpoint` after each batch, so it's
        // durable across restarts.
        let already_scanned = if is_fresh {
            0
        } else {
            store.scanned_count().await.unwrap_or(0)
        };
        {
            let mut guard = self
                .migration_progress
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut progress = crate::common::migration_progress::MigrationProgress::new(
                target_name.clone(),
                total_blobs,
            );
            if already_scanned > 0 {
                progress.bump(already_scanned);
            }
            *guard = Some(progress);
        }

        let source_kind = self.source.backend_type();
        let target_kind = target.backend_type();
        tracing::info!(
            target: "audit",
            event = "backend_migration.run_started",
            run_id = %store.run_id(),
            source_name = %active_backend_name,
            target_name = %target_name,
            source_kind = source_kind,
            target_kind = target_kind,
            resuming = !is_fresh,
            "backend_migration starting {active_backend_name} ({source_kind}) → {target_name} ({target_kind})"
        );

        // Cursor = the last-visited blob hash, UTF-8-encoded. On resume
        // walk `WHERE hash > $cursor`. `None` / empty = start from the
        // smallest hash. Same shape `blobs_consistency` uses.
        let mut cursor: Option<String> = match resume_cursor {
            None => None,
            Some(bytes) if bytes.is_empty() => None,
            Some(bytes) => match String::from_utf8(bytes) {
                Ok(s) => Some(s),
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("invalid cursor: not valid UTF-8: {e}"),
                    };
                }
            },
        };

        // Restored on Resume, exactly like `already_scanned` above.
        //
        // These used to start at zero on every segment while
        // `scanned_count` was restored, so one counter described the
        // migration and the other four described the current segment.
        // A run that paused and resumed then reported `copied: 0`
        // beside a `scanned_count` in the thousands — the numbers were
        // measuring different things and only one of them said so.
        // `checkpoint_counters` below persists them per batch so a
        // pause cannot discard them.
        let restore = |key: &'static str| async move {
            if is_fresh {
                0
            } else {
                store.stat_u64(key).await.unwrap_or(0)
            }
        };
        let mut copied_count = restore("copied").await;
        // Populated by the smart-skip probe below: target blob
        // already exists at the current head format+key, so a
        // rewrite would be identical bytes. Cheap (15-byte range
        // read via `is_at_head_format`), massive latency win on
        // resume + on backends where the source was rotated to the
        // same key as the target already had.
        let mut skipped_count: u64 = restore("skipped").await;
        let mut failed_count = restore("failed").await;
        let mut source_missing_count = restore("source_missing").await;

        loop {
            // Cooperative cancel poll between batches.
            match store.status().await {
                Ok(RunStatus::CancelRequested) => {
                    tracing::info!(
                        target: "oxicloud::migration",
                        event = "backend_migration.cancelled",
                        run_id = %store.run_id(),
                        copied = copied_count,
                        skipped = skipped_count,
                        failed = failed_count,
                        source_missing = source_missing_count,
                        "backend_migration cancelled cooperatively, pausing"
                    );
                    // A TERMINAL cancel must give writes back.
                    //
                    // Cancel ends the run with no swap, so the source
                    // stays the active backend and there is nothing left
                    // to protect. Leaving the gate set stranded the whole
                    // application read-only with no way out: the flag is
                    // persisted, so a restart reloaded it rather than
                    // clearing it, and the only escape was editing
                    // `admin_settings` by hand.
                    //
                    // A plain PAUSE deliberately keeps the gate. The
                    // cursor stays valid only while nothing writes, so
                    // resuming after allowing writes could miss a blob
                    // written below the cursor — see the plan's
                    // "Why NOT to release the gate on pause". Cancel is
                    // the escape hatch, and it is the operator's call.
                    self.release_readonly_on_terminal_cancel(store).await;
                    return RunOutcome::Paused {
                        cursor: cursor
                            .as_ref()
                            .map(|s| s.as_bytes().to_vec())
                            .unwrap_or_default(),
                    };
                }
                Ok(_) => {}
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("status poll: {e}"),
                    };
                }
            }

            // Fetch the next batch. `hash > $1` keyset pagination on
            // the PK; index-only scan.
            let rows: Vec<(String, i64)> = match sqlx::query_as(
                r#"
                SELECT hash, size
                  FROM storage.blobs
                 WHERE ($1::text IS NULL OR hash > $1)
                 ORDER BY hash
                 LIMIT $2
                "#,
            )
            .bind(cursor.as_deref())
            .bind(BATCH_SIZE)
            .fetch_all(self.pool.as_ref())
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("batch fetch: {e}"),
                    };
                }
            };

            if rows.is_empty() {
                return self
                    .finish_completed(
                        store,
                        &target_name,
                        &active_backend_name,
                        target.clone(),
                        copied_count,
                        skipped_count,
                        failed_count,
                        source_missing_count,
                    )
                    .await;
            }

            for (hash, size) in &rows {
                // Probe SOURCE first — without this a run would
                // silently "succeed" against a source that's missing
                // blobs the DB expects, and the audit intent of the
                // walk is lost (relevant on any post-migration state
                // where target may already have every blob). A
                // missing-on-source blob is a real data-loss
                // condition; record it and move on — we never
                // "copy" from nothing.
                match self.source.blob_exists(hash).await {
                    Ok(true) => {}
                    Ok(false) => {
                        source_missing_count += 1;
                        tracing::warn!(
                            target: "oxicloud::migration",
                            event = "backend_migration.source_missing",
                            run_id = %store.run_id(),
                            hash = %hash,
                            source = source_kind,
                            "blob absent from source; recording data-loss finding, no copy"
                        );
                        record_or_log(
                            store,
                            BACKEND_MIGRATION_JOB_NAME,
                            "source_missing",
                            "data_loss",
                            None,
                            serde_json::json!({
                                "hash":   hash,
                                "size":   size,
                                "source": source_kind,
                                "target": target_kind,
                            }),
                        )
                        .await;
                        continue;
                    }
                    Err(e) if e.is_transient() => {
                        // PAUSE. Skipping here was a data-loss path.
                        //
                        // The old comment called this "a network blip"
                        // and `continue`d, reasoning that a re-run would
                        // re-probe. It would not: the cursor advances to
                        // the batch's last hash regardless, so a skipped
                        // row is never revisited by THIS run — and unlike
                        // a copy failure it recorded no finding, so
                        // `failed` stayed 0, the run reached
                        // `finish_completed`, and the pointer flipped to
                        // a target missing every blob the outage
                        // covered.
                        //
                        // That is the worst shape available: a migration
                        // reporting success while having silently
                        // dropped whatever was unreachable at the time.
                        tracing::warn!(
                            target: "oxicloud::migration",
                            event = "backend_migration.source_unreachable",
                            run_id = %store.run_id(),
                            hash = %hash,
                            copied = copied_count,
                            error = %e,
                            "source unreachable while probing; pausing at the last checkpoint"
                        );
                        return RunOutcome::from_domain_error(
                            cursor.as_ref().map(|s| s.as_bytes()),
                            &format!(
                                "source unreachable while probing ({copied_count} blob(s) \
                                 copied so far)"
                            ),
                            &e,
                        );
                    }
                    Err(e) => {
                        // Permanent probe failure. Still skipped rather
                        // than fatal — one unprobeable blob must not
                        // abort the migration — but it now records a
                        // finding, so the run cannot report clean while
                        // having skipped rows, and `blobs_consistency`
                        // is not the only thing that would ever notice.
                        tracing::warn!(
                            target: "oxicloud::migration",
                            event = "backend_migration.source_probe_error",
                            run_id = %store.run_id(),
                            hash = %hash,
                            error = %e,
                            "source blob_exists probe failed; recording finding, skipping row"
                        );
                        failed_count += 1;
                        record_or_log(
                            store,
                            BACKEND_MIGRATION_JOB_NAME,
                            "migration_failed",
                            "data_loss",
                            None,
                            serde_json::json!({
                                "hash":   hash,
                                "size":   size,
                                "source": source_kind,
                                "target": target_kind,
                                "error":  format!("source probe failed: {e}"),
                            }),
                        )
                        .await;
                        continue;
                    }
                }

                // Smart skip via v1 header inspection: read the
                // target's first 15 bytes and only rewrite if the
                // stored format+key_fp differs from the target's
                // current head. This is the "if file exists and
                // destination key mismatch, overwrite it" rule.
                //
                // Failure of the probe → treat as "not at head" →
                // fall through to overwrite. Safe because the
                // overwrite is atomic (Local: tempfile + rename;
                // S3/Azure: unconditional PUT via the newly-fixed
                // `put_blob_from_bytes_replace` overrides).
                //
                // Historical note: earlier we had `blob_exists`
                // skip (K1.0), which silently skipped mismatched
                // keys and produced mixed-encryption backends. K1.2
                // removed that skip and made every blob rewrite
                // unconditionally. This slice replaces the
                // unconditional rewrite with a smart skip that's
                // both correct (checks the header, not just
                // existence) AND fast (skips the ~99% of resume
                // blobs already at head format).
                let head_check = target.head_check(hash).await;
                if matches!(head_check, HeadCheck::Match) {
                    skipped_count += 1;
                    tracing::debug!(
                        target: "oxicloud::migration",
                        event = "backend_migration.blob_skipped_head_match",
                        run_id = %store.run_id(),
                        hash = %hash,
                        head_format = %target.head_format(),
                        "target blob already at head format — skipping rewrite"
                    );
                    continue;
                }

                match copy_blob(self.source.as_ref(), target.clone(), hash).await {
                    Ok(()) => {
                        copied_count += 1;
                        // Log the concrete action: overwrite (blob
                        // existed with wrong format — the K1.2 repair
                        // case) vs fresh write (blob absent). Info
                        // level for both so a single log tail shows
                        // operators exactly what happened per blob.
                        match head_check {
                            HeadCheck::Mismatch(prev) => tracing::info!(
                                target: "oxicloud::migration",
                                event = "backend_migration.blob_overwritten",
                                run_id = %store.run_id(),
                                hash = %hash,
                                previous_format = %prev,
                                new_format = %target.head_format(),
                                "🔄 target blob existed with different format — overwritten"
                            ),
                            HeadCheck::Absent => tracing::info!(
                                target: "oxicloud::migration",
                                event = "backend_migration.blob_written",
                                run_id = %store.run_id(),
                                hash = %hash,
                                new_format = %target.head_format(),
                                "✍️  fresh blob written to target"
                            ),
                            // Unreachable in practice — we already
                            // early-`continue`d on Match above.
                            HeadCheck::Match => {}
                        }
                    }
                    Err(e) => {
                        // A transient failure pauses IMMEDIATELY. Not
                        // after a threshold — on the first one.
                        //
                        // The cursor advances to the batch's LAST hash,
                        // after this loop. So continuing past a transient
                        // failure lets the batch finish and the cursor
                        // move BEYOND the blob that failed, and nothing
                        // revisits it: the run would carry a `data_loss`
                        // finding for a blob that was never damaged, only
                        // briefly unreachable. Ed caught this in review of
                        // a "tolerate N consecutive" version — that
                        // version skipped up to N blobs per batch for
                        // exactly this reason.
                        //
                        // Pausing here keeps the cursor at the PREVIOUS
                        // batch's end, so a resume re-walks this batch
                        // and retries the blob. Re-copying a few
                        // already-present blobs is free — the walk
                        // short-circuits on them.
                        //
                        // Tolerate-and-continue still applies to
                        // PERMANENT failures, which is what it was built
                        // for: one corrupt or unreadable blob must not
                        // abort a migration of millions, and retrying it
                        // would fail identically.
                        //
                        // The copy has already been retried beneath this
                        // (RetryBlobBackend: 3 attempts with backoff), so
                        // arriving here means 4 attempts failed.
                        if e.is_transient() {
                            tracing::warn!(
                                target: "oxicloud::migration",
                                event = "backend_migration.backend_unreachable",
                                run_id = %store.run_id(),
                                hash = %hash,
                                copied = copied_count,
                                error = %e,
                                "backend unreachable; pausing at the last checkpoint so this \
                                 blob is retried on resume"
                            );
                            // `migration_readonly` stays engaged — only
                            // Cancel releases it. See
                            // `release_readonly_on_terminal_cancel`.
                            return RunOutcome::from_domain_error(
                                cursor.as_ref().map(|s| s.as_bytes()),
                                &format!(
                                    "backend unreachable while copying ({copied_count} blob(s) \
                                     copied so far)"
                                ),
                                &e,
                            );
                        }
                        failed_count += 1;
                        tracing::warn!(
                            target: "oxicloud::migration",
                            event = "backend_migration.blob_failed",
                            run_id = %store.run_id(),
                            hash = %hash,
                            error = %e,
                            "failed to migrate blob; recording finding, continuing"
                        );
                        // resource_id stays None — blob hash isn't a
                        // UUID. Real identifier lives in `detail.hash`
                        // where the admin UI reads it.
                        record_or_log(
                            store,
                            BACKEND_MIGRATION_JOB_NAME,
                            "migration_failed",
                            "data_loss",
                            None,
                            serde_json::json!({
                                "hash":   hash,
                                "size":   size,
                                "source": source_kind,
                                "target": target_kind,
                                "error":  e.to_string(),
                            }),
                        )
                        .await;
                    }
                }
            }

            // Advance cursor + checkpoint. `delta_count` counts WORK
            // ATTEMPTED (copied + skipped + failed), not successful
            // copies alone — otherwise the progress bar stalls whenever
            // a batch is dominated by already-present blobs, which is
            // exactly the case on a resume.
            let last_hash = rows.last().map(|(h, _)| h.clone()).expect("non-empty rows");
            cursor = Some(last_hash.clone());
            let batch_len = rows.len() as u64;
            if let Err(e) = store.checkpoint(last_hash.into_bytes(), batch_len).await {
                return RunOutcome::Failed {
                    message: format!("checkpoint: {e}"),
                };
            }
            // Persist the counters alongside the cursor. Absolute
            // values, not deltas — the merge is last-write-wins, and
            // the checkpoint above already made this batch's work part
            // of the durable position. A failure here is logged but
            // does NOT fail the run: the cursor is the correctness-
            // critical write, these are reporting.
            let counters: serde_json::Map<String, serde_json::Value> = serde_json::json!({
                "copied":         copied_count,
                "skipped":        skipped_count,
                "failed":         failed_count,
                "source_missing": source_missing_count,
            })
            .as_object()
            .cloned()
            .unwrap_or_default();
            if let Err(e) = store.checkpoint_counters(&counters).await {
                tracing::warn!(
                    target: "oxicloud::migration",
                    event = "backend_migration.counter_persist_failed",
                    error = %e,
                    "could not persist per-batch counters; totals may under-report after a resume"
                );
            }
            // Bump the shared progress snapshot so the server-status
            // header middleware surfaces fresh numbers on every
            // user's next API call. Guard is held only for a struct
            // update — microseconds.
            {
                let mut guard = self
                    .migration_progress
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(progress) = guard.as_mut() {
                    progress.bump(batch_len);
                }
            }

            if (rows.len() as i64) < BATCH_SIZE {
                return self
                    .finish_completed(
                        store,
                        &target_name,
                        &active_backend_name,
                        target.clone(),
                        copied_count,
                        skipped_count,
                        failed_count,
                        source_missing_count,
                    )
                    .await;
            }
        }
    }
}

impl BackendMigrationService {
    /// Clear `migration_readonly` when the cancel was TERMINAL.
    ///
    /// Cancel ends the run with no swap: the source is still the active
    /// backend, so there is nothing left for the write freeze to
    /// protect, and leaving it set locks the whole application out of
    /// writes. The flag is persisted, so that state survived restarts —
    /// the only escape was hand-editing `admin_settings`.
    ///
    /// **Pause is deliberately not this.** The cursor is a position in a
    /// hash-ordered walk, and it stays valid only while nothing writes.
    /// Release the gate on pause and a blob written afterwards whose
    /// hash sorts BELOW the cursor is never visited, so the run
    /// completes, flips the pointer, and reads for that hash 404 against
    /// a target that never received it. Cancel is safe precisely because
    /// it ENDS the run: a later retry starts fresh and rescans
    /// everything.
    ///
    /// Distinguished by the same `cancel_intent` param the engine reads
    /// to decide `Cancelled` vs `Paused`, so the two cannot disagree
    /// about which kind of stop this was.
    ///
    /// Best effort, and deliberately so: a run that has already been
    /// cancelled should not be turned into a hard failure by a DB blip
    /// while releasing a flag. The in-memory store still happens, so
    /// writes resume in THIS process even if the persist fails; the loud
    /// warning is what tells an operator the DB copy needs attention.
    async fn release_readonly_on_terminal_cancel(&self, store: &dyn JobStore) {
        let terminal = store
            .get_string_param(crate::infrastructure::scheduler::CANCEL_INTENT_PARAM)
            .await
            .ok()
            .flatten()
            .as_deref()
            == Some(crate::infrastructure::scheduler::CANCEL_INTENT_TERMINATE);
        if !terminal {
            return;
        }

        if let Err(e) = persist_migration_readonly(self.pool.as_ref(), false).await {
            tracing::warn!(
                target: "oxicloud::migration",
                event = "storage.migration_readonly.release_persist_failed",
                run_id = %store.run_id(),
                error = %e,
                "could not persist migration_readonly=false after a terminal cancel; writes \
                 resume in this process but a restart will come up read-only until \
                 admin_settings is corrected"
            );
        }
        if let Err(e) =
            crate::infrastructure::services::entry_backend::persist_backend_write_lock_holder(
                self.pool.as_ref(),
                None,
            )
            .await
        {
            tracing::warn!(
                target: "oxicloud::migration",
                event = "storage.backend_write_lock.release_persist_failed",
                run_id = %store.run_id(),
                error = %e,
                "typed holder NULL persist failed on terminal cancel; the bool was cleared \
                 so writes resume this process, but a restart will reseed the gate until \
                 admin_settings is corrected"
            );
        }
        self.backend_write_gate.release();
        self.migration_readonly.store(false, Ordering::Relaxed);
        tracing::info!(
            target: "audit",
            event = "storage.migration_readonly.released",
            reason = "migration_cancelled",
            run_id = %store.run_id(),
            "🚧 migration_readonly released after terminal cancel — writes resume, active \
             backend unchanged"
        );
    }

    /// Terminal successful path — reached from both Completed sites
    /// in the batch loop (empty-first-batch and short-batch).
    ///
    /// Four things happen here, in order, and each has a fail
    /// posture:
    ///
    /// 1. Persist `active_backend_name = target_name` to
    ///    `admin_settings`. Fatal on error — reporting `Completed`
    ///    while the DB still says the old entry is active would
    ///    strand the migrated bytes (next boot would come up on the
    ///    OLD backend). Operator retries — the walk short-circuits
    ///    on already-present blobs, so the retry is cheap.
    /// 2. **Hot-swap** the runtime blob backend to the target. The
    ///    already-initialized `target` backend is passed in from
    ///    `run_resumable` (built via `build_entry_backend`, so
    ///    encryption + config are set up); `SwappableBlobBackend`'s
    ///    `swap` is a `RwLock::write` — instantaneous. In-flight
    ///    reads holding the old inner `Arc` finish against the old
    ///    backend; new operations see the new one.
    /// 3. Update `active_backend_name` in the shared `RwLock` so a
    ///    second migration triggered right after (target != active)
    ///    sees the new active name without a restart.
    /// 4. Persist + clear `migration_readonly` — writes resume,
    ///    against the new backend. If DB persist fails at this step,
    ///    log a warning and clear the in-memory flag anyway: the
    ///    next boot's clear rule will fix the DB row on restart if
    ///    it's still stale.
    #[allow(clippy::too_many_arguments)]
    async fn finish_completed(
        &self,
        store: &dyn JobStore,
        target_name: &str,
        previous_active: &str,
        target_backend: Arc<dyn BlobStorageBackend>,
        copied: u64,
        skipped: u64,
        failed: u64,
        source_missing: u64,
    ) -> RunOutcome {
        // ── Failure gate ───────────────────────────────────────────
        // Refuse to flip the active backend if ANY blob failed to
        // migrate or was missing on the source (#918). Flipping to a
        // partial target strands live traffic on incomplete data —
        // reads for the missing hashes would 404. Findings are already
        // recorded per-blob in the batch loop; operator inspects, then
        // either:
        //   - retries (walk short-circuits on already-present blobs,
        //     so the retry costs only the failed ones), OR
        //   - fixes the source, retries, OR
        //   - accepts the loss and manually flips via
        //     `oxicloud --select-storage <target>`.
        //
        // Readonly is cleared either way — the source is still the
        // active backend, and users shouldn't be locked out because
        // of a partial run. Progress snapshot cleared too so the
        // header middleware stops emitting.
        if let Some(reason) = cutover_refusal(failed, source_missing) {
            let readonly_persisted = persist_migration_readonly(self.pool.as_ref(), false)
                .await
                .is_ok();
            let _ =
                crate::infrastructure::services::entry_backend::persist_backend_write_lock_holder(
                    self.pool.as_ref(),
                    None,
                )
                .await;
            self.backend_write_gate.release();
            self.migration_readonly.store(false, Ordering::Relaxed);
            {
                let mut guard = self
                    .migration_progress
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = None;
            }
            if !readonly_persisted {
                tracing::warn!(
                    target: "oxicloud::migration",
                    event = "backend_migration.readonly_clear_persist_failed",
                    run_id = %store.run_id(),
                    "cleared migration_readonly in memory (writes allowed against source) but the \
                     DB persist failed. Boot-clear rule will fix on next restart."
                );
            }
            tracing::info!(
                target: "audit",
                event = "backend_migration.aborted",
                reason = reason,
                run_id = %store.run_id(),
                active_backend_name = previous_active,
                target_name = target_name,
                copied = copied,
                skipped = skipped,
                failed = failed,
                source_missing = source_missing,
                "🛑 backend_migration aborted — {failed} blob(s) failed, {source_missing} missing \
                 on source, active backend left at `{previous_active}`, readonly cleared. Inspect findings and retry, or accept \
                 the partial migration via `oxicloud storage select {target_name}`."
            );
            return RunOutcome::Failed {
                message: format!(
                    "{failed} blob(s) failed to migrate, {source_missing} missing on source — \
                     active backend NOT switched \
                     (still `{previous_active}`). Retry the run (short-circuits on already-copied \
                     blobs) or accept the partial migration manually via \
                     `oxicloud storage select {target_name}`."
                ),
            };
        }

        // 1. DB pointer.
        if let Err(e) = persist_active_backend_name(self.pool.as_ref(), target_name).await {
            return RunOutcome::Failed {
                message: format!(
                    "copy finished but writing active_backend_name = `{target_name}` to \
                     admin_settings failed: {e}. Bytes are on the target; retrigger the run \
                     once the DB is reachable and it will short-circuit on already-present \
                     blobs and re-attempt the pointer flip."
                ),
            };
        }

        // 2. Runtime hot-swap.
        self.blob_backend_hot_swap.swap(target_backend);

        // 3. In-memory active-name mirror.
        {
            let mut guard = self
                .active_backend_name
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = target_name.to_string();
        }

        // 4. Drop read-only. In this order (after swap) so no write
        // slips through against the OLD backend between "readonly
        // off" and "backend swapped".
        let readonly_persisted = persist_migration_readonly(self.pool.as_ref(), false)
            .await
            .is_ok();
        let _ = crate::infrastructure::services::entry_backend::persist_backend_write_lock_holder(
            self.pool.as_ref(),
            None,
        )
        .await;
        self.backend_write_gate.release();
        self.migration_readonly.store(false, Ordering::Relaxed);
        // Clear the shared progress snapshot so the server-status
        // header stops emitting on subsequent requests. Guard held
        // only for the assignment.
        {
            let mut guard = self
                .migration_progress
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = None;
        }

        if !readonly_persisted {
            tracing::warn!(
                target: "oxicloud::migration",
                event = "backend_migration.readonly_clear_persist_failed",
                run_id = %store.run_id(),
                "cleared migration_readonly in memory (writes allowed) but the DB persist \
                 failed. If the server crashes before next boot, boot will re-seed the flag \
                 to true; boot-clear rule then flips it since active-matches and no in-flight."
            );
        }

        tracing::info!(
            target: "audit",
            event = "backend_migration.completed",
            run_id = %store.run_id(),
            active_backend_name = target_name,
            previous_active = previous_active,
            copied = copied,
            skipped = skipped,
            failed = failed,
            source_missing = source_missing,
            "✅ backend_migration completed — hot-swapped runtime backend to `{target_name}`, \
             writes resumed. No restart required."
        );
        // Per-run summary counters merged into `stats` for the admin
        // UI drawer. Same shape as `backend_rotate`'s extras + one
        // extra `source_missing` counter unique to migration.
        RunOutcome::completed_with(serde_json::json!({
            "copied":         copied,
            "skipped":        skipped,
            "failed":         failed,
            "source_missing": source_missing,
        }))
    }
}

/// Why the cutover must not flip, if it must not. A skipped blob is never
/// success: `source_missing` blocks like `failed` (#918).
fn cutover_refusal(failed: u64, source_missing: u64) -> Option<&'static str> {
    if failed > 0 {
        Some("blobs_failed")
    } else if source_missing > 0 {
        Some("source_missing")
    } else {
        None
    }
}

/// Physical-storage identity string for a `NamedStorageEntry`. Two
/// entries with the same identity point at the same physical
/// location (same disk dir, same S3 bucket, same Azure container)
/// regardless of encryption key or credentials. Used by the second-
/// line refusal in `run_resumable` to catch in-place encryption
/// rotation attempts (same physical storage, K1 → K2 → reads-during-
/// migration break). See `docs/plan/storage-multi-entry.md` §Encryption.
///
/// Deliberately excludes:
/// - Encryption key — otherwise same-bucket-different-key would look
///   like a legit migration, hiding the corruption.
/// - Credentials — two entries with different access keys pointing
///   at the same bucket ARE the same physical storage.
/// - Region for S3 — the bucket URI is the primary key; region is a
///   routing hint (though endpoint_url is included since it changes
///   the actual host bytes land on).
fn entry_identity(entry: &NamedStorageEntry) -> String {
    use crate::common::config::StorageBackendType;
    match entry.backend {
        StorageBackendType::Local => {
            format!("local:{}", entry.root_dir.as_deref().unwrap_or(""))
        }
        StorageBackendType::S3 => match entry.s3.as_ref() {
            Some(s3) => format!(
                "s3:{}/{}:path_style={}",
                s3.endpoint_url.as_deref().unwrap_or("aws"),
                s3.bucket,
                s3.force_path_style,
            ),
            None => "s3:<missing-config>".to_string(),
        },
        StorageBackendType::Azure => match entry.azure.as_ref() {
            Some(az) => format!(
                "azure:{}/{}",
                az.account_name.as_str(),
                az.container.as_str()
            ),
            None => "azure:<missing-config>".to_string(),
        },
    }
}

/// Copy one blob: stream source bytes to a temp file, then hand the
/// path to `target.put_blob`. The spool-through-disk shape matches
/// what the old `migration_job::copy_blob` did — some backends'
/// `put_blob` want a path they can `rename(2)` or multi-part upload
/// from, not an in-memory buffer. The temp file lives in
/// `std::env::temp_dir()/oxicloud-migration/{hash}.tmp` and is
/// removed on success (best-effort on the failure paths — the OS
/// cleans up on reboot).
async fn copy_blob(
    source: &dyn BlobStorageBackend,
    target: Arc<EncryptedBlobBackend>,
    hash: &str,
) -> Result<(), DomainError> {
    // Read the full plaintext from source (source is wrapped in
    // `EncryptedBlobBackend`, so its `get_blob_stream` decrypts
    // transparently — even legacy plaintext blobs come out clean
    // via the BLAKE3 rescue). Collected in-memory because the
    // target's `put_blob_from_bytes_replace` needs a `Bytes`.
    //
    // For CDC chunks (every blob written since chunking landed)
    // this is ≤ 1 MiB. Legacy whole-file blobs pay a full-blob
    // buffer here; acceptable given rotate/migration are admin-
    // triggered operations. Streaming through a temp file (the
    // old shape) doesn't help — target still needs the bytes.
    let stream = source.get_blob_stream(hash).await?;
    let plaintext = collect_stream_bytes(stream).await?;
    target
        .put_blob_from_bytes_replace(hash, plaintext)
        .await
        .map(|_bytes_written| ())
}

async fn collect_stream_bytes(
    stream: crate::application::ports::blob_storage_ports::BlobStream,
) -> Result<Bytes, DomainError> {
    use bytes::BytesMut;
    let mut buf = BytesMut::new();
    let mut stream = std::pin::pin!(stream);
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            DomainError::internal_error("BackendMigration", format!("source stream read: {e}"))
        })?;
        buf.extend_from_slice(&bytes);
    }
    Ok(buf.freeze())
}

#[cfg(test)]
mod tests {
    use super::cutover_refusal;

    /// #918: a run with only `source_missing` blobs (failed = 0) passed the
    /// gate and flipped the active backend onto a target missing them.
    #[test]
    fn source_missing_refuses_the_cutover() {
        assert_eq!(cutover_refusal(0, 18), Some("source_missing"));
        assert_eq!(cutover_refusal(2, 18), Some("blobs_failed"));
        assert_eq!(cutover_refusal(0, 0), None);
    }
}
