//! Fifth tenant of Part 2 (recoverable-run engine).
//!
//! **Merge-joins** the backend's blob enumeration against
//! `storage.blobs`, both ordered by hash, so a single pass yields the
//! delta in *both* directions rather than one.
//!
//! It previously walked the backend and probed the DB with
//! `WHERE hash = ANY($1)` over each page, which could only ever see
//! backend-only entries: a row whose bytes are gone never appears in a
//! backend listing, so it was invisible here by construction. That half
//! was left to `blobs_consistency`'s per-row HEAD probe, which does not
//! survive the row counts this plan produces — see
//! `docs/plan/derived-blobs.md`. That probe is now gone: this tenant
//! owns every backend-side check, and `blobs_consistency` is DB-only.
//!
//! ### Per-row checks
//!
//! * `orphan_blob` (severity `inconsistent`) — bytes on disk / S3 /
//!   Azure with no registry row. Not data-loss (nothing broken —
//!   just storage overhead), but points at dedup_gc or
//!   ingest-path drift. Recovery = register-registry-row (if the
//!   bytes are still needed) OR delete the file (if truly orphan).
//! * `blob_missing_from_backend` (severity `data_loss`) — a registry
//!   row whose bytes are absent. The opposite direction and the more
//!   serious one: an orphan wastes space, this loses a file.
//! * `blob_corrupted` (severity `data_loss`, `?deep=true` only) —
//!   the key exists on both sides but the bytes behind it no longer
//!   hash to it. Silent bit-rot.
//! * `blob_unreadable` (severity `data_loss`, `?deep=true` only) —
//!   the key exists but the bytes cannot be read at all: decrypt
//!   failure (missing key), transport error, permissions. Same impact
//!   as corruption from a file's point of view, different remedy,
//!   hence a separate kind. Triage on the recorded `error`.
//!
//! ### Deep mode
//!
//! The last two moved here from `blobs_consistency`, which used to
//! carry a backend solely for them. Re-hashing is backend work end to
//! end — the only DB input is the hash — and this walk already holds
//! the matched key pairs, which is exactly the set worth reading. It
//! costs a full read of every blob, so it is opt-in.
//!
//! ### Why the two orderings agree
//!
//! The merge-join's premise is that the backend's byte order and the
//! database's `ORDER BY hash` rank identically. They do, because hashes
//! are lowercase BLAKE3 hex of fixed length: over `[0-9a-f]` digits
//! precede letters in both, and there is no case to fold. A hash column
//! that ever admitted uppercase or variable length would break this
//! silently and in both directions at once.
//!
//! ### When enumeration fails
//!
//! **The run fails.** There is no degraded mode.
//!
//! There used to be: an error on the first `list_blob_hashes` call
//! emitted a `backend_unenumerable` anomaly and fell back to
//! `probe_each_row`, one `blob_exists` per `storage.blobs` row. That
//! recovered `blob_missing_from_backend` (the direction that loses
//! FILES) but never `orphan_blob`, since bytes no row claims are
//! invisible to anything starting from the database.
//!
//! It was written for two cases, and neither exists:
//!
//! * **Azure** — enumerates since the 256-way shard walk (see
//!   `AzureBlobBackend::list_blob_hashes` for why it needs one to do
//!   what S3 gets from `StartAfter`).
//! * **Mid-migration** — never applied. That justification named a
//!   `MigrationBlobBackend` that does not exist;
//!   `SwappableBlobBackend::list_blob_hashes` forwards to whatever is
//!   currently active, as do the Encrypted, Cached and Retry wrappers.
//!   Do not reintroduce the claim without grepping for the impl.
//!
//! So the only thing still reaching it was a *transient* failure — auth
//! blip, throttle, network — being relabelled as a capability limit and
//! silently costing orphan coverage. A failed run is louder than an
//! anomaly on an otherwise-clean-looking scan, which was the fallback's
//! own stated goal.
//!
//! The trait default still returns `operation_not_supported`, so a
//! future write-only or read-only-mirror backend would fail every run
//! here. **That is when the fallback should come back — with tests.**
//! It had none, which is the other half of why it went.
//!
//! ### Grace window
//!
//! Skip orphans whose backend mtime is within the last hour. Same
//! shape as `blobs_consistency` + `dedup_gc`: matches the
//! durability-before-visibility gap in the write path.
//!
//! ### Cost profile
//!
//! Batched: fetch N hashes from the backend, do one
//! `WHERE hash = ANY($1)` DB probe per batch, set-difference in
//! Rust. Dedup savings: yes — a chunk shared by 5 files still
//! walks once. On local backend the walk is
//! `walkdir + fs::metadata` per file (fast). On S3 the walk is
//! `ListObjectsV2` (rate-limited but paginated). Progress bar
//! uses `COUNT(*) FROM storage.blobs` as the approximate
//! denominator (backend count ≈ blob count on a healthy install;
//! deviation IS the finding).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};

use crate::domain::errors::DomainError;
use sqlx::PgPool;

use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::infrastructure::scheduler::{
    JobRegistry, JobRunArgs, JobStore, JobStoreProvider, ProgressKind, RecoverableJobHandler,
    RunOutcome, RunStatus, record_or_log,
};
use crate::infrastructure::services::blob_diagnostics::affected_files;

pub const BACKEND_CONSISTENCY_JOB_NAME: &str = "backend_consistency";

/// `params` JSONB key under which the entry name being enumerated is
/// stashed on a Fresh run (matches `TARGET_NAME_PARAM` on
/// `backend_migration`). Resumed runs re-read it so a paused audit
/// survives restart without the admin re-specifying the target.
///
/// Defined here rather than in `blobs_consistency`, which no longer
/// touches a backend and so has no entry to scope.
pub const PROBED_STORAGE_PARAM: &str = "probed_storage";

/// Batch size for backend enumeration + DB probe. 500 amortises the DB
/// round-trip; larger batches on S3 hit ListObjectsV2's per-request
/// limit (1000) with wasted rows filtered client-side, and smaller ones
/// over-poll the DB.
///
/// **This is not the cancel cadence.** It used to be: a shallow batch is
/// one backend list + one DB probe + a Rust set-difference, so polling
/// once per batch kept cancel sub-second. Deep mode then moved into this
/// tenant and added 500 full blob reads per batch — measured at 155 ms
/// each against remote S3, so ~63 s per batch — and a cancel poll that
/// only ran between batches left Pause/Cancel unresponsive for a minute
/// on exactly the run an operator most wants to stop.
///
/// [`DEEP_CANCEL_POLL_EVERY`] decouples the two: cancellation is now
/// checked inside the verify loop, so this constant went back to being
/// purely about I/O batching.
const BATCH_SIZE: usize = 500;

/// How many deep verifications to run between cancel polls.
///
/// A poll is one small indexed DB read (~0.1 ms) against a blob read
/// measured at 155 ms on remote storage, so polling every blob would
/// cost well under 1%. 16 keeps even a local-backend deep run — where a
/// verify is ~0.8 ms and the ratio is far less favourable — under a
/// couple of percent, while capping cancel latency at well under a
/// second on any backend.
///
/// Shallow batches do not need this: they are already fast enough that
/// the per-batch poll bounds latency on its own.
const DEEP_CANCEL_POLL_EVERY: u64 = 16;

/// Grace window — orphans younger than this are skipped, since the
/// write path is durability-before-visibility: bytes hit disk before
/// the `storage.blobs` row is inserted. A scan catching a blob
/// mid-write would false-positive it as orphan. Matches
/// `blobs_consistency` + `dedup_gc`.
const CREATE_GRACE: Duration = Duration::hours(1);

pub struct BackendConsistencyCheck {
    pool: Arc<PgPool>,
    /// Default backend to enumerate when `args.storage` is `None` —
    /// the live LIVE backend, injected at DI. `?storage=<name>`
    /// swaps in a fresh backend for the named entry (via
    /// [`build_entry_backend`]).
    backend: Arc<dyn BlobStorageBackend>,
    /// Snapshot of `AppConfig.storage_entries` for `?storage=<name>`
    /// resolution. Same rule blobs_consistency uses.
    storage_entries: Vec<crate::common::config::NamedStorageEntry>,
    /// `OXICLOUD_STORAGE_PATH` fallback for Local entries with no
    /// `_ROOT_DIR`. Same fallback rule as boot.
    storage_path_fallback: std::path::PathBuf,
}

impl BackendConsistencyCheck {
    pub fn new(
        pool: Arc<PgPool>,
        backend: Arc<dyn BlobStorageBackend>,
        storage_entries: Vec<crate::common::config::NamedStorageEntry>,
        storage_path_fallback: std::path::PathBuf,
    ) -> Self {
        Self {
            pool,
            backend,
            storage_entries,
            storage_path_fallback,
        }
    }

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
impl RecoverableJobHandler for BackendConsistencyCheck {
    fn name(&self) -> &str {
        BACKEND_CONSISTENCY_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Merge-joins the storage backend's blob enumeration against \
         storage.blobs, both ordered by hash, so one pass yields the delta \
         in both directions: bytes on the backend no DB row claims, and \
         rows whose bytes are gone. If the backend cannot be enumerated \
         the run fails rather than reporting partial coverage. \
         Add ?deep=true to also read every matched blob back and re-hash \
         it, catching silent bit-rot — that is a full read of storage and \
         can take hours. Read-only in every mode: nothing is uploaded or \
         deleted."
    }

    fn mutates(&self) -> crate::infrastructure::scheduler::Mutates {
        // Discovery-only by default; `?repair=true` writes deletion-queue rows.
        // Declared rather than left at the `Never` default so the admin UI offers
        // the toggle with a confirmation instead of presenting a scan that can
        // quietly change state.
        crate::infrastructure::scheduler::Mutates::OnRepairOnly
    }

    fn repair_description(&self) -> Option<&'static str> {
        Some(
            "Queues every orphaned blob for reclamation. This run DELETES \
             NOTHING itself — it records the intent in the deletion queue, and \
             `backend_reclaim` unlinks each object only after re-checking, under \
             a row lock, that nothing references it. So an object that became \
             referenced again between the scan and the drain is never deleted: \
             the queued intent is discarded instead. Reversible until the drain \
             runs, by emptying the queue.",
        )
    }

    fn parameters(&self) -> &'static [crate::infrastructure::scheduler::JobParam] {
        use crate::infrastructure::scheduler::JobParam;
        const PARAMS: &[JobParam] = &[
            JobParam::boolean(
                "deep",
                false,
                "Read every matched blob back and re-hash it, catching \
                 silent bit-rot. A full read of storage — can take hours.",
            ),
            JobParam::string(
                "storage",
                "Name of the storage entry to audit. Absent audits the \
                 active backend; naming an entry is how either side of a \
                 migration gets audited directly.",
            ),
            JobParam::boolean(
                "repair",
                false,
                "Queue each orphaned blob for reclamation instead of only \
                 reporting it. Nothing is deleted by this run: the object is \
                 recorded in the deletion queue and backend_reclaim unlinks it \
                 after re-checking that nothing references it.",
            ),
        ];
        PARAMS
    }

    /// Approximate total: on a healthy install every backend blob
    /// has a `storage.blobs` row, so the DB count is a proxy for
    /// the backend count. The fraction deviating from 1.0 at run
    /// end IS informative — a fraction of 1.05 means the backend
    /// holds ~5% orphan bytes, which is exactly what this check
    /// surfaces per-row.
    async fn count_total(&self) -> Option<u64> {
        let row: Result<(i64,), sqlx::Error> = sqlx::query_as("SELECT COUNT(*) FROM storage.blobs")
            .fetch_one(self.pool.as_ref())
            .await;
        match row {
            Ok((n,)) => Some(n.max(0) as u64),
            Err(e) => {
                tracing::debug!(
                    target: "oxicloud::consistency",
                    event = "backend_consistency.count_total_failed",
                    error = %e,
                    "count_total failed — run will not surface a progress bar"
                );
                None
            }
        }
    }

    fn progress_kind(&self) -> ProgressKind {
        // Approximate — the denominator (DB count) is a proxy for
        // the backend count. Deviation is meaningful (see the
        // count_total doc).
        ProgressKind::Approximate
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        args: &JobRunArgs,
        resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        // Resolve the backend to probe. Mirrors the shape
        // `blobs_consistency` uses — Fresh + args.storage=Some stamps
        // probed_storage into params; Resumed reads it back so a
        // mid-audit restart re-uses the same target.
        // `run_or_resume` persists and restores `storage` for us now, so
        // the normal path is a plain read.
        //
        // The fallback is a MIGRATION concern, not defensiveness. This job
        // used to persist the same value under its own
        // `probed_storage` key; a run paused before this change has that
        // key and no `storage` one. Without the fallback such a run would
        // resume against the ACTIVE backend instead of the entry it was
        // auditing — silently auditing the wrong thing, which is worse
        // than failing. Removable once no pre-upgrade paused runs remain.
        let probed_storage: Option<String> = match args.get_str("storage") {
            Some(name) => Some(name.to_string()),
            None if resume_cursor.is_some() => {
                match store.get_string_param(PROBED_STORAGE_PARAM).await {
                    Ok(legacy) => {
                        if legacy.is_some() {
                            tracing::info!(
                                target: "oxicloud::consistency",
                                event = "backend_consistency.legacy_storage_param",
                                run_id = %store.run_id(),
                                "resumed a run that recorded its target under the pre-declaration \
                                 `probed_storage` key"
                            );
                        }
                        legacy
                    }
                    Err(e) => {
                        return RunOutcome::Failed {
                            message: format!("read {PROBED_STORAGE_PARAM} from params: {e}"),
                        };
                    }
                }
            }
            None => None,
        };
        // The entry name this run audits, recorded in the outcome so a
        // finished run says WHAT it checked.
        //
        // Without it a completed run is silent about its target: findings
        // carry `backend`, but a clean run has none, so after switching
        // the active backend there is no way to tell which storage a
        // previous green run actually verified. Ed hit exactly that —
        // a 1.5s local sweep read as an S3 audit.
        //
        // Read from `admin_settings` rather than a boot-time snapshot,
        // because a migration cutover rewrites it while the process
        // lives; a cached copy would name the pre-cutover entry. Best
        // effort: this is a label, and failing an audit over it would be
        // the wrong trade.
        let audited_entry: Option<String> = match &probed_storage {
            Some(name) => Some(name.clone()),
            None => {
                match crate::infrastructure::services::entry_backend::resolve_active_entry(
                    self.pool.as_ref(),
                    &self.storage_entries,
                )
                .await
                {
                    Ok(crate::infrastructure::services::entry_backend::ActiveEntry::Explicit(
                        e,
                    )) => Some(e.name.clone()),
                    // Unset means the boot fallback picked the first
                    // entry; naming it would be a guess, and a wrong
                    // label is worse than an absent one.
                    _ => None,
                }
            }
        };

        let backend: Arc<dyn BlobStorageBackend> = match &probed_storage {
            None => self.backend.clone(),
            Some(name) => match self.storage_entries.iter().find(|e| &e.name == name) {
                Some(entry) => crate::infrastructure::services::entry_backend::build_entry_backend(
                    entry,
                    &self.storage_path_fallback,
                ),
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
                            "storage entry `{name}` not found in OXICLOUD_STORAGE_ENTRIES. \
                             Available: [{available}]"
                        ),
                    };
                }
            },
        };
        if let Err(e) = backend.initialize().await {
            // Nothing has been scanned yet, so there is no cursor to keep
            // — but the distinction still matters: an unreachable endpoint
            // pauses and can be resumed once it is back, while a wrong
            // bucket or bad credentials stays terminal.
            return RunOutcome::from_domain_error(None, "probed backend init", &e);
        }
        if let Some(name) = &probed_storage {
            tracing::info!(
                target: "audit",
                event = "backend_consistency.probe_scoped",
                run_id = %store.run_id(),
                probed_storage = %name,
                "backend_consistency enumerating entry `{name}` (via ?storage=<name>) instead \
                 of live backend"
            );
        }

        // Deep mode — read every matched blob back and re-hash it, rather
        // than trusting that a key present on both sides means the bytes
        // behind it are still the bytes that key names.
        //
        // It lives here rather than in `blobs_consistency` because it is
        // a backend operation end to end: the only DB input is the hash,
        // which this merge-join already holds. Keeping it there forced
        // that tenant to carry a backend for one flag, which is the
        // overlap this split removes.
        //
        // Persisted to `params.deep` and restored on resume by
        // `run_or_resume`, so a Paused deep scan does not silently
        // continue shallow and the run-detail view can show what the scan
        // actually verified.
        let deep = args.get_bool("deep");
        let repair = args.get_bool("repair");

        // Verify through storage, never through a read-through cache.
        //
        // A cache answers from its own copy, so re-hashing through one
        // checks the CACHE: rot on the remote is masked by a good cached
        // copy, and rot in the cache is recorded as `blob_corrupted`
        // against a healthy remote — sending an operator to the wrong
        // layer. The finding names `backend.backend_type()`, so that
        // attribution has to be true.
        //
        // Only the cache is peeled; the decryptor stays, because the
        // cache holds plaintext and the content hash is over plaintext.
        // `?storage=<entry>` already builds an uncached stack, so this
        // only changes the live-backend path — which is the one that was
        // silently fast.
        let verify_backend = backend.uncached().unwrap_or_else(|| backend.clone());
        // Counter, not just a flag: a deep run that verified nothing and
        // a deep run that verified everything are otherwise
        // indistinguishable in the outcome, which is exactly the
        // ambiguity that made a 1.5s "deep" sweep over 2022 chunks look
        // plausible.
        let mut verified_count = 0u64;
        if deep {
            tracing::info!(
                target: "oxicloud::consistency",
                event = "backend_consistency.deep_mode_active",
                run_id = %store.run_id(),
                cached_read_bypassed = backend.uncached().is_some(),
                "deep mode: re-reading + re-hashing every matched blob (bit-rot detection)"
            );
        }

        // Cursor = opaque backend continuation token, UTF-8-encoded.
        // Each backend defines its own format (local = shard/hash,
        // S3 = ListObjectsV2 continuation token, Azure = list
        // marker); the tenant just passes it through.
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

        let mut finding_count = 0u64;

        // What the deletion queue already holds, hash → is it parked.
        //
        // Without this the severity of an orphan depended on whether THIS
        // run enqueued it, not on whether it was already queued — so a
        // discovery-only re-run before the drain caught up reported
        // in-flight work as an unhandled `orphan_blob` at `inconsistent`.
        // That is what sends an operator looking for more jobs to run, and
        // it is the same "re-announce a standing problem" shape the
        // alerting diff exists to prevent.
        //
        // Loaded once rather than probed per orphan: the queue is drained
        // every 300 s so its depth is normally zero, and one query beats a
        // round trip per orphan on a bucket walk. The race is benign in
        // both directions — an entry drained mid-walk means we stay quiet
        // about an object that no longer exists, and one enqueued mid-walk
        // by someone else is merely reported as fresh.
        let queued_for_reclaim: std::collections::HashMap<String, bool> =
            match sqlx::query_as::<_, (String, bool)>(
                "SELECT hash, parked_at IS NOT NULL
               FROM storage.pending_actions
              WHERE action = 'deletion'",
            )
            .fetch_all(self.pool.as_ref())
            .await
            {
                Ok(rows) => rows.into_iter().collect(),
                Err(e) => {
                    // Degrade to the old behaviour rather than failing the run:
                    // over-reporting an orphan is noise, and refusing to walk
                    // the backend because one bookkeeping query failed would
                    // lose the whole sweep.
                    tracing::warn!(
                        target: "oxicloud::consistency",
                        event = "backend_consistency.queue_snapshot_failed",
                        run_id = %store.run_id(),
                        error = %e,
                        "could not read the deletion queue; orphans already queued \
                         will be reported as if fresh"
                    );
                    std::collections::HashMap::new()
                }
            };
        let mut already_queued_count = 0u64;
        let mut parked_count = 0u64;
        let mut reported_unknowns = std::collections::HashSet::new();

        loop {
            // Cancel poll between batches.
            match store.status().await {
                Ok(RunStatus::CancelRequested) => {
                    tracing::info!(
                        target: "oxicloud::consistency",
                        event = "backend_consistency.cancelled",
                        run_id = %store.run_id(),
                        finding_count = finding_count,
                        "backend_consistency cancelled cooperatively, pausing"
                    );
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

            // Fetch next batch from the backend. `BlobListPage`
            // splits canonical blobs (checked for orphan) from
            // "unknown" entries (sidecar files, foreign namespaces —
            // emitted as informational notices).
            let page = match backend.list_blob_hashes(cursor.clone(), BATCH_SIZE).await {
                Ok(v) => v,
                Err(e) => {
                    // Fail loudly, first batch or not.
                    //
                    // A first-batch failure used to degrade to
                    // `probe_each_row` instead. That was written for
                    // backends which genuinely cannot enumerate, and none
                    // ship today — see the module docs for why the two it
                    // named do not apply. What was left reaching it was a
                    // transient error relabelled as a capability limit, on
                    // a run that then looked clean while having lost orphan
                    // coverage entirely.
                    //
                    // Whether the enumeration died on page 1 or page 900,
                    // the audit did not complete, and the operator needs to
                    // know that rather than read a green run.
                    // Transient (throttle, 5xx, connection reset) pauses at
                    // the cursor so a resume continues the sweep;
                    // everything else fails terminally. Losing a
                    // half-finished audit of a million-object bucket to a
                    // brief 503 is the case this distinction exists for —
                    // the retry decorator has already given up by the time
                    // the error arrives here.
                    return RunOutcome::from_domain_error(
                        cursor.as_ref().map(|s| s.as_bytes()),
                        &format!("backend enumeration failed on {}", backend.backend_type()),
                        &e,
                    );
                }
            };

            let grace_cutoff = Utc::now() - CREATE_GRACE;

            // Non-canonical files in the blob namespace — sidecars,
            // wrong extensions, foreign namespaces. Informational
            // only (severity `anomaly`, blue notice pill). Emitted
            // BEFORE the blob orphan probes so operators see them
            // grouped near the top of the findings list per batch.
            // Grace-window filter applies here too — a temp file
            // being written should not fire a notice.
            for unknown in &page.unknowns {
                // A later page may walk the same shard again.
                if reported_unknowns.contains(&unknown.path) {
                    continue;
                }
                if let Some(mtime) = unknown.mtime
                    && mtime > grace_cutoff
                {
                    continue;
                }
                reported_unknowns.insert(unknown.path.clone());
                finding_count += 1;
                record_or_log(
                    store,
                    BACKEND_CONSISTENCY_JOB_NAME,
                    "unknown_backend_file",
                    "anomaly",
                    None,
                    serde_json::json!({
                        "path":    unknown.path,
                        "mtime":   unknown.mtime.map(|t| t.to_rfc3339()),
                        "backend": backend.backend_type(),
                        "note":    "non-canonical file in blob namespace (sidecar / wrong extension); not managed by dedup",
                    }),
                )
                .await;
            }

            if page.blobs.is_empty() {
                if page.next_cursor.is_some() {
                    return RunOutcome::Failed {
                        message: format!(
                            "backend enumeration on {} returned a page without a blob before \
                             its end; it cannot be compared with the registry",
                            backend.backend_type()
                        ),
                    };
                }
                let rows = match self.rows_without_any_blob(backend.as_ref(), &cursor).await {
                    Ok(rows) => rows,
                    Err(outcome) => return outcome,
                };
                let idle_entry = match &probed_storage {
                    Some(name) if cursor.is_none() => !self.is_active_entry(name).await,
                    _ => false,
                };
                match empty_listing(rows, idle_entry) {
                    EmptyListing::Continue => {}
                    EmptyListing::IdleEntry => {
                        tracing::info!(
                            target: "oxicloud::consistency",
                            event = "backend_consistency.entry_empty",
                            run_id = %store.run_id(),
                            registry_rows = rows,
                            "the audited entry is not the active one and holds no blob; \
                             registry rows were not compared"
                        );
                        return RunOutcome::completed_with(serde_json::json!({
                            "deep":          deep,
                            "verified":      0,
                            "backend":       backend.backend_type(),
                            "storage_entry": audited_entry,
                            "scoped":        true,
                            "entry_empty":   true,
                            "registry_rows_not_compared": rows,
                        }));
                    }
                    EmptyListing::Suspicious => {
                        return RunOutcome::Failed {
                            message: format!(
                                "the {} backend lists no blob at all, but storage.blobs has \
                                 {rows} rows. Check that the storage is mounted and that the \
                                 entry names the right directory or bucket. If it does, all of \
                                 these blobs are lost",
                                backend.backend_type()
                            ),
                        };
                    }
                }
            }

            // ── Merge-join, not a one-sided probe ────────────────
            //
            // Both sides are ordered by hash ascending — the backend by
            // contract (`BlobStorageBackend::list_blob_hashes`), the DB by
            // `ORDER BY hash` — so one pass yields BOTH deltas instead of
            // one:
            //
            //   * present on the backend, absent from the DB → `orphan_blob`
            //   * present in the DB, absent from the backend →
            //     `blob_missing_from_backend` (data loss, not overhead)
            //
            // The old form probed `WHERE hash = ANY($1)` over the backend
            // page, so it could only ever see the first kind: a row whose
            // bytes are gone never appears in a backend listing and was
            // invisible here by construction.
            //
            // Ordering is the whole premise, so it is worth being explicit
            // about why the two agree. Hashes are lowercase BLAKE3 hex of
            // fixed length, and over `[0-9a-f]` the database collation and
            // byte order rank identically (digits before letters in both,
            // no case folding to disagree about). A hash column that ever
            // admitted uppercase or variable length would break this
            // silently, in both directions.
            let db_hashes: Vec<String> = match sqlx::query_as::<_, (String,)>(
                r#"SELECT hash FROM storage.blobs
                    WHERE ($1::text IS NULL OR hash > $1)
                    ORDER BY hash
                    LIMIT $2"#,
            )
            .bind(cursor.as_deref())
            .bind(BATCH_SIZE as i64)
            .fetch_all(self.pool.as_ref())
            .await
            {
                Ok(rows) => rows.into_iter().map(|(h,)| h).collect(),
                Err(e) => {
                    return RunOutcome::Failed {
                        message: format!("db page: {e}"),
                    };
                }
            };

            let backend_done = page.next_cursor.is_none();
            let db_done = db_hashes.len() < BATCH_SIZE;
            let horizon = horizon(
                page.blobs.last().map(|e| e.hash.as_str()),
                backend_done,
                db_hashes.last().map(|s| s.as_str()),
                db_done,
            );
            let in_range = |h: &str| horizon.is_none_or(|limit| h <= limit);

            let mut bi = page.blobs.iter().peekable();
            let mut di = db_hashes.iter().peekable();
            // Highest hash fully handled in THIS batch — findings
            // recorded, bytes verified if deep. A mid-batch pause resumes
            // here, so it must only advance once an arm is finished with
            // its item, never on entry.
            let mut settled: Option<String> = None;
            loop {
                match (bi.peek(), di.peek()) {
                    // Present on both sides. Shallow: nothing to say — the
                    // key exists where the registry claims. Deep: the key
                    // matching says nothing about the bytes behind it, so
                    // read them back and re-hash.
                    //
                    // Guarded by `in_range` so a pair past the horizon is
                    // not read twice — the cursor stops at the horizon, so
                    // that pair comes round again next batch and is
                    // verified then.
                    (Some(b), Some(d)) if b.hash == **d => {
                        if deep && in_range(&b.hash) {
                            // Cancel poll INSIDE the verify loop, because
                            // the per-batch poll bounds latency by one
                            // batch — ~63 s of remote reads in deep mode,
                            // a minute of an apparently ignored Cancel on
                            // a run that may last hours.
                            //
                            // Pauses at `settled`, the last pair fully
                            // handled, NOT at the batch's start cursor.
                            // The merge-join walks both sides in
                            // ascending hash order, so everything at or
                            // below `settled` has had its findings
                            // recorded and its bytes verified — resuming
                            // there re-does one pair, not five hundred.
                            //
                            // The batch-start cursor would have been
                            // correct but wasteful: in the FIRST batch it
                            // is empty, so a pause 27 s into a 63 s batch
                            // threw away the whole scan.
                            if verified_count.is_multiple_of(DEEP_CANCEL_POLL_EVERY)
                                && matches!(store.status().await, Ok(RunStatus::CancelRequested))
                            {
                                let resume_at = settled.clone().or_else(|| cursor.clone());
                                tracing::info!(
                                    target: "oxicloud::consistency",
                                    event = "backend_consistency.cancelled_mid_verify",
                                    run_id = %store.run_id(),
                                    verified = verified_count,
                                    resume_at = resume_at.as_deref().unwrap_or("<start>"),
                                    "deep verify cancelled mid-batch, pausing at the last settled hash"
                                );
                                // Checkpoint so the cursor survives even
                                // if the engine's Paused write races a
                                // restart; `scanned_count` is already
                                // counted per batch, so add nothing here.
                                let bytes = resume_at
                                    .as_ref()
                                    .map(|s| s.as_bytes().to_vec())
                                    .unwrap_or_default();
                                if let Err(e) = store.checkpoint(bytes.clone(), 0).await {
                                    tracing::warn!(
                                        target: "oxicloud::consistency",
                                        event = "backend_consistency.pause_checkpoint_failed",
                                        run_id = %store.run_id(),
                                        error = %e,
                                        "could not persist the mid-batch cursor; resume will \
                                         restart from the previous batch"
                                    );
                                }
                                return RunOutcome::Paused { cursor: bytes };
                            }
                            verified_count += 1;
                            match self
                                .verify_bytes(store, verify_backend.as_ref(), &b.hash)
                                .await
                            {
                                VerifyOutcome::Clean => {}
                                VerifyOutcome::Finding => finding_count += 1,
                                // Pause at the PREVIOUS settled hash, not this
                                // one: this blob was never concluded about, so the
                                // resumed run must re-verify it rather than skip it.
                                VerifyOutcome::Transient(e) => {
                                    return RunOutcome::from_domain_error(
                                        settled.as_ref().map(|h| h.as_bytes()),
                                        "deep verify read",
                                        &e,
                                    );
                                }
                            }
                        }
                        settled = Some(b.hash.clone());
                        bi.next();
                        di.next();
                    }
                    // Backend-only: bytes with no registry row.
                    (Some(b), d_opt)
                        if d_opt.is_none_or(|d| b.hash.as_str() < d.as_str())
                            && in_range(&b.hash) =>
                    {
                        // Grace window: the write path is
                        // durability-before-visibility, so bytes exist
                        // briefly before their row does. Without this every
                        // in-flight upload reads as an orphan.
                        if !matches!(b.mtime, Some(m) if m > grace_cutoff) {
                            // Under `?repair=true`, hand the orphan to the
                            // deletion queue instead of only naming it.
                            //
                            // Queue rather than unlink here, deliberately. This
                            // scan holds a stale listing — the enumeration
                            // started before the comparison reached this hash —
                            // so deleting from inside it would act on a view of
                            // the world that may already be wrong. The drain
                            // re-verifies under a row lock immediately before its
                            // unlink, so routing through it means an object that
                            // became referenced in the meantime is never deleted;
                            // its queued intent is discarded instead.
                            //
                            // It also means repair inherits the retry, backoff
                            // and parking the queue already provides, rather than
                            // being one more best-effort delete of the kind this
                            // whole plan exists to remove.
                            // Already in the queue? Then this is work in
                            // flight, not an undiscovered orphan, and the
                            // answer does not depend on whether this run is
                            // repairing.
                            //
                            // `Some(true)` is the case worth keeping loud: the
                            // drain exhausted its attempts and parked the
                            // entry, so nothing will retry it automatically.
                            // Folding that in with the healthy in-flight ones
                            // would silence the only orphan that actually
                            // needs a human.
                            match queued_for_reclaim.get(&b.hash) {
                                Some(true) => {
                                    parked_count += 1;
                                    finding_count += 1;
                                    record_or_log(
                                        store,
                                        BACKEND_CONSISTENCY_JOB_NAME,
                                        "orphan_blob_reclaim_parked",
                                        "inconsistent",
                                        None,
                                        serde_json::json!({
                                            "hash":    b.hash,
                                            "backend": backend.backend_type(),
                                            "note": "queued for reclaim but PARKED — the drain \
                                                     exhausted its attempts and will not retry \
                                                     automatically. See storage.pending_actions \
                                                     .last_error, then un-park once the cause \
                                                     is fixed.",
                                        }),
                                    )
                                    .await;
                                    settled = Some(b.hash.clone());
                                    bi.next();
                                    continue;
                                }
                                Some(false) => {
                                    // Queued and still being retried. Not a
                                    // finding: `backend_reclaim` drains every
                                    // 300 s and re-verifies under a row lock
                                    // before unlinking. Counted so the run
                                    // still accounts for it.
                                    already_queued_count += 1;
                                    settled = Some(b.hash.clone());
                                    bi.next();
                                    continue;
                                }
                                None => {}
                            }

                            finding_count += 1;
                            let queued = if repair {
                                match sqlx::query(
                                    "INSERT INTO storage.pending_actions
                                         (hash, action, object, size_bytes, entry_name)
                                     VALUES ($1, 'deletion', 'blob', $2, $3)
                                     ON CONFLICT (hash, action) DO NOTHING",
                                )
                                .bind(&b.hash)
                                // 0, because the enumeration does not carry sizes
                                // and asking the backend per orphan would add a
                                // round trip to a scan that may be walking
                                // millions of keys. `size_bytes` only feeds the
                                // backlog's "reclaimable space" figure, so it
                                // under-reports for queue rows from this path
                                // rather than costing anything.
                                .bind(0_i64)
                                // The audited entry, which for `?storage=<name>`
                                // is NOT the active backend — recording it is the
                                // only way the drain could ever tell them apart.
                                .bind(args.get_str("storage"))
                                .execute(self.pool.as_ref())
                                .await
                                {
                                    Ok(_) => true,
                                    Err(e) => {
                                        tracing::warn!(
                                            "backend_consistency: failed to queue orphan {} \
                                             for reclaim: {e}",
                                            &b.hash[..b.hash.len().min(12)],
                                        );
                                        false
                                    }
                                }
                            } else {
                                false
                            };
                            record_or_log(
                                store,
                                BACKEND_CONSISTENCY_JOB_NAME,
                                // Distinct kind when queued, so the findings
                                // drawer distinguishes "found and handed to the
                                // drain" from "found, nothing done" — and severity
                                // `info` for the former, matching the
                                // `refcount_repaired` convention that a handled
                                // finding is not an anomaly.
                                if queued {
                                    "orphan_blob_queued"
                                } else {
                                    "orphan_blob"
                                },
                                if queued { "info" } else { "inconsistent" },
                                None,
                                serde_json::json!({
                                    "hash":    b.hash,
                                    "mtime":   b.mtime.map(|t| t.to_rfc3339()),
                                    "backend": backend.backend_type(),
                                    "queued_for_reclaim": queued,
                                }),
                            )
                            .await;
                        }
                        settled = Some(b.hash.clone());
                        bi.next();
                    }
                    // DB-only: a row whose bytes are gone. Severity is
                    // `data_loss`, not `inconsistent` — an orphan wastes
                    // space, this loses a file.
                    (b_opt, Some(d))
                        if b_opt.is_none_or(|b| d.as_str() < b.hash.as_str()) && in_range(d) =>
                    {
                        finding_count += 1;
                        record_or_log(
                            store,
                            BACKEND_CONSISTENCY_JOB_NAME,
                            "blob_missing_from_backend",
                            "data_loss",
                            None,
                            serde_json::json!({
                                "hash":    d,
                                "backend": backend.backend_type(),
                                "note":    "registry row with no bytes on the backend",
                            }),
                        )
                        .await;
                        settled = Some((*d).clone());
                        di.next();
                    }
                    // Past the horizon on both sides, or both exhausted.
                    _ => break,
                }
            }

            // Advance to the horizon, not the backend's own cursor.
            //
            // One hash serves both sides: they share an ordering, so "resume
            // after H" means `start_after(H)` on the backend and
            // `WHERE hash > H` in the DB. Advancing past the horizon would
            // skip the un-judged tail of whichever side reached further.
            //
            // Scanned count covers blobs and unknowns, since both were
            // walked.
            let batch_len = (page.blobs.len() + page.unknowns.len()) as u64;
            let exhausted = backend_done && db_done;
            cursor = if exhausted {
                None
            } else {
                horizon.map(|h| h.to_string())
            };

            let cursor_bytes = cursor
                .as_ref()
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            if let Err(e) = store.checkpoint(cursor_bytes, batch_len).await {
                return RunOutcome::Failed {
                    message: format!("checkpoint: {e}"),
                };
            }

            // Both sides drained → the sweep is complete.
            if cursor.is_none() {
                tracing::info!(
                    target: "oxicloud::consistency",
                    event = "backend_consistency.completed",
                    run_id = %store.run_id(),
                    finding_count = finding_count,
                    verified = verified_count,
                    "backend_consistency completed with {} finding(s)",
                    finding_count
                );
                // `verified` is reported on EVERY run, zero included:
                // absent-vs-zero is exactly the distinction an operator
                // needs, and omitting it on a shallow run would make
                // "deep verified nothing" look like "this was shallow".
                return RunOutcome::completed_with(serde_json::json!({
                    "deep":          deep,
                    "verified":      verified_count,
                    "backend":       backend.backend_type(),
                    "storage_entry": audited_entry,
                    "scoped":        probed_storage.is_some(),
                    // Orphans the deletion queue already held. Reported even
                    // when zero: "none were already queued" and "the queue
                    // could not be read" are different facts, and the warn
                    // on the snapshot failure is the only other trace of the
                    // latter.
                    "already_queued": already_queued_count,
                    // Queued but PARKED — the drain gave up on these. Each is
                    // also a finding, because nothing retries them until a
                    // human intervenes.
                    "reclaim_parked": parked_count,
                }));
            }
        }
    }
}

/// Up to which hash a pair of pages can be judged; `None` means all of it.
///
/// Beyond the last hash of a side that has more pages, a hash missing there may
/// be on its next page. A finished side sets no limit: it has nothing more.
fn horizon<'a>(
    backend_last: Option<&'a str>,
    backend_done: bool,
    db_last: Option<&'a str>,
    db_done: bool,
) -> Option<&'a str> {
    match (backend_done, db_done) {
        (true, true) => None,
        (true, false) => db_last,
        (false, true) => backend_last,
        (false, false) => backend_last.min(db_last),
    }
}

/// What an audit makes of a backend that lists no blob at all.
#[derive(Debug, PartialEq)]
enum EmptyListing {
    /// Not empty, or the registry has no rows either.
    Continue,
    /// `?storage=` names an entry the instance does not run on, such as a fresh
    /// migration target. Empty is legitimate there.
    IdleEntry,
    /// A lost mount, a wrong bucket or real loss of everything: the listing
    /// cannot tell. One `data_loss` finding per blob would outlive a mount that
    /// comes back, so the run fails once and names the causes.
    Suspicious,
}

fn empty_listing(rows: i64, idle_entry: bool) -> EmptyListing {
    match (rows, idle_entry) {
        (0, _) => EmptyListing::Continue,
        (_, true) => EmptyListing::IdleEntry,
        (_, false) => EmptyListing::Suspicious,
    }
}

impl BackendConsistencyCheck {
    /// Number of registry rows if the backend holds no blob at all, else 0.
    async fn rows_without_any_blob(
        &self,
        backend: &dyn BlobStorageBackend,
        cursor: &Option<String>,
    ) -> Result<i64, RunOutcome> {
        // Behind a cursor an empty page is the normal end, unless the storage
        // went away since.
        if cursor.is_some() {
            match backend.list_blob_hashes(None, 1).await {
                Ok(first) if first.blobs.is_empty() => {}
                Ok(_) => return Ok(0),
                Err(e) => {
                    return Err(RunOutcome::from_domain_error(
                        cursor.as_ref().map(|c| c.as_bytes()),
                        "backend enumeration re-check",
                        &e,
                    ));
                }
            }
        }
        sqlx::query_scalar("SELECT COUNT(*) FROM storage.blobs")
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| RunOutcome::Failed {
                message: format!("count registry rows: {e}"),
            })
    }

    /// Whether `name` is the entry the instance runs on. `true` when that
    /// cannot be read: an empty listing then fails the run instead of passing.
    async fn is_active_entry(&self, name: &str) -> bool {
        use crate::infrastructure::services::entry_backend::{ActiveEntry, resolve_active_entry};
        match resolve_active_entry(self.pool.as_ref(), &self.storage_entries).await {
            Ok(ActiveEntry::Explicit(entry)) => entry.name == name,
            // Boot falls back to the first entry.
            Ok(ActiveEntry::Unset) => self.storage_entries.first().is_none_or(|e| e.name == name),
            Err(_) => true,
        }
    }

    /// Deep-mode per-blob verification. Reads the blob back, re-hashes it,
    /// and records what it finds. Returns the number of findings recorded
    /// (0 or 1) so the caller's counter stays the single tally.
    ///
    /// Moved here from `blobs_consistency` along with the rest of the
    /// backend-touching work: the merge-join already holds a verified
    /// key pair, which is exactly the set worth reading.
    async fn verify_bytes(
        &self,
        store: &dyn JobStore,
        backend: &dyn BlobStorageBackend,
        hash: &str,
    ) -> VerifyOutcome {
        // Re-read once before concluding anything.
        //
        // A mid-body failure escapes every retry decorator — `get_blob_stream`
        // retries OPENING the stream, and the error arrives while consuming the
        // body — so without this a single dropped connection is indistinguishable
        // from corruption. A second read settles it: a truncated object fails
        // identically, a transport blip does not. One extra read on the rare
        // failure, against a job that already reads every object.
        let mut outcome = recompute_hash(backend, hash).await;
        if outcome.is_err() {
            tracing::debug!(
                target: "oxicloud::consistency",
                hash = %hash,
                "deep verify failed; re-reading once before concluding"
            );
            outcome = recompute_hash(backend, hash).await;
        }

        match outcome {
            // The bytes still hash to the key they are filed under.
            Ok(computed) if computed == hash => VerifyOutcome::Clean,
            // Silent bit-rot. `computed_hash` is reported rather than a
            // bare "mismatch" because the value is diagnostic: a one-bit
            // flip, a truncation and a whole-object swap leave distinct
            // signatures.
            Ok(computed) => {
                let affected = affected_files(self.pool.as_ref(), hash).await;
                record_or_log(
                    store,
                    BACKEND_CONSISTENCY_JOB_NAME,
                    "blob_corrupted",
                    "data_loss",
                    None,
                    serde_json::json!({
                        "hash":           hash,
                        "computed_hash":  computed,
                        "backend":        backend.backend_type(),
                        "affected_files": affected,
                    }),
                )
                .await;
                VerifyOutcome::Finding
            }
            // Transient after a retry: the backend is degraded, not this object.
            // Hand it back so the run PAUSES at its cursor instead of recording
            // `data_loss` — and pause before writing anything, or the finding
            // outlives the outage that caused it with nothing to retract it.
            //
            // Every later read would fail too, so continuing would emit one
            // finding per remaining object.
            Err(e) if e.is_transient() => {
                tracing::warn!(
                    target: "oxicloud::consistency",
                    event = "backend_consistency.read_transient",
                    run_id = %store.run_id(),
                    hash = %hash,
                    error = %e,
                    "⏸️ blob read failed transiently after a retry — pausing the run"
                );
                VerifyOutcome::Transient(e)
            }
            // Bytes are there by key but cannot be read at all: decrypt
            // failure (missing key), permissions. Same impact as corruption
            // from a file's point of view — the content is inaccessible — but a
            // different remedy, which is why it is a separate kind rather than
            // folded into `blob_corrupted`. Operators triage on `error`.
            Err(e) => {
                let affected = affected_files(self.pool.as_ref(), hash).await;
                record_or_log(
                    store,
                    BACKEND_CONSISTENCY_JOB_NAME,
                    "blob_unreadable",
                    "data_loss",
                    None,
                    serde_json::json!({
                        "hash":           hash,
                        "backend":        backend.backend_type(),
                        "affected_files": affected,
                        "error":          e.to_string(),
                        // The chain, not just the outermost message — the cause
                        // is what distinguishes a missing key from a permissions
                        // problem, and triage starts here.
                        "error_chain":    crate::infrastructure::services::blob_diagnostics::error_chain(&e),
                    }),
                )
                .await;
                tracing::warn!(
                    target: "oxicloud::consistency",
                    event = "backend_consistency.blob_unreadable",
                    run_id = %store.run_id(),
                    hash = %hash,
                    error = %e,
                    "🚨 blob unreadable in deep mode — recorded finding, continuing"
                );
                VerifyOutcome::Finding
            }
        }
    }
}

/// What a deep verify concluded about one blob.
///
/// Richer than a finding count because a transient failure must reach the caller
/// as a decision — pause the run — rather than as a number it adds up.
enum VerifyOutcome {
    /// Bytes read and hashed to their key.
    Clean,
    /// A finding was recorded; keep scanning.
    Finding,
    /// Still transient after a retry — the backend is degraded. The caller
    /// pauses; nothing was recorded.
    Transient(DomainError),
}

/// Deep-mode helper — read the blob from the backend and recompute its
/// BLAKE3 hash. Returns the recomputed hex string; callers compare it
/// against the expected hash themselves. Returning the actual hash (not
/// a bool) lets the finding surface WHAT the bytes now hash to, which is
/// diagnostic gold: a one-bit flip has a very different signature from a
/// chunk-boundary corruption or a truncated read. `Err(_)` on any
/// backend-side error — the caller records that as `blob_unreadable`
/// rather than as corruption.
async fn recompute_hash(
    backend: &dyn BlobStorageBackend,
    expected_hash: &str,
) -> Result<String, crate::common::errors::DomainError> {
    use crate::common::errors::DomainError;
    use futures::StreamExt;

    let mut stream = backend.get_blob_stream(expected_hash).await?;
    let mut hasher = blake3::Hasher::new();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            DomainError::internal_error("BackendConsistency", format!("stream read: {e}"))
        })?;
        hasher.update(&bytes);
    }

    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod horizon_tests {
    use super::{EmptyListing, empty_listing, horizon};

    // The larger of the two last hashes was the limit once one side was done,
    // so rows and objects on the other side's next page were judged missing.
    #[test]
    fn the_unfinished_side_sets_the_limit() {
        assert_eq!(horizon(Some("f"), true, Some("5"), false), Some("5"));
        assert_eq!(horizon(Some("5"), false, Some("f"), true), Some("5"));
        // The other way round the finished side has simply nothing beyond.
        assert_eq!(horizon(Some("5"), true, Some("f"), false), Some("f"));
        assert_eq!(horizon(Some("f"), false, Some("5"), true), Some("f"));
        assert_eq!(horizon(None, true, Some("5"), false), Some("5"));
        assert_eq!(horizon(Some("5"), false, None, true), Some("5"));
    }

    #[test]
    fn two_unfinished_sides_meet_at_the_smaller_hash() {
        assert_eq!(horizon(Some("5"), false, Some("f"), false), Some("5"));
        assert_eq!(horizon(Some("f"), false, Some("5"), false), Some("5"));
        // Both pages end at the same hash.
        assert_eq!(horizon(Some("5"), false, Some("5"), false), Some("5"));
    }

    #[test]
    fn two_finished_sides_have_no_limit() {
        assert_eq!(horizon(Some("5"), true, Some("f"), true), None);
        assert_eq!(horizon(None, true, None, true), None);
    }

    #[test]
    fn an_empty_backend_is_only_suspicious_where_rows_expect_blobs() {
        assert_eq!(empty_listing(0, false), EmptyListing::Continue);
        assert_eq!(empty_listing(0, true), EmptyListing::Continue);
        assert_eq!(empty_listing(3, true), EmptyListing::IdleEntry);
        assert_eq!(empty_listing(3, false), EmptyListing::Suspicious);
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code, unused_imports)]
mod horizon_integration_tests {
    use super::*;
    use crate::common::config::{NamedStorageEntry, StorageBackendType};
    use crate::infrastructure::scheduler::{JobParamValue, OpenedRun, PgJobStoreProvider};
    use crate::infrastructure::services::backend_reclaim_service::{BackendReclaim, Settled};
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use std::path::Path;

    /// More than two pages.
    const N: usize = 2 * BATCH_SIZE + 100;

    /// Ascending, and before every real hash of the shared database.
    fn hashes(tag: &str) -> Vec<String> {
        (0..N).map(|i| format!("0000{tag:0>56}{i:04x}")).collect()
    }

    /// Older than the grace window.
    fn write_object(root: &Path, hash: &str) {
        let shard = root.join(".blobs").join(&hash[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        let file = std::fs::File::create(shard.join(format!("{hash}.blob"))).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
    }

    async fn clear(pool: &PgPool, hashes: &[String]) {
        for sql in [
            "DELETE FROM storage.pending_actions WHERE hash = ANY($1)",
            "DELETE FROM storage.blobs WHERE hash = ANY($1)",
        ] {
            sqlx::query(sql).bind(hashes).execute(pool).await.unwrap();
        }
    }

    async fn insert_rows(pool: &PgPool, hashes: &[String]) {
        sqlx::query("INSERT INTO storage.blobs (hash, size) SELECT h, 0 FROM UNNEST($1::text[]) h")
            .bind(hashes)
            .execute(pool)
            .await
            .unwrap();
    }

    /// An entry over the sweep's own root.
    fn entry(name: &str) -> NamedStorageEntry {
        NamedStorageEntry {
            name: name.to_string(),
            backend: StorageBackendType::Local,
            root_dir: None,
            s3: None,
            azure: None,
            encryption: None,
        }
    }

    /// Sweeps `root` with repair on; returns the outcome and `(kind, hash)` of
    /// the findings about `hashes`.
    async fn sweep(
        pool: &Arc<PgPool>,
        tag: &str,
        root: &Path,
        storage: Option<&str>,
        hashes: &[String],
    ) -> (RunOutcome, Vec<(String, String)>) {
        // Own job name: one run per name may be active in the shared database.
        let job = format!("test_horizon_{tag}");
        sqlx::query("DELETE FROM jobs.recoverable_runs WHERE job_name = $1")
            .bind(&job)
            .execute(pool.as_ref())
            .await
            .unwrap();
        let OpenedRun::Fresh { store } = PgJobStoreProvider::new(pool.clone())
            .open_or_start(&job, false)
            .await
            .unwrap()
        else {
            panic!("expected a fresh run");
        };
        let backend = Arc::new(LocalBlobBackend::new(root));
        let check = BackendConsistencyCheck::new(
            pool.clone(),
            backend,
            vec![entry("first"), entry("other")],
            root.to_path_buf(),
        );
        let args = JobRunArgs::new(
            [
                ("repair".to_string(), JobParamValue::Boolean(true)),
                (
                    "storage".to_string(),
                    JobParamValue::String(storage.map(str::to_string)),
                ),
            ]
            .into(),
        );
        let outcome = check.run_resumable(store.as_ref(), &args, None).await;
        let findings = sqlx::query_as(
            "SELECT kind, detail->>'hash' FROM jobs.run_findings
              WHERE run_id = $1 AND detail->>'hash' = ANY($2)",
        )
        .bind(store.run_id())
        .bind(hashes)
        .fetch_all(pool.as_ref())
        .await
        .unwrap();
        sqlx::query("DELETE FROM jobs.recoverable_runs WHERE job_name = $1")
            .bind(&job)
            .execute(pool.as_ref())
            .await
            .unwrap();
        (outcome, findings)
    }

    async fn test_pool() -> Arc<PgPool> {
        let url = crate::integration_test_support::test_db_url();
        Arc::new(PgPool::connect(&url).await.expect("connect to test DB"))
    }

    fn count(findings: &[(String, String)], kind: &str) -> usize {
        findings.iter().filter(|(k, _)| k == kind).count()
    }

    /// Few objects, many rows: a healthy object on a later page of rows was an
    /// orphan, queued for deletion, and the rows before it were never judged.
    #[tokio::test]
    async fn an_object_beyond_the_page_of_rows_is_no_orphan() {
        let pool = test_pool().await;
        let hashes = hashes("a1");
        clear(&pool, &hashes).await;
        let dir = tempfile::tempdir().unwrap();
        insert_rows(&pool, &hashes).await;
        let healthy = &hashes[N - 1];
        write_object(dir.path(), healthy);

        let (outcome, findings) = sweep(&pool, "rows", dir.path(), None, &hashes).await;
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM storage.pending_actions WHERE hash = $1")
                .bind(healthy)
                .fetch_one(pool.as_ref())
                .await
                .unwrap();
        clear(&pool, &hashes).await;

        assert!(
            matches!(outcome, RunOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert!(
            !findings.iter().any(|(_, h)| h == healthy),
            "healthy blob reported"
        );
        assert_eq!(queued, 0);
        assert_eq!(count(&findings, "blob_missing_from_backend"), N - 1);
        assert_eq!(findings.len(), N - 1);
    }

    /// Few rows, many objects: a healthy row on a later page of objects was
    /// reported as data loss, and the orphans before it were skipped.
    #[tokio::test]
    async fn a_row_beyond_the_page_of_objects_is_not_lost() {
        let pool = test_pool().await;
        let hashes = hashes("b2");
        clear(&pool, &hashes).await;
        let dir = tempfile::tempdir().unwrap();
        for hash in &hashes {
            write_object(dir.path(), hash);
        }
        let healthy = &hashes[N - 1];
        insert_rows(&pool, std::slice::from_ref(healthy)).await;

        let (outcome, findings) = sweep(&pool, "objects", dir.path(), None, &hashes).await;
        clear(&pool, &hashes).await;

        assert!(
            matches!(outcome, RunOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert!(
            !findings.iter().any(|(_, h)| h == healthy),
            "healthy row reported"
        );
        assert_eq!(count(&findings, "orphan_blob_queued"), N - 1);
        assert_eq!(findings.len(), N - 1);
    }

    /// An unmounted disk lists nothing. That was a clean, completed run.
    #[tokio::test]
    async fn an_empty_backend_with_rows_fails_without_judging_them() {
        let pool = test_pool().await;
        let hashes = hashes("c3");
        clear(&pool, &hashes).await;
        let dir = tempfile::tempdir().unwrap();
        insert_rows(&pool, &hashes[..1]).await;

        let (outcome, findings) = sweep(&pool, "empty", dir.path(), None, &hashes).await;
        clear(&pool, &hashes).await;

        match outcome {
            RunOutcome::Failed { message } => assert!(message.contains("mounted"), "{message}"),
            other => panic!("an empty backend must not pass, got {other:?}"),
        }
        assert!(findings.is_empty(), "{findings:?}");
    }

    /// A fresh migration target is empty for a good reason, the active entry is
    /// not, even when it is audited by name.
    #[tokio::test]
    async fn an_empty_entry_fails_only_when_it_is_the_active_one() {
        let pool = test_pool().await;
        let hashes = hashes("e5");
        clear(&pool, &hashes).await;
        let dir = tempfile::tempdir().unwrap();
        insert_rows(&pool, &hashes[..1]).await;

        // No active entry is stored, so the first one is active.
        let (idle, idle_findings) = sweep(&pool, "idle", dir.path(), Some("other"), &hashes).await;
        let (active, _) = sweep(&pool, "active", dir.path(), Some("first"), &hashes).await;
        clear(&pool, &hashes).await;

        let RunOutcome::Completed { extra_stats } = idle else {
            panic!("an idle entry may be empty, got {idle:?}");
        };
        assert_eq!(extra_stats["entry_empty"], true);
        assert!(extra_stats["registry_rows_not_compared"].as_i64() >= Some(1));
        assert!(idle_findings.is_empty(), "{idle_findings:?}");
        assert!(matches!(active, RunOutcome::Failed { .. }), "{active:?}");
    }

    /// The second line of defence: a wrong deletion intent for a blob that is
    /// still referenced is dropped, and the object stays.
    #[tokio::test]
    async fn reclaim_keeps_an_object_that_is_still_referenced() {
        let pool = test_pool().await;
        let hashes = &hashes("d4")[..2];
        clear(&pool, hashes).await;
        let dir = tempfile::tempdir().unwrap();
        insert_rows(&pool, &hashes[..1]).await;
        for hash in hashes {
            write_object(dir.path(), hash);
            sqlx::query(
                "INSERT INTO storage.pending_actions (hash, action, object, size_bytes)
                 VALUES ($1, 'deletion', 'blob', 0)",
            )
            .bind(hash)
            .execute(pool.as_ref())
            .await
            .unwrap();
        }
        let backend = Arc::new(LocalBlobBackend::new(dir.path()));
        let reclaim = BackendReclaim::new(pool.clone(), backend.clone());
        let referenced = reclaim.settle_one(&hashes[0], None).await;
        let orphan = reclaim.settle_one(&hashes[1], None).await;
        clear(&pool, hashes).await;

        assert!(matches!(referenced, Settled::Cancelled));
        assert!(backend.blob_exists(&hashes[0]).await.unwrap());
        // Control: the same intent on an unreferenced object does delete.
        assert!(matches!(orphan, Settled::Reclaimed { .. }));
        assert!(!backend.blob_exists(&hashes[1]).await.unwrap());
    }
}
