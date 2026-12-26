//! `BlobHandler` — reading and writing file content by hash.
//!
//! **This is the one way to touch file content.** Every service that
//! needs bytes goes through here rather than taking an
//! `Arc<dyn BlobStorageBackend>` of its own — see `src/AGENTS.md`. That
//! is what the name is for: it was `DedupService` until 2026-10-04, which
//! narrated *how* it works rather than *what it is*, and new service
//! authors read "dedup" and did not realise this was the read path they
//! were supposed to use.
//!
//! Deduplication is one internal strategy, alongside CDC chunking,
//! ref-counting and GC — all documented below, and all still called
//! "dedup" where that is what they mean.
//!
//! ## Content-addressable storage with CDC deduplication (PostgreSQL-backed)
//!
//! Implements sub-file deduplication using FastCDC (content-defined chunking).
//! Files are split into variable-size chunks (64 KB – 1 MB, avg 256 KB)
//! using the FastCDC 2020 algorithm. Each chunk is BLAKE3-hashed and stored
//! independently in the blob backend. A *manifest* in PostgreSQL maps the
//! whole-file hash to the ordered list of chunk hashes that compose it.
//!
//! Architecture:
//! ```text
//! ┌─────────────────┐     ┌─────────────────────┐     ┌─────────────┐
//! │ storage.files   │────▶│ chunk_manifests      │────▶│ storage.blobs│──▶ Blob Store
//! │ (references)    │     │ (file→[chunk_hashes])│     │ (chunks)     │
//! └─────────────────┘     └─────────────────────┘     └─────────────┘
//! ```
//!
//! **Backward compatibility**: files uploaded before CDC (legacy whole-file
//! blobs in `storage.blobs`) are served transparently — when no manifest
//! row exists for a hash, the service falls back to direct blob reads.
//!
//! ## `LEGACY-WHOLE-FILE-BLOB` — the tag, and what it is for
//!
//! Those fallbacks are tagged with that string so the whole set can be found
//! with one grep. They exist only for content written before CDC chunking:
//! `store_from_stream` always writes a manifest, so nothing on a current build
//! can create a new whole-file blob.
//!
//! **The removal criterion is a number, not a judgement call:** once
//! `backend_rechunk` reports zero legacy blobs, no input reaches any tagged
//! branch and every one of them can go. That is the whole reason the
//! conversion was promoted from a detached boot task to a job — "is it safe to
//! delete these?" needs an answer an operator can read off the admin panel,
//! not one inferred from boot logs.
//!
//! Until then they are load-bearing: a blob the sweep has not reached yet is
//! still served through them, which is what makes the migration safe to run
//! incrementally. Delete them as one change, with the count in the commit
//! message. See `docs/plan/storage-consistency.md` §1.
//!
//! **Single-pass streaming ingest** (store_from_stream):
//!   1. FastCDC boundaries, per-chunk BLAKE3 and the whole-file BLAKE3 are
//!      all computed WHILE the bytes arrive — no spool file, no mmap
//!      re-read. Peak RAM stays bounded (current chunk + one small batch).
//!   2. Per batch of distinct chunks, ONE `UPDATE … RETURNING` bumps
//!      ref_count on already-known chunks (pinning them against concurrent
//!      reclaim for the rest of the upload) and atomically classifies the
//!      rest as new — no check-then-bump TOCTOU window.
//!   3. Only *new* chunks are written to the blob backend (unsynced,
//!      bounded concurrency). Bytes the store already knows never touch
//!      disk — a full dedup hit performs zero content writes.
//!   4. At end of stream ONE batched fsync sweep makes the new chunks
//!      durable, then ONE batched INSERT registers them — durability
//!      before visibility.
//!   5. Single manifest INSERT (~few ms). An identical concurrent upload
//!      is resolved via ON CONFLICT: the loser releases its chunk
//!      references and turns into a dedup hit.
//!   6. PG connections are never held during disk I/O.
//!
//! Benefits:
//! - Each uploaded byte hits the disk at most ONCE (dedup hits: zero)
//! - Sub-file dedup: edited files share unchanged chunks
//! - ACID durability — crash-safe, zero orphaned index entries
//! - 60-80% storage reduction for versioned / edited files

use bytes::Bytes;
use futures::stream::{self, StreamExt};
use futures::{Stream, TryStreamExt};

use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::io::StreamReader;

use crate::application::ports::blob_lifecycle::BlobLifecycleHook;
use crate::application::ports::blob_reference_ports::{BlobReferenceRegistry, RefLevel};
use crate::application::ports::blob_storage_ports::{BlobStorageBackend, BlobStream};
use crate::application::ports::dedup_ports::{
    BlobMetadataDto, DedupPort, DedupResultDto, DedupStatsDto,
};
use crate::application::services::blob_lifecycle_service::BlobLifecycleService;
use crate::domain::errors::{DomainError, ErrorKind};

// ── CDC Constants ────────────────────────────────────────────────────────────

/// Minimum CDC chunk size (64 KB).
pub const CDC_MIN_CHUNK: usize = 65_536;
/// Average CDC chunk size (256 KB).
pub const CDC_AVG_CHUNK: usize = 262_144;
/// Maximum CDC chunk size (1 MB).
pub const CDC_MAX_CHUNK: usize = 1_048_576;

// ════════════════════════════════════════════════════════════════════════════
// ref_count audit log — attribution trail for ref_count changes
//
// Emitted at every semantic ref-count mutation site so an unexplained drift
// (`manifests_consistency` / `blobs_consistency` finding) can be traced back
// to its calling function within one log query. See
// `docs/plan/refcount-audit.md` for design rationale, retention model, and
// upgrade path to a DB-backed table if log retention proves insufficient.
//
// Enable at runtime with `RUST_LOG=oxicloud::refcount=info`. Off by default;
// info-level so a healthy prod deployment doesn't spam the log stream.
// ════════════════════════════════════════════════════════════════════════════

/// Table names the audit stream uses. Constants (not free strings) so grep
/// across a log stream matches a fixed vocabulary and a typo in a call site
/// fails to compile instead of silently drifting.
mod refcount_audit_table {
    pub const CHUNK_MANIFESTS: &str = "chunk_manifests";
    pub const BLOBS: &str = "blobs";
}

/// Source labels for the audit stream — one stable string per Rust function
/// that mutates a ref_count. Kept as a module so `grep source=` on the log
/// stream shows a fixed enumeration; a rename here is intentional, a rename
/// at a call site alone doesn't compile.
///
/// See `docs/plan/refcount-audit.md § Callsites to instrument` for the full
/// list. New callers add a new constant here; adding one string at the call
/// site alone is discouraged (breaks the "closed vocabulary" property).
mod refcount_audit_source {
    pub const STORE_FROM_STREAM_NEW_MANIFEST: &str = "store_from_stream.new_manifest";
    pub const BUMP_MANIFEST_IF_EXISTS: &str = "bump_manifest_if_exists";
    pub const ADOPT_CHUNK_LIST: &str = "adopt_chunk_list";
    pub const ADD_REFERENCE_MANIFEST: &str = "add_reference.manifest";
    pub const ADD_REFERENCE_LEGACY: &str = "add_reference.legacy";
    pub const REMOVE_MANIFEST_REFERENCE_DECREMENT: &str = "remove_manifest_reference.decrement";
    pub const REMOVE_MANIFEST_REFERENCE_DELETE: &str = "remove_manifest_reference.delete";
    pub const REMOVE_LEGACY_REFERENCE: &str = "remove_legacy_reference";
    pub const STORE_ATTACHED_BLOB_SAME_CONTENT_BALANCE: &str =
        "store_attached_blob.same_content_balance";
    pub const STORE_ATTACHED_BLOB_REPLACE_RELEASE: &str = "store_attached_blob.replace_release";
}

/// Outcome of [`BlobHandler::store_attached_blob_if_absent`]. Split
/// so the caller (`thumb_attached_import_service`) can bump its
/// `imported` vs `already` counters without a second query.
#[derive(Debug, Clone)]
pub enum AttachedBlobInsertOutcome {
    /// We won the atomic INSERT — the row now points at `hash`.
    Inserted { hash: String },
    /// A row already existed when the atomic INSERT ran (someone else
    /// won, or the migration was re-triggered). `existing_hash` is
    /// the row's current `blob_hash` as read moments after the DO
    /// NOTHING resolved — useful for the import service's
    /// verify-and-unlink readback.
    AlreadyPresent { existing_hash: String },
}

/// Emit a single audit line for a ref_count change. Called AFTER the SQL
/// UPDATE / INSERT / DELETE returns Ok, so a rolled-back transaction won't
/// leave a phantom log line (the SQL error path returns before this call).
///
/// `delta` is the signed change (`+1` on increment, `-1` on decrement,
/// `-old_count` when the row is deleted at its last reference — the
/// convention is "resulting ref_count is 0 for reads afterward").
///
/// The tracing span inherits request-scope context (request_id, caller_id
/// from auth middleware, job run id from scheduler) automatically, so
/// no explicit correlation-id plumbing is needed here.
#[inline]
fn audit_ref_count(table: &'static str, hash: &str, delta: i32, source: &'static str) {
    tracing::info!(
        target: "oxicloud::refcount",
        table,
        hash = %hash,
        delta,
        source,
        "ref_count {}", if delta >= 0 { "+" } else { "-" }
    );
}

// ── CDC helper types ─────────────────────────────────────────────────────────

/// Everything a streaming chunk ingest learned about its byte stream.
///
/// Produced by [`BlobHandler::ingest_chunks_from_stream`]. On success the
/// ingest session holds exactly ONE `storage.blobs.ref_count` reference per
/// *distinct* chunk hash; the caller must either attach those references to
/// a manifest or hand them back via `release_chunk_refs`.
struct ChunkIngestOutcome {
    /// BLAKE3 of the complete byte stream (the future manifest key).
    file_hash: String,
    /// Total bytes consumed from the stream.
    total_size: u64,
    /// Per-occurrence chunk hashes, in file order (the manifest layout).
    chunk_hashes: Vec<String>,
    /// Per-occurrence chunk sizes, in file order.
    chunk_sizes: Vec<u64>,
    /// How many distinct chunks were actually written to the backend.
    newly_written: usize,
}

impl ChunkIngestOutcome {
    /// Distinct chunk hashes — the set this ingest holds one reference on each.
    fn distinct_hashes(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.chunk_hashes
            .iter()
            .filter(|h| seen.insert(h.as_str()))
            .cloned()
            .collect()
    }
}

/// Compensation guard for an in-flight ingest session.
///
/// Tracks the two side effects a session accumulates before its chunks are
/// fully registered: ref_count pins taken on pre-existing chunks and freshly
/// written (still unregistered) chunk files. If the session future is dropped
/// mid-stream — a client disconnect aborts the whole handler future — the
/// guard spawns a rollback so pinned chunks don't leak references forever and
/// written files become GC-collectible rows instead of invisible orphans.
/// Whether the ingest loop overlaps batch settling with source reading
/// (default on). `OXICLOUD_INGEST_OVERLAP=0` restores the old inline
/// behaviour — kept as a bench/ops escape hatch.
fn ingest_overlap_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("OXICLOUD_INGEST_OVERLAP").map_or(true, |v| v != "0" && v != "false")
    })
}

/// Compensation ledger of one ingest session. Shared (`Arc<tokio::Mutex>`)
/// between the ingest loop and the overlapped batch-settle task: the settler
/// holds the lock for the whole batch and records progressively, so a
/// rollback (explicit or Drop-spawned) that acquires the lock is guaranteed
/// to observe every pin/write the in-flight settle made.
#[derive(Default)]
struct IngestState {
    /// Pre-existing chunks whose ref_count this session bumped (distinct).
    pinned: Vec<String>,
    /// Chunks written to the backend but not yet registered: (hash, size).
    written: Vec<(String, i64)>,
}

struct IngestGuard {
    pool: Arc<PgPool>,
    backend: Arc<dyn BlobStorageBackend>,
    state: Arc<tokio::sync::Mutex<IngestState>>,
    armed: bool,
}

impl IngestGuard {
    fn new(pool: Arc<PgPool>, backend: Arc<dyn BlobStorageBackend>) -> Self {
        Self {
            pool,
            backend,
            state: Arc::new(tokio::sync::Mutex::new(IngestState::default())),
            armed: true,
        }
    }

    /// The session's chunks are fully registered — references now belong to
    /// the caller, nothing to compensate.
    fn disarm(mut self) {
        self.armed = false;
    }

    /// Deterministic rollback for handled errors (awaited inline, unlike the
    /// spawned Drop path).
    async fn rollback(mut self) {
        self.armed = false;
        // Lock acquisition serializes after any in-flight batch settle, so
        // its pins/writes are visible here.
        let (pinned, written) = {
            let mut st = self.state.lock().await;
            (
                std::mem::take(&mut st.pinned),
                std::mem::take(&mut st.written),
            )
        };
        Self::run_rollback(self.pool.clone(), self.backend.clone(), pinned, written).await;
    }

    /// Release pins and surface written-but-unregistered chunk files to GC.
    ///
    /// Best-effort: every step logs instead of failing — the worst outcome of
    /// a failed rollback is a bounded ref_count over-count (storage leak),
    /// never data loss.
    async fn run_rollback(
        pool: Arc<PgPool>,
        backend: Arc<dyn BlobStorageBackend>,
        pinned: Vec<String>,
        written: Vec<(String, i64)>,
    ) {
        if !pinned.is_empty()
            && let Err(e) = sqlx::query(
                "UPDATE storage.blobs
                    SET ref_count   = GREATEST(ref_count - 1, 0),
                        orphaned_at = CASE WHEN GREATEST(ref_count - 1, 0) = 0 THEN now() ELSE orphaned_at END
                  WHERE hash = ANY($1)",
            )
            .bind(&pinned)
            .execute(pool.as_ref())
            .await
        {
            tracing::warn!(
                "Ingest rollback: failed to release {} chunk pins: {e}",
                pinned.len()
            );
        }

        if written.is_empty() {
            return;
        }
        // Durability first, then visibility at ref_count 0 so the existing GC
        // sweep can reclaim the bytes — a backend file with no PG row would be
        // invisible to it. ON CONFLICT DO NOTHING keeps a concurrent
        // uploader's row (and its references) intact.
        // `written` is owned and dead after this rollback — unzip it (moving each
        // 64-byte hash String out) instead of cloning every hash purely to
        // reshape for `sync_blobs(&[String])` + the UNNEST bind.
        // (benches/ROUND23.md §U1)
        let (hashes, sizes): (Vec<String>, Vec<i64>) = written.into_iter().unzip();
        // The registration below is gated on this succeeding, and that gate
        // is the whole point: it is the one compensation in this path whose
        // failure errs toward LOSS rather than leak.
        //
        // Ungated, the chain is:
        //   1. the rows claim these chunks exist; durability was never
        //      confirmed,
        //   2. a later identical upload's `pin_claimable_chunks` finds them,
        //      treats them as present, and skips the write — "chunks the
        //      store already has are dropped from RAM without any disk I/O",
        //   3. so that file references bytes nobody confirmed hit disk, and a
        //      crash loses them.
        //
        // Harmless where `sync_blobs` is a no-op (S3, Azure — a PUT is
        // durable on return). On Local it is a real fsync, so it needs
        // Local + a failed fsync + an identical re-upload + a crash. Narrow,
        // and still the wrong direction to err in.
        //
        // What skipping the INSERT costs: these objects become row-less, so
        // the cheap DB-driven GC cannot see them and `backend_consistency`
        // — a bucket walk — is what finds them, with `backend_reclaim`
        // reclaiming. Slower reclamation of bytes nothing references, in
        // exchange for never claiming durability we do not have.
        if let Err(e) = backend.sync_blobs(&hashes).await {
            tracing::warn!(
                target: "audit",
                event = "ingest_rollback.sync_failed",
                reason = "unsynced_chunks_left_unregistered",
                chunk_count = hashes.len(),
                error = %e,
                "👮🏻‍♂️ Ingest rollback: sync of {} chunks failed, so they are \
                 deliberately NOT registered — a row claiming unsynced bytes \
                 could be adopted by a later identical upload. They are now \
                 row-less objects; `backend_consistency` finds them and \
                 `backend_reclaim` reclaims them: {e}",
                hashes.len(),
            );
            return;
        }
        if let Err(e) = sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count, orphaned_at)
             SELECT h, s, 0, now() FROM UNNEST($1::text[], $2::bigint[]) AS t(h, s)
             ON CONFLICT (hash) DO NOTHING",
        )
        .bind(&hashes)
        .bind(&sizes)
        .execute(pool.as_ref())
        .await
        {
            tracing::warn!(
                "Ingest rollback: failed to register {} orphan chunks for GC: {e}",
                hashes.len()
            );
        }
    }
}

impl Drop for IngestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The rollback task locks the shared state first, so it naturally
        // waits out an in-flight batch settle and observes its recordings.
        let state = self.state.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let pool = self.pool.clone();
                let backend = self.backend.clone();
                handle.spawn(async move {
                    let (pinned, written) = {
                        let mut st = state.lock().await;
                        (
                            std::mem::take(&mut st.pinned),
                            std::mem::take(&mut st.written),
                        )
                    };
                    if pinned.is_empty() && written.is_empty() {
                        return;
                    }
                    Self::run_rollback(pool, backend, pinned, written).await;
                });
            }
            Err(_) => tracing::warn!(
                "Ingest guard dropped outside a runtime: any pins / written chunks \
                 stay leaked until the next GC sweep",
            ),
        }
    }
}

/// Content-Addressable Storage Service with CDC (PostgreSQL-backed)
///
/// Splits files into variable-size chunks via FastCDC, stores each chunk
/// in the [`BlobStorageBackend`], and maintains a manifest in PostgreSQL
/// mapping file_hash → \[chunk_hashes\].  BLAKE3 hashing, ref-counting
/// and the PostgreSQL dedup index all live here.
/// Immutable chunk map of one CDC blob (`storage.chunk_manifests` row,
/// minus the mutable `ref_count`). Content-addressed: for a given
/// `file_hash` every chunk list yields the same bytes, which is what makes
/// [`BlobHandler::manifest_cached`] safe. The list changes only when its chunks
/// are gone (`adopt_chunk_list`).
pub struct ChunkManifest {
    pub chunk_hashes: Vec<String>,
    pub chunk_sizes: Vec<i64>,
    pub total_size: i64,
}

/// Chunks a REMOTE storage is known to hold, so that saving a large file again
/// does not cost one request per unchanged chunk. Local disks are always asked.
/// It outlives a storage migration, which copies everything before it switches.
type KnownChunks = moka::sync::Cache<String, ()>;

/// For a failed read: a chunk that turns out to be gone is no longer known.
fn forget_if_gone(known: &KnownChunks, hash: &str, e: &DomainError) {
    if e.kind == ErrorKind::NotFound {
        known.invalidate(hash);
    }
}

/// Cancel the queued deletions of chunks that are about to be written, and
/// return them. Why this must come before the write: see `settle_batch`.
async fn cancel_deletions(pool: &PgPool, hashes: &[&str]) -> Result<HashSet<String>, DomainError> {
    sqlx::query_scalar::<_, String>(
        "DELETE FROM storage.pending_actions
          WHERE hash = ANY($1) AND action = 'deletion'
          RETURNING hash",
    )
    .bind(hashes)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().collect())
    .map_err(|e| {
        DomainError::internal_error(
            "Dedup",
            format!("Failed to cancel queued deletions for incoming chunks: {e}"),
        )
    })
}

/// Which of `hashes` the ACTIVE storage does not hold. A `storage.blobs` row is
/// no proof: the server may have been started on another storage (Enoiko #193). Asks
/// past the read cache, and an error is an error, never "missing".
async fn missing_from_storage(
    backend: &Arc<dyn BlobStorageBackend>,
    known: &KnownChunks,
    hashes: Vec<String>,
) -> Result<HashSet<String>, DomainError> {
    const CONCURRENCY: usize = 16;
    // Object stores prefetch 8 chunks, disks 2 unless tuned (`read_prefetch`).
    let remote = backend.read_prefetch() >= 8;
    let storage = backend.uncached().unwrap_or_else(|| backend.clone());
    stream::iter(hashes)
        .map(|hash| {
            let storage = storage.clone();
            async move {
                if remote && known.contains_key(&hash) {
                    return Ok(None);
                }
                if !storage.blob_exists(&hash).await? {
                    return Ok(Some(hash));
                }
                if remote {
                    known.insert(hash, ());
                }
                Ok(None)
            }
        })
        .buffer_unordered(CONCURRENCY)
        .try_filter_map(|missing| async move { Ok(missing) })
        .try_collect()
        .await
}

type IntegrityManifest = (String, Vec<String>, Vec<i64>, i64);
const INTEGRITY_SERIAL_FAST_PATH_OCCURRENCES: usize = 4;

struct IntegrityBlobSizes<'a> {
    /// Sorted borrowed keys make the scratch table compact and avoid cloning
    /// 64-byte content hashes. Windows contain at most 256 occurrences, so an
    /// O(log N) lookup is bounded to eight string comparisons.
    hashes: Vec<&'a str>,
    sizes: Vec<Option<u64>>,
}

impl<'a> IntegrityBlobSizes<'a> {
    fn new(mut hashes: Vec<&'a str>) -> Self {
        hashes.sort_unstable();
        hashes.dedup();
        let sizes = vec![None; hashes.len()];
        Self { hashes, sizes }
    }

    #[inline]
    fn get(&self, hash: &str) -> Option<u64> {
        self.hashes
            .binary_search(&hash)
            .ok()
            .and_then(|index| self.sizes[index])
    }
}

#[inline]
fn integrity_uses_serial_fast_path(manifests: &[IntegrityManifest]) -> bool {
    if manifests.len() == 1 {
        let (_, hashes, sizes, _) = &manifests[0];
        return hashes.len() != sizes.len()
            || hashes.len() <= INTEGRITY_SERIAL_FAST_PATH_OCCURRENCES;
    }

    let mut occurrences = 0usize;
    for (_, hashes, sizes, _) in manifests {
        if hashes.len() == sizes.len() {
            occurrences = occurrences.saturating_add(hashes.len());
            if occurrences > INTEGRITY_SERIAL_FAST_PATH_OCCURRENCES {
                return false;
            }
        }
    }
    true
}

/// Unique backend keys referenced by structurally valid manifests.
///
/// A malformed row is skipped wholesale by the historical integrity check;
/// including its hashes here would add backend I/O and could produce messages
/// that the serial implementation never emitted.
fn integrity_chunk_sizes(manifests: &[IntegrityManifest]) -> IntegrityBlobSizes<'_> {
    let mut hashes = Vec::new();
    for (_, chunk_hashes, chunk_sizes, _) in manifests {
        if chunk_hashes.len() == chunk_sizes.len() {
            hashes.extend(chunk_hashes.iter().map(String::as_str));
        }
    }
    IntegrityBlobSizes::new(hashes)
}

/// Replay manifest validation in database/occurrence order from one backend
/// result per distinct hash. Keeping formatting here preserves the exact
/// issue text (including one message for every repeated occurrence).
fn integrity_manifest_issues(
    manifests: &[IntegrityManifest],
    blob_sizes: &IntegrityBlobSizes<'_>,
) -> Vec<String> {
    let mut issues = Vec::new();
    for (file_hash, chunk_hashes, chunk_sizes, total_size) in manifests {
        let label = &file_hash[..file_hash.len().min(12)];

        if chunk_hashes.len() != chunk_sizes.len() {
            issues.push(format!(
                "Manifest {label}: chunk_hashes/chunk_sizes length mismatch"
            ));
            continue;
        }

        let sum: i64 = chunk_sizes.iter().sum();
        if sum != *total_size {
            issues.push(format!(
                "Manifest {label}: total_size {total_size} != sum of chunk_sizes {sum}"
            ));
        }

        for (i, chunk_hash) in chunk_hashes.iter().enumerate() {
            let chunk_label = &chunk_hash[..chunk_hash.len().min(12)];
            match blob_sizes.get(chunk_hash) {
                Some(actual_size) => {
                    if actual_size != chunk_sizes[i] as u64 {
                        issues.push(format!(
                            "Manifest {label} chunk {chunk_label}: size mismatch \
                             (expected {}, actual {actual_size})",
                            chunk_sizes[i]
                        ));
                    }
                }
                None => issues.push(format!(
                    "Manifest {label} chunk {chunk_label}: missing in backend"
                )),
            }
        }
    }
    issues
}

async fn populate_integrity_blob_sizes<'a>(
    backend: Arc<dyn BlobStorageBackend>,
    blob_sizes: IntegrityBlobSizes<'a>,
    concurrency: usize,
) -> IntegrityBlobSizes<'a> {
    let concurrency = concurrency.max(1);
    let IntegrityBlobSizes { hashes, mut sizes } = blob_sizes;
    let mut pending = futures::stream::FuturesUnordered::new();
    let mut next = 0usize;
    while next < hashes.len() || !pending.is_empty() {
        while next < hashes.len() && pending.len() < concurrency {
            let index = next;
            let hash = hashes[index];
            let backend = backend.clone();
            pending.push(async move {
                let size = backend.blob_size(hash).await.ok();
                (index, size)
            });
            next += 1;
        }
        if let Some((index, size)) = pending.next().await {
            sizes[index] = size;
        }
    }
    IntegrityBlobSizes { hashes, sizes }
}

/// Build the manifest reap statement from the registered reference sources.
///
/// **A manifest is collectible when, and only when, no registered source
/// references it.** The reference registry is the sole authority; `ref_count`
/// does not appear in this predicate at all.
///
/// # Why `ref_count` was removed from it
///
/// This used to read `ref_count <= 0 OR <unreferenced>`. Each arm had a
/// purpose — the single-file delete path decrements the counter via
/// `cleanup_if_orphaned`, while bulk paths (user cascade, `empty_trash`) only
/// fire the `storage.blobs` trigger and leave the counter untouched — so the
/// disjunction looked like belt and braces.
///
/// It was the opposite. With `OR`, **either signal alone deletes**, so a
/// counter that under-reports does not merely report a wrong number: it makes
/// live content collectible, and the registry that knows better is never
/// consulted because the first arm already matched. That is not hypothetical.
/// `storage.copy_folder_tree` used to take references with
/// `UPDATE storage.blobs … WHERE hash = blob_hash`, which matches nothing for
/// a CDC file — whose `blob_hash` names a manifest, not a chunk — so it took
/// no reference at all. Copy a folder, delete the original, and the copy's
/// bytes were reaped.
///
/// Dropping the counter arm loses no coverage, because the single-file path
/// deletes the `storage.files` row too, which makes the row unreferenced
/// anyway. And it costs no performance: under `OR`, Postgres had to evaluate
/// the `EXISTS` union for every row whose `ref_count` was above zero — which
/// on a healthy install is nearly all of them — so the expensive predicate was
/// already running unconditionally.
///
/// What it does change: a counter stuck *high* with no referrers left is no
/// longer reaped here. That is the bulk-delete residue, and it now belongs to
/// the manifest-level refcount recompute (`docs/plan/derived-blobs.md`,
/// coverage matrix row 7) — a counter being wrong is a job for the thing that
/// reconciles counters, not for the thing that deletes data.
///
/// The predicate is registry-driven rather than naming `storage.files`
/// directly, so a new referring table — thumbnails via
/// `storage.content_derived_blobs`, previews via
/// `storage.file_attached_blobs` — is covered by registering its source.
/// Hardcoded, each new table would have had its manifests reaped on the next
/// sweep despite a correct `ref_count`.
///
/// `$2` is the grace window in seconds: an upload in flight holds an
/// unreferenced manifest until its files row commits (#917).
///
/// Pinned by `gc_reference_authority_integration_tests`.
///
/// # Panics
///
/// If no source contributes at [`RefLevel::Manifest`]. That is a wiring bug,
/// and it must be loud: with no source, "nothing references it" is vacuously
/// true for every row and this statement would delete every manifest in the
/// database. `BlobHandler::new` always registers `FilesReferenceSource`, so
/// the only way to reach this is to pass a deliberately empty registry.
/// Build the chunk/blob reap statement (GC phase 2) from the registered
/// reference sources.
///
/// Unlike [`manifest_reap_sql`], the registry predicate here is **added to**
/// the hardcoded guards rather than replacing them. That asymmetry is
/// deliberate and the reason this was not a mechanical swap.
///
/// `no_reference_predicate` is built from fragments designed for *counting*,
/// and `FilesReferenceSource`'s chunk-level fragment deliberately excludes
/// files whose `blob_hash` has a manifest — otherwise a single-chunk blob,
/// where the file hash and its lone chunk hash are the same BLAKE3, would be
/// counted at both levels. Correct for a recompute; too narrow for a reap
/// guard. A `storage.blobs` row keyed by a MULTI-chunk file's hash — which
/// exists transiently while `rechunk` migrates a legacy blob, and is not a
/// member of its own manifest's `chunk_hashes` — would satisfy the registry's
/// "unreferenced" test while a live `storage.files` row still points at it.
/// Swapping the guards out would have reaped it mid-migration.
///
/// So the statement keeps `NOT EXISTS (manifest lists it as a chunk)` and
/// `NOT EXISTS (any file points at it)`, and ANDs the registry predicate on
/// top. Adding a conjunct can only ever spare more rows, never reap more, so
/// this cannot regress; what it buys is that a future source contributing at
/// [`RefLevel::Chunk`] is honoured automatically instead of being silently
/// missed — the same failure that made Phase 1's hardcoded cross-check
/// dangerous.
///
/// Today the registry adds nothing operationally:
/// `content_derived_blobs` and `file_attached_blobs` both return `None` at
/// `RefLevel::Chunk`, so its union is exactly manifests + legacy files. The
/// point is what happens when that stops being true.
///
/// `$1` is the batch limit, `$2` the grace window in seconds.
///
/// # Panics
///
/// If no source contributes at [`RefLevel::Chunk`]. Same reasoning as
/// [`manifest_reap_sql`]: a missing predicate must be loud rather than
/// silently degrading to "nothing references anything".
fn blob_reap_sql(registry: &BlobReferenceRegistry) -> String {
    let unreferenced = registry
        .no_reference_predicate(RefLevel::Chunk, "b.hash")
        .expect(
            "no chunk-level blob reference source registered: the reap \
             predicate would lose its registry cross-check",
        );

    // The row delete and the queue insert are ONE statement, so they commit
    // together or not at all. That atomicity is the whole fix: previously the
    // row went first and the unlink followed best-effort, so a failed unlink
    // left bytes with no row — invisible to this very sweep, which is
    // DB-driven. A crash between the two steps had the same effect.
    //
    // `ON CONFLICT (hash, action) DO NOTHING`, never DO UPDATE: the intent is
    // idempotent, and resetting `attempts` / `last_error` / `parked_at` would
    // defeat the backoff exactly under churn, silently un-park entries a human
    // parked, and destroy the diagnostic. The one case that should get a clean
    // slate — a hash re-uploaded then dereferenced again — already does, because
    // the re-upload DELETES the row (see the resurrection race in the plan).
    //
    // `entry_name` is left NULL, meaning "drain via the active backend" — see
    // the migration for why nothing can name the entry here.
    format!(
        "WITH reaped AS (
             DELETE FROM storage.blobs
                  WHERE ctid = ANY(
                      SELECT b.ctid FROM storage.blobs b
                       WHERE b.ref_count <= 0
                         AND (b.orphaned_at IS NULL
                              OR b.orphaned_at < now() - ($2::int * interval '1 second'))
                         AND NOT EXISTS (
                             SELECT 1 FROM storage.chunk_manifests m
                              WHERE m.chunk_hashes @> ARRAY[b.hash::text]
                         )
                         AND NOT EXISTS (
                             SELECT 1 FROM storage.files f
                              WHERE f.blob_hash = b.hash
                         )
                         AND {unreferenced}
                       LIMIT $1
                  )
                  RETURNING hash, size
         ), queued AS (
             INSERT INTO storage.pending_actions (hash, action, object, size_bytes)
             SELECT hash, 'deletion', 'blob', size FROM reaped
             ON CONFLICT (hash, action) DO NOTHING
         )
         SELECT hash, size FROM reaped"
    )
}

fn manifest_reap_sql(registry: &BlobReferenceRegistry) -> String {
    let orphaned = registry
        .no_reference_predicate(RefLevel::Manifest, "m.file_hash")
        .expect(
            "no manifest-level blob reference source registered: the reap \
             predicate would match every manifest",
        );

    format!(
        "DELETE FROM storage.chunk_manifests
 WHERE ctid = ANY(
     SELECT ctid
       FROM storage.chunk_manifests m
      WHERE {orphaned}
        AND m.referenced_at < now() - ($2::int * interval '1 second')
      LIMIT $1
 )
 RETURNING file_hash, chunk_hashes, total_size"
    )
}

/// Row returned by [`BlobHandler::list_files_by_blob_hash`] — the ids,
/// trash flag, and parent folder's display name that the §9b Layer 2
/// siblings-list handler needs to drive per-row authz evaluation,
/// `POST /api/batch/trash` against the user's picks, and a chooser
/// that can disambiguate several siblings sharing the same filename
/// (e.g. the same screenshot stored at three different folder depths).
/// Trashed rows ARE included: a trashed file still holds a blob
/// reference until the trash entry is purged, so leaving them out of
/// the response would lie to the delete-UX about whether an action
/// will actually free bytes.
#[derive(sqlx::FromRow, Debug, Clone)]
pub struct FileBlobSiblingRow {
    pub id: uuid::Uuid,
    pub name: String,
    pub drive_id: uuid::Uuid,
    pub folder_id: Option<uuid::Uuid>,
    /// Display name of the parent folder — `storage.folders.name`,
    /// resolved via a LEFT JOIN so a drive-root file (`folder_id =
    /// NULL`) carries `None` without erroring the query.
    pub folder_name: Option<String>,
    pub is_trashed: bool,
}

pub struct BlobHandler {
    /// Pluggable blob storage backend (local FS, S3, …).
    backend: Arc<dyn BlobStorageBackend>,
    /// PostgreSQL connection pool (dedup index in `storage.blobs`) — primary,
    /// used by request-path operations (store_from_stream, etc.).
    pool: Arc<PgPool>,
    /// Isolated maintenance pool for long-running operations
    /// (verify_integrity, garbage_collect) that must never starve the primary.
    maintenance_pool: Arc<PgPool>,
    /// Single lifecycle dispatcher — fired on blob created / deleted.
    blob_lifecycle: Option<Arc<BlobLifecycleService>>,
    /// `file_hash → ChunkManifest` for the read path — every stream / range
    /// / full read of a CDC blob used to pay one manifest query first, even
    /// for the media the gallery re-reads constantly. Positive-only (a
    /// legacy blob gaining a manifest via background rechunking must be
    /// seen immediately), weight-bounded (a manifest is ~72 B per chunk),
    /// short TTL so GC'd manifests age out fast (benches/MANIFEST-CACHE.md).
    manifest_cache: moka::future::Cache<String, Arc<ChunkManifest>>,
    /// See [`KnownChunks`].
    known_chunks: KnownChunks,
    /// Every table that holds blob references, so GC agrees with the
    /// consistency jobs on what "referenced" means. Defaults to the two
    /// built-in sources; DI replaces it once more tables exist. Never
    /// optional — an empty registry would make "nothing references it"
    /// vacuously true and the manifest sweep would reap everything.
    reference_registry: Arc<BlobReferenceRegistry>,
    /// The manifest reap statement, built once from `reference_registry`.
    /// Kept as a field so `garbage_collect` runs a fixed statement rather
    /// than assembling SQL inside a delete loop — see `manifest_reap_sql`.
    manifest_reap_sql: String,
    /// The chunk/blob reap statement (GC phase 2), same treatment — see
    /// [`blob_reap_sql`], including why its registry predicate is additive
    /// rather than a replacement for the hardcoded guards.
    blob_reap_sql: String,
}

impl BlobHandler {
    /// Create a new dedup service backed by PostgreSQL.
    ///
    /// * `backend` — pluggable blob storage (local filesystem, S3, etc.).
    /// * `pool` — primary pool for request-path operations.
    /// * `maintenance_pool` — isolated pool for verify_integrity / garbage_collect.
    pub fn new(
        backend: Arc<dyn BlobStorageBackend>,
        pool: Arc<PgPool>,
        maintenance_pool: Arc<PgPool>,
    ) -> Self {
        let registry = Arc::new(Self::default_reference_registry(pool.clone()));
        Self {
            backend,
            pool,
            maintenance_pool,
            blob_lifecycle: None,
            manifest_cache: Self::build_manifest_cache(),
            known_chunks: Self::build_known_chunks(),
            reference_registry: registry.clone(),
            manifest_reap_sql: manifest_reap_sql(&registry),
            blob_reap_sql: blob_reap_sql(&registry),
        }
    }

    /// Every built-in blob-reference source, in one place.
    ///
    /// This is THE definition of "what references a blob" — DI does not
    /// assemble its own, it reads this one back via
    /// [`Self::reference_registry`] and hands it to the consistency jobs, so
    /// GC and the sweeps cannot disagree. Keeping it as the construction
    /// default also means every path — including tests — has a
    /// manifest-level source, so the reap predicate can never degenerate to
    /// "nothing references anything".
    fn default_reference_registry(pool: Arc<PgPool>) -> BlobReferenceRegistry {
        crate::infrastructure::repositories::pg::blob_reference_sources::built_in_registry(pool)
    }

    /// About 12 MiB when full. The hour bounds how long an object that was
    /// deleted behind our back still counts as present.
    fn build_known_chunks() -> KnownChunks {
        moka::sync::Cache::builder()
            .max_capacity(100_000)
            .time_to_live(std::time::Duration::from_secs(60 * 60))
            .build()
    }

    /// See the `manifest_cache` field docs. Weight ≈ real heap bytes of one
    /// entry; 32 MiB cap ≈ tens of thousands of typical (sub-1 GB) files.
    fn build_manifest_cache() -> moka::future::Cache<String, Arc<ChunkManifest>> {
        moka::future::Cache::builder()
            .weigher(|key: &String, value: &Arc<ChunkManifest>| {
                (key.len() + value.chunk_hashes.len() * 80 + 64) as u32
            })
            .max_capacity(32 * 1024 * 1024)
            .time_to_live(std::time::Duration::from_secs(60))
            .build()
    }

    /// Registers the blob-reference registry used by the manifest reap
    /// predicate. Without it `garbage_collect` skips manifest collection
    /// entirely — see `docs/plan/derived-blobs.md`.
    pub fn with_reference_registry(mut self, registry: Arc<BlobReferenceRegistry>) -> Self {
        self.manifest_reap_sql = manifest_reap_sql(&registry);
        self.blob_reap_sql = blob_reap_sql(&registry);
        self.reference_registry = registry;
        self
    }

    /// Store a server-derived artifact and record the mapping from the
    /// content it was derived from.
    ///
    /// One call does the whole contract, so no caller has to remember the
    /// accounting:
    ///
    /// 1. writes the bytes through the normal CDC path — derived blobs get
    ///    the same backend, encryption, migration and rotation as any other
    ///    content, and `store_from_stream` takes exactly one reference;
    /// 2. records `(source_hash, kind, variant) -> blob_hash`;
    /// 3. **releases that reference if the mapping already existed**, because
    ///    the row that would justify it is not ours — two instances racing
    ///    to render the same thumbnail must leave `ref_count` at 1, not 2.
    ///
    /// `bytes` is expected to be small (a thumbnail is 3-90 KB, below
    /// `CDC_MIN_CHUNK`, so this is a single chunk). See
    /// `docs/plan/derived-blobs.md`.
    ///
    /// Returns the derived blob hash.
    /// Attach user-supplied bytes to a FILE — the file-keyed twin of
    /// [`Self::store_derived_blob`].
    ///
    /// Same storage path (the bytes are still content-addressed and still
    /// deduplicated), different mapping: the row is keyed by `file_id`, so
    /// two files holding identical attached bytes get two rows and two
    /// references. Sharing the mapping is what must not happen — a
    /// content-keyed client preview would let one user's upload be served
    /// for another user's file.
    ///
    /// `ON CONFLICT … DO UPDATE`, unlike the derived twin: re-uploading a
    /// preview for the same `(file_id, kind, variant)` is a deliberate
    /// replacement, whereas a re-derived thumbnail is the same bytes again.
    /// The reference held by the row being replaced is released.
    pub async fn store_attached_blob(
        &self,
        file_id: &str,
        kind: &str,
        variant: &str,
        content_type: &str,
        bytes: Bytes,
        uploaded_by: uuid::Uuid,
    ) -> Result<String, DomainError> {
        let stored = self
            .store_from_stream(
                stream::once(async move { Ok::<Bytes, std::io::Error>(bytes) }),
                Some(content_type.to_string()),
            )
            .await?;
        let attached_hash = stored.hash().to_string();

        // Read the hash being superseded BEFORE upserting.
        //
        // It cannot come from `RETURNING`: PostgreSQL only permits `EXCLUDED`
        // in the `SET` and `WHERE` of `DO UPDATE`, so a RETURNING clause
        // comparing old against new is a syntax error — and one that surfaces
        // only at runtime, where this method's best-effort caller swallows it
        // into a warning while the sidecar keeps the feature looking healthy.
        //
        // The gap between this SELECT and the upsert is benign: losing the
        // race leaves one stale reference, which the manifest recompute
        // reports rather than anything being lost or served wrongly.
        let previous: Option<(String,)> = sqlx::query_as(
            "SELECT blob_hash FROM storage.file_attached_blobs
              WHERE file_id = $1::uuid AND kind = $2 AND variant = $3",
        )
        .bind(file_id)
        .bind(kind)
        .bind(variant)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("read attached blob: {e}")))?;

        sqlx::query(
            "INSERT INTO storage.file_attached_blobs
                 (file_id, kind, variant, blob_hash, content_type, uploaded_by)
             VALUES ($1::uuid, $2, $3, $4, $5, $6)
             ON CONFLICT (file_id, kind, variant) DO UPDATE
                 SET blob_hash    = EXCLUDED.blob_hash,
                     content_type = EXCLUDED.content_type,
                     uploaded_by  = EXCLUDED.uploaded_by,
                     created_at   = now()",
        )
        .bind(file_id)
        .bind(kind)
        .bind(variant)
        .bind(&attached_hash)
        .bind(content_type)
        .bind(uploaded_by)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("record attached blob: {e}")))?;

        // Two shapes to balance depending on whether the UPSERT was a
        // real content replacement or a same-content re-store:
        //
        // - `previous == Some(old) && old != attached_hash` — different
        //   content overwritten in the row. Release the old blob's ref
        //   (its file_attached row is gone; would leak forever otherwise).
        //
        // - `previous == Some(old) && old == attached_hash` — SAME-content
        //   re-store. `store_from_stream` above incremented the manifest
        //   unconditionally, but the row's blob_hash didn't change so no
        //   logical reference was added. Cancel the phantom increment
        //   here, or it accumulates one +1 leak per same-content call.
        //   Mirrors the pattern `store_derived_blob` uses on its
        //   `ON CONFLICT DO NOTHING` `inserted == 0` branch.
        //   See `docs/plan/refcount-audit.md` for how the audit stream
        //   would surface this class of drift if it reappears.
        //
        // - `previous == None` — brand new (file_id, kind, variant) row.
        //   `store_from_stream`'s +1 pairs with the new row's implicit
        //   reference; nothing to release.
        if let Some((old_hash,)) = previous {
            let source = if old_hash == attached_hash {
                refcount_audit_source::STORE_ATTACHED_BLOB_SAME_CONTENT_BALANCE
            } else {
                refcount_audit_source::STORE_ATTACHED_BLOB_REPLACE_RELEASE
            };
            if let Err(e) = self.remove_reference(&old_hash).await {
                tracing::warn!(
                    target: "oxicloud::dedup",
                    error = %e,
                    kind = source,
                    "failed to balance attached-blob reference for {}",
                    &old_hash[..old_hash.len().min(12)],
                );
            }
        }

        Ok(attached_hash)
    }

    /// Atomic never-overwrite variant of [`Self::store_attached_blob`],
    /// for migration/import paths whose semantic is "write if absent,
    /// leave alone if present" — mirrors the shape
    /// [`Self::store_derived_blob`] already uses.
    ///
    /// The plain `store_attached_blob` reads `previous`, then upserts,
    /// then decrements — non-transactional. That's correct for the
    /// user-driven PUT thumbnail path (a real replacement should
    /// release the superseded blob), but it opens a check-then-act
    /// race with concurrent writers when the caller's intent is
    /// "only import if this file hasn't already got a preview".
    /// `thumb_attached_import_service` is exactly that caller.
    ///
    /// This variant uses a single-statement `INSERT ... ON CONFLICT
    /// DO NOTHING` — race-free by construction. If the row already
    /// exists (any content), the atomic INSERT is a no-op and we
    /// release the reference `store_from_stream` just took. If we
    /// won the insert, the reference is legitimately held by our
    /// new row.
    ///
    /// Return value discriminates the two cases so the caller can
    /// track its own `imported` vs `already` counters:
    /// - [`AttachedBlobInsertOutcome::Inserted`] — we wrote the row.
    /// - [`AttachedBlobInsertOutcome::AlreadyPresent`] — a row was
    ///   there when we arrived; we made no change and released our
    ///   ref. `existing_hash` is the concurrent winner's blob hash,
    ///   returned via a follow-up SELECT (so it's not strictly
    ///   atomic with the INSERT, but that's fine — the row's shape
    ///   is stable now that a concurrent writer can no longer
    ///   collide with us here; any later change goes through the
    ///   full `store_attached_blob` UPSERT path, which is out of
    ///   scope for this method's "if absent" contract).
    pub async fn store_attached_blob_if_absent(
        &self,
        file_id: &str,
        kind: &str,
        variant: &str,
        content_type: &str,
        bytes: Bytes,
        uploaded_by: uuid::Uuid,
    ) -> Result<AttachedBlobInsertOutcome, DomainError> {
        let stored = self
            .store_from_stream(
                stream::once(async move { Ok::<Bytes, std::io::Error>(bytes) }),
                Some(content_type.to_string()),
            )
            .await?;
        let attached_hash = stored.hash().to_string();

        // Single-statement atomic INSERT. `ON CONFLICT DO NOTHING`
        // means: if another writer got there first, we silently
        // yield. Same primitive `store_derived_blob` uses.
        let inserted = sqlx::query(
            "INSERT INTO storage.file_attached_blobs
                 (file_id, kind, variant, blob_hash, content_type, uploaded_by)
             VALUES ($1::uuid, $2, $3, $4, $5, $6)
             ON CONFLICT (file_id, kind, variant) DO NOTHING",
        )
        .bind(file_id)
        .bind(kind)
        .bind(variant)
        .bind(&attached_hash)
        .bind(content_type)
        .bind(uploaded_by)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("record attached blob: {e}")))?
        .rows_affected();

        if inserted == 0 {
            // Row already existed when we arrived. Release the ref
            // `store_from_stream` above took — the row that would
            // justify it is not ours. Best-effort: leaving a
            // dangling ref is worse than a warn log line.
            if let Err(e) = self.remove_reference(&attached_hash).await {
                tracing::warn!(
                    target: "oxicloud::dedup",
                    error = %e,
                    "failed to release duplicate attached-blob reference for {}",
                    &attached_hash[..attached_hash.len().min(12)],
                );
            }

            // Fetch the concurrent winner's hash so the import
            // service can readback-verify against its sidecar. The
            // window between DO NOTHING and this SELECT is narrow;
            // if the row gets updated in it, the sidecar delete
            // path fails its verify and keeps the sidecar — the
            // conservative fallback.
            let existing = self.find_attached_blob(file_id, kind, variant).await;
            return Ok(AttachedBlobInsertOutcome::AlreadyPresent {
                existing_hash: existing.map(|r| r.blob_hash).unwrap_or_default(),
            });
        }

        Ok(AttachedBlobInsertOutcome::Inserted {
            hash: attached_hash,
        })
    }

    /// Look up bytes attached to a file. File-keyed counterpart of
    /// [`Self::find_derived_blob`].
    pub async fn find_attached_blob(
        &self,
        file_id: &str,
        kind: &str,
        variant: &str,
    ) -> Option<crate::application::ports::dedup_ports::DerivedBlobRef> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT blob_hash, content_type FROM storage.file_attached_blobs
              WHERE file_id = $1::uuid AND kind = $2 AND variant = $3",
        )
        .bind(file_id)
        .bind(kind)
        .bind(variant)
        .fetch_optional(self.pool.as_ref())
        .await
        .ok()
        .flatten()
        .map(|(blob_hash, content_type)| {
            crate::application::ports::dedup_ports::DerivedBlobRef {
                blob_hash,
                content_type,
            }
        })
    }

    pub async fn store_derived_blob(
        &self,
        source_hash: &str,
        kind: &str,
        variant: &str,
        content_type: &str,
        bytes: Bytes,
    ) -> Result<String, DomainError> {
        let stored = self
            .store_from_stream(
                stream::once(async move { Ok::<Bytes, std::io::Error>(bytes) }),
                Some(content_type.to_string()),
            )
            .await?;
        let derived_hash = stored.hash().to_string();

        let inserted = sqlx::query(
            // The source must still EXIST, or this row can never be cleaned
            // up. `purge_derived_blobs` runs from the source's reap, so a
            // mapping written after that reap is unreachable forever: nothing
            // will reap that hash a second time, and the orphaned row holds
            // its derived blob's ref_count at 1, which GC is then correct to
            // refuse. Permanent leak, three rows per image.
            //
            // It is not hypothetical. Background thumbnail generation is
            // spawned and unawaited, so an upload deleted promptly — which a
            // test suite does constantly, and users do occasionally — has its
            // render finish AFTER the blob was reaped and then record a
            // mapping to a corpse.
            //
            // Checking both tables because `source_hash` names a Blob:
            // a manifest for CDC content, a bare blob row for legacy
            // whole-file content.
            //
            // Zero rows here is indistinguishable from the ON CONFLICT case,
            // and both want the same handling — release the reference the
            // blob write just took — which the caller already does.
            "INSERT INTO storage.content_derived_blobs
                 (source_hash, kind, variant, blob_hash, content_type)
             SELECT $1, $2, $3, $4, $5
              WHERE EXISTS (SELECT 1 FROM storage.chunk_manifests WHERE file_hash = $1)
                 OR EXISTS (SELECT 1 FROM storage.blobs           WHERE hash      = $1)
             ON CONFLICT (source_hash, kind, variant) DO NOTHING",
        )
        .bind(source_hash)
        .bind(kind)
        .bind(variant)
        .bind(&derived_hash)
        .bind(content_type)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("record derived blob: {e}")))?
        .rows_affected();

        if inserted == 0 {
            // Two causes, one correct response.
            //
            // Either someone else already mapped this variant (ON CONFLICT),
            // or the source Blob no longer exists so the WHERE EXISTS above
            // refused the row. Both leave our blob write with no mapping
            // behind it, and in both cases keeping the reference would pin
            // the blob forever — inflating ref_count on every re-render in
            // the first case, stranding an unreachable blob in the second.
            if let Err(e) = self.remove_reference(&derived_hash).await {
                tracing::warn!(
                    target: "oxicloud::dedup",
                    error = %e,
                    "failed to release duplicate derived-blob reference for {}",
                    &derived_hash[..derived_hash.len().min(12)],
                );
            }
        }

        Ok(derived_hash)
    }

    /// Look up a derived artifact by its source content. Read counterpart of
    /// [`Self::store_derived_blob`].
    pub async fn find_derived_blob(
        &self,
        source_hash: &str,
        kind: &str,
        variant: &str,
    ) -> Option<crate::application::ports::dedup_ports::DerivedBlobRef> {
        match self.lookup_derived(source_hash, kind, variant).await {
            crate::application::ports::dedup_ports::DerivedLookup::Found(r) => Some(r),
            _ => None,
        }
    }

    /// Full three-way answer: no row, a negative verdict, or the blob.
    ///
    /// Callers deciding whether to spend a decode want the middle case,
    /// which [`Self::find_derived_blob`] cannot express — it folds
    /// "never attempted" and "attempted, not worth it" into the same
    /// `None`, and a caller acting on that repeats the expensive work
    /// forever. Use this wherever the derivation is costly; use
    /// `find_derived_blob` when you only need the bytes.
    ///
    /// A query error reads as `Missing`, deliberately: a database blip
    /// should cost a redundant render, never a wrong "not derivable"
    /// that suppresses a derivation the content can support.
    pub async fn lookup_derived(
        &self,
        source_hash: &str,
        kind: &str,
        variant: &str,
    ) -> crate::application::ports::dedup_ports::DerivedLookup {
        use crate::application::ports::dedup_ports::{DerivedBlobRef, DerivedLookup};

        let row = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT blob_hash, content_type FROM storage.content_derived_blobs
              WHERE source_hash = $1 AND kind = $2 AND variant = $3",
        )
        .bind(source_hash)
        .bind(kind)
        .bind(variant)
        .fetch_optional(self.pool.as_ref())
        .await
        .ok()
        .flatten();

        match row {
            None => DerivedLookup::Missing,
            // The CHECK constraint keeps blob_hash and content_type NULL
            // together, so one NULL is the whole negative row.
            Some((None, _)) | Some((_, None)) => DerivedLookup::NotDerivable,
            Some((Some(blob_hash), Some(content_type))) => DerivedLookup::Found(DerivedBlobRef {
                blob_hash,
                content_type,
            }),
        }
    }

    /// Record that this derivation is not worth attempting again.
    ///
    /// For outcomes that are deterministic in the source content — a
    /// transcode that came out larger, a source that will not decode, a
    /// source over the decode ceiling. **Never** for a timeout, a closed
    /// semaphore, or an I/O error: those are properties of the moment,
    /// and a row written for one marks good content underivable forever
    /// with nothing to retry it.
    ///
    /// Takes no reference on any Blob — there is no derived Blob to hold
    /// one. The row is dependent on its source and is reaped with it,
    /// same as a positive row.
    ///
    /// Guarded by the same source-exists check as `store_derived_blob`:
    /// a row whose source has already been reaped is a permanent leak of
    /// a mapping nothing will ever clean up.
    pub async fn store_derived_negative(
        &self,
        source_hash: &str,
        kind: &str,
        variant: &str,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "INSERT INTO storage.content_derived_blobs
                 (source_hash, kind, variant, blob_hash, content_type)
             SELECT $1, $2, $3, NULL, NULL
              WHERE EXISTS (SELECT 1 FROM storage.chunk_manifests WHERE file_hash = $1)
                 OR EXISTS (SELECT 1 FROM storage.blobs           WHERE hash      = $1)
             ON CONFLICT (source_hash, kind, variant) DO NOTHING",
        )
        .bind(source_hash)
        .bind(kind)
        .bind(variant)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("Dedup", format!("store_derived_negative: {e}"))
        })?;
        Ok(())
    }

    /// The registry backing the reap predicate.
    ///
    /// Exposed so `blobs_consistency` recomputes refcounts from the *same*
    /// source set GC reaps from. If the two ever diverged, the sweep would
    /// bless counts the collector disagrees with — and the collector wins,
    /// destructively.
    pub fn reference_registry(&self) -> Arc<BlobReferenceRegistry> {
        self.reference_registry.clone()
    }

    /// Registers the blob lifecycle dispatcher (thumbnail cleanup, …).
    pub fn with_blob_lifecycle(mut self, lifecycle: Arc<BlobLifecycleService>) -> Self {
        self.blob_lifecycle = Some(lifecycle);
        self
    }

    fn fire_blob_creation_hooks(&self, hash: &str, content_type: Option<&str>) {
        if let Some(lc) = &self.blob_lifecycle {
            lc.on_blob_created(hash, content_type);
        }
    }

    /// Everything that must happen when a blob is permanently reaped:
    /// drop the artifacts derived FROM it, then notify the lifecycle hooks.
    ///
    /// Boxed because it is mutually recursive with `remove_reference`:
    /// releasing a thumbnail's reference can reap the thumbnail's own blob,
    /// which comes back through here. It terminates after one level —
    /// nothing is derived from a thumbnail, so the inner purge finds no rows.
    fn reap_blob<'a>(
        &'a self,
        hash: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.purge_derived_blobs(hash).await;
            self.fire_blob_hooks(hash);
        })
    }

    /// Delete every artifact derived from `source_hash` and release the
    /// manifest references those rows held.
    ///
    /// The delete counterpart of [`Self::store_derived_blob`]. Without it a
    /// thumbnail pins its own blob forever: the mapping row keeps
    /// `chunk_manifests.ref_count` at 1 with no file behind it, so GC never
    /// reclaims the bytes and a full delete leaves orphans on disk.
    async fn purge_derived_blobs(&self, source_hash: &str) {
        let derived: Vec<(String,)> = match sqlx::query_as(
            "DELETE FROM storage.content_derived_blobs
              WHERE source_hash = $1
              RETURNING blob_hash",
        )
        .bind(source_hash)
        .fetch_all(self.pool.as_ref())
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    target: "oxicloud::dedup",
                    error = %e,
                    "failed to purge derived blobs for {}",
                    &source_hash[..source_hash.len().min(12)],
                );
                return;
            }
        };

        // Silent on success until now, which made three distinct outcomes
        // indistinguishable from the outside: never called, called and found
        // nothing, or found rows whose release then failed. Chasing an
        // orphaned-derived-row leak cost several full suite runs for exactly
        // that reason, so the call announces itself.
        //
        // `info` when it actually deleted something — that is rare (only when
        // a source Blob dies) and it is the line that proves the reap path
        // reached here. `debug` for the common no-op.
        if derived.is_empty() {
            tracing::debug!(
                target: "oxicloud::dedup",
                "purge_derived_blobs: no rows for {}",
                &source_hash[..source_hash.len().min(12)],
            );
        } else {
            tracing::info!(
                target: "oxicloud::dedup",
                rows = derived.len(),
                "purge_derived_blobs: releasing {} derived row(s) for {}",
                derived.len(),
                &source_hash[..source_hash.len().min(12)],
            );
        }

        for (blob_hash,) in derived {
            if let Err(e) = self.remove_reference(&blob_hash).await {
                tracing::warn!(
                    target: "oxicloud::dedup",
                    error = %e,
                    "failed to release derived blob {}",
                    &blob_hash[..blob_hash.len().min(12)],
                );
            }
        }

        self.purge_content_facts(source_hash).await;
    }

    /// Delete the content-keyed satellite ROWS for a dying Blob.
    ///
    /// Distinct from the loop above, and the distinction is the whole
    /// point. `content_derived_blobs` rows point at a derived *artifact*
    /// and therefore hold a reference that must be released; these tables
    /// are columns — facts parsed out of the bytes — so there is nothing to
    /// release and the row simply goes.
    ///
    /// They are dependent references holding no `ref_count`
    /// (`20261104000000_audio_metadata_content_keyed.sql`), so nothing else
    /// will ever collect them: no FK, no cascade. Called from here rather
    /// than from each reap site so there is exactly one place that can be
    /// forgotten when the next content-keyed table is added.
    ///
    /// Best-effort by design, matching the loop above: a failure here
    /// leaves a recoverable orphan that `satellites_consistency` reports,
    /// whereas propagating would abort a reap that has already deleted
    /// bytes. Loud, not fatal.
    async fn purge_content_facts(&self, source_hash: &str) {
        // One list, so adding the next content-keyed table is one line
        // rather than another copy of this match.
        for (table, sql) in [
            (
                "audio metadata",
                "DELETE FROM audio.content_metadata WHERE source_hash = $1",
            ),
            (
                "capture metadata",
                "DELETE FROM storage.content_metadata WHERE source_hash = $1",
            ),
        ] {
            match sqlx::query(sql)
                .bind(source_hash)
                .execute(self.pool.as_ref())
                .await
            {
                Ok(r) if r.rows_affected() > 0 => {
                    tracing::info!(
                        target: "oxicloud::dedup",
                        rows = r.rows_affected(),
                        "purge_content_facts: dropped {} for {}",
                        table,
                        &source_hash[..source_hash.len().min(12)],
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    // Keep going: one failing table must not strand the
                    // other, and neither should abort a reap that has
                    // already deleted bytes.
                    tracing::warn!(
                        target: "oxicloud::dedup",
                        error = %e,
                        "failed to purge {} for {}",
                        table,
                        &source_hash[..source_hash.len().min(12)],
                    );
                }
            }
        }
    }

    fn fire_blob_hooks(&self, hash: &str) {
        if let Some(lc) = &self.blob_lifecycle {
            lc.on_blob_deleted(hash);
        }
    }

    /// Creates a stub instance for testing — never hits PG or the filesystem.
    ///
    /// Gated for unit tests (`cfg(test)`) and for the DB integration build
    /// (`--features integration_tests`, used by CI and `just test-integration`).
    #[cfg(any(test, feature = "integration_tests"))]
    /// Like [`Self::new_stub`] but on a **real** pool, for integration
    /// tests that need `remove_reference` to actually run.
    ///
    /// `new_stub`'s pool points at `postgres://invalid`, which is right
    /// for asserting on generated SQL and useless for anything that
    /// executes it. Kept beside it so the two cannot drift in what they
    /// register — a registry difference would change the reap predicate
    /// and make a test prove the wrong thing.
    #[cfg(any(test, feature = "integration_tests"))]
    pub fn new_for_test(pool: Arc<sqlx::PgPool>) -> Self {
        use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
        let registry = Arc::new(Self::default_reference_registry(pool.clone()));
        Self {
            backend: Arc::new(LocalBlobBackend::new(Path::new("/tmp/oxicloud_test_blobs"))),
            pool: pool.clone(),
            maintenance_pool: pool.clone(),
            blob_lifecycle: None,
            manifest_cache: Self::build_manifest_cache(),
            known_chunks: Self::build_known_chunks(),
            reference_registry: registry.clone(),
            manifest_reap_sql: manifest_reap_sql(&registry),
            blob_reap_sql: blob_reap_sql(&registry),
        }
    }

    pub fn new_stub() -> Self {
        use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
        let stub_pool = Arc::new(
            sqlx::pool::PoolOptions::<sqlx::Postgres>::new()
                .max_connections(1)
                .connect_lazy("postgres://invalid:5432/none")
                .unwrap(),
        );
        let stub_registry = Arc::new(Self::default_reference_registry(stub_pool.clone()));
        Self {
            backend: Arc::new(LocalBlobBackend::new(Path::new("/tmp/oxicloud_stub_blobs"))),
            pool: stub_pool.clone(),
            maintenance_pool: stub_pool.clone(),
            blob_lifecycle: None,
            manifest_cache: Self::build_manifest_cache(),
            known_chunks: Self::build_known_chunks(),
            reference_registry: stub_registry.clone(),
            manifest_reap_sql: manifest_reap_sql(&stub_registry),
            blob_reap_sql: blob_reap_sql(&stub_registry),
        }
    }

    /// Initialize the service (delegate to backend + log stats from PG).
    pub async fn initialize(&self) -> Result<(), DomainError> {
        self.backend.initialize().await?;

        // The reap statement is assembled from the registered reference
        // sources, so it is not greppable in the source tree. It DELETES
        // manifests, so log it unconditionally at info rather than hiding it
        // behind a filter an operator has to know to enable — if what GC
        // considers "referenced" ever changes, that must be visible on the
        // next boot without anyone going looking.
        //
        // Whitespace-collapsed to a single field so a multi-line query does
        // not sprawl across the boot log; expand it with
        // `sed 's/ AND / AND\n  /g'` or just paste it into psql.
        tracing::info!(
            target: "oxicloud::dedup",
            sources = ?self
                .reference_registry
                .sources()
                .iter()
                .map(|s| s.source_name())
                .collect::<Vec<_>>(),
            statement = %self
                .manifest_reap_sql
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            "🧹 manifest reap predicate registered"
        );

        let blob_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM storage.blobs")
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap_or(0);

        let blob_bytes: i64 =
            sqlx::query_scalar("SELECT COALESCE(SUM(size), 0) FROM storage.blobs")
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap_or(0);

        let manifest_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM storage.chunk_manifests")
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap_or(0);

        tracing::info!(
            "Dedup service initialized (backend={}, CDC): {} chunk blobs ({} bytes), {} manifests",
            self.backend.backend_type(),
            blob_count,
            blob_bytes,
            manifest_count,
        );

        Ok(())
    }

    /// Return a reference to the underlying blob storage backend.
    pub fn backend(&self) -> &Arc<dyn BlobStorageBackend> {
        &self.backend
    }

    /// Read the first `len` bytes of one stored OBJECT, bypassing the
    /// disk cache.
    ///
    /// `object_hash` is a *storage* address — a chunk hash for CDC
    /// content, a whole-file hash for legacy. Not a Blob hash: resolving
    /// manifest → first chunk is the caller's job (see
    /// [`Self::first_chunk_hashes`]), because the caller has a whole page
    /// of hashes to resolve in one query and this would otherwise do it
    /// one at a time.
    ///
    /// **Uncached on purpose.** `CachedBlobBackend` fills on a miss by
    /// downloading the WHOLE object into its LRU and then serving the
    /// range. A corpus-wide sweep is ~100 % miss, so reading through the
    /// cache would pull every byte of every blob *and* evict the entire
    /// hot working set to do it. Only the cache is peeled; the decryptor
    /// stays, so what comes back is plaintext and the magic bytes are
    /// real. Same `uncached()` posture as `backend_consistency`'s deep
    /// mode.
    pub async fn read_object_head_uncached(
        &self,
        object_hash: &str,
        len: u64,
    ) -> Result<Bytes, DomainError> {
        let backend = self
            .backend
            .uncached()
            .unwrap_or_else(|| self.backend.clone());

        let mut stream = backend
            .get_blob_range_stream(object_hash, 0, Some(len))
            .await?;

        // Accumulate rather than take the first chunk: the backend
        // decides its own framing, and a 4 KiB first frame would
        // silently halve the sniff window.
        let mut head = Vec::with_capacity(len as usize);
        while let Some(frame) = stream.next().await {
            let frame = frame.map_err(|e| {
                DomainError::internal_error("Dedup", format!("read object head: {e}"))
            })?;
            head.extend_from_slice(&frame);
            if head.len() as u64 >= len {
                head.truncate(len as usize);
                break;
            }
        }
        Ok(Bytes::from(head))
    }

    /// Resolve Blob hashes to `(first chunk hash, total size)` for the
    /// CDC ones, in a single query on the maintenance pool.
    ///
    /// A hash ABSENT from the result is legacy whole-file content, whose
    /// storage address is the Blob hash itself — so the caller reads the
    /// head from `hash` directly. Returning a sparse map rather than an
    /// entry per input is what makes that distinction available to the
    /// caller without a second query.
    ///
    /// Reading the first CHUNK rather than the Blob is a real saving on
    /// encrypted backends: `EncryptedBlobBackend::get_blob_range_stream`
    /// decrypts the entire object before slicing it, so targeting the
    /// first chunk caps that at one chunk instead of the whole file.
    ///
    /// Deliberately NOT routed through `manifest_cached`: that moka is
    /// sized for the live read path, and a full-corpus walk would evict
    /// it wholesale for entries it will never look at twice.
    pub async fn first_chunk_hashes(
        &self,
        hashes: &[String],
    ) -> Result<HashMap<String, (String, i64)>, DomainError> {
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }
        // `chunk_hashes[1]` is NULLABLE, and not as an edge case: PostgreSQL
        // subscripting an EMPTY array yields NULL, and a zero-byte file has
        // a manifest with no chunks at all. Decoding it as `String` made the
        // whole job fail on the first such row with "unexpected null; try
        // decoding as an `Option`" — found on a real corpus, where it took
        // one empty file to stop a corpus-wide sweep.
        let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT file_hash, chunk_hashes[1], total_size
               FROM storage.chunk_manifests
              WHERE file_hash = ANY($1)",
        )
        .bind(hashes)
        .fetch_all(self.maintenance_pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("first_chunk_hashes: {e}")))?;

        // A chunkless manifest is simply left OUT of the map, which the
        // contract already covers: absent means "no first chunk to read
        // from", and the caller falls back to the Blob hash. There is
        // nothing to sniff in zero bytes either way, so `infer` stays
        // silent and the content is correctly left alone.
        Ok(rows
            .into_iter()
            .filter_map(|(h, first, size)| first.map(|f| (h, (f, size))))
            .collect())
    }

    // ── Path helpers ─────────────────────────────────────────────

    /// Get the local blob path for a given hash (if the backend supports it).
    pub fn blob_path(&self, hash: &str) -> PathBuf {
        self.backend
            .local_blob_path(hash)
            .unwrap_or_else(|| PathBuf::from(format!("remote://{}", hash)))
    }

    // ── Hash helpers ─────────────────────────────────────────────

    /// Calculate BLAKE3 hash of a file (~5× faster than SHA-256).
    ///
    /// Uses memory-mapped I/O with rayon parallelism.  Used by
    /// `verify_integrity` to re-hash local blob files.
    pub async fn hash_file(path: &Path) -> std::io::Result<String> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut hasher = blake3::Hasher::new();
            hasher.update_mmap_rayon(&path)?;
            Ok(hasher.finalize().to_hex().to_string())
        })
        .await
        .expect("hash_file: spawn_blocking task panicked")
    }

    // ── Core store operations (streaming CDC) ───────────────────

    /// Maximum concurrent chunk uploads to the blob backend.
    const CHUNK_UPLOAD_CONCURRENCY: usize = 8;
    /// Flush the pending distinct-chunk batch after this many chunks…
    const FLUSH_MAX_CHUNKS: usize = 32;
    /// …or after this many buffered bytes, whichever comes first. Together
    /// with the ≤ 1 MiB chunk in flight this bounds peak RAM per upload to
    /// ~9 MiB regardless of file size.
    const FLUSH_MAX_BYTES: usize = 8 * 1024 * 1024;

    /// Grace period (seconds) a blob must stay orphaned (`ref_count = 0`)
    /// before [`garbage_collect`](Self::garbage_collect) may physically delete
    /// it. Mirrors git's `gc.pruneExpire`: content that became unreferenced
    /// only moments ago is never reaped, so a concurrent uploader about to pin
    /// a just-orphaned chunk — or a delta-upload client that registered loose
    /// chunks at `ref_count = 0` and is about to commit their manifest — cannot
    /// race the sweep. Must comfortably exceed the longest plausible gap
    /// between registering a chunk and referencing it (any in-flight upload).
    ///
    /// `pub` because sibling consistency tenants derive their own grace
    /// windows from this value — notably `blobs_consistency`'s
    /// `blob_orphan_stalled` check, which flags rows that have been sitting
    /// past `GC_ORPHAN_GRACE_SECS × 24` (a healthy sweep would never trip
    /// that). Keeping the two grace values coupled at the constant, rather
    /// than at two hand-tuned magic numbers, means tuning this one auto-
    /// scales the stall threshold too.
    pub const GC_ORPHAN_GRACE_SECS: i64 = 60 * 60; // 1 hour

    /// Store content with CDC deduplication, straight from a byte stream —
    /// the single write path for every upload surface (REST multipart,
    /// WebDAV PUT, NextCloud PUT, chunked-upload assembly, WOPI PutFile).
    ///
    /// One pass over the incoming bytes: FastCDC boundary detection,
    /// per-chunk BLAKE3, the whole-file BLAKE3, dedup lookups and blob
    /// writes all happen while the stream is still arriving. There is no
    /// spool file and no re-read — each uploaded byte touches the disk at
    /// most once, and not at all when the store already has its chunk.
    ///
    /// Identical-content races (two clients uploading the same file
    /// concurrently) are resolved at the manifest INSERT via ON CONFLICT:
    /// the loser releases its chunk references and returns `ExistingBlob`.
    pub async fn store_from_stream<S>(
        &self,
        source: S,
        content_type: Option<String>,
    ) -> Result<DedupResultDto, DomainError>
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send,
    {
        let outcome = self.ingest_chunks_from_stream(source).await?;
        tracing::debug!(
            "CDC stream ingested: {} ({} bytes, {} chunks, {} written)",
            &outcome.file_hash[..12],
            outcome.total_size,
            outcome.chunk_hashes.len(),
            outcome.newly_written,
        );
        let distinct = outcome.distinct_hashes();
        self.attach_manifest(
            &outcome.file_hash,
            &outcome.chunk_hashes,
            &outcome.chunk_sizes,
            outcome.total_size,
            content_type,
            &distinct,
        )
        .await
    }

    /// Attach a manifest to chunk references the caller already holds (one
    /// per distinct chunk hash) — the shared accounting tail of both
    /// [`store_from_stream`] and the delta-upload commit.
    ///
    /// On a lost insert race or an already-existing manifest, the existing
    /// manifest's ref_count is bumped FIRST and only then are the held chunk
    /// references released (`distinct_held`); the reverse order could leave
    /// the caller's file row without any manifest reference behind it.
    pub async fn attach_manifest(
        &self,
        file_hash: &str,
        chunk_hashes: &[String],
        chunk_sizes: &[u64],
        total_size: u64,
        content_type: Option<String>,
        distinct_held: &[String],
    ) -> Result<DedupResultDto, DomainError> {
        // Asked before the manifest exists, because the answer can fail.
        let lost_whole_blob = match self.lost_whole_blob(file_hash, chunk_hashes).await {
            Ok(lost) => lost,
            Err(e) => {
                self.release_chunk_refs(self.pool.as_ref(), distinct_held)
                    .await;
                return Err(e);
            }
        };
        let sizes: Vec<i64> = chunk_sizes.iter().map(|s| *s as i64).collect();
        let db = |e: sqlx::Error| {
            DomainError::internal_error("Dedup", format!("Failed to insert manifest: {e}"))
        };
        // A bounded retry covers the rare interleaving where the manifest
        // that beat our INSERT is deleted again before our ref bump lands.
        for _ in 0..3 {
            let insert = |references: i32| {
                sqlx::query(
                    "INSERT INTO storage.chunk_manifests
                         (file_hash, chunk_hashes, chunk_sizes, total_size, chunk_count, content_type, ref_count)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (file_hash) DO NOTHING",
                )
                .bind(file_hash)
                .bind(chunk_hashes)
                .bind(&sizes)
                .bind(total_size as i64)
                .bind(chunk_hashes.len() as i32)
                .bind(&content_type)
                .bind(references)
            };
            let mut references = 1;
            let inserted = if lost_whole_blob {
                let mut tx = self.pool.begin().await.map_err(db)?;
                references += Self::take_whole_blob_references(&mut tx, file_hash)
                    .await
                    .map_err(db)?;
                let inserted = insert(references).execute(&mut *tx).await.map_err(db)?;
                // Not ours: dropping the transaction gives the references back.
                if inserted.rows_affected() > 0 {
                    tx.commit().await.map_err(db)?;
                }
                inserted
            } else {
                insert(references)
                    .execute(self.pool.as_ref())
                    .await
                    .map_err(db)?
            }
            .rows_affected();

            if inserted > 0 {
                tracing::info!(
                    "NEW BLOB (CDC): {} ({} bytes, {} chunks)",
                    &file_hash[..12],
                    total_size,
                    chunk_hashes.len(),
                );
                // The manifest INSERT above set `ref_count = 1` — that's
                // the initial reference held by whatever callsite drove
                // this ingest (a file's body, a preview attachment, a
                // derivation). Audit-log the +1 so drift investigations
                // can find where a manifest first came into existence.
                audit_ref_count(
                    refcount_audit_table::CHUNK_MANIFESTS,
                    file_hash,
                    references,
                    refcount_audit_source::STORE_FROM_STREAM_NEW_MANIFEST,
                );
                self.fire_blob_creation_hooks(file_hash, content_type.as_deref());
                return Ok(DedupResultDto::NewBlob {
                    hash: file_hash.to_string(),
                    size: total_size,
                });
            }

            // The manifest already exists — either this exact content was
            // stored before or an identical concurrent upload just won the
            // race. Bump ITS ref_count, then hand back the held references.
            if self
                .adopt_chunk_list(file_hash, chunk_hashes, chunk_sizes, distinct_held)
                .await?
            {
                return Ok(DedupResultDto::ExistingBlob {
                    hash: file_hash.to_string(),
                    size: total_size,
                    saved_bytes: 0,
                });
            }
            if let Some(existing_size) = self.bump_manifest_if_exists(file_hash).await? {
                self.release_chunk_refs(self.pool.as_ref(), distinct_held)
                    .await;
                tracing::info!(
                    "DEDUP HIT (manifest): {} ({} bytes saved)",
                    &file_hash[..12],
                    existing_size,
                );
                return Ok(DedupResultDto::ExistingBlob {
                    hash: file_hash.to_string(),
                    size: existing_size as u64,
                    saved_bytes: existing_size as u64,
                });
            }
        }

        self.release_chunk_refs(self.pool.as_ref(), distinct_held)
            .await;
        Err(DomainError::internal_error(
            "Dedup",
            format!("Manifest insert/bump kept racing for {file_hash}"),
        ))
    }

    /// Files from before chunking point at a blob that holds the whole content.
    /// Whether there is one that the storage lost: these files read through the
    /// manifest as soon as it exists, so it has to start with their references.
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    async fn lost_whole_blob(
        &self,
        file_hash: &str,
        chunk_hashes: &[String],
    ) -> Result<bool, DomainError> {
        if chunk_hashes.iter().any(|chunk| chunk == file_hash) {
            return Ok(false);
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM storage.blobs WHERE hash = $1 AND ref_count > 0)",
        )
        .bind(file_hash)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Whole blob lookup: {e}")))?;
        Ok(known
            && !self
                .missing_chunks(&[file_hash.to_string()])
                .await?
                .is_empty())
    }

    /// Remove the row of a lost whole-file blob and return the references its
    /// files held. Other manifests that list it as a chunk keep theirs.
    async fn take_whole_blob_references(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        file_hash: &str,
    ) -> Result<i32, sqlx::Error> {
        let Some(held) = sqlx::query_scalar::<_, i32>(
            "SELECT ref_count FROM storage.blobs WHERE hash = $1 FOR UPDATE",
        )
        .bind(file_hash)
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(0);
        };
        let as_chunk: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.chunk_manifests WHERE chunk_hashes @> ARRAY[$1]::text[]",
        )
        .bind(file_hash)
        .fetch_one(&mut **tx)
        .await?;
        let sql = if as_chunk == 0 {
            "DELETE FROM storage.blobs WHERE hash = $1 AND $2 = 0"
        } else {
            "UPDATE storage.blobs SET ref_count = $2 WHERE hash = $1"
        };
        let as_chunk = as_chunk as i32;
        sqlx::query(sql)
            .bind(file_hash)
            .bind(as_chunk)
            .execute(&mut **tx)
            .await?;
        Ok((held - as_chunk).max(0))
    }

    /// The existing manifest may be cut differently (delta clients choose their
    /// own boundaries), so the caller's chunks say nothing about its chunks.
    /// If the storage lacks one of those, point the manifest at the caller's
    /// list, which is complete. True when it did: the held references then
    /// belong to the manifest, which also got its new reference.
    async fn adopt_chunk_list(
        &self,
        file_hash: &str,
        chunk_hashes: &[String],
        chunk_sizes: &[u64],
        distinct_held: &[String],
    ) -> Result<bool, DomainError> {
        let db = |e: sqlx::Error| {
            DomainError::internal_error("Dedup", format!("Failed to repair manifest: {e}"))
        };
        let old: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT chunk_hashes FROM storage.chunk_manifests
              WHERE file_hash = $1 AND chunk_hashes <> $2",
        )
        .bind(file_hash)
        .bind(chunk_hashes)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db)?;
        let Some(old) = old else {
            return Ok(false);
        };
        match self.missing_chunks(&old).await {
            Ok(missing) if missing.is_empty() => return Ok(false),
            Ok(_) => {}
            Err(e) => {
                self.release_chunk_refs(self.pool.as_ref(), distinct_held)
                    .await;
                return Err(e);
            }
        }

        let swapped = sqlx::query(
            "UPDATE storage.chunk_manifests
                SET chunk_hashes = $2, chunk_sizes = $3, chunk_count = $4,
                    ref_count = ref_count + 1
              WHERE file_hash = $1 AND chunk_hashes = $5",
        )
        .bind(file_hash)
        .bind(chunk_hashes)
        .bind(chunk_sizes.iter().map(|s| *s as i64).collect::<Vec<_>>())
        .bind(chunk_hashes.len() as i32)
        .bind(&old)
        .execute(self.pool.as_ref())
        .await
        .map_err(db)?
        .rows_affected();
        if swapped == 0 {
            return Ok(false);
        }
        // Not in one transaction with the swap, which would hold the manifest
        // while it waits for chunks. A crash in between leaks references.
        self.release_chunk_refs(self.pool.as_ref(), &old).await;
        self.manifest_cache.invalidate(file_hash).await;
        audit_ref_count(
            refcount_audit_table::CHUNK_MANIFESTS,
            file_hash,
            1,
            refcount_audit_source::ADOPT_CHUNK_LIST,
        );
        Ok(true)
    }

    /// The distinct `hashes` the active storage does not hold.
    pub async fn missing_chunks(&self, hashes: &[String]) -> Result<HashSet<String>, DomainError> {
        let distinct: HashSet<String> = hashes.iter().cloned().collect();
        missing_from_storage(
            &self.backend,
            &self.known_chunks,
            distinct.into_iter().collect(),
        )
        .await
    }

    // ── Delta-upload primitives ──────────────────────────────────
    //
    // The delta protocol ("upload only what changed") lets a client claim
    // chunks by hash instead of sending their bytes. Two invariants keep
    // that from becoming a content oracle or a poisoning vector:
    //
    // 1. **Ownership**: without bytes, a caller may only claim chunks that
    //    are already reachable through their own files (live OR trashed,
    //    since trash is a deferred-delete state — the user can restore the
    //    file at any time, so the content is still theirs), or unreferenced
    //    orphans (ref_count = 0 — i.e. "I just uploaded it"). Everything
    //    else must be uploaded; the store dedups it on write.
    // 2. **Verification**: a declared file_hash is never trusted — the
    //    commit re-reads the proposed chunk sequence server-side and
    //    recomputes BLAKE3 before any manifest row exists. A forged hash
    //    would otherwise poison future whole-file dedup hits for OTHER
    //    users uploading the genuine content.
    //
    // The download direction reuses invariant 1: a chunk's bytes are only
    // served to callers whose own files already reference it.

    /// The ordered chunk list composing `file_hash`, for the delta-download
    /// manifest: `(chunks[(hash, size)], total_size)`.
    ///
    /// Legacy whole-file blobs (pre-CDC, not yet re-chunked) are presented
    /// as a single-chunk manifest of themselves — the chunk download path
    /// can serve them directly, so sync clients need no special case.
    pub async fn manifest_chunk_list(
        &self,
        file_hash: &str,
    ) -> Result<Option<(Vec<(String, u64)>, u64)>, DomainError> {
        let manifest = sqlx::query_as::<_, (Vec<String>, Vec<i64>, i64)>(
            "SELECT chunk_hashes, chunk_sizes, total_size
               FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(file_hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Manifest lookup: {e}")))?;

        if let Some((hashes, sizes, total)) = manifest {
            let chunks = hashes
                .into_iter()
                .zip(sizes.into_iter().map(|s| s as u64))
                .collect();
            return Ok(Some((chunks, total as u64)));
        }

        // Legacy fallback: the blob is its own single chunk.
        let legacy = sqlx::query_scalar::<_, i64>("SELECT size FROM storage.blobs WHERE hash = $1")
            .bind(file_hash)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Legacy blob lookup: {e}"))
            })?;
        Ok(legacy.map(|size| (vec![(file_hash.to_string(), size as u64)], size as u64)))
    }

    /// Sizes of the given chunk hashes from the dedup index, keyed by hash.
    /// Hashes without a row are simply absent from the result.
    pub async fn chunk_sizes(
        &self,
        hashes: &[String],
    ) -> Result<std::collections::HashMap<String, u64>, DomainError> {
        if hashes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        sqlx::query_as::<_, (String, i64)>(
            "SELECT hash, size FROM storage.blobs WHERE hash = ANY($1)",
        )
        .bind(hashes)
        .fetch_all(self.pool.as_ref())
        .await
        .map(|rows| rows.into_iter().map(|(h, s)| (h, s as u64)).collect())
        .map_err(|e| DomainError::internal_error("Dedup", format!("chunk_sizes query: {e}")))
    }

    /// Read-ahead depth the backend recommends for multi-chunk drains
    /// (1 local, 8 for request-latency-bound object stores) — see
    /// `BlobStorageBackend::read_prefetch` and benches/BLOB-PREFETCH.md.
    pub fn read_prefetch(&self) -> usize {
        self.backend.read_prefetch()
    }

    /// Stream one chunk's raw bytes from the backend. The caller is
    /// responsible for entitlement (see [`claimable_chunks`]).
    pub async fn chunk_stream(
        &self,
        hash: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, DomainError>
    {
        self.open_blob(hash).await
    }

    async fn open_blob(&self, hash: &str) -> Result<BlobStream, DomainError> {
        self.backend
            .get_blob_stream(hash)
            .await
            .inspect_err(|e| forget_if_gone(&self.known_chunks, hash, e))
    }

    /// Of `hashes` (distinct), the subset `caller_id` may claim without
    /// uploading bytes: chunks referenced by manifests of files in drives
    /// where the caller holds a **writable role** (owner / editor /
    /// contributor), or directly referenced as (legacy) whole-file blobs
    /// under the same predicate. Backed by the GIN index on
    /// `chunk_manifests.chunk_hashes`.
    ///
    /// Post-D7 (`project_d7_policy_calls` LOCKED design): entitlement is
    /// drive-membership + writable-role, not the legacy `user_id`
    /// filter. Viewers/commenters are excluded — they can't legitimately
    /// upload content into a drive, so they can't claim
    /// "already-uploaded" via dedup. Group memberships (direct +
    /// transitive) are expanded inline through
    /// `storage.caller_group_ids($2)`.
    ///
    /// Trashed files count as ownership: a trashed file's content is still
    /// under the caller's writable scope (restorable until trash-empty),
    /// so a re-upload of the same content should hit the dedup fast path
    /// instead of forcing the caller to re-send bytes they already have
    /// on the server. Must stay in lockstep with [`pin_claimable_chunks`],
    /// which actually bumps the ref_count using the same entitlement set.
    pub async fn claimable_chunks(
        &self,
        caller_id: uuid::Uuid,
        hashes: &[String],
    ) -> Result<HashSet<String>, DomainError> {
        if hashes.is_empty() {
            return Ok(HashSet::new());
        }
        sqlx::query_scalar::<_, String>(
            "SELECT c.h FROM UNNEST($1::text[]) AS c(h)
              WHERE EXISTS (
                        SELECT 1
                          FROM storage.files f
                          JOIN storage.chunk_manifests m ON m.file_hash = f.blob_hash
                         WHERE m.chunk_hashes @> ARRAY[c.h]
                           AND EXISTS (
                                 SELECT 1 FROM storage.role_grants g
                                  WHERE g.resource_type = 'drive'
                                    AND g.resource_id   = f.drive_id
                                    AND g.role IN ('owner', 'editor', 'contributor')
                                    AND (g.expires_at IS NULL OR g.expires_at > NOW())
                                    AND (
                                          (g.subject_type = 'user'  AND g.subject_id = $2)
                                       OR (g.subject_type = 'group' AND g.subject_id IN
                                               (SELECT storage.caller_group_ids($2)))
                                        )
                               )
                    )
                 OR EXISTS (
                        SELECT 1 FROM storage.files f2
                         WHERE f2.blob_hash = c.h
                           AND EXISTS (
                                 SELECT 1 FROM storage.role_grants g
                                  WHERE g.resource_type = 'drive'
                                    AND g.resource_id   = f2.drive_id
                                    AND g.role IN ('owner', 'editor', 'contributor')
                                    AND (g.expires_at IS NULL OR g.expires_at > NOW())
                                    AND (
                                          (g.subject_type = 'user'  AND g.subject_id = $2)
                                       OR (g.subject_type = 'group' AND g.subject_id IN
                                               (SELECT storage.caller_group_ids($2)))
                                        )
                               )
                    )",
        )
        .bind(hashes)
        .bind(caller_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map(|rows| rows.into_iter().collect())
        .map_err(|e| DomainError::internal_error("Dedup", format!("claimable_chunks query: {e}")))
    }

    /// Pin one reference on each of `hashes` (distinct) that the caller is
    /// entitled to claim — writably-scoped chunks (see [`claimable_chunks`])
    /// or unreferenced orphans (`ref_count = 0`, the just-uploaded state).
    /// One statement: entitlement check and bump are atomic per row, so a
    /// concurrent last-reference delete can never be resurrected and a
    /// non-entitled hash is simply not returned.
    ///
    /// Post-D7 (`project_d7_policy_calls` LOCKED): entitlement uses the
    /// same drive-membership + writable-role predicate as
    /// [`claimable_chunks`] — MUST STAY IN LOCKSTEP with that query.
    /// Group memberships resolve through `storage.caller_group_ids($2)`.
    ///
    /// Entitlement includes files in trash: a trashed file is still
    /// within the caller's writable scope, the content is still theirs
    /// to re-reference, and the race with trash-empty is handled the
    /// same way as `add_reference` — if GC has already deleted the blob
    /// row, the UPDATE affects 0 rows and the hash is simply absent from
    /// the returned set.
    ///
    /// Returns the set actually pinned; the caller compares against its
    /// input and reports the difference as `still_missing`.
    pub async fn pin_claimable_chunks(
        &self,
        caller_id: uuid::Uuid,
        hashes: &[String],
    ) -> Result<HashSet<String>, DomainError> {
        if hashes.is_empty() {
            return Ok(HashSet::new());
        }
        sqlx::query_scalar::<_, String>(
            "UPDATE storage.blobs b
                SET ref_count = ref_count + 1
              WHERE b.hash = ANY($1)
                AND ( b.ref_count = 0
                      OR EXISTS (
                             SELECT 1
                               FROM storage.files f
                               JOIN storage.chunk_manifests m ON m.file_hash = f.blob_hash
                              WHERE m.chunk_hashes @> ARRAY[b.hash::text]
                                AND EXISTS (
                                      SELECT 1 FROM storage.role_grants g
                                       WHERE g.resource_type = 'drive'
                                         AND g.resource_id   = f.drive_id
                                         AND g.role IN ('owner', 'editor', 'contributor')
                                         AND (g.expires_at IS NULL OR g.expires_at > NOW())
                                         AND (
                                               (g.subject_type = 'user'  AND g.subject_id = $2)
                                            OR (g.subject_type = 'group' AND g.subject_id IN
                                                    (SELECT storage.caller_group_ids($2)))
                                             )
                                    )
                         )
                      OR EXISTS (
                             SELECT 1 FROM storage.files f2
                              WHERE f2.blob_hash = b.hash
                                AND EXISTS (
                                      SELECT 1 FROM storage.role_grants g
                                       WHERE g.resource_type = 'drive'
                                         AND g.resource_id   = f2.drive_id
                                         AND g.role IN ('owner', 'editor', 'contributor')
                                         AND (g.expires_at IS NULL OR g.expires_at > NOW())
                                         AND (
                                               (g.subject_type = 'user'  AND g.subject_id = $2)
                                            OR (g.subject_type = 'group' AND g.subject_id IN
                                                    (SELECT storage.caller_group_ids($2)))
                                             )
                                    )
                         ) )
              RETURNING b.hash",
        )
        .bind(hashes)
        .bind(caller_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map(|rows| rows.into_iter().collect())
        .map_err(|e| {
            DomainError::internal_error("Dedup", format!("pin_claimable_chunks query: {e}"))
        })
    }

    /// Release one reference per distinct hash — the public counterpart of
    /// [`pin_claimable_chunks`] for aborted commits. Best-effort.
    pub async fn release_pinned_chunks(&self, hashes: &[String]) {
        self.release_chunk_refs(self.pool.as_ref(), hashes).await;
    }

    /// Store client-provided loose chunks (delta upload, step 2).
    ///
    /// Each element of `frames` is one chunk's raw bytes (the wire framing
    /// is the interface layer's concern). The hash is ALWAYS computed
    /// server-side — a declared hash is never trusted for content
    /// addressing. Chunks are written unsynced, made durable with one
    /// batched sweep, then registered at `ref_count = 0`: unreferenced
    /// orphans that either get pinned by a following commit or swept by
    /// the periodic GC if the client never returns. `ON CONFLICT DO
    /// NOTHING` keeps existing rows' reference counts untouched.
    ///
    /// Returns `(hash, size)` per frame, in input order.
    pub async fn store_loose_chunks<S>(&self, frames: S) -> Result<Vec<(String, u64)>, DomainError>
    where
        S: Stream<Item = Result<Bytes, DomainError>> + Send,
    {
        futures::pin_mut!(frames);

        let mut received: Vec<(String, u64)> = Vec::new();
        let mut new_rows: Vec<(String, i64)> = Vec::new();
        // Intra-request dedup set keyed on the raw 32-byte BLAKE3 digest
        // (`[u8; 32]`, `Copy` — no per-distinct-chunk 64-byte `String` heap
        // key), mirroring the streaming ingest loop (benches/ROUND17.md §D2).
        // hex ↔ digest is bijective, so membership is identical to the old
        // `HashSet<String>`.
        let mut seen: HashSet<[u8; 32]> = HashSet::new();

        while let Some(frame) = frames.next().await {
            let data = frame?;
            if data.len() > CDC_MAX_CHUNK {
                return Err(DomainError::validation_error(format!(
                    "Chunk frame of {} bytes exceeds the {CDC_MAX_CHUNK}-byte maximum",
                    data.len()
                )));
            }
            let digest = blake3::hash(&data);
            let hash = digest.to_hex().to_string();
            let len = data.len();
            if seen.insert(*digest.as_bytes()) {
                // `rewrite`: see `settle_batch`.
                let rewrite = !cancel_deletions(self.pool.as_ref(), &[&hash])
                    .await?
                    .is_empty();
                if rewrite {
                    self.backend
                        .put_blob_from_bytes_replace(&hash, data)
                        .await?;
                } else {
                    self.backend
                        .put_blob_from_bytes_unsynced(&hash, data)
                        .await?;
                }
                // First occurrence: `received` needs a copy, `new_rows` moves it.
                received.push((hash.clone(), len as u64));
                new_rows.push((hash, len as i64));
            } else {
                // Duplicate within this request — move the hex into `received`
                // (no clone; the blob is already registered by its first
                // occurrence). Same `received` sequence, input order preserved.
                received.push((hash, len as u64));
            }
        }

        if !new_rows.is_empty() {
            // Durability before visibility — same invariant as the ingest
            // engine: no PG row may ever point at unsynced bytes.
            // `new_rows` is owned and dead after this block — unzip (move the
            // hash Strings out) instead of cloning each one for the reshape +
            // UNNEST bind. (benches/ROUND23.md §U1)
            let (hashes, sizes): (Vec<String>, Vec<i64>) = new_rows.into_iter().unzip();
            self.backend.sync_blobs(&hashes).await?;
            sqlx::query(
                "INSERT INTO storage.blobs (hash, size, ref_count, orphaned_at)
                 SELECT h, s, 0, now() FROM UNNEST($1::text[], $2::bigint[]) AS t(h, s)
                 ON CONFLICT (hash) DO NOTHING",
            )
            .bind(&hashes)
            .bind(&sizes)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to register chunks: {e}"))
            })?;
        }

        Ok(received)
    }

    /// Verification read for the delta commit: stream the proposed chunk
    /// sequence from the backend, recompute the whole-file BLAKE3 and
    /// capture the first bytes for MIME sniffing. The caller must hold a
    /// pin on every chunk (so a concurrent GC cannot pull bytes out from
    /// under the read). Also validates each chunk's actual size against
    /// the declared one — the manifest's Range arithmetic depends on it.
    pub async fn hash_chunk_sequence(
        &self,
        chunks: Vec<(String, u64)>,
        sniff_len: usize,
    ) -> Result<(String, Vec<u8>), DomainError> {
        let mut hasher = blake3::Hasher::new();
        let mut head: Vec<u8> = Vec::with_capacity(sniff_len.min(16 * 1024));

        // Overlap the NEXT chunk's open with the current chunk's hash+drain
        // — the same `buffered(read_prefetch)` combinator as the download
        // path (benches/BLOB-PREFETCH.md measured +7-12 % on local disk;
        // request-latency-bound object stores gain far more). Hashing stays
        // strictly in manifest order: `buffered` yields in input order.
        let prefetch = self.backend.read_prefetch().max(1);
        let backend = self.backend.clone();
        let known = self.known_chunks.clone();
        let mut opened = futures::stream::iter(chunks)
            .map(move |(hash, declared_size)| {
                let backend = backend.clone();
                let known = known.clone();
                async move {
                    backend
                        .get_blob_stream(&hash)
                        .await
                        .inspect_err(|e| forget_if_gone(&known, &hash, e))
                        .map(|s| (hash, declared_size, s))
                }
            })
            .buffered(prefetch);

        while let Some(next) = opened.next().await {
            let (hash, declared_size, mut stream) = next?;
            let (hash, declared_size) = (&hash, &declared_size);
            let mut actual: u64 = 0;
            while let Some(part) = stream.next().await {
                let part = part.map_err(|e| {
                    DomainError::internal_error(
                        "Dedup",
                        format!("Verification read of chunk {hash}: {e}"),
                    )
                })?;
                actual += part.len() as u64;
                hasher.update(&part);
                if head.len() < sniff_len {
                    let take = (sniff_len - head.len()).min(part.len());
                    head.extend_from_slice(&part[..take]);
                }
            }
            if actual != *declared_size {
                return Err(DomainError::validation_error(format!(
                    "Chunk {hash} is {actual} bytes, manifest declares {declared_size}"
                )));
            }
        }

        Ok((hasher.finalize().to_hex().to_string(), head))
    }

    /// Bump a manifest's ref_count if it exists; returns its total_size.
    /// Single statement — no window between the existence check and the bump.
    async fn bump_manifest_if_exists(&self, file_hash: &str) -> Result<Option<i64>, DomainError> {
        let bumped = sqlx::query_scalar::<_, i64>(
            "UPDATE storage.chunk_manifests SET ref_count = ref_count + 1
              WHERE file_hash = $1
              RETURNING total_size",
        )
        .bind(file_hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("Dedup", format!("Failed to bump manifest ref_count: {e}"))
        })?;

        if bumped.is_some() {
            audit_ref_count(
                refcount_audit_table::CHUNK_MANIFESTS,
                file_hash,
                1,
                refcount_audit_source::BUMP_MANIFEST_IF_EXISTS,
            );
        }
        Ok(bumped)
    }

    /// Stream → chunk store, WITHOUT creating a manifest.
    ///
    /// Splits the stream with FastCDC while computing per-chunk and
    /// whole-stream BLAKE3 hashes, then settles each batch of distinct
    /// chunks against PG:
    ///
    /// 1. ONE `UPDATE … RETURNING` per batch pins every already-known chunk
    ///    (`ref_count + 1` — protecting it from a concurrent last-reference
    ///    delete for the rest of the upload) and atomically classifies the
    ///    remaining hashes as new. No check-then-bump TOCTOU window.
    /// 2. New chunks are written to the backend unsynced with bounded
    ///    concurrency; chunks the store already has are dropped from RAM
    ///    without any disk I/O.
    /// 3. At end of stream, ONE `sync_blobs` sweep makes the new chunks
    ///    durable, then ONE batched INSERT registers them (`ON CONFLICT`
    ///    bumps instead — a concurrent identical upload may have registered
    ///    the same brand-new chunk first). Durability before visibility.
    ///
    /// `ref_count` is taken once per *distinct* chunk — symmetric with
    /// `remove_manifest_reference`, which decrements via
    /// `WHERE hash = ANY(chunk_hashes)` (each row once). A repeated chunk
    /// (zero-filled regions, concatenated archives) must not over-count or
    /// the blob leaks forever.
    ///
    /// If the returned references are not attached to a manifest, the caller
    /// must hand them back via `release_chunk_refs`. If this future is
    /// dropped mid-stream (client disconnect), the internal guard rolls the
    /// session back in a spawned task.
    async fn ingest_chunks_from_stream<S>(
        &self,
        source: S,
    ) -> Result<ChunkIngestOutcome, DomainError>
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send,
    {
        let guard = IngestGuard::new(self.pool.clone(), self.backend.clone());

        let reader = StreamReader::new(Box::pin(source));
        let mut chunker = fastcdc::v2020::AsyncStreamCDC::new(
            reader,
            CDC_MIN_CHUNK,
            CDC_AVG_CHUNK,
            CDC_MAX_CHUNK,
        );
        let chunk_stream = chunker.as_stream();
        futures::pin_mut!(chunk_stream);

        let mut file_hasher = blake3::Hasher::new();
        let mut total_size: u64 = 0;
        let mut chunk_hashes: Vec<String> = Vec::new();
        let mut chunk_sizes: Vec<u64> = Vec::new();
        // Keyed on the raw 32-byte BLAKE3 digest (`Copy`, no heap) rather than
        // the 64-char hex String: the intra-upload dedup set no longer clones a
        // String per chunk, holds 32-byte inline keys, and hashes 32 bytes not
        // 64 on every membership test (benches/ROUND17.md §D2).
        let mut session_seen: HashSet<[u8; 32]> = HashSet::new();
        let mut pending: Vec<(String, Bytes)> = Vec::new();
        let mut pending_bytes: usize = 0;
        // Depth-1 settle pipeline: batch N settles on a spawned task while
        // the loop keeps reading/chunking/hashing batch N+1 from the source
        // — the inline shape froze the reader (and the client's socket) for
        // every settle (benches/INGEST-OVERLAP.md). The task records into
        // the guard's shared state under its lock, so rollback stays exact
        // even if this future is dropped mid-settle.
        let mut in_flight: Option<tokio::task::JoinHandle<Result<(), DomainError>>> = None;

        /// Await the previous batch's settle, mapping panics/aborts to a
        /// domain error so both are compensated identically.
        async fn join_settle(
            handle: tokio::task::JoinHandle<Result<(), DomainError>>,
        ) -> Result<(), DomainError> {
            match handle.await {
                Ok(res) => res,
                Err(e) => Err(DomainError::internal_error(
                    "Dedup",
                    format!("Chunk settle task failed: {e}"),
                )),
            }
        }

        while let Some(item) = chunk_stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(e) => {
                    if let Some(handle) = in_flight.take() {
                        let _ = join_settle(handle).await;
                    }
                    guard.rollback().await;
                    return Err(DomainError::internal_error(
                        "Dedup",
                        format!("Upload stream failed: {e}"),
                    ));
                }
            };

            let data = chunk.data;
            total_size += data.len() as u64;
            // Per-chunk hashing is ≤ 1 MiB of BLAKE3 (< 1 ms) — cheaper than
            // a spawn_blocking round-trip per chunk.
            file_hasher.update(&data);
            let digest = blake3::hash(&data);
            let hash = digest.to_hex().to_string();
            chunk_sizes.push(data.len() as u64);

            // The hex `hash` is materialised once. A genuinely new chunk needs
            // it in three places — the ordered manifest, the dedup set key and
            // the backend write — but the set keys on the raw digest (no clone),
            // so only `chunk_hashes` is cloned before `pending` takes the
            // original. A duplicate within this upload needs it only for the
            // manifest: the `else` moves it in, no clone (benches/ROUND17.md §D2).
            if session_seen.insert(*digest.as_bytes()) {
                pending_bytes += data.len();
                chunk_hashes.push(hash.clone());
                pending.push((hash, Bytes::from(data)));
                if pending.len() >= Self::FLUSH_MAX_CHUNKS || pending_bytes >= Self::FLUSH_MAX_BYTES
                {
                    if let Some(handle) = in_flight.take()
                        && let Err(e) = join_settle(handle).await
                    {
                        guard.rollback().await;
                        return Err(e);
                    }
                    let batch = std::mem::take(&mut pending);
                    let handle = tokio::spawn(Self::settle_batch(
                        self.pool.clone(),
                        self.backend.clone(),
                        self.known_chunks.clone(),
                        guard.state.clone(),
                        batch,
                    ));
                    // Bench/ops escape hatch: OXICLOUD_INGEST_OVERLAP=0
                    // reproduces the old inline-settle behaviour (await the
                    // batch before reading on) — used by
                    // benches/INGEST-OVERLAP.md for an in-binary A/B.
                    if ingest_overlap_enabled() {
                        in_flight = Some(handle);
                    } else if let Err(e) = join_settle(handle).await {
                        guard.rollback().await;
                        return Err(e);
                    }
                    pending_bytes = 0;
                }
            } else {
                // Duplicate within this upload: only the ordered manifest needs
                // the hash. Move it in — no set/pending copy, zero extra allocs.
                chunk_hashes.push(hash);
            }
        }

        if let Some(handle) = in_flight.take()
            && let Err(e) = join_settle(handle).await
        {
            guard.rollback().await;
            return Err(e);
        }
        if let Err(e) = Self::settle_batch(
            self.pool.clone(),
            self.backend.clone(),
            self.known_chunks.clone(),
            guard.state.clone(),
            std::mem::take(&mut pending),
        )
        .await
        {
            guard.rollback().await;
            return Err(e);
        }

        // ── Durability before visibility for the new chunks ──────
        // One batched fsync sweep (no-op for remote backends, durable on
        // PUT), then one batched INSERT. A crash before the INSERT leaves
        // only unreferenced files; never a row pointing at unsynced bytes.
        // No settle is in flight past this point — the lock is uncontended.
        let (new_hashes, new_sizes): (Vec<String>, Vec<i64>) = {
            let st = guard.state.lock().await;
            (
                st.written.iter().map(|(h, _)| h.clone()).collect(),
                st.written.iter().map(|(_, s)| *s).collect(),
            )
        };
        if !new_hashes.is_empty() {
            if let Err(e) = self.backend.sync_blobs(&new_hashes).await {
                guard.rollback().await;
                return Err(e);
            }

            let registered = sqlx::query(
                "INSERT INTO storage.blobs (hash, size, ref_count)
                 SELECT h, s, 1 FROM UNNEST($1::text[], $2::bigint[]) AS t(h, s)
                 ON CONFLICT (hash) DO UPDATE
                   SET ref_count = storage.blobs.ref_count + 1, orphaned_at = NULL",
            )
            .bind(&new_hashes)
            .bind(&new_sizes)
            .execute(self.pool.as_ref())
            .await;

            if let Err(e) = registered {
                guard.rollback().await;
                return Err(DomainError::internal_error(
                    "Dedup",
                    format!("Failed to register chunks: {e}"),
                ));
            }
        }

        let newly_written = new_hashes.len();
        guard.disarm();

        Ok(ChunkIngestOutcome {
            file_hash: file_hasher.finalize().to_hex().to_string(),
            total_size,
            chunk_hashes,
            chunk_sizes,
            newly_written,
        })
    }

    /// Settle one batch of distinct in-RAM chunks against PG + the backend.
    ///
    /// Static (no `&self`) so the ingest loop can run it on a spawned task
    /// and keep consuming the source stream while the batch settles — the
    /// inline shape stalled the reader for the whole settle every 8 MiB
    /// (benches/INGEST-OVERLAP.md). The shared-state lock is held for the
    /// entire batch: pinned hashes and written chunks are recorded
    /// progressively under it, so a failure (or a rollback racing this
    /// settle) leaves nothing untracked.
    async fn settle_batch(
        pool: Arc<PgPool>,
        backend: Arc<dyn BlobStorageBackend>,
        known_chunks: KnownChunks,
        state: Arc<tokio::sync::Mutex<IngestState>>,
        batch: Vec<(String, Bytes)>,
    ) -> Result<(), DomainError> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut guard = state.lock().await;

        // Pin-or-classify in one statement: rows that exist take this
        // session's reference NOW; hashes not returned don't exist and are
        // ours to write. Bind borrowed `&str`s — sqlx encodes `&[&str]` to
        // `text[]` identically to the owned Strings the old `.clone()` built,
        // so no per-chunk hash String is allocated just to run the query
        // (the pattern favorites_pg_repository.rs:271 already uses). The
        // borrow is scoped so it ends before `batch` is moved below.
        let pinned: HashSet<String> = {
            let hashes: Vec<&str> = batch.iter().map(|(h, _)| h.as_str()).collect();
            sqlx::query_scalar::<_, String>(
                "UPDATE storage.blobs SET ref_count = ref_count + 1, orphaned_at = NULL
                  WHERE hash = ANY($1)
                  RETURNING hash",
            )
            .bind(&hashes)
            .fetch_all(pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to pin existing chunks: {e}"))
            })?
            .into_iter()
            .collect()
        };

        // The pins are recorded before anything below can fail.
        guard.pinned.extend(pinned.iter().cloned());
        let (known, to_write): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .partition(|(hash, _)| pinned.contains(hash));

        // ── A row is no proof that the storage has the bytes (Enoiko #193) ──
        // We hold them right now, so store what is gone instead of dropping
        // it. `replace` is durable on return and atomic for a reader.
        let hashes = known.iter().map(|(hash, _)| hash.clone()).collect();
        let missing = missing_from_storage(&backend, &known_chunks, hashes).await?;
        if !missing.is_empty() {
            let storage = backend.uncached().unwrap_or_else(|| backend.clone());
            let restored: Vec<String> = stream::iter(known)
                .filter(|(hash, _)| std::future::ready(missing.contains(hash)))
                .map(|(hash, data)| {
                    let storage = storage.clone();
                    async move {
                        storage.put_blob_from_bytes_replace(&hash, data).await?;
                        Ok::<_, DomainError>(hash)
                    }
                })
                .buffer_unordered(Self::CHUNK_UPLOAD_CONCURRENCY)
                .try_collect()
                .await?;
            tracing::warn!(
                target: "audit",
                event = "storage.chunks_restored",
                reason = "missing_from_active_storage",
                count = restored.len(),
                sample = %restored[0],
                "👮🏻‍♂️ known content was missing in the active storage and has been \
                 stored again from an upload. Run backend_consistency to see what \
                 else is missing",
            );
        }
        if to_write.is_empty() {
            return Ok(());
        }

        // ── Cancel any queued deletion for the chunks we are about to write ──
        //
        // These hashes have NO live `storage.blobs` row — that is exactly what
        // made them "ours to write" above — and a hash with no row is precisely
        // the state `dedup_gc` leaves behind when it reaps: row deleted, deletion
        // intent queued, bytes still on the backend. So the bytes we are about to
        // rely on may be scheduled for unlinking.
        //
        // `DELETE … RETURNING` is the whole serialisation, and the ordering is
        // what makes it correct: cancel BEFORE writing.
        //
        //   * Row present → we delete it, `backend_reclaim` can never act on that
        //     hash again, and our write stands.
        //   * Row absent because the drain already committed → the bytes are gone
        //     with it, so the write below actually writes.
        //   * Drain mid-unlink, holding the row lock → this DELETE WAITS for its
        //     transaction, and once it commits we are in the previous case.
        //
        // The wait is the point. A plain `DELETE` blocks where the drain's
        // `FOR UPDATE SKIP LOCKED` skips, and that asymmetry is deliberate: the
        // drain has a thousand other rows it could do, while this upload needs
        // *this* hash and proceeding as though the object were safe is the
        // data-loss outcome.
        //
        // Without this, the deletion queue would make things WORSE than the
        // best-effort unlink it replaced: the window between "row reaped" and
        // "bytes unlinked" grows from sub-second to the drain interval, and an
        // upload landing inside it would adopt bytes about to be deleted.
        let contested: HashSet<String> = {
            let hashes: Vec<&str> = to_write.iter().map(|(h, _)| h.as_str()).collect();
            cancel_deletions(pool.as_ref(), &hashes).await?
        };

        // Unsynced writes — durability comes from the single end-of-stream
        // sweep, before any PG row references these chunks.
        let results: Vec<Result<(String, i64), DomainError>> = stream::iter(to_write)
            .map(|(hash, data)| {
                let backend = backend.clone();
                let rewrite = contested.contains(&hash);
                async move {
                    let len = data.len() as i64;
                    if rewrite {
                        // Queued for deletion means nothing referenced these
                        // bytes, so their provenance is unverified — a truncated
                        // or half-written object from an earlier failure would be
                        // silently adopted by the idempotent-skip path, which
                        // writes nothing when the object merely EXISTS. Rewrite
                        // instead. Paid only on this rare path, and it makes a
                        // re-upload self-heal an orphan rather than inherit it.
                        backend.put_blob_from_bytes_replace(&hash, data).await?;
                    } else {
                        backend.put_blob_from_bytes_unsynced(&hash, data).await?;
                    }
                    Ok((hash, len))
                }
            })
            .buffer_unordered(Self::CHUNK_UPLOAD_CONCURRENCY)
            .collect()
            .await;

        let mut first_err: Option<DomainError> = None;
        for result in results {
            match result {
                Ok(row) => guard.written.push(row),
                Err(e) => first_err = first_err.or(Some(e)),
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // ── Reference counting ───────────────────────────────────────

    /// Check if a blob with the given hash exists (manifest or legacy).
    pub async fn blob_exists(&self, hash: &str) -> bool {
        // Check manifest first
        let manifest = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM storage.chunk_manifests WHERE file_hash = $1)",
        )
        .bind(hash)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap_or(false);

        if manifest {
            return true;
        }

        // Legacy blob
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM storage.blobs WHERE hash = $1)")
            .bind(hash)
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap_or(false)
    }

    /// Returns `true` if the caller has a **writable role** on at least one
    /// drive containing a (possibly trashed) file that references the blob
    /// identified by `hash`.
    ///
    /// Post-D7 (`project_d7_policy_calls` LOCKED): same
    /// drive-membership + writable-role predicate as
    /// [`claimable_chunks`] / [`pin_claimable_chunks`] — MUST stay in
    /// lockstep with them. Group memberships (direct + transitive)
    /// expand inline via `storage.caller_group_ids($2)`. Viewers /
    /// commenters are excluded — they can't legitimately upload into
    /// a drive, so they can't claim "already-uploaded" via dedup.
    pub async fn user_owns_blob_reference(&self, hash: &str, user_id: &str) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(
                SELECT 1
                  FROM storage.files f
                 WHERE f.blob_hash = $1
                   AND EXISTS (
                         SELECT 1 FROM storage.role_grants g
                          WHERE g.resource_type = 'drive'
                            AND g.resource_id   = f.drive_id
                            AND g.role IN ('owner', 'editor', 'contributor')
                            AND (g.expires_at IS NULL OR g.expires_at > NOW())
                            AND (
                                  (g.subject_type = 'user'  AND g.subject_id = $2::uuid)
                               OR (g.subject_type = 'group' AND g.subject_id IN
                                       (SELECT storage.caller_group_ids($2::uuid)))
                                )
                       )
             )",
        )
        .bind(hash)
        .bind(user_id)
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap_or(false)
    }

    /// Batch variant of [`Self::user_owns_blob_reference`]: given candidate
    /// hashes, return the subset the caller can already reference — in ONE
    /// query (backed by `idx_files_blob_hash`). Lets a client hash a whole
    /// upload set and learn which files it can skip with a single round trip
    /// instead of one probe per file.
    ///
    /// Post-D7: same drive-membership + writable-role predicate as the
    /// single check. Anti-enumeration is preserved — only hashes present
    /// in a drive the caller can write to come back.
    pub async fn user_owned_blob_references(
        &self,
        hashes: &[String],
        user_id: &str,
    ) -> Vec<String> {
        if hashes.is_empty() {
            return Vec::new();
        }
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT f.blob_hash
               FROM storage.files f
              WHERE f.blob_hash = ANY($1)
                AND EXISTS (
                      SELECT 1 FROM storage.role_grants g
                       WHERE g.resource_type = 'drive'
                         AND g.resource_id   = f.drive_id
                         AND g.role IN ('owner', 'editor', 'contributor')
                         AND (g.expires_at IS NULL OR g.expires_at > NOW())
                         AND (
                               (g.subject_type = 'user'  AND g.subject_id = $2::uuid)
                            OR (g.subject_type = 'group' AND g.subject_id IN
                                    (SELECT storage.caller_group_ids($2::uuid)))
                             )
                    )",
        )
        .bind(hashes)
        .bind(user_id)
        .fetch_all(self.pool.as_ref())
        .await
        .unwrap_or_default()
    }

    /// List every file row referencing `hash` — live AND trashed —
    /// up to `limit + 1` so the caller can distinguish "complete
    /// fan-out" from "there is more". Trashed rows are included
    /// because they still hold a blob reference (ref_count only drops
    /// when the trash entry is purged), so excluding them would hide
    /// bytes the user needs to see to understand why deletion of a
    /// live sibling may not free storage. The caller surfaces this
    /// via the per-row `is_trashed` flag.
    ///
    /// No authz filter applied here — the handler filters to the
    /// caller's Read-visible subset via `check_files_read_batch` so
    /// the engine's per-drive role cache is reused, and the SQL path
    /// stays a cheap `idx_files_blob_hash` lookup. Rows ordered by
    /// `(created_at, id)` so the same page contents come back on
    /// repeat probes.
    ///
    /// §9b Layer 2 of `docs/plan/photos-resources-migration.md`.
    pub async fn list_files_by_blob_hash(&self, hash: &str, limit: i64) -> Vec<FileBlobSiblingRow> {
        sqlx::query_as::<_, FileBlobSiblingRow>(
            "SELECT f.id,
                    f.name,
                    f.drive_id,
                    f.folder_id,
                    fo.name AS folder_name,
                    f.is_trashed
               FROM storage.files f
          LEFT JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE f.blob_hash = $1
              ORDER BY f.created_at ASC, f.id ASC
              LIMIT $2",
        )
        .bind(hash)
        .bind(limit)
        .fetch_all(self.pool.as_ref())
        .await
        .unwrap_or_default()
    }

    /// Get metadata for a blob (manifest-aware with legacy fallback).
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    pub async fn get_blob_metadata(&self, hash: &str) -> Option<BlobMetadataDto> {
        // Check manifest first
        let manifest = sqlx::query_as::<_, (i64, i32, Option<String>)>(
            "SELECT total_size, ref_count, content_type
             FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .ok()
        .flatten();

        if let Some((total_size, ref_count, content_type)) = manifest {
            return Some(BlobMetadataDto {
                hash: hash.to_owned(),
                size: total_size as u64,
                ref_count: ref_count as u32,
                content_type,
            });
        }

        // Legacy blob
        let row = sqlx::query_as::<_, (String, i64, i32, Option<String>)>(
            "SELECT hash, size, ref_count, content_type FROM storage.blobs WHERE hash = $1",
        )
        .bind(hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .ok()
        .flatten()?;

        Some(BlobMetadataDto {
            hash: row.0,
            size: row.1 as u64,
            ref_count: row.2 as u32,
            content_type: row.3,
        })
    }

    /// Add a reference (manifest-aware with legacy fallback).
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    pub async fn add_reference(&self, hash: &str) -> Result<(), DomainError> {
        // Try manifest first
        let manifest_affected = sqlx::query(
            "UPDATE storage.chunk_manifests SET ref_count = ref_count + 1 WHERE file_hash = $1",
        )
        .bind(hash)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("Dedup", format!("Failed to add manifest ref: {}", e))
        })?
        .rows_affected();

        if manifest_affected > 0 {
            audit_ref_count(
                refcount_audit_table::CHUNK_MANIFESTS,
                hash,
                1,
                refcount_audit_source::ADD_REFERENCE_MANIFEST,
            );
            return Ok(());
        }

        // Legacy blob
        let rows_affected =
            sqlx::query(
                "UPDATE storage.blobs SET ref_count = ref_count + 1, orphaned_at = NULL WHERE hash = $1",
            )
                .bind(hash)
                .execute(self.pool.as_ref())
                .await
                .map_err(|e| {
                    DomainError::internal_error(
                        "Dedup",
                        format!("Failed to increment ref_count: {}", e),
                    )
                })?
                .rows_affected();

        if rows_affected == 0 {
            return Err(DomainError::new(
                ErrorKind::NotFound,
                "Blob",
                format!("Blob not found: {}", hash),
            ));
        }

        audit_ref_count(
            refcount_audit_table::BLOBS,
            hash,
            1,
            refcount_audit_source::ADD_REFERENCE_LEGACY,
        );
        Ok(())
    }

    /// [`Self::add_reference`] for an upload that sends no bytes: `NotFound`
    /// when the storage does not hold all of the content, so that the client
    /// sends it (Enoiko #193).
    pub async fn add_reference_if_stored(&self, hash: &str) -> Result<(), DomainError> {
        let chunks = match self.manifest_cached(hash).await? {
            Some(manifest) => manifest.chunk_hashes.clone(),
            None => vec![hash.to_string()],
        };
        if !self.missing_chunks(&chunks).await?.is_empty() {
            return Err(DomainError::not_found("Blob", hash));
        }
        self.add_reference(hash).await
    }

    /// Hand back one reference that will not be committed (rejected upload).
    /// A failure leaves a surplus reference — a leak, never a loss — so it is
    /// logged rather than returned: the caller is already on an error path.
    pub async fn release_uncommitted(&self, hash: &str) {
        if let Err(e) = self.remove_reference(hash).await {
            tracing::warn!(
                "Failed to release blob reference of rejected upload {}: {e}",
                &hash[..hash.len().min(12)]
            );
        }
    }

    /// Remove a reference from a blob (manifest-aware with legacy fallback).
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    ///
    /// For CDC manifests: decrements manifest ref_count.  When it reaches 0
    /// the manifest is deleted and all chunk ref_counts are decremented;
    /// chunks that reach 0 are left for [`garbage_collect`](Self::garbage_collect)
    /// to reclaim once they have been orphaned past the grace window — unlinking
    /// them here would race a concurrent upload re-referencing the same chunk.
    ///
    /// For legacy blobs: uses a single TX with `SELECT … FOR UPDATE`. A legacy
    /// whole-file hash can never be re-created by an ingest (uploads are always
    /// CDC now), so its file is unlinked eagerly — there is no writer to race.
    pub async fn remove_reference(&self, hash: &str) -> Result<bool, DomainError> {
        // ── CDC manifest path ────────────────────────────────────
        let has_manifest: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM storage.chunk_manifests WHERE file_hash = $1)",
        )
        .bind(hash)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Manifest lookup: {}", e)))?;

        if has_manifest {
            return self.remove_manifest_reference(hash).await;
        }

        // ── Legacy whole-file blob path ──────────────────────────
        self.remove_legacy_reference(hash).await
    }

    /// Remove a manifest reference.  When the last reference is removed the
    /// manifest is deleted and its chunks are dereferenced, but the chunk files
    /// are NOT unlinked here: a chunk hash can be re-uploaded concurrently, so
    /// unlinking right after the commit would race that re-reference (the same
    /// TOCTOU the GC grace window guards). Newly-orphaned chunks are stamped and
    /// reclaimed by [`garbage_collect`](Self::garbage_collect).
    async fn remove_manifest_reference(&self, file_hash: &str) -> Result<bool, DomainError> {
        let mut tx = self.pool.begin().await.map_err(|e| {
            DomainError::internal_error("Dedup", format!("Failed to begin TX: {}", e))
        })?;

        // Lock manifest row. Its chunk list counts only under the lock: an
        // upload may just have replaced it (`adopt_chunk_list`).
        let current = sqlx::query_as::<_, (i32, Vec<String>)>(
            "SELECT ref_count, chunk_hashes
               FROM storage.chunk_manifests WHERE file_hash = $1 FOR UPDATE",
        )
        .bind(file_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Lock manifest: {}", e)))?;

        let Some((current_rc, chunk_hashes)) = current else {
            tx.rollback().await.ok();
            return Ok(false);
        };

        if current_rc <= 1 {
            // Last reference — delete the manifest and dereference its chunks.
            sqlx::query("DELETE FROM storage.chunk_manifests WHERE file_hash = $1")
                .bind(file_hash)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    DomainError::internal_error("Dedup", format!("Delete manifest: {}", e))
                })?;

            // Decrement chunk ref_counts and stamp orphaned_at on the ones that
            // reach 0. We deliberately do NOT delete the chunk rows or unlink
            // their files here: a chunk hash can be re-uploaded concurrently, so
            // unlinking right after this commit would race that re-reference
            // (the TOCTOU the grace window guards). garbage_collect() reclaims
            // them safely once orphaned past the grace window. GREATEST clamps
            // the single-chunk case where the PG file-delete trigger already
            // decremented the row (file_hash == chunk_hash).
            sqlx::query(
                "UPDATE storage.blobs
                    SET ref_count   = GREATEST(ref_count - 1, 0),
                        orphaned_at = CASE WHEN GREATEST(ref_count - 1, 0) = 0 THEN now() ELSE orphaned_at END
                  WHERE hash = ANY($1)",
            )
            .bind(&chunk_hashes)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::internal_error("Dedup", format!("Decrement chunks: {}", e)))?;

            tx.commit()
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("Commit: {}", e)))?;

            // Post-commit so a concurrent read can't re-cache the manifest
            // between invalidation and the delete becoming visible.
            self.manifest_cache.invalidate(file_hash).await;

            // File content is gone — drop its blob-keyed thumbnails now.
            self.reap_blob(file_hash).await;

            tracing::info!(
                "MANIFEST DELETED: {} ({} chunks dereferenced; orphans reclaimed by GC)",
                &file_hash[..12],
                chunk_hashes.len()
            );
            // Emit AFTER the commit so a rolled-back TX doesn't leave a
            // phantom audit line — the "delta = -current_rc" reflects
            // "the manifest is gone, effective ref_count is 0". Convention
            // for the audit stream: use the delta that would produce a
            // read-back of 0.
            audit_ref_count(
                refcount_audit_table::CHUNK_MANIFESTS,
                file_hash,
                -current_rc,
                refcount_audit_source::REMOVE_MANIFEST_REFERENCE_DELETE,
            );
            Ok(true)
        } else {
            // Still has references — just decrement
            sqlx::query(
                "UPDATE storage.chunk_manifests SET ref_count = ref_count - 1 WHERE file_hash = $1",
            )
            .bind(file_hash)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Decrement manifest: {}", e))
            })?;

            tx.commit()
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("Commit: {}", e)))?;

            tracing::debug!("Reference removed from manifest {}", &file_hash[..12]);
            audit_ref_count(
                refcount_audit_table::CHUNK_MANIFESTS,
                file_hash,
                -1,
                refcount_audit_source::REMOVE_MANIFEST_REFERENCE_DECREMENT,
            );
            Ok(false)
        }
    }

    /// Remove a reference from a legacy whole-file blob.
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    async fn remove_legacy_reference(&self, hash: &str) -> Result<bool, DomainError> {
        let mut tx = self.pool.begin().await.map_err(|e| {
            DomainError::internal_error("Dedup", format!("Failed to begin transaction: {}", e))
        })?;

        // Lock the row exclusively — prevents a concurrent ingest from
        // incrementing ref_count while we might be deleting
        let row = sqlx::query_as::<_, (i32, i64)>(
            "SELECT ref_count, size FROM storage.blobs WHERE hash = $1 FOR UPDATE",
        )
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| {
            DomainError::internal_error("Dedup", format!("Failed to lock blob row: {}", e))
        })?;

        let Some((ref_count, _size)) = row else {
            // Blob doesn't exist — nothing to do
            tx.rollback().await.ok();
            return Ok(false);
        };

        let new_ref_count = (ref_count - 1).max(0);

        if new_ref_count == 0 {
            // Last reference — delete row from PG
            // Row delete and deletion intent in ONE statement, inside the
            // caller's transaction — the same shape as `blob_reap_sql`.
            //
            // This path used to delete the row, commit, then unlink the object
            // best-effort with a `warn!`. That is the defect that stranded 29
            // blobs via `dedup_gc`: once the row is gone nothing DB-driven can
            // ever look at the hash again, so a failed unlink was unrecoverable
            // and invisible. It reaches here too — and note this path also serves
            // DERIVED and ATTACHED artifacts, which have no unlink path of their
            // own: `purge_derived_blobs` drops the mapping rows and calls
            // `remove_reference` on each, so they land in exactly this code.
            sqlx::query(
                "WITH reaped AS (
                     DELETE FROM storage.blobs WHERE hash = $1
                     RETURNING hash, size
                 )
                 INSERT INTO storage.pending_actions (hash, action, object, size_bytes)
                 SELECT hash, 'deletion', 'blob', size FROM reaped
                 ON CONFLICT (hash, action) DO NOTHING",
            )
            .bind(hash)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to delete blob row: {}", e))
            })?;

            tx.commit().await.map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to commit: {}", e))
            })?;

            // No unlink here. `backend_reclaim` owns it, and owns the retry that
            // a best-effort call in this position could never have.

            // Bug 3 fix: notify hooks — e.g. thumbnail cleanup keyed by hash
            self.reap_blob(hash).await;

            tracing::info!("BLOB DELETED: {} (no more references)", &hash[..12]);
            audit_ref_count(
                refcount_audit_table::BLOBS,
                hash,
                -ref_count,
                refcount_audit_source::REMOVE_LEGACY_REFERENCE,
            );
            Ok(true)
        } else {
            // Still has references — just decrement
            sqlx::query("UPDATE storage.blobs SET ref_count = $1 WHERE hash = $2")
                .bind(new_ref_count)
                .bind(hash)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    DomainError::internal_error(
                        "Dedup",
                        format!("Failed to decrement ref_count: {}", e),
                    )
                })?;

            tx.commit().await.map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to commit: {}", e))
            })?;

            tracing::debug!("Reference removed from blob {}", &hash[..12]);
            audit_ref_count(
                refcount_audit_table::BLOBS,
                hash,
                -1,
                refcount_audit_source::REMOVE_LEGACY_REFERENCE,
            );
            Ok(false)
        }
    }

    /// Targeted cleanup for a single blob after the PG trigger has already
    /// decremented its ref_count.  Deletes the blob row, disk file, and
    /// blob-keyed thumbnails if ref_count has reached 0.
    ///
    /// Handles both the legacy whole-file blob path (storage.blobs) and the
    /// CDC manifest path (storage.chunk_manifests).  Best-effort: logs
    /// warnings on failure rather than returning an error.
    pub async fn cleanup_if_orphaned(&self, hash: &str) {
        let short = &hash[..hash.len().min(12)];

        // 2026-08-23 refactor: this function used to compensate for the
        // OLD PG trigger `trg_files_decrement_blob_ref` unconditionally
        // decrementing `storage.blobs.ref_count`, which was wrong for
        // CDC files (their `blob_hash` names a `chunk_manifests.file_hash`,
        // not a chunk-in-a-manifest). The compensation branches would:
        //   * Decrement `chunk_manifests.ref_count` a SECOND time (the
        //     trigger having wrongly touched blobs, not the manifest);
        //   * Undo the trigger's blob decrement (rc > 1 branch);
        //   * Call `remove_manifest_reference` (rc <= 1 branch), which
        //     deletes manifest + dereferences chunks — again duplicating
        //     work the trigger should own.
        //
        // Migration `20261017000000_file_delete_trigger_manifest_aware.sql`
        // rewrote the trigger to be manifest-aware, so it now correctly
        // decrements EITHER the manifest OR the blob depending on which
        // one the hash names, walks chunks on last-ref manifest delete,
        // and leaves the counters in a consistent state without any
        // compensation call. Running the old compensation ON TOP of the
        // new trigger causes double-decrement / double-delete and is
        // exactly what broke `dedup_blob_cleanup.hurl` step 7
        // (`ref_count == 1` observed 0 after purging one of two dedup
        // uploads).
        //
        // What remains here: **physical cleanup only**. If the trigger
        // brought a LEGACY whole-file blob to ref_count = 0 and no
        // manifest still references it (either directly via file_hash or
        // indirectly as a chunk in another manifest's chunk_hashes[]),
        // reap the DB row and the backend file eagerly. For CDC chunks
        // whose ref_count reached 0 via the trigger's last-ref manifest
        // path, `dedup_gc` handles physical reap with a grace window
        // against re-upload races.
        //
        // Callers can keep invoking `cleanup_if_orphaned` unconditionally
        // — for CDC paths it's a cheap no-op (manifest still exists OR
        // the hash never had a blob row), for legacy paths it reaps.
        // Row delete and deletion intent in ONE statement — same reasoning as
        // `remove_legacy_reference` above and `blob_reap_sql`: the moment this row
        // is gone, nothing DB-driven can find the hash again, so a best-effort
        // unlink after the fact is unrecoverable if it fails.
        let deleted_blob = sqlx::query_scalar::<_, String>(
            "WITH reaped AS ( \
                 DELETE FROM storage.blobs \
                     WHERE hash = $1 \
                       AND ref_count <= 0 \
                       AND NOT EXISTS (SELECT 1 FROM storage.chunk_manifests \
                                         WHERE $1 = ANY(chunk_hashes)) \
                   RETURNING hash, size \
             ), queued AS ( \
                 INSERT INTO storage.pending_actions (hash, action, object, size_bytes) \
                 SELECT hash, 'deletion', 'blob', size FROM reaped \
                 ON CONFLICT (hash, action) DO NOTHING \
             ) \
             SELECT hash FROM reaped",
        )
        .bind(hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .unwrap_or(None);

        if deleted_blob.is_some() {
            // No unlink here either — `backend_reclaim` owns it.
            self.reap_blob(hash).await;
            tracing::info!("cleanup_if_orphaned: queued orphaned legacy blob {short} for reclaim");
        }
    }

    // ── Read operations ──────────────────────────────────────────

    /// Build an in-order, prefetched byte stream over a CDC file's chunks.
    ///
    /// Read-ahead depth is the backend's hint (1 for local disk, higher for
    /// remote object stores where overlapping fetches hide per-chunk latency).
    /// Shared by [`Self::read_blob_stream`] and [`Self::read_blob_bytes`] so both
    /// build the chunk stream identically from a manifest's `chunk_hashes`.
    /// Takes the shared manifest `Arc` and iterates its hashes by index —
    /// the old `Vec<String>` signature forced every read to deep-clone the
    /// whole hash list out of the cached manifest before the first byte
    /// (N ~64-B String allocs per read of an N-chunk file); the per-chunk
    /// `Arc` bump here is a single atomic increment.
    fn stream_chunks(
        &self,
        manifest: Arc<ChunkManifest>,
    ) -> Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>> {
        let prefetch = self.backend.read_prefetch().max(1);
        let backend = self.backend.clone();
        let known = self.known_chunks.clone();
        let chunk_stream = stream::iter(0..manifest.chunk_hashes.len())
            .map(move |i| {
                let backend = backend.clone();
                let known = known.clone();
                let manifest = manifest.clone();
                async move {
                    backend
                        .get_blob_stream(&manifest.chunk_hashes[i])
                        .await
                        .inspect_err(|e| forget_if_gone(&known, &manifest.chunk_hashes[i], e))
                        .map_err(|e| std::io::Error::other(e.to_string()))
                }
            })
            .buffered(prefetch)
            .try_flatten();
        Box::pin(chunk_stream)
    }

    /// Cached manifest fetch for the read path (see the `manifest_cache`
    /// field docs). `None` = legacy whole-file blob — never cached, so a
    /// background rechunk that creates a manifest is honoured immediately.
    ///
    /// Misses are single-flighted through `try_get_with`: K concurrent cold
    /// readers of one newly-hot file (e.g. parallel Range probes on a big
    /// video) coalesce onto ONE manifest SELECT instead of K. The
    /// positive-only contract is preserved by routing "no manifest row" and
    /// DB failures through the loader's error channel, which moka never
    /// caches. The zero-alloc `get` fast path stays in front so warm reads
    /// don't pay the owned-key clone `try_get_with` requires.
    async fn manifest_cached(&self, hash: &str) -> Result<Option<Arc<ChunkManifest>>, DomainError> {
        if let Some(m) = self.manifest_cache.get(hash).await {
            return Ok(Some(m));
        }

        enum MissKind {
            Legacy,
            Db(String),
        }

        let pool = self.pool.clone();
        let query_hash = hash.to_string();
        let result = self
            .manifest_cache
            .try_get_with(hash.to_string(), async move {
                let row = sqlx::query_as::<_, (Vec<String>, Vec<i64>, i64)>(
                    "SELECT chunk_hashes, chunk_sizes, total_size
                     FROM storage.chunk_manifests WHERE file_hash = $1",
                )
                .bind(&query_hash)
                .fetch_optional(pool.as_ref())
                .await
                .map_err(|e| MissKind::Db(e.to_string()))?;
                match row {
                    Some((chunk_hashes, chunk_sizes, total_size)) => Ok(Arc::new(ChunkManifest {
                        chunk_hashes,
                        chunk_sizes,
                        total_size,
                    })),
                    None => Err(MissKind::Legacy),
                }
            })
            .await;
        match result {
            Ok(m) => Ok(Some(m)),
            Err(miss) => match &*miss {
                MissKind::Legacy => Ok(None),
                MissKind::Db(msg) => Err(DomainError::internal_error(
                    "Dedup",
                    format!("Manifest lookup: {}", msg),
                )),
            },
        }
    }

    /// Stream blob content — CDC-aware with legacy fallback.
    /// `LEGACY-WHOLE-FILE-BLOB` — deletable once `backend_rechunk` reports zero.
    ///
    /// For CDC files: looks up the manifest (RAM-cached), then streams
    /// chunks in order, concatenating them into a single byte stream.
    /// For legacy blobs: delegates directly to the backend.
    pub async fn read_blob_stream(
        &self,
        hash: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, DomainError>
    {
        match self.manifest_cached(hash).await? {
            Some(m) => Ok(self.stream_chunks(m)),
            // Legacy whole-file blob
            None => self.open_blob(hash).await,
        }
    }

    /// Read the full blob into memory — CDC-aware with legacy fallback.
    ///
    /// This is intended for image-oriented workflows such as thumbnail
    /// generation where the downstream library already requires the full
    /// payload in memory to decode the image.
    ///
    /// A single manifest query fetches BOTH the size hint (for the buffer
    /// pre-allocation) and the chunk list — they live in the same
    /// `chunk_manifests` PK row, so reading them separately (the old
    /// `blob_size` + `read_blob_stream`) doubled the manifest round-trips on
    /// every full-blob read (e.g. 2N queries for an N-image gallery cold load).
    pub async fn read_blob_bytes(&self, hash: &str) -> Result<Bytes, DomainError> {
        let (mut stream, expected_size) = match self.manifest_cached(hash).await? {
            Some(m) => {
                let expected = m.total_size.max(0) as usize;
                (self.stream_chunks(m), expected)
            }
            None => {
                // Legacy whole-file blob: size + stream straight from the backend.
                let size = self.backend.blob_size(hash).await? as usize;
                (self.open_blob(hash).await?, size)
            }
        };

        let mut data = Vec::with_capacity(expected_size);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to read blob chunk: {}", e))
            })?;
            data.extend_from_slice(&chunk);
        }

        Ok(Bytes::from(data))
    }

    /// Stream a blob to a temp file for extractors that only accept a
    /// filesystem `Path` (id3, mp3_duration, ffprobe, nom-exif video).
    /// CDC-aware — reads through [`Self::read_blob_stream`] so a chunked
    /// file's chunks are concatenated on the fly. Peak process-heap =
    /// one chunk (~1 MiB) regardless of blob size.
    ///
    /// `temp_dir` is the destination directory (typically
    /// `AppConfig::temp_dir`, from env `OXICLOUD_TEMP_DIR`). `suffix`
    /// is appended to the tempfile name (e.g. `".mp3"`, `".jpg"`) so
    /// content-sniffing extractors get a hint. The returned
    /// `NamedTempFile` auto-removes on drop; callers pass `.path()`
    /// to the extractor, then let the guard fall out of scope.
    pub async fn stream_blob_to_tempfile(
        &self,
        hash: &str,
        temp_dir: &std::path::Path,
        suffix: &str,
    ) -> Result<tempfile::NamedTempFile, DomainError> {
        use tokio::io::AsyncWriteExt;
        let named = tempfile::Builder::new()
            .prefix("oxi-blob-")
            .suffix(suffix)
            .tempfile_in(temp_dir)
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("mktemp in {:?}: {e}", temp_dir))
            })?;
        // Re-open with tokio's async File so we can await writes.
        let path = named.path().to_path_buf();
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .await
            .map_err(|e| DomainError::internal_error("Dedup", format!("reopen temp: {e}")))?;
        // CDC-aware: manifest lookup + chunk concat OR legacy backend passthrough.
        let mut stream = self.read_blob_stream(hash).await?;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk
                .map_err(|e| DomainError::internal_error("Dedup", format!("stream chunk: {e}")))?;
            file.write_all(&bytes)
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("temp write: {e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| DomainError::internal_error("Dedup", format!("temp flush: {e}")))?;
        drop(file);
        Ok(named)
    }

    /// Stream a byte range — CDC-aware with legacy fallback.
    ///
    /// For CDC files: calculates which chunks overlap the requested range,
    /// then streams only the relevant portions.
    pub async fn read_blob_range_stream(
        &self,
        hash: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, DomainError>
    {
        if let Some(m) = self.manifest_cached(hash).await? {
            let end = end.unwrap_or(m.total_size as u64);

            // Calculate which chunks overlap [start, end). Chunks are
            // addressed by manifest INDEX (the hash is read through the
            // shared `Arc` at fetch time) — a `bytes=0-` probe of an
            // N-chunk video used to clone all N hash Strings here.
            let mut offset: u64 = 0;
            // (chunk_index, range_start_within_chunk, range_end_within_chunk)
            let mut selected: Vec<(usize, u64, Option<u64>)> = Vec::new();

            for (i, &chunk_size) in m.chunk_sizes.iter().enumerate() {
                let chunk_size = chunk_size as u64;
                let chunk_end = offset + chunk_size;

                if chunk_end > start && offset < end {
                    let range_start = start.saturating_sub(offset);
                    let range_end = if chunk_end > end {
                        Some(end - offset)
                    } else {
                        None
                    };
                    selected.push((i, range_start, range_end));
                }

                offset += chunk_size;
                if offset >= end {
                    break;
                }
            }

            // Stream selected chunks with ranges. Read-ahead depth from the
            // backend hint (local=1; remote overlaps fetches — see read_blob_stream).
            let prefetch = self.backend.read_prefetch().max(1);
            let backend = self.backend.clone();
            let known = self.known_chunks.clone();
            let chunk_stream = stream::iter(selected)
                .map(move |(i, range_start, range_end)| {
                    let backend = backend.clone();
                    let known = known.clone();
                    let manifest = m.clone();
                    async move {
                        backend
                            .get_blob_range_stream(
                                &manifest.chunk_hashes[i],
                                range_start,
                                range_end,
                            )
                            .await
                            .inspect_err(|e| forget_if_gone(&known, &manifest.chunk_hashes[i], e))
                            .map_err(|e| std::io::Error::other(e.to_string()))
                    }
                })
                .buffered(prefetch)
                .try_flatten();

            Ok(Box::pin(chunk_stream))
        } else {
            // Legacy whole-file blob
            self.backend
                .get_blob_range_stream(hash, start, end)
                .await
                .inspect_err(|e| forget_if_gone(&self.known_chunks, hash, e))
        }
    }

    /// Get blob size — manifest-aware with legacy fallback.
    pub async fn blob_size(&self, hash: &str) -> Result<u64, DomainError> {
        // Check manifest first (RAM cache, else one O(1) PG row)
        if let Some(m) = self.manifest_cached(hash).await? {
            return Ok(m.total_size as u64);
        }

        // Legacy: delegate to backend
        self.backend.blob_size(hash).await
    }

    // ── Statistics (computed from PG) ────────────────────────────

    /// Get deduplication statistics (CDC + legacy).
    pub async fn get_stats(&self) -> DedupStatsDto {
        // Physical storage (all blobs = chunks + legacy).
        //
        // The `::bigint` casts on the SUM columns are load-bearing:
        // Postgres's `SUM(bigint)` returns `numeric` (not bigint), and
        // sqlx has no default decode from `numeric` into Rust's `i64`.
        // Without the cast, this `query_as` FAILS on a non-empty
        // `storage.blobs` table — decode error → the outer
        // `unwrap_or((0, 0))` silently swallows it and every operator
        // sees `total_blobs = 0, total_bytes_stored = 0` in the admin
        // UI while their disk holds gigabytes. On an EMPTY table SUM
        // is NULL, COALESCE inlines the literal integer `0`, the row
        // decodes fine, and the bug never surfaces during dev — hence
        // it lasted so long.
        let (total_blobs, total_bytes_stored): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(size), 0)::bigint FROM storage.blobs")
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap_or((0, 0));

        // Referenced bytes from CDC manifests. Same `numeric`-vs-`bigint`
        // gotcha: `SUM(numeric)` → `numeric`; wrap the whole sum in
        // `::bigint` so `query_scalar::<_, i64>` decodes cleanly.
        let manifest_referenced: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(total_size::BIGINT * ref_count), 0)::bigint FROM storage.chunk_manifests",
        )
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap_or(0);

        // Referenced bytes from legacy blobs (those not used as CDC chunks).
        // A legacy blob has its hash directly in storage.files.blob_hash.
        // We approximate by subtracting manifest-attributed storage.
        let all_blob_referenced: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size::BIGINT * ref_count), 0)::bigint FROM storage.blobs",
        )
        .fetch_one(self.pool.as_ref())
        .await
        .unwrap_or(0);

        let manifest_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM storage.chunk_manifests")
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap_or(0);

        // If manifests exist, use manifest-based referenced bytes;
        // otherwise fall back to pure legacy calculation.
        let total_bytes_referenced = if manifest_count > 0 {
            // Legacy blobs that aren't chunks contribute directly;
            // CDC manifests contribute total_size × ref_count.
            // Approximation: all_blob_referenced overcounts chunk sharing,
            // but manifest_referenced accounts for file-level dedup.
            manifest_referenced.max(all_blob_referenced) as u64
        } else {
            all_blob_referenced as u64
        };

        let total_blobs = total_blobs as u64;
        let total_bytes_stored = total_bytes_stored as u64;
        let bytes_saved = total_bytes_referenced.saturating_sub(total_bytes_stored);
        let dedup_ratio = if total_bytes_stored > 0 {
            total_bytes_referenced as f64 / total_bytes_stored as f64
        } else {
            1.0
        };

        // Deletion-queue backlog, in one round trip.
        //
        // Reported beside the storage figures because it qualifies them:
        // `total_bytes_stored` counts bytes whose rows are already gone and
        // whose unlink has not happened yet, so a large backlog means the
        // storage number is an over-count rather than live usage.
        //
        // Defaults to zeroes on error rather than failing the whole stats call —
        // an unreadable queue must not blank out the storage figures an operator
        // came for. The table may also legitimately not exist yet on an instance
        // mid-migration.
        let (reclaim_pending, reclaim_oldest_secs, reclaim_parked): (i64, i64, i64) =
            sqlx::query_as(
                "SELECT
                     COUNT(*) FILTER (WHERE parked_at IS NULL),
                     COALESCE(
                         EXTRACT(EPOCH FROM (now() - MIN(requested_at)
                             FILTER (WHERE parked_at IS NULL)))::bigint,
                         0),
                     COUNT(*) FILTER (WHERE parked_at IS NOT NULL)
                   FROM storage.pending_actions
                  WHERE action = 'deletion'",
            )
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap_or((0, 0, 0));

        DedupStatsDto {
            total_blobs,
            total_bytes_stored,
            total_bytes_referenced,
            bytes_saved,
            dedup_hits: 0,
            dedup_ratio,
            reclaim_pending: reclaim_pending.max(0) as u64,
            reclaim_oldest_secs: reclaim_oldest_secs.max(0) as u64,
            reclaim_parked: reclaim_parked.max(0) as u64,
        }
    }

    // ── Maintenance ──────────────────────────────────────────────

    /// Verify integrity of all stored data (manifests + blobs).
    ///
    /// For CDC manifests: verifies chunk count, total_size consistency,
    /// and that every referenced chunk exists in the backend.
    /// For blobs (chunks + legacy): verifies existence, size, and
    /// (for local backends) re-hashes to confirm content integrity.
    pub async fn verify_integrity(&self) -> Result<Vec<String>, DomainError> {
        const VERIFY_CONCURRENCY: usize = 16;
        const VERIFY_MANIFEST_CONCURRENCY: usize = 8;
        // Peak temporary memory stays below 256 borrowed keys/results instead
        // of scaling with every unique chunk in the store. The independent
        // BoxFut gate at 250k unique occurrences measured +112 KiB phase-1
        // RSS (+0.4284%) and +80 KiB full-method RSS (+0.3053%), explicitly
        // accepted in exchange for the large local/remote latency wins.
        const VERIFY_OCCURRENCE_BATCH: usize = 256;
        let mut issues = Vec::new();

        // ── Phase 1: Verify CDC manifests ────────────────────────
        let manifests: Vec<IntegrityManifest> = sqlx::query_as(
            "SELECT file_hash, chunk_hashes, chunk_sizes, total_size
             FROM storage.chunk_manifests",
        )
        .fetch_all(self.maintenance_pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("List manifests: {}", e)))?;

        // Stores needing at most four probes keep the exact serial fast path:
        // the zero-latency A/B gate showed the result map/futures overhead can
        // dominate there. Larger stores issue one size probe per DISTINCT chunk in
        // each bounded window and overlap at most VERIFY_MANIFEST_CONCURRENCY
        // probes.
        // Results are then replayed per manifest/occurrence to preserve every
        // historical issue message; hashes crossing a window are re-probed.
        if integrity_uses_serial_fast_path(&manifests) {
            // Deliberately retain the original loop shape for the tiny case;
            // the independent gate measures this as the unchanged baseline.
            for (file_hash, chunk_hashes, chunk_sizes, total_size) in &manifests {
                let label = &file_hash[..file_hash.len().min(12)];

                if chunk_hashes.len() != chunk_sizes.len() {
                    issues.push(format!(
                        "Manifest {label}: chunk_hashes/chunk_sizes length mismatch"
                    ));
                    continue;
                }

                let sum: i64 = chunk_sizes.iter().sum();
                if sum != *total_size {
                    issues.push(format!(
                        "Manifest {label}: total_size {total_size} != sum of chunk_sizes {sum}"
                    ));
                }

                for (i, chunk_hash) in chunk_hashes.iter().enumerate() {
                    let chunk_label = &chunk_hash[..chunk_hash.len().min(12)];
                    match self.backend.blob_size(chunk_hash).await {
                        Ok(actual_size) => {
                            if actual_size != chunk_sizes[i] as u64 {
                                issues.push(format!(
                                    "Manifest {label} chunk {chunk_label}: size mismatch \
                                     (expected {}, actual {actual_size})",
                                    chunk_sizes[i]
                                ));
                            }
                        }
                        Err(_) => issues.push(format!(
                            "Manifest {label} chunk {chunk_label}: missing in backend"
                        )),
                    }
                }
            }
        } else if !manifests.is_empty() {
            // Consecutive small manifests share one bounded result table, so
            // shared chunks are still probed once per window. A pathological
            // single manifest is sliced by occurrence below; neither shape can
            // make scratch RAM scale with the complete store.
            let mut start = 0;
            while start < manifests.len() {
                let (_, chunk_hashes, chunk_sizes, _) = &manifests[start];
                if chunk_hashes.len() == chunk_sizes.len()
                    && chunk_hashes.len() > VERIFY_OCCURRENCE_BATCH
                {
                    let (file_hash, chunk_hashes, chunk_sizes, total_size) = &manifests[start];
                    let label = &file_hash[..file_hash.len().min(12)];
                    let sum: i64 = chunk_sizes.iter().sum();
                    if sum != *total_size {
                        issues.push(format!(
                            "Manifest {label}: total_size {total_size} != sum of chunk_sizes {sum}"
                        ));
                    }

                    for offset in (0..chunk_hashes.len()).step_by(VERIFY_OCCURRENCE_BATCH) {
                        let end = (offset + VERIFY_OCCURRENCE_BATCH).min(chunk_hashes.len());
                        let initial = IntegrityBlobSizes::new(
                            chunk_hashes[offset..end]
                                .iter()
                                .map(String::as_str)
                                .collect(),
                        );
                        let blob_sizes = populate_integrity_blob_sizes(
                            self.backend.clone(),
                            initial,
                            VERIFY_MANIFEST_CONCURRENCY,
                        )
                        .await;
                        for (relative, chunk_hash) in chunk_hashes[offset..end].iter().enumerate() {
                            let i = offset + relative;
                            let chunk_label = &chunk_hash[..chunk_hash.len().min(12)];
                            match blob_sizes.get(chunk_hash) {
                                Some(actual_size) => {
                                    if actual_size != chunk_sizes[i] as u64 {
                                        issues.push(format!(
                                            "Manifest {label} chunk {chunk_label}: size mismatch \
                                             (expected {}, actual {actual_size})",
                                            chunk_sizes[i]
                                        ));
                                    }
                                }
                                None => issues.push(format!(
                                    "Manifest {label} chunk {chunk_label}: missing in backend"
                                )),
                            }
                        }
                    }
                    start += 1;
                    continue;
                }

                let mut occurrences = 0;
                let mut end = start;
                while end < manifests.len() {
                    let (_, chunk_hashes, chunk_sizes, _) = &manifests[end];
                    let next = if chunk_hashes.len() == chunk_sizes.len() {
                        chunk_hashes.len()
                    } else {
                        0
                    };
                    if next > VERIFY_OCCURRENCE_BATCH
                        || (occurrences > 0 && occurrences + next > VERIFY_OCCURRENCE_BATCH)
                    {
                        break;
                    }
                    occurrences += next;
                    end += 1;
                }
                debug_assert!(end > start);
                let batch = &manifests[start..end];
                let initial = integrity_chunk_sizes(batch);
                let blob_sizes = populate_integrity_blob_sizes(
                    self.backend.clone(),
                    initial,
                    VERIFY_MANIFEST_CONCURRENCY,
                )
                .await;
                issues.extend(integrity_manifest_issues(batch, &blob_sizes));
                start = end;
            }
        }

        // ── Phase 2: Verify blobs (chunks + legacy) ──────────────
        let mut row_stream = sqlx::query_as::<_, (String, i64)>(
            "SELECT hash, size FROM storage.blobs ORDER BY hash",
        )
        .fetch(self.maintenance_pool.as_ref());

        let mut total = 0usize;
        let mut batch = Vec::with_capacity(VERIFY_CONCURRENCY);

        loop {
            let maybe_row = row_stream.try_next().await.map_err(|e| {
                DomainError::internal_error("Dedup", format!("Failed to list blobs: {}", e))
            })?;

            let is_done = maybe_row.is_none();

            if let Some(row) = maybe_row {
                total += 1;
                batch.push(row);
            }

            if batch.len() >= VERIFY_CONCURRENCY || (is_done && !batch.is_empty()) {
                let backend = self.backend.clone();
                let current_batch =
                    std::mem::replace(&mut batch, Vec::with_capacity(VERIFY_CONCURRENCY));

                let blob_issues: Vec<String> = stream::iter(current_batch)
                    .map(move |(hash, expected_size)| {
                        let backend = backend.clone();
                        async move {
                            let mut issues = Vec::new();

                            match backend.blob_size(&hash).await {
                                Ok(actual_size) => {
                                    if actual_size != expected_size as u64 {
                                        issues.push(format!(
                                            "{}: size mismatch (expected: {}, actual: {})",
                                            hash, expected_size, actual_size,
                                        ));
                                    }
                                }
                                Err(_) => {
                                    issues.push(format!("{}: blob missing in backend", hash));
                                    return issues;
                                }
                            };

                            if let Some(blob_path) = backend.local_blob_path(&hash) {
                                match Self::hash_file(&blob_path).await {
                                    Ok(actual_hash) => {
                                        if actual_hash != hash {
                                            issues.push(format!(
                                                "{}: hash mismatch (actual: {})",
                                                hash, actual_hash,
                                            ));
                                        }
                                    }
                                    Err(e) => {
                                        issues.push(format!("{}: read error ({})", hash, e));
                                    }
                                }
                            }

                            issues
                        }
                    })
                    .buffer_unordered(VERIFY_CONCURRENCY)
                    .flat_map(stream::iter)
                    .collect()
                    .await;

                issues.extend(blob_issues);
            }

            if is_done {
                break;
            }
        }

        if issues.is_empty() {
            tracing::info!(
                "Integrity check passed ({} manifests, {} blobs)",
                manifests.len(),
                total
            );
        } else {
            tracing::warn!("Integrity check found {} issues", issues.len());
        }

        Ok(issues)
    }

    /// Garbage collect orphaned manifests and blobs.
    ///
    /// Phase 1: Delete unreferenced manifests past the grace window, then
    /// decrement chunk ref_counts for their chunks.
    /// Phase 2: Delete blobs (chunks + legacy) that are unreferenced
    /// (ref_count = 0), no longer listed by any manifest or file, and have
    /// been orphaned for at least [`GC_ORPHAN_GRACE_SECS`](Self::GC_ORPHAN_GRACE_SECS).
    /// The grace window and reference cross-checks together make the sweep safe
    /// against a concurrent uploader re-referencing a just-orphaned chunk.
    pub async fn garbage_collect(&self) -> Result<(u64, u64), DomainError> {
        self.garbage_collect_with_grace(Self::GC_ORPHAN_GRACE_SECS)
            .await
    }

    /// Test-only variant that bypasses the orphan grace window — used
    /// by `POST /api/admin/jobs/dedup_gc/trigger?force=true` (via the
    /// `JobRunArgs.force` dispatch in `JobHandler::run`) so the
    /// integration suite can reap just-orphaned blobs synchronously
    /// (waiting out the production 1 h grace inside a test run is a
    /// non-starter). Drops the same rows the regular sweep would, just
    /// without the time floor. Unsafe under concurrent uploads because
    /// it reopens the TOCTOU window the grace closes — only the
    /// admin-triggered `?force=true` path reaches here.
    pub async fn garbage_collect_force(&self) -> Result<(u64, u64), DomainError> {
        self.garbage_collect_with_grace(0).await
    }

    async fn garbage_collect_with_grace(&self, grace_secs: i64) -> Result<(u64, u64), DomainError> {
        const BATCH_SIZE: i64 = 500;

        let mut total_deleted = 0u64;
        let mut total_bytes = 0u64;

        // ── Phase 1: GC orphaned manifests ───────────────────────
        // A manifest is collectible when NO registered reference source
        // references its file_hash. That single condition covers both
        // delete paths: the single-file service path removes the
        // storage.files row, and so do the bulk paths (user cascade,
        // empty_trash) — whichever decrements ref_count along the way is
        // irrelevant here. `referenced_at` grace: see `manifest_reap_sql`.
        //
        // ref_count is deliberately NOT part of this. It used to be, as
        // `ref_count <= 0 OR <unreferenced>`, which meant a counter that
        // under-reported deleted live content without ever consulting the
        // registry that knew better. See `manifest_reap_sql` for the full
        // reasoning and for what moved to the refcount recompute instead.
        loop {
            // Keep the historically cheap DELETE-only shape for the dominant
            // no-work sweep. Embedding it in the delete/aggregate/update CTE
            // made an all-live batch 15-45% slower despite issuing the same one
            // statement. With one returned manifest, retain the exact serial
            // update. From two onward, aggregate in-process and issue one UPDATE:
            // the measured crossover is already positive at two, while 500 and
            // 1,000 manifests improve by 60.03x and 51.16x respectively.
            // Assembled once at construction (see `manifest_reap_sql`), not
            // per sweep: no string work in the hot path, a stable statement for
            // prepared-statement caching, and a byte-for-byte golden test.
            let batch: Vec<(String, Vec<String>, i64)> = sqlx::query_as(&self.manifest_reap_sql)
                .bind(BATCH_SIZE)
                .bind(grace_secs as i32)
                .fetch_all(self.maintenance_pool.as_ref())
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("GC manifests: {e}")))?;

            if batch.is_empty() {
                break;
            }

            // The DELETE above commits independently of the refcount UPDATE.
            // Invalidate every row it returned before the next fallible SQL
            // operation so an UPDATE error cannot leave a deleted manifest
            // reachable through the process cache. Do this exactly once; hooks
            // and accounting remain below and run only after refcounts succeed.
            for (file_hash, _, _) in &batch {
                self.manifest_cache.invalidate(file_hash).await;

                // Drop everything derived FROM this Blob, exactly as
                // `reap_blob` does for the single-blob path.
                //
                // Without this, bulk manifest reaping orphans the rows: the
                // reap predicate protects a manifest that IS a derived
                // artifact (`content_derived_blobs.blob_hash`), but
                // deliberately not one that is the SOURCE of them — counting
                // `source_hash` as a reference would pin every original for
                // as long as a thumbnail existed. So the source is reaped
                // correctly, and the purge has to follow it.
                //
                // It did not, and the leak is permanent rather than cosmetic:
                // the orphaned row holds `chunk_manifests.ref_count` at 1 on
                // the thumbnail's own blob, so GC is thereafter *correct* to
                // refuse it and those bytes are never reclaimed. Every
                // deleted image left three of them behind — one per size.
                //
                // Found by storage_cleanup_check.sh: three leftover blobs,
                // all `derived=1`, all naming one `src` whose manifest, blob
                // row and files were already gone.
                self.purge_derived_blobs(file_hash).await;
            }

            if batch.len() == 1 {
                sqlx::query(
                    "UPDATE storage.blobs
                        SET ref_count = GREATEST(ref_count - 1, 0),
                            orphaned_at = CASE
                                WHEN GREATEST(ref_count - 1, 0) = 0 THEN now()
                                ELSE orphaned_at
                            END
                      WHERE hash = ANY($1)",
                )
                .bind(&batch[0].1)
                .execute(self.maintenance_pool.as_ref())
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("GC chunk refs: {e}")))?;
            } else {
                // One reference is owned per DISTINCT chunk hash per manifest,
                // even if that chunk occurs multiple times in the file. Borrow
                // hashes while aggregating so shared chunks are cloned only once.
                let mut decrements = HashMap::<&str, i32>::new();
                for (_, chunk_hashes, _) in &batch {
                    let distinct: HashSet<&str> = chunk_hashes.iter().map(String::as_str).collect();
                    for hash in distinct {
                        *decrements.entry(hash).or_default() += 1;
                    }
                }
                let (hashes, decrement_by): (Vec<String>, Vec<i32>) = decrements
                    .into_iter()
                    .map(|(hash, decrement)| (hash.to_owned(), decrement))
                    .unzip();

                sqlx::query(
                    "UPDATE storage.blobs b
                        SET ref_count = GREATEST(b.ref_count - d.decrement_by, 0),
                            orphaned_at = CASE
                                WHEN GREATEST(b.ref_count - d.decrement_by, 0) = 0
                                THEN now()
                                ELSE b.orphaned_at
                            END
                       FROM unnest($1::text[], $2::integer[]) AS d(hash, decrement_by)
                      WHERE b.hash = d.hash",
                )
                .bind(&hashes)
                .bind(&decrement_by)
                .execute(self.maintenance_pool.as_ref())
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("GC chunk refs: {e}")))?;
            }

            for (file_hash, chunk_hashes, size) in &batch {
                // Fire the blob hooks against the **manifest's file_hash** —
                // that's the key thumbnails are stored under (whole-file
                // BLAKE3, not chunk hashes). Phase 2 below fires hooks for
                // individual chunk hashes only; without this call, a
                // CDC-chunked file's thumbnails leak on disk because the
                // chunk-keyed hook never finds them. Symptom: orphan webp
                // under `.thumbnails/{icon,preview,large}/<file_hash>.webp`
                // after a user-cascade-delete of a video upload.
                self.reap_blob(file_hash).await;

                total_bytes += *size as u64;
                tracing::debug!(
                    "GC: removed manifest {} ({} chunks)",
                    &file_hash[..file_hash.len().min(12)],
                    chunk_hashes.len()
                );
            }
            total_deleted += batch.len() as u64;

            tokio::task::yield_now().await;
        }

        // ── Phase 2: GC orphaned blobs/chunks ────────────────────
        // A blob row is collectible only when ALL of these hold:
        //   • ref_count <= 0, AND
        //   • it has been orphaned for at least GC_ORPHAN_GRACE_SECS (or has a
        //     NULL orphaned_at — a pre-migration row or a path that never
        //     stamped it; those are safe to take immediately), AND
        //   • no manifest still lists it as a chunk, AND
        //   • no file still points at it directly (legacy whole-file blob),
        //     AND
        //   • no registered reference source claims it at the chunk level.
        //
        // The NOT EXISTS guards mean a stale ref_count = 0 on still-referenced
        // content can only delay collection, never delete live bytes — unlike
        // Phase 1 before `manifest_reap_sql` dropped its ref_count arm, this
        // phase always had that property. The registry conjunct is additive
        // (see `blob_reap_sql`): it cannot reap anything the hardcoded guards
        // would have spared, it just stops a future chunk-level source from
        // being missed. The grace window keeps a
        // concurrent uploader that is about to pin a just-orphaned chunk from
        // racing the row-delete → file-unlink gap (see GC_ORPHAN_GRACE_SECS).
        // The ctid snapshot already protects against a pin that commits DURING
        // the DELETE (the pin rewrites the row's ctid, so it drops out of the
        // set); grace covers the remaining post-commit unlink window.
        loop {
            let batch: Vec<(String, i64)> = sqlx::query_as(&self.blob_reap_sql)
                .bind(BATCH_SIZE)
                .bind(grace_secs as i32)
                .fetch_all(self.maintenance_pool.as_ref())
                .await
                .map_err(|e| DomainError::internal_error("Dedup", format!("GC blobs: {e}")))?;

            if batch.is_empty() {
                break;
            }
            let n = batch.len();

            // NO backend unlink here any more. The statement above enqueued each
            // reaped hash into `storage.pending_actions` in the same transaction
            // as the row delete, and `backend_reclaim` unlinks from there.
            //
            // This is the fix for the 29 stranded blobs. The unlink used to
            // happen right here, best-effort, with a `warn!` on failure — and a
            // failure left bytes that this sweep could never see again, because
            // it selects from `storage.blobs` and the row was already gone. The
            // work is not being deferred for elegance: it is being made
            // RETRYABLE, which a fire-and-forget call in a loop cannot be.
            //
            // Division of labour, now that two jobs share one deletion:
            // `dedup_gc` decides what is unreferenced and records the intent;
            // `backend_reclaim` acts on the intent and clears it. Neither does
            // the other's work, and `dedup_gc` no longer touches the backend at
            // all — so its runtime stops depending on backend latency.
            for (hash, size) in &batch {
                self.reap_blob(hash).await;
                total_bytes += *size as u64;
            }
            total_deleted += n as u64;

            tokio::task::yield_now().await;
        }

        if total_deleted > 0 {
            tracing::info!("GC: removed {total_deleted} items ({total_bytes} bytes)");
        }

        Ok((total_deleted, total_bytes))
    }

    // ── Legacy whole-file blob re-chunk migration ────────────────
    //
    // Files uploaded before CDC chunking landed (migration
    // 20260414000000_chunk_manifests) are stored as ONE whole-file blob with
    // no manifest. Every legacy fallback in this service exists to serve
    // them — and with encryption enabled, a Range read of one decrypts the
    // ENTIRE blob (AES-GCM is all-or-nothing per blob).
    //
    // This migration converts each legacy blob into a regular CDC file:
    // after it, the converted file is indistinguishable from a native CDC
    // upload, every read takes the chunked path, and the legacy fallbacks
    // go permanently cold (they remain as the safety net while a deployment
    // is mid-migration; they can be deleted from the codebase once fleets
    // report `legacy re-chunk: nothing to do`).
    //
    // Per-hash algorithm:
    //   1. Stream the blob through the normal read path (this decrypts it
    //      when encryption is on) straight into the chunk-ingest engine —
    //      no spool file — verifying BLAKE3 == hash before keeping the
    //      chunks (each distinct chunk bumped once — the manifest's
    //      reference).
    //   2. One short accounting TX with the blob row locked:
    //      manifest INSERT with ref_count = N (current file rows referencing
    //      the hash), blob ref_count -= N (those references now live on the
    //      manifest), DELETE the blob row only if it hits exactly 0.
    //   3. Physically delete the whole-file blob only when its row was
    //      removed. Single-chunk files (chunk hash == file hash) keep the
    //      physical blob — it IS the chunk; only the bookkeeping moves.
    //
    // Concurrency: the row lock serializes against the file-delete trigger
    // and the legacy dedup-hit path. A racing identical upload can land one
    // legacy reference after our commit; the blob row then survives (> 0)
    // and that file stays readable through the legacy fallback — a bounded
    // space leak, never data loss. A crash between step 1 and 2 leaks one
    // +1 on that file's chunk refs (re-run re-bumps); also a bounded leak,
    // never data loss.

    /// Count legacy whole-file blobs still referenced by at least one file
    /// row (the migration's work queue). Runs on the maintenance pool.
    pub async fn count_legacy_blobs(&self) -> Result<i64, DomainError> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM storage.blobs b
              WHERE NOT EXISTS (SELECT 1 FROM storage.chunk_manifests m
                                 WHERE m.file_hash = b.hash)
                AND EXISTS (SELECT 1 FROM storage.files f
                             WHERE f.blob_hash = b.hash)",
        )
        .fetch_one(self.maintenance_pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Count legacy blobs: {e}")))
    }

    /// One page of the migration's work queue, ordered by hash and starting
    /// strictly after `cursor`.
    ///
    /// Same predicate as [`Self::count_legacy_blobs`] — a blob with no
    /// manifest that at least one file still references.
    ///
    /// Keyset paging on `hash` rather than the in-memory exclusion list
    /// [`Self::rechunk_legacy_blobs`] carries: a hash that fails conversion is
    /// passed over simply because the cursor has advanced beyond it, so the
    /// sweep cannot loop on a corrupt blob without the caller tracking
    /// anything. It is also what lets the run resume after a pause, which an
    /// in-memory list cannot survive.
    pub async fn legacy_blob_candidates_after(
        &self,
        cursor: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, Option<String>)>, DomainError> {
        sqlx::query_as(
            "SELECT b.hash, b.content_type FROM storage.blobs b
              WHERE NOT EXISTS (SELECT 1 FROM storage.chunk_manifests m
                                 WHERE m.file_hash = b.hash)
                AND EXISTS (SELECT 1 FROM storage.files f
                             WHERE f.blob_hash = b.hash)
                AND ($2::text IS NULL OR b.hash > $2)
              ORDER BY b.hash
              LIMIT $1",
        )
        .bind(limit)
        .bind(cursor)
        .fetch_all(self.maintenance_pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Legacy candidate page: {e}")))
    }

    /// [`Self::rechunk_one_legacy_blob`] for the `backend_rechunk` job, which
    /// owns the walk so it can checkpoint and honour a cancel.
    ///
    /// Returns what changed so the job can record it as a finding — see
    /// [`RechunkedBlob`].
    pub async fn rechunk_legacy_blob(
        &self,
        hash: &str,
        content_type: Option<String>,
    ) -> Result<RechunkedBlob, DomainError> {
        self.rechunk_one_legacy_blob(hash, content_type).await
    }

    /// Spawn the legacy re-chunk migration as a background task.
    ///
    /// Zero-cost when no legacy blobs exist (one COUNT query, debug log).
    /// Called from the composition root after `initialize()`.
    ///
    /// **Superseded by the `backend_rechunk` job, and no longer called.** The
    /// composition root used to spawn this at boot; the job is now in the default
    /// `OXICLOUD_JOBS_STARTUP` instead, so the sweep still runs on every start
    /// but with an admin trigger, run history, findings and a resumable cursor —
    /// "has this converged on my instance?" stopped being a question you answer
    /// by reading boot logs.
    ///
    /// Kept as public API for one release so an embedder calling it directly is
    /// not broken without warning. Delete it with `OXICLOUD_LEGACY_RECHUNK`
    /// (`docs/plan/storage-consistency.md` §1b).
    pub fn spawn_legacy_rechunk(self: &Arc<Self>) {
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            match svc.count_legacy_blobs().await {
                Ok(0) => {
                    tracing::debug!("Legacy re-chunk: no legacy whole-file blobs — nothing to do");
                }
                Ok(n) => {
                    tracing::info!(
                        "Legacy re-chunk: {n} pre-CDC whole-file blob(s) referenced by files — \
                         starting background migration (maintenance pool)"
                    );
                    match svc.rechunk_legacy_blobs().await {
                        Ok(report) => tracing::info!(
                            migrated = report.migrated,
                            failed = report.failed,
                            freed_bytes = report.freed_bytes,
                            "Legacy re-chunk complete: {} blob(s) converted to CDC manifests, \
                             {} failed (left untouched), {} bytes of whole-file blobs freed",
                            report.migrated,
                            report.failed,
                            report.freed_bytes,
                        ),
                        Err(e) => tracing::error!("Legacy re-chunk aborted: {e}"),
                    }
                }
                Err(e) => tracing::error!("Legacy re-chunk: startup count failed: {e}"),
            }
        });
    }

    /// Convert every legacy whole-file blob into CDC chunks + manifest.
    ///
    /// Incremental and resumable: a manifest row is the per-hash "done"
    /// marker, so re-running after a crash continues where it left off.
    /// Per-hash failures (e.g. a corrupt blob that no longer matches its
    /// hash) are logged, counted, and skipped — they never block the sweep.
    pub async fn rechunk_legacy_blobs(&self) -> Result<LegacyRechunkReport, DomainError> {
        const BATCH_SIZE: i64 = 64;
        /// Hard cap on per-hash failures before aborting the sweep — if
        /// this many blobs are corrupt something is systemically wrong and
        /// an operator should look before we touch anything else.
        const MAX_FAILURES: usize = 1_000;

        let mut report = LegacyRechunkReport::default();
        // Failed hashes are excluded from the candidate query so a corrupt
        // blob cannot make the sweep loop forever.
        let mut failed_hashes: Vec<String> = Vec::new();

        loop {
            let batch: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT b.hash, b.content_type FROM storage.blobs b
                  WHERE NOT EXISTS (SELECT 1 FROM storage.chunk_manifests m
                                     WHERE m.file_hash = b.hash)
                    AND EXISTS (SELECT 1 FROM storage.files f
                                 WHERE f.blob_hash = b.hash)
                    AND NOT (b.hash = ANY($2))
                  ORDER BY b.hash
                  LIMIT $1",
            )
            .bind(BATCH_SIZE)
            .bind(&failed_hashes)
            .fetch_all(self.maintenance_pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Legacy candidate query: {e}"))
            })?;

            if batch.is_empty() {
                break;
            }

            for (hash, content_type) in batch {
                match self.rechunk_one_legacy_blob(&hash, content_type).await {
                    Ok(converted) => {
                        report.migrated += 1;
                        report.freed_bytes += converted.freed_bytes;
                        if report.migrated % 50 == 0 {
                            tracing::info!(
                                "Legacy re-chunk progress: {} migrated, {} failed",
                                report.migrated,
                                report.failed
                            );
                        }
                    }
                    Err(e) => {
                        report.failed += 1;
                        tracing::error!(
                            "Legacy re-chunk: blob {} failed (left untouched): {e}",
                            &hash[..hash.len().min(12)],
                        );
                        failed_hashes.push(hash);
                        if failed_hashes.len() >= MAX_FAILURES {
                            return Err(DomainError::internal_error(
                                "Dedup",
                                format!(
                                    "Legacy re-chunk: aborting after {MAX_FAILURES} per-blob \
                                     failures — inspect blob storage integrity"
                                ),
                            ));
                        }
                    }
                }
                tokio::task::yield_now().await;
            }
        }

        Ok(report)
    }

    /// Migrate a single legacy whole-file blob. Returns the number of
    /// physical bytes freed (0 when the blob doubles as its own chunk).
    async fn rechunk_one_legacy_blob(
        &self,
        hash: &str,
        content_type: Option<String>,
    ) -> Result<RechunkedBlob, DomainError> {
        // ── 1. Stream + verify (decrypts via the normal read path) ──
        // The chunk store is fed directly from the blob read stream — no
        // spool file. Sizes come from the CDC pass over the hash-verified
        // plaintext; `storage.blobs.size` is legacy metadata we don't trust
        // for the manifest's Range arithmetic.
        let (chunk_hashes, chunk_sizes) = self.ingest_legacy_blob(hash).await?;
        let total_size: u64 = chunk_sizes.iter().sum();

        // ── 2. Accounting TX: move the file references onto the manifest ──
        let mut tx =
            self.maintenance_pool.begin().await.map_err(|e| {
                DomainError::internal_error("Dedup", format!("Rechunk TX begin: {e}"))
            })?;

        // Lock the legacy blob row — serializes against the file-delete
        // trigger and the legacy dedup-hit path for this hash.
        let blob_row_exists = sqlx::query_scalar::<_, i32>(
            "SELECT ref_count FROM storage.blobs WHERE hash = $1 FOR UPDATE",
        )
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Rechunk lock blob: {e}")))?
        .is_some();

        // The ids, not just a count — this is a migration that rewrites how a
        // file's content is stored, so if anything looks wrong afterwards the
        // first question is "which files did it touch?". Answering that from a
        // count is impossible, and reconstructing it later is impossible too:
        // the whole point of the conversion is that the file no longer
        // references this hash directly. Same predicate and same transaction as
        // the COUNT it replaces, so `file_refs` below is identical.
        let file_ids: Vec<uuid::Uuid> =
            sqlx::query_scalar("SELECT id FROM storage.files WHERE blob_hash = $1")
                .bind(hash)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| {
                    DomainError::internal_error("Dedup", format!("Rechunk count refs: {e}"))
                })?;
        let file_refs: i64 = file_ids.len() as i64;

        // ref_count = N file references; if every reference vanished while
        // we were spooling, the zero-ref manifest is swept by the existing
        // GC (which also unwinds the chunk refs taken in store_chunks).
        let inserted = sqlx::query(
            "INSERT INTO storage.chunk_manifests
                 (file_hash, chunk_hashes, chunk_sizes, total_size, chunk_count,
                  content_type, ref_count)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (file_hash) DO NOTHING",
        )
        .bind(hash)
        .bind(&chunk_hashes)
        .bind(chunk_sizes.iter().map(|s| *s as i64).collect::<Vec<_>>())
        .bind(total_size as i64)
        .bind(chunk_hashes.len() as i32)
        .bind(&content_type)
        .bind(file_refs as i32)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::internal_error("Dedup", format!("Rechunk manifest: {e}")))?
        .rows_affected();

        if inserted == 0 {
            // A manifest appeared concurrently — only possible if the same
            // content was re-uploaded and fully stored while we streamed.
            // Their bookkeeping is already correct; drop ours.
            tx.rollback().await.ok();
            self.release_chunk_refs(self.maintenance_pool.as_ref(), &chunk_hashes)
                .await;
            return Ok(RechunkedBlob::default());
        }

        // The N file references now live on the manifest; remove them from
        // the legacy blob and drop its row only when nothing else (other
        // manifests using this blob as a chunk, racing legacy references)
        // still points at it.
        let mut blob_row_deleted = false;
        if blob_row_exists {
            sqlx::query(
                "UPDATE storage.blobs
                    SET ref_count = GREATEST(ref_count - $2, 0)
                  WHERE hash = $1",
            )
            .bind(hash)
            .bind(file_refs as i32)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::internal_error("Dedup", format!("Rechunk deref blob: {e}"))
            })?;

            blob_row_deleted =
                sqlx::query("DELETE FROM storage.blobs WHERE hash = $1 AND ref_count = 0")
                    .bind(hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| {
                        DomainError::internal_error("Dedup", format!("Rechunk drop blob: {e}"))
                    })?
                    .rows_affected()
                    > 0;
        }

        tx.commit()
            .await
            .map_err(|e| DomainError::internal_error("Dedup", format!("Rechunk commit: {e}")))?;

        // ── 3. Physical cleanup (after commit) ──
        // Deleted row ⇒ the hash is not one of its own chunks (a single-chunk
        // file keeps ref_count ≥ 1 from the manifest), but guard anyway.
        let mut freed = 0;
        if blob_row_deleted && !chunk_hashes.iter().any(|c| c == hash) {
            match self.backend.delete_blob(hash).await {
                Ok(()) => freed = total_size,
                Err(e) => {
                    // Don't just warn. The blob row is gone, so nothing
                    // DB-driven can ever look at this hash again — the old
                    // comment here said as much ("GC will not retry — row is
                    // gone"), which is the precise shape of the defect that
                    // stranded 29 blobs. Record the intent so `backend_reclaim`
                    // retries it.
                    //
                    // The fast path is unchanged: the unlink is attempted inline
                    // and usually succeeds, so the object is normally gone before
                    // this function returns. Only the failure becomes durable
                    // instead of lost.
                    if let Err(q) = sqlx::query(
                        "INSERT INTO storage.pending_actions
                             (hash, action, object, size_bytes)
                         VALUES ($1, 'deletion', 'blob', $2)
                         ON CONFLICT (hash, action) DO NOTHING",
                    )
                    .bind(hash)
                    .bind(total_size as i64)
                    .execute(self.maintenance_pool.as_ref())
                    .await
                    {
                        tracing::error!(
                            "Legacy re-chunk: converted {} but could neither delete the old \
                             whole-file blob ({e}) nor queue it for reclaim ({q}) — those bytes \
                             are leaked until backend_consistency finds them",
                            &hash[..hash.len().min(12)],
                        );
                    } else {
                        tracing::warn!(
                            "Legacy re-chunk: converted {} but failed to delete the old \
                             whole-file blob ({e}) — queued for backend_reclaim",
                            &hash[..hash.len().min(12)],
                        );
                    }
                }
            }
        }

        // On the AUDIT channel, at `info`, naming the FILES and not just the
        // hash.
        //
        // Audit rather than plain operational logging, for consistency with what
        // is already there: `job.trigger` is an audit event
        // (`admin_handler.rs:3022`), so an operator filtering the audit channel
        // for what a job run did would otherwise see it start and never see what
        // it changed. This migration rewrites how a file's content is stored, so
        // "did this job touch the file that is now misbehaving?" is exactly the
        // question the audit channel exists to answer.
        //
        // `info` rather than the previous `debug`: at debug the answer was absent
        // from every normal deployment's logs. Bounded by construction — the work
        // queue only shrinks and nothing creates new whole-file blobs, so this is
        // one line per blob ONCE per instance, not steady-state chatter.
        tracing::info!(
            target: "audit",
            event = "storage.blob_rechunked",
            hash = %hash,
            chunk_count = chunk_hashes.len(),
            file_refs,
            file_ids = ?file_ids,
            freed_bytes = freed,
            whole_file_blob_freed = blob_row_deleted,
            "🧩 legacy re-chunk: {} → {} chunk(s), {} file ref(s) moved to manifest{}",
            &hash[..hash.len().min(12)],
            chunk_hashes.len(),
            file_refs,
            if blob_row_deleted {
                ", whole-file blob freed"
            } else {
                ""
            },
        );

        Ok(RechunkedBlob {
            freed_bytes: freed,
            chunk_count: chunk_hashes.len(),
            file_ids,
        })
    }

    /// Re-chunk one legacy whole-file blob straight from the backend read
    /// stream (no spool file), verifying that the streamed content still
    /// matches its recorded BLAKE3 before the chunks are kept.
    ///
    /// On mismatch the freshly taken chunk references are released — the
    /// written chunk bytes become unreferenced rows the GC sweeps — and an
    /// error is returned; the legacy blob itself stays untouched.
    async fn ingest_legacy_blob(&self, hash: &str) -> Result<(Vec<String>, Vec<u64>), DomainError> {
        let stream = self.read_blob_stream(hash).await?;
        let outcome = self.ingest_chunks_from_stream(stream).await?;
        if outcome.file_hash != hash {
            let distinct = outcome.distinct_hashes();
            self.release_chunk_refs(self.maintenance_pool.as_ref(), &distinct)
                .await;
            return Err(DomainError::internal_error(
                "Dedup",
                format!(
                    "Blob content does not match its hash (expected {hash}, got {})",
                    outcome.file_hash
                ),
            ));
        }
        Ok((outcome.chunk_hashes, outcome.chunk_sizes))
    }

    /// Best-effort compensation: drop one reference per *distinct* chunk
    /// hash (clamped at 0). Used whenever an ingest session's references end
    /// up not being attached to a manifest — dedup hit, lost insert race, or
    /// content-verification failure.
    async fn release_chunk_refs(&self, pool: &PgPool, chunk_hashes: &[String]) {
        if chunk_hashes.is_empty() {
            return;
        }
        if let Err(e) = sqlx::query(
            "UPDATE storage.blobs
                SET ref_count   = GREATEST(ref_count - 1, 0),
                    orphaned_at = CASE WHEN GREATEST(ref_count - 1, 0) = 0 THEN now() ELSE orphaned_at END
              WHERE hash = ANY($1)",
        )
        .bind(chunk_hashes)
        .execute(pool)
        .await
        {
            tracing::warn!("Dedup: failed to release chunk refs: {e}");
        }
    }
}

/// What converting ONE legacy whole-file blob changed.
///
/// Returned rather than only logged so `backend_rechunk` can record it as a
/// finding: logs rotate, and a migration that rewrites how a file's content is
/// stored is exactly the thing an operator wants a durable, drillable record of
/// weeks later. The file ids are the load-bearing part — after the conversion
/// the file no longer references this hash directly, so "which files did that
/// blob belong to?" becomes unanswerable from the database alone.
#[derive(Debug, Default, Clone)]
pub struct RechunkedBlob {
    /// Physical bytes freed — 0 when the blob doubles as its own single chunk.
    pub freed_bytes: u64,
    /// Chunks the content was split into.
    pub chunk_count: usize,
    /// Files whose content this blob held, and whose references moved onto the
    /// new manifest.
    pub file_ids: Vec<uuid::Uuid>,
}

/// Outcome of a [`BlobHandler::rechunk_legacy_blobs`] sweep.
#[derive(Debug, Default, Clone, Copy)]
pub struct LegacyRechunkReport {
    /// Legacy blobs successfully converted to CDC manifests.
    pub migrated: u64,
    /// Blobs that failed (corrupt / unreadable) and were left untouched.
    pub failed: u64,
    /// Physical bytes of whole-file blobs deleted after conversion.
    pub freed_bytes: u64,
}

// ─── Port implementation ─────────────────────────────────────────────────────

impl DedupPort for BlobHandler {
    async fn blob_exists(&self, hash: &str) -> bool {
        self.blob_exists(hash).await
    }

    async fn find_derived_blob(
        &self,
        source_hash: &str,
        kind: &str,
        variant: &str,
    ) -> Option<crate::application::ports::dedup_ports::DerivedBlobRef> {
        self.find_derived_blob(source_hash, kind, variant).await
    }

    async fn get_blob_metadata(&self, hash: &str) -> Option<BlobMetadataDto> {
        self.get_blob_metadata(hash).await
    }

    async fn read_blob_stream(
        &self,
        hash: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, DomainError>
    {
        self.read_blob_stream(hash).await
    }

    async fn read_blob_range_stream(
        &self,
        hash: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, DomainError>
    {
        self.read_blob_range_stream(hash, start, end).await
    }

    async fn blob_size(&self, hash: &str) -> Result<u64, DomainError> {
        self.blob_size(hash).await
    }

    async fn add_reference(&self, hash: &str) -> Result<(), DomainError> {
        self.add_reference(hash).await
    }

    async fn remove_reference(&self, hash: &str) -> Result<bool, DomainError> {
        self.remove_reference(hash).await
    }

    async fn hash_file(&self, path: &Path) -> Result<String, DomainError> {
        BlobHandler::hash_file(path)
            .await
            .map_err(DomainError::from)
    }

    fn blob_path(&self, hash: &str) -> PathBuf {
        self.blob_path(hash)
    }

    async fn get_stats(&self) -> DedupStatsDto {
        self.get_stats().await
    }

    async fn flush(&self) -> Result<(), DomainError> {
        // No-op: PostgreSQL handles persistence automatically via WAL/commit
        Ok(())
    }

    async fn verify_integrity(&self) -> Result<Vec<String>, DomainError> {
        self.verify_integrity().await
    }
}

// ─── JobRegistry integration ────────────────────────────────────────────────

/// Registered name for the dedup GC job. Stable identifier used in
/// log lines, `admin.background_runs.job_name` (when Part 2 lands),
/// and admin URLs (`POST /api/admin/jobs/dedup_gc/trigger`).
pub const DEDUP_GC_JOB_NAME: &str = "dedup_gc";

impl BlobHandler {
    /// Register self with the periodic-job scheduler and return the
    /// same `Arc<Self>` for DI-style chaining. **On-demand only** —
    /// registered with `interval = None`. The periodic GC role
    /// belongs to trash cleanup (which invokes `garbage_collect()`
    /// inline as its tail step); a duplicate scheduled tick here
    /// would double the reclamation work. Registration exists solely
    /// to expose the admin trigger uniformly.
    pub async fn register(
        self: std::sync::Arc<Self>,
        registry: &crate::infrastructure::scheduler::JobRegistry,
    ) -> std::sync::Arc<Self> {
        registry
            .register(
                self.clone() as std::sync::Arc<dyn crate::infrastructure::scheduler::JobHandler>,
                None, // on-demand
                None, // no timeout
            )
            .await;
        self
    }
}

#[async_trait::async_trait]
impl crate::infrastructure::scheduler::JobHandler for BlobHandler {
    fn name(&self) -> &str {
        DEDUP_GC_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Reclaims blobs and chunk manifests that no file, thumbnail or \
         preview references any more, once they are past the orphan grace \
         window. Trash cleanup already runs this as its tail step; \
         triggering it here is for reclaiming immediately rather than at \
         the next tick. Add ?force=true to skip the grace window."
    }

    /// Deletes bytes. `force` is its accelerator, not a repair flag —
    /// there is nothing this job reports without also acting on it.
    fn mutates(&self) -> crate::infrastructure::scheduler::Mutates {
        crate::infrastructure::scheduler::Mutates::Always
    }

    /// Runs one `garbage_collect` sweep — the same reclamation that
    /// `TrashCleanupService` invokes inline as its tail step, exposed
    /// through the scheduler so operators can trigger it uniformly via
    /// `POST /api/admin/jobs/dedup_gc/trigger`.
    ///
    /// Registered with `interval = None` (on-demand only): the periodic
    /// tick belongs to trash cleanup, whose sweep already runs GC as
    /// its final phase. Registering a redundant periodic tick here
    /// would double the reclamation work with no benefit; the admin
    /// trigger is what the registered entry buys us — uniform log lines,
    /// panic containment, exclusivity vs. any concurrent trigger.
    ///
    /// `count` reports blobs reclaimed; `extra.bytes_reclaimed` reports
    /// the freed disk. GC returning `(0, 0)` is normal — it means trash
    /// cleanup already reaped everything.
    ///
    /// `force = true` skips the orphan grace window
    /// (`garbage_collect_force` — grace_secs = 0). Same semantic as
    /// `POST /api/admin/jobs/dedup_gc/trigger?force=true`. Unsafe
    /// under concurrent uploads: only reachable through the admin
    /// endpoint and only intentionally used by tests + operator
    /// diagnostic sessions.
    fn parameters(&self) -> &'static [crate::infrastructure::scheduler::JobParam] {
        use crate::infrastructure::scheduler::JobParam;
        // A named `const` rather than a bare `&[…]` literal: implicit
        // const promotion does not cover `const fn` calls, so the
        // literal would be a temporary. Same shape in every job.
        const PARAMS: &[JobParam] = &[JobParam::boolean(
            "force",
            false,
            "Skip the orphan grace window. Unsafe under concurrent \
             uploads — it reopens the TOCTOU window the grace closes.",
        )];
        PARAMS
    }

    async fn run(
        &self,
        args: &crate::infrastructure::scheduler::JobRunArgs,
    ) -> crate::infrastructure::scheduler::JobOutcome {
        use crate::infrastructure::scheduler::JobOutcome;
        let force = args.get_bool("force");
        let result = if force {
            self.garbage_collect_force().await
        } else {
            self.garbage_collect().await
        };
        match result {
            Ok((items, bytes)) => JobOutcome::ok_with(
                items,
                serde_json::json!({ "bytes_reclaimed": bytes, "forced": force }),
            ),
            Err(e) => JobOutcome::err(format!("dedup GC failed: {e}")),
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Golden test for the statement `garbage_collect` runs against production
    /// data. It is assembled from the registered reference sources rather than
    /// written as a literal, so this pins the whole thing byte-for-byte — the
    /// point being that a reviewer reads the SQL *here* instead of mentally
    /// evaluating the registry.
    ///
    /// If this fails after adding a source, read the diff carefully: the new
    /// branch must appear inside the `NOT (...)` group, ORed with the others.
    /// A branch landing outside that group inverts the predicate for every
    /// other source and reaps live manifests.
    ///
    /// **`ref_count` must not reappear in this statement.** It used to be
    /// there as `ref_count <= 0 OR NOT (…)`, which let a counter that
    /// under-reported delete content the registry still knew was referenced.
    /// If a future change reintroduces it, this test fails, and that failure
    /// is the point — see `manifest_reap_sql` and
    /// `gc_reference_authority_integration_tests`.
    #[tokio::test]
    async fn manifest_reap_statement_is_stable() {
        let sql = BlobHandler::new_stub().manifest_reap_sql;
        let expected = r#"DELETE FROM storage.chunk_manifests
 WHERE ctid = ANY(
     SELECT ctid
       FROM storage.chunk_manifests m
      WHERE NOT (EXISTS (SELECT 1 FROM storage.files cnt_f WHERE cnt_f.blob_hash = m.file_hash)
        OR EXISTS (SELECT 1 FROM storage.content_derived_blobs cnt_d WHERE cnt_d.blob_hash = m.file_hash)
        OR EXISTS (SELECT 1 FROM storage.file_attached_blobs cnt_a WHERE cnt_a.blob_hash = m.file_hash))
        AND m.referenced_at < now() - ($2::int * interval '1 second')
      LIMIT $1
 )
 RETURNING file_hash, chunk_hashes, total_size"#;
        assert_eq!(sql, expected, "reap statement changed:\n{sql}");
        assert!(
            !sql.contains("ref_count"),
            "ref_count is back in the reap predicate — the counter must not be \
             able to delete data on its own"
        );
    }

    /// The reap predicate must never match a manifest that some source still
    /// references. With an empty registry `NOT (...)` would have no operands,
    /// so the builder refuses rather than emitting a statement that deletes
    /// every manifest in the database.
    #[test]
    #[should_panic(expected = "no manifest-level blob reference source")]
    fn empty_registry_refuses_to_build_reap_statement() {
        let _ = manifest_reap_sql(&BlobReferenceRegistry::new());
    }

    #[test]
    #[should_panic(expected = "no chunk-level blob reference source")]
    fn empty_registry_refuses_to_build_blob_reap_statement() {
        let _ = blob_reap_sql(&BlobReferenceRegistry::new());
    }

    /// Golden test for GC phase 2, same purpose as the manifest one.
    ///
    /// Note what this pins that the manifest statement does not: the two
    /// hardcoded `NOT EXISTS` guards **and** the registry predicate, ANDed.
    /// The registry fragment is not a replacement here — see `blob_reap_sql`
    /// for why substituting it would reap a legacy blob row mid-rechunk.
    ///
    /// It now also pins the `pending_actions` arm, which is the load-bearing
    /// part of the whole storage-consistency fix: the row delete and the
    /// deletion-intent insert must remain in ONE statement, so they commit
    /// together. Split them and a crash — or any failure — between the two
    /// strands bytes with no row, invisible to this very sweep because it
    /// selects from `storage.blobs`. That is how 29 orphaned blobs accumulated.
    /// `ON CONFLICT (hash, action) DO NOTHING` is equally deliberate: DO UPDATE
    /// would reset the drain's backoff and un-park entries a human parked.
    #[tokio::test]
    async fn blob_reap_statement_is_stable() {
        let sql = BlobHandler::new_stub().blob_reap_sql;
        let expected = r#"WITH reaped AS (
             DELETE FROM storage.blobs
                  WHERE ctid = ANY(
                      SELECT b.ctid FROM storage.blobs b
                       WHERE b.ref_count <= 0
                         AND (b.orphaned_at IS NULL
                              OR b.orphaned_at < now() - ($2::int * interval '1 second'))
                         AND NOT EXISTS (
                             SELECT 1 FROM storage.chunk_manifests m
                              WHERE m.chunk_hashes @> ARRAY[b.hash::text]
                         )
                         AND NOT EXISTS (
                             SELECT 1 FROM storage.files f
                              WHERE f.blob_hash = b.hash
                         )
                         AND NOT (EXISTS (SELECT 1 FROM storage.files cnt_f WHERE cnt_f.blob_hash = b.hash AND NOT EXISTS (SELECT 1 FROM storage.chunk_manifests cnt_m WHERE cnt_m.file_hash = cnt_f.blob_hash))
        OR EXISTS (SELECT 1 FROM storage.chunk_manifests cnt_m WHERE b.hash = ANY(cnt_m.chunk_hashes)))
                       LIMIT $1
                  )
                  RETURNING hash, size
         ), queued AS (
             INSERT INTO storage.pending_actions (hash, action, object, size_bytes)
             SELECT hash, 'deletion', 'blob', size FROM reaped
             ON CONFLICT (hash, action) DO NOTHING
         )
         SELECT hash, size FROM reaped"#;
        assert_eq!(sql, expected, "blob reap statement changed:\n{sql}");
    }

    /// The reason phase 2 became registry-driven at all.
    ///
    /// Today no source contributes at [`RefLevel::Chunk`] beyond files and
    /// manifests, so the registry conjunct is operationally redundant and a
    /// golden test alone would not notice if it stopped being wired up. This
    /// registers a synthetic chunk-level source and asserts its fragment
    /// reaches the statement — which is what stops a future
    /// `content_derived_blobs`-style table from being silently missed the way
    /// Phase 1's hardcoded cross-check missed them.
    #[tokio::test]
    async fn a_new_chunk_level_source_reaches_the_blob_reap_statement() {
        use crate::application::ports::blob_reference_ports::BlobReferenceSource;

        struct FakeChunkSource;

        #[async_trait::async_trait]
        impl BlobReferenceSource for FakeChunkSource {
            fn source_name(&self) -> &'static str {
                "fake_chunk_source"
            }
            fn ref_count_sql(&self, level: RefLevel, outer: &str) -> Option<String> {
                self.ref_exists_sql(level, outer)
            }
            fn ref_exists_sql(&self, level: RefLevel, outer: &str) -> Option<String> {
                match level {
                    RefLevel::Chunk => Some(format!(
                        "EXISTS (SELECT 1 FROM storage.zzz_fake WHERE blob_hash = {outer})"
                    )),
                    RefLevel::Manifest => None,
                }
            }
            async fn count_references(&self, _hash: &str) -> Result<u64, DomainError> {
                Ok(0)
            }
            async fn list_referenced_blobs(
                &self,
                _cursor: Option<Vec<u8>>,
                _limit: usize,
            ) -> Result<(Vec<String>, Option<Vec<u8>>), DomainError> {
                Ok((Vec::new(), None))
            }
        }

        let mut registry = BlobReferenceRegistry::new();
        registry.register(Arc::new(FakeChunkSource));
        let sql = blob_reap_sql(&registry);

        assert!(
            sql.contains("storage.zzz_fake"),
            "a chunk-level source must reach the phase-2 reap guard:\n{sql}"
        );
    }
    use std::collections::HashSet;
    use tempfile::NamedTempFile;

    /// Helper: write `data` to a temp file and return its path.
    async fn write_temp_file(data: &[u8]) -> NamedTempFile {
        let file = NamedTempFile::new().unwrap();
        tokio::fs::write(file.path(), data).await.unwrap();
        file
    }

    /// One chunk as seen by the streaming analyser.
    struct TestChunk {
        hash: String,
        offset: usize,
        length: usize,
    }

    /// Run the exact same streaming chunker the ingest engine uses
    /// (`AsyncStreamCDC` + the production CDC parameters) over an in-memory
    /// buffer, feeding it in `frame`-sized pieces to exercise the refill
    /// logic the same way HTTP body frames do.
    ///
    /// Returns the whole-stream BLAKE3 plus per-chunk metadata.
    async fn stream_cdc(data: &[u8], frame: usize) -> (String, Vec<TestChunk>) {
        let frames: Vec<Result<Bytes, std::io::Error>> = data
            .chunks(frame.max(1))
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let reader = StreamReader::new(Box::pin(stream::iter(frames)));
        let mut chunker = fastcdc::v2020::AsyncStreamCDC::new(
            reader,
            CDC_MIN_CHUNK,
            CDC_AVG_CHUNK,
            CDC_MAX_CHUNK,
        );
        let chunk_stream = chunker.as_stream();
        futures::pin_mut!(chunk_stream);

        let mut file_hasher = blake3::Hasher::new();
        let mut chunks = Vec::new();
        while let Some(item) = chunk_stream.next().await {
            let chunk = item.expect("in-memory stream cannot fail");
            file_hasher.update(&chunk.data);
            chunks.push(TestChunk {
                hash: blake3::hash(&chunk.data).to_hex().to_string(),
                offset: chunk.offset as usize,
                length: chunk.length,
            });
        }
        (file_hasher.finalize().to_hex().to_string(), chunks)
    }

    const TEST_FRAME: usize = 64 * 1024; // typical HTTP body frame size

    // ── Stream chunking ≡ slice chunking ─────────────────────────
    //
    // The whole dedup index hinges on this invariant: the boundaries (and
    // therefore the chunk hashes) produced by the streaming chunker must be
    // identical to FastCDC over the full in-memory slice, regardless of how
    // the bytes were framed on the wire. Pre-streaming blobs were chunked
    // via mmap + slice FastCDC — their chunks must keep deduplicating
    // against newly streamed uploads.

    #[tokio::test]
    async fn test_stream_chunking_matches_slice_chunking() {
        let data: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|i| ((i as u64).wrapping_mul(6364136223846793005).wrapping_add(1)) as u8)
            .collect();

        let slice_chunks: Vec<(usize, usize)> =
            fastcdc::v2020::FastCDC::new(&data, CDC_MIN_CHUNK, CDC_AVG_CHUNK, CDC_MAX_CHUNK)
                .map(|c| (c.offset, c.length))
                .collect();

        for frame in [7usize, 4096, TEST_FRAME, data.len()] {
            let (_, streamed) = stream_cdc(&data, frame).await;
            assert_eq!(
                streamed.len(),
                slice_chunks.len(),
                "chunk count must not depend on framing (frame={frame})"
            );
            for (s, (offset, length)) in streamed.iter().zip(slice_chunks.iter()) {
                assert_eq!((s.offset, s.length), (*offset, *length), "frame={frame}");
                let expected = blake3::hash(&data[*offset..*offset + *length])
                    .to_hex()
                    .to_string();
                assert_eq!(s.hash, expected, "frame={frame}");
            }
        }
    }

    // ── Determinism ──────────────────────────────────────────────

    #[tokio::test]
    async fn test_cdc_deterministic_same_content() {
        let data = vec![42u8; 512 * 1024]; // 512 KB of 0x2A

        let (hash1, chunks1) = stream_cdc(&data, TEST_FRAME).await;
        let (hash2, chunks2) = stream_cdc(&data, 4096).await;

        assert_eq!(hash1, hash2, "same content must produce same file hash");
        assert_eq!(
            chunks1.len(),
            chunks2.len(),
            "same content must produce same chunk count"
        );
        for (c1, c2) in chunks1.iter().zip(chunks2.iter()) {
            assert_eq!(c1.hash, c2.hash);
            assert_eq!(c1.offset, c2.offset);
            assert_eq!(c1.length, c2.length);
        }
    }

    // ── Empty stream ─────────────────────────────────────────────

    #[tokio::test]
    async fn test_cdc_empty_stream() {
        let (hash, chunks) = stream_cdc(b"", TEST_FRAME).await;

        assert!(chunks.is_empty(), "empty stream must produce zero chunks");
        assert_eq!(hash, blake3::hash(b"").to_hex().to_string());
    }

    // ── Small file (below min chunk) → single chunk ──────────────

    #[tokio::test]
    async fn test_cdc_small_file_single_chunk() {
        let data = b"Hello, OxiCloud CDC dedup!";
        let (hash, chunks) = stream_cdc(data, TEST_FRAME).await;

        assert_eq!(chunks.len(), 1, "tiny file must be a single chunk");
        assert_eq!(chunks[0].offset, 0);
        assert_eq!(chunks[0].length, data.len());
        assert_eq!(hash, blake3::hash(data).to_hex().to_string());
    }

    // ── Chunk sizes within CDC bounds ────────────────────────────

    #[tokio::test]
    async fn test_cdc_chunk_sizes_within_bounds() {
        // 4 MB file of pseudo-random data (deterministic seed)
        let data: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|i| ((i as u64).wrapping_mul(6364136223846793005).wrapping_add(1)) as u8)
            .collect();

        let (_, chunks) = stream_cdc(&data, TEST_FRAME).await;

        assert!(chunks.len() > 1, "4 MB should produce multiple chunks");

        // All non-last chunks must be within [min, max]
        for (i, chunk) in chunks.iter().enumerate() {
            let is_last = i == chunks.len() - 1;
            if !is_last {
                assert!(
                    chunk.length >= CDC_MIN_CHUNK,
                    "non-last chunk {} too small: {} < {}",
                    i,
                    chunk.length,
                    CDC_MIN_CHUNK,
                );
            }
            assert!(
                chunk.length <= CDC_MAX_CHUNK,
                "chunk {} too large: {} > {}",
                i,
                chunk.length,
                CDC_MAX_CHUNK,
            );
        }
    }

    // ── File hash matches hash_file() ────────────────────────────

    #[tokio::test]
    async fn test_cdc_file_hash_matches_hash_file() {
        let data: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        let f = write_temp_file(&data).await;

        let (cdc_hash, _) = stream_cdc(&data, TEST_FRAME).await;
        let standalone_hash = BlobHandler::hash_file(f.path()).await.unwrap();

        assert_eq!(
            cdc_hash, standalone_hash,
            "streamed file hash must match standalone hash_file()"
        );
    }

    // ── Reassembly: chunks are contiguous and cover the file ─────

    #[tokio::test]
    async fn test_cdc_chunks_are_contiguous() {
        let data: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 199) as u8).collect();

        let (_, chunks) = stream_cdc(&data, TEST_FRAME).await;

        let mut expected_offset = 0usize;
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(
                chunk.offset, expected_offset,
                "chunk {} starts at {} but expected {}",
                i, chunk.offset, expected_offset
            );
            expected_offset += chunk.length;
        }
        assert_eq!(expected_offset, data.len(), "chunks must cover entire file");
    }

    // ── Sub-file dedup: similar files share chunks ───────────────

    #[tokio::test]
    async fn test_cdc_similar_files_share_chunks() {
        // Create a base file of 2 MB with random-ish data
        let base: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|i| ((i as u64).wrapping_mul(6364136223846793005).wrapping_add(1)) as u8)
            .collect();

        // Modified file: change only the last 64 KB
        let mut modified = base.clone();
        let start = modified.len() - 64 * 1024;
        for b in &mut modified[start..] {
            *b = b.wrapping_add(1);
        }

        let (hash_base, chunks_base) = stream_cdc(&base, TEST_FRAME).await;
        let (hash_mod, chunks_mod) = stream_cdc(&modified, TEST_FRAME).await;

        // File hashes must differ
        assert_ne!(
            hash_base, hash_mod,
            "modified file must have different hash"
        );

        // Collect chunk hashes
        let base_set: HashSet<&str> = chunks_base.iter().map(|c| c.hash.as_str()).collect();
        let mod_set: HashSet<&str> = chunks_mod.iter().map(|c| c.hash.as_str()).collect();

        let shared = base_set.intersection(&mod_set).count();

        // With only the last 64 KB changed, most chunks should be shared.
        // The first ~1.9 MB of content is identical → expect significant overlap.
        let min_expected_shared = chunks_base.len().min(chunks_mod.len()) / 2;
        assert!(
            shared >= min_expected_shared,
            "expected at least {} shared chunks between similar files, got {} \
             (base: {} chunks, modified: {} chunks)",
            min_expected_shared,
            shared,
            chunks_base.len(),
            chunks_mod.len()
        );
    }

    // ── Large file produces expected chunk count ──────────────────

    #[tokio::test]
    async fn test_cdc_large_file_chunk_count() {
        // 8 MB should produce roughly 8MB / 256KB ≈ 32 chunks (±)
        let data: Vec<u8> = (0..8 * 1024 * 1024)
            .map(|i| ((i as u64).wrapping_mul(2862933555777941757).wrapping_add(3)) as u8)
            .collect();

        let (_, chunks) = stream_cdc(&data, TEST_FRAME).await;

        // With 256KB avg, expect 20-60 chunks for 8MB
        assert!(
            chunks.len() >= 8 && chunks.len() <= 128,
            "8 MB file should produce 8-128 chunks (avg 256KB), got {}",
            chunks.len()
        );

        let total_size: usize = chunks.iter().map(|c| c.length).sum();
        assert_eq!(
            total_size,
            data.len(),
            "total chunk sizes must equal file size"
        );
    }

    // ── Prefix insert: CDC shifts only locally ───────────────────

    #[tokio::test]
    async fn test_cdc_insert_at_beginning_preserves_later_chunks() {
        // Base file: 2 MB of deterministic data
        let base: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|i| ((i as u64).wrapping_mul(6364136223846793005).wrapping_add(1)) as u8)
            .collect();

        // Insert 128 KB at the beginning (simulates a header change)
        let prefix: Vec<u8> = (0..128 * 1024).map(|i| (i % 173) as u8).collect();
        let mut with_prefix = prefix;
        with_prefix.extend_from_slice(&base);

        let (_, chunks_base) = stream_cdc(&base, TEST_FRAME).await;
        let (_, chunks_prefix) = stream_cdc(&with_prefix, TEST_FRAME).await;

        let base_set: HashSet<&str> = chunks_base.iter().map(|c| c.hash.as_str()).collect();
        let prefix_set: HashSet<&str> = chunks_prefix.iter().map(|c| c.hash.as_str()).collect();

        // CDC's content-defined boundaries mean chunks after the insertion
        // should resynchronize — we expect *some* shared chunks, proving
        // CDC is better than fixed-size chunking (which would share zero).
        let shared = base_set.intersection(&prefix_set).count();
        assert!(
            shared > 0,
            "CDC should resynchronize and share chunks after insertion \
             (base: {} chunks, with-prefix: {} chunks, shared: 0)",
            chunks_base.len(),
            chunks_prefix.len()
        );
    }

    // ── ChunkIngestOutcome helpers ───────────────────────────────

    #[test]
    fn test_distinct_hashes_deduplicates_preserving_order() {
        let outcome = ChunkIngestOutcome {
            file_hash: String::new(),
            total_size: 0,
            chunk_hashes: vec!["a".into(), "b".into(), "a".into(), "c".into(), "b".into()],
            chunk_sizes: vec![1, 2, 1, 3, 2],
            newly_written: 0,
        };
        assert_eq!(outcome.distinct_hashes(), vec!["a", "b", "c"]);
    }

    #[test]
    fn integrity_phase_one_deduplicates_probes_but_replays_each_occurrence() {
        let manifests: Vec<IntegrityManifest> = vec![
            (
                "file-a".into(),
                vec!["shared".into(), "missing-x".into(), "shared".into()],
                vec![256, 256, 257],
                1,
            ),
            ("file-b".into(), vec!["shared".into()], vec![999], 999),
            ("bad".into(), vec!["never-query".into()], vec![], 0),
        ];

        let mut sizes = integrity_chunk_sizes(&manifests);
        assert_eq!(
            sizes.hashes.len(),
            2,
            "shared hash must be probed only once"
        );
        assert_eq!(
            sizes.hashes,
            vec!["missing-x", "shared"],
            "borrowed keys must be sorted for binary-search replay"
        );
        assert!(
            sizes.hashes.binary_search(&"never-query").is_err(),
            "malformed manifests keep the historical no-probe behaviour"
        );

        let shared = sizes.hashes.binary_search(&"shared").unwrap();
        sizes.sizes[shared] = Some(256);
        assert_eq!(
            integrity_manifest_issues(&manifests, &sizes),
            vec![
                "Manifest file-a: total_size 1 != sum of chunk_sizes 769",
                "Manifest file-a chunk missing-x: missing in backend",
                "Manifest file-a chunk shared: size mismatch (expected 257, actual 256)",
                "Manifest file-b chunk shared: size mismatch (expected 999, actual 256)",
                "Manifest bad: chunk_hashes/chunk_sizes length mismatch",
            ]
        );
    }

    #[test]
    fn integrity_phase_one_serial_fast_path_covers_zero_latency_break_even() {
        let manifest = |name: &str, count: usize| -> IntegrityManifest {
            (
                name.into(),
                (0..count).map(|i| format!("hash-{i}")).collect(),
                vec![256; count],
                (count * 256) as i64,
            )
        };

        assert!(integrity_uses_serial_fast_path(&[manifest("one", 2)]));
        assert!(integrity_uses_serial_fast_path(&[
            manifest("one", 1),
            manifest("two", 1),
        ]));
        assert!(integrity_uses_serial_fast_path(&[manifest("one", 4)]));
        assert!(
            !integrity_uses_serial_fast_path(&[manifest("one", 5)]),
            "the measured concurrent path starts above four occurrences"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Integration tests for the legacy re-chunk migration — require the test
// database (run via `just test-integration`, which spawns it and applies
// migrations). Gated on `--features integration_tests` like the other PG suites.
//
// Each test seeds its own synthetic "legacy" state (a whole-file blob row in
// `storage.blobs` + file rows pointing at it, no manifest) with unique
// `rust-test-rechunk-*` names, then runs the sweep and asserts on the DB
// state for ITS hash only — concurrent test sweeps may migrate each other's
// blobs first, which is fine (and exercises the idempotency paths).
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod rechunk_integration_tests {
    use super::*;
    use crate::infrastructure::services::encrypted_blob_backend::EncryptedBlobBackend;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::Row;
    use sqlx::postgres::PgPoolOptions;
    use tempfile::TempDir;
    use uuid::Uuid;

    async fn test_pool() -> Arc<PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        Arc::new(pool)
    }

    /// Returns `(user_id, drive_id)`. Post-D0 every internal user has a
    /// default Personal drive (provisioned by `PersonalDriveLifecycleHook`
    /// during init-test-schema.sh's user seeding); the JOIN below picks
    /// the user-drive pair atomically so test fixtures can insert into
    /// `storage.files` with both `user_id` and `drive_id` populated.
    async fn seed_user(pool: &PgPool) -> (Uuid, Uuid) {
        sqlx::query(
            "SELECT u.id AS user_id, d.id AS drive_id
               FROM auth.users u
               JOIN storage.drives d ON d.default_for_user = u.id
              LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .map(|r| (r.get::<Uuid, _>("user_id"), r.get::<Uuid, _>("drive_id")))
        .expect("auth.users + storage.drives must be seeded (init-test-schema.sh)")
    }

    /// Plain local backend in a fresh temp dir.
    async fn local_svc(pool: &Arc<PgPool>, dir: &TempDir) -> BlobHandler {
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        BlobHandler::new(backend, pool.clone(), pool.clone())
    }

    /// AES-256-GCM-encrypted local backend in a fresh temp dir.
    async fn encrypted_svc(pool: &Arc<PgPool>, dir: &TempDir) -> BlobHandler {
        let inner = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        inner.initialize().await.expect("init backend");
        let key = EncryptedBlobBackend::generate_key();
        let backend = Arc::new(EncryptedBlobBackend::new_single_aes(inner, &key));
        BlobHandler::new(backend, pool.clone(), pool.clone())
    }

    /// Non-trivial content of `len` bytes + a random 16-byte tail, so every
    /// invocation produces a unique hash — stale rows left behind by a
    /// previously failed run (panics skip cleanup) can never collide with
    /// the current one.
    fn content(len: usize, salt: u8) -> Vec<u8> {
        let mut data: Vec<u8> = (0..len)
            .map(|i| {
                ((i % 251) as u8)
                    .wrapping_add(salt)
                    .wrapping_add((i / 7919) as u8)
            })
            .collect();
        data.extend_from_slice(Uuid::new_v4().as_bytes());
        data
    }

    /// Seed a pre-CDC legacy blob: physical blob via the backend + a
    /// `storage.blobs` row (ref_count = n_files) + `n_files` file rows.
    /// Returns (hash, file row ids). When `corrupt_stored_bytes` is Some,
    /// the PHYSICAL content differs from the indexed hash.
    async fn seed_legacy(
        svc: &BlobHandler,
        pool: &PgPool,
        dir: &TempDir,
        data: &[u8],
        n_files: i32,
        label: &str,
        corrupt_stored_bytes: Option<&[u8]>,
    ) -> (String, Vec<Uuid>) {
        let hash = blake3::hash(data).to_hex().to_string();
        let stored = corrupt_stored_bytes.unwrap_or(data);

        let src = dir.path().join(format!("seed-{label}.tmp"));
        tokio::fs::write(&src, stored).await.expect("write seed");
        svc.backend().put_blob(&hash, &src).await.expect("put blob");

        sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count, content_type)
             VALUES ($1, $2, $3, 'application/octet-stream')
             ON CONFLICT (hash) DO UPDATE SET ref_count = storage.blobs.ref_count + $3",
        )
        .bind(&hash)
        .bind(data.len() as i64)
        .bind(n_files)
        .execute(pool)
        .await
        .expect("insert legacy blob row");

        let (_user_id, drive_id) = seed_user(pool).await;
        let mut file_ids = Vec::new();
        for i in 0..n_files {
            let name = format!(
                "rust-test-rechunk-{label}-{}-{i}",
                &Uuid::new_v4().to_string()[..8]
            );
            // Post-D7: `user_id` omitted — column is nullable and unused
            // on new rows.
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO storage.files (name, drive_id, blob_hash, size)
                 VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(&name)
            .bind(drive_id)
            .bind(&hash)
            .bind(data.len() as i64)
            .fetch_one(pool)
            .await
            .expect("insert file row");
            file_ids.push(id);
        }
        (hash, file_ids)
    }

    /// Best-effort cleanup of everything a test seeded/created for `hash`.
    async fn cleanup(pool: &PgPool, hash: &str, file_ids: &[Uuid]) {
        let chunks: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT chunk_hashes FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(hash)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);

        let _ = sqlx::query("DELETE FROM storage.files WHERE id = ANY($1)")
            .bind(file_ids)
            .execute(pool)
            .await;
        // Also scrub test-named rows from previously failed runs (panics
        // skip the end-of-test cleanup) that reference the same hash.
        let _ = sqlx::query(
            "DELETE FROM storage.files
              WHERE blob_hash = $1 AND name LIKE 'rust-test-rechunk-%'",
        )
        .bind(hash)
        .execute(pool)
        .await;
        let _ = sqlx::query("DELETE FROM storage.chunk_manifests WHERE file_hash = $1")
            .bind(hash)
            .execute(pool)
            .await;
        let mut to_drop = chunks.unwrap_or_default();
        to_drop.push(hash.to_string());
        let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
            .bind(&to_drop)
            .execute(pool)
            .await;
    }

    async fn collect(svc: &BlobHandler, hash: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stream = svc.read_blob_stream(hash).await.expect("stream");
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("chunk"));
        }
        out
    }

    /// Manifest row (ref_count, total_size, chunk_hashes), if present.
    async fn manifest(pool: &PgPool, hash: &str) -> Option<(i32, i64, Vec<String>)> {
        sqlx::query_as(
            "SELECT ref_count, total_size, chunk_hashes
               FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(hash)
        .fetch_optional(pool)
        .await
        .expect("manifest query")
    }

    async fn blob_row(pool: &PgPool, hash: &str) -> Option<i32> {
        sqlx::query_scalar("SELECT ref_count FROM storage.blobs WHERE hash = $1")
            .bind(hash)
            .fetch_optional(pool)
            .await
            .expect("blob query")
    }

    // ── 1. Multi-chunk blob: refs move to manifest, whole-file blob freed ──
    #[tokio::test]
    async fn rechunk_multi_chunk_moves_refs_and_frees_blob() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;

        // 3 MiB ⇒ ≥ 3 CDC chunks (max chunk = 1 MiB), 2 referencing files.
        let data = content(3 * 1024 * 1024, 1);
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 2, "multi", None).await;

        assert!(svc.count_legacy_blobs().await.unwrap() >= 1);
        svc.rechunk_legacy_blobs().await.expect("sweep");

        let (rc, total, chunks) = manifest(&pool, &hash).await.expect("manifest created");
        assert_eq!(rc, 2, "both file references must move to the manifest");
        assert_eq!(total, data.len() as i64);
        assert!(chunks.len() >= 3, "3 MiB must split into ≥3 chunks");

        // Whole-file blob fully dereferenced: row gone, physical file gone.
        assert_eq!(blob_row(&pool, &hash).await, None);
        assert!(!svc.backend().blob_exists(&hash).await.unwrap());

        // Every chunk row carries exactly the manifest's reference.
        for c in &chunks {
            assert_eq!(blob_row(&pool, c).await, Some(1), "chunk {c}");
        }

        // Content integrity through the chunked read path + a Range that
        // crosses a chunk boundary.
        assert_eq!(collect(&svc, &hash).await, data);
        let mut ranged = Vec::new();
        let mut s = svc
            .read_blob_range_stream(&hash, 1_500_000, Some(1_500_100))
            .await
            .expect("range");
        while let Some(chunk) = s.next().await {
            ranged.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(ranged, &data[1_500_000..1_500_100]);

        cleanup(&pool, &hash, &files).await;
    }

    // ── 2. Single-chunk blob: physical blob IS the chunk and must survive ──
    #[tokio::test]
    async fn rechunk_single_chunk_keeps_physical_blob() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;

        // 50 KB < CDC_MIN_CHUNK ⇒ exactly one chunk whose hash == file hash.
        let data = content(50 * 1024, 2);
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 1, "single", None).await;

        svc.rechunk_legacy_blobs().await.expect("sweep");

        let (rc, total, chunks) = manifest(&pool, &hash).await.expect("manifest created");
        assert_eq!(rc, 1);
        assert_eq!(total, data.len() as i64);
        assert_eq!(chunks, vec![hash.clone()], "the file IS its single chunk");

        // Blob row survives with exactly the manifest's chunk reference;
        // the physical bytes were never rewritten.
        assert_eq!(blob_row(&pool, &hash).await, Some(1));
        assert!(svc.backend().blob_exists(&hash).await.unwrap());
        assert_eq!(collect(&svc, &hash).await, data);

        cleanup(&pool, &hash, &files).await;
    }

    // ── 3. Corrupt blob (content ≠ hash): fail, count, leave untouched ──
    #[tokio::test]
    async fn rechunk_corrupt_blob_left_untouched() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;

        let data = content(100 * 1024, 3);
        let mut wrong = data.clone();
        wrong[0] ^= 0xFF;
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 1, "corrupt", Some(&wrong)).await;

        let report = svc.rechunk_legacy_blobs().await.expect("sweep");
        assert!(report.failed >= 1, "the corrupt blob must be counted");

        // Nothing was touched: no manifest, blob row + refs + file intact.
        assert_eq!(manifest(&pool, &hash).await, None);
        assert_eq!(blob_row(&pool, &hash).await, Some(1));
        assert!(svc.backend().blob_exists(&hash).await.unwrap());
        let files_left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM storage.files WHERE blob_hash = $1")
                .bind(&hash)
                .fetch_one(pool.as_ref())
                .await
                .unwrap();
        assert_eq!(files_left, 1);

        cleanup(&pool, &hash, &files).await;
    }

    // ── 4. Empty blob: empty manifest, empty stream ──
    #[tokio::test]
    async fn rechunk_empty_blob() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;

        // The empty-content hash is a constant (no per-run uniqueness is
        // possible), so scrub any leftovers from a previously failed run.
        let empty_hash = blake3::hash(&[]).to_hex().to_string();
        cleanup(&pool, &empty_hash, &[]).await;

        let (hash, files) = seed_legacy(&svc, &pool, &dir, &[], 1, "empty", None).await;

        svc.rechunk_legacy_blobs().await.expect("sweep");

        let (rc, total, chunks) = manifest(&pool, &hash).await.expect("manifest created");
        assert_eq!((rc, total), (1, 0));
        assert!(chunks.is_empty());
        assert!(collect(&svc, &hash).await.is_empty());

        cleanup(&pool, &hash, &files).await;
    }

    // ── 5. Encrypted backend: spool decrypts, chunks re-encrypt, Range works ──
    #[tokio::test]
    async fn rechunk_encrypted_multi_chunk_roundtrip() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = encrypted_svc(&pool, &dir).await;

        let data = content(2 * 1024 * 1024 + 333, 4);
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 1, "enc", None).await;

        svc.rechunk_legacy_blobs().await.expect("sweep");

        let (rc, total, chunks) = manifest(&pool, &hash).await.expect("manifest created");
        assert_eq!(rc, 1);
        assert_eq!(total, data.len() as i64);
        assert!(chunks.len() >= 2);
        assert_eq!(blob_row(&pool, &hash).await, None, "whole-file blob freed");

        // The point of the whole migration: a Range read now decrypts only
        // the overlapping ≤1 MiB chunks, and returns correct plaintext.
        assert_eq!(collect(&svc, &hash).await, data);
        let mut ranged = Vec::new();
        let mut s = svc
            .read_blob_range_stream(&hash, 1_100_000, Some(1_100_064))
            .await
            .expect("range");
        while let Some(chunk) = s.next().await {
            ranged.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(ranged, &data[1_100_000..1_100_064]);

        cleanup(&pool, &hash, &files).await;
    }

    // ─── stream_blob_to_tempfile — CDC-aware read to a filesystem path ───
    //
    // Regression tests for the fix landed on `fix/services-use-blob-abstraction`:
    // audio_metadata_service, media_metadata_service, and face_indexing_service
    // all read blob content via BlobHandler (`read_blob_bytes` /
    // `stream_blob_to_tempfile`), NOT the raw `BlobStorageBackend`. If someone
    // reverts a service to `backend.get_blob_stream(hash)`, this test fails
    // because `hash` is a chunk-manifest hash — the physical backend has no
    // blob at that key. Bug returns silently otherwise; these tests catch it.

    /// Local backend: seed a > 64 KiB blob, rechunk to CDC, then call
    /// `stream_blob_to_tempfile` and verify the tempfile contents match
    /// the original. Proves the CDC chunk-concat path works.
    #[tokio::test]
    async fn stream_blob_to_tempfile_reads_cdc_chunked_local() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;

        // 200 KiB → forced multi-chunk after rechunk_legacy_blobs.
        let data = content(200 * 1024, 33);
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 1, "cdc-local", None).await;
        svc.rechunk_legacy_blobs().await.expect("sweep");

        // Sanity: rechunk actually produced a manifest (i.e. we're on the
        // CDC path, not the legacy-fallback branch of read_blob_stream).
        assert!(
            manifest(&pool, &hash).await.is_some(),
            "expected a CDC manifest after rechunk (test wouldn't cover the bug otherwise)"
        );

        // New method — the entry point audio/media services use.
        let temp_dir = TempDir::new().unwrap();
        let named = svc
            .stream_blob_to_tempfile(&hash, temp_dir.path(), ".bin")
            .await
            .expect("stream_blob_to_tempfile must succeed on CDC-chunked blob");

        let round_tripped = tokio::fs::read(named.path()).await.expect("read tempfile");
        assert_eq!(round_tripped, data, "tempfile content must match original");

        cleanup(&pool, &hash, &files).await;
    }

    /// Encrypted backend variant — proves the wrapper stack (decryption
    /// on read) is honoured. Same regression class: if a service reads
    /// raw ciphertext instead of going through BlobHandler, this fails.
    #[tokio::test]
    async fn stream_blob_to_tempfile_reads_cdc_chunked_encrypted() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = encrypted_svc(&pool, &dir).await;

        let data = content(150 * 1024, 77);
        let (hash, files) = seed_legacy(&svc, &pool, &dir, &data, 1, "cdc-enc", None).await;
        svc.rechunk_legacy_blobs().await.expect("sweep");

        assert!(
            manifest(&pool, &hash).await.is_some(),
            "expected a CDC manifest after rechunk"
        );

        let temp_dir = TempDir::new().unwrap();
        let named = svc
            .stream_blob_to_tempfile(&hash, temp_dir.path(), ".bin")
            .await
            .expect("stream_blob_to_tempfile must succeed on encrypted CDC blob");

        let round_tripped = tokio::fs::read(named.path()).await.expect("read tempfile");
        assert_eq!(
            round_tripped, data,
            "tempfile content must match original plaintext (wrapper stack must decrypt transparently)"
        );

        cleanup(&pool, &hash, &files).await;
    }
}

/// Serializes every integration test that runs a **global** GC sweep.
///
/// GC sweeps the shared integration database, while each test intentionally
/// owns a different `TempDir`-backed blob store. Two sweep tests running
/// concurrently can therefore delete test A's row through test B's backend,
/// leaving A's physical blob behind and failing an assertion that has nothing
/// to do with the code under test. Production has one shared backend for the
/// swept database; serializing only these tests models that invariant.
///
/// **Any new test that calls `garbage_collect*` must take this guard**,
/// wherever it lives in this file. It sat inside
/// `delta_upload_integration_tests` until `gc_reference_authority_integration_tests`
/// was added without it and broke
/// `garbage_collect_honours_grace_window_and_references` — a failure that
/// appeared only in the full suite and pointed at the wrong test. Hoisted to
/// module scope so the next suite finds it.
///
/// `allow(dead_code)`: gated on a cfg flag rather than on `test`, so a plain
/// build with `--features integration_tests` compiles it while `#[tokio::test]`
/// drops every caller.
#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
static GC_TEST_SERIALIZER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ─────────────────────────────────────────────────────────────────────────────
// Integration tests for the delta-upload primitives — the entitlement and
// verification rules the chunk-negotiation protocol stands on. Same gating
// and DB conventions as the re-chunk suite above.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod delta_upload_integration_tests {
    use super::*;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::Row;
    use sqlx::postgres::PgPoolOptions;
    use tempfile::TempDir;
    use uuid::Uuid;

    async fn test_pool() -> Arc<PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        Arc::new(pool)
    }

    /// Returns `(user_id, drive_id)` — same shape as the rechunk tests'
    /// `seed_user`. Post-D0 every internal user has a default Personal
    /// drive provisioned by `PersonalDriveLifecycleHook`.
    async fn seed_user(pool: &PgPool) -> (Uuid, Uuid) {
        sqlx::query(
            "SELECT u.id AS user_id, d.id AS drive_id
               FROM auth.users u
               JOIN storage.drives d ON d.default_for_user = u.id
              LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .map(|r| (r.get::<Uuid, _>("user_id"), r.get::<Uuid, _>("drive_id")))
        .expect("auth.users + storage.drives must be seeded (init-test-schema.sh)")
    }

    async fn local_svc(pool: &Arc<PgPool>, dir: &TempDir) -> BlobHandler {
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        BlobHandler::new(backend, pool.clone(), pool.clone())
    }

    /// Store `data` through the streaming path and give `user_id` a file
    /// row referencing it — making its chunks claimable by that user.
    ///
    /// **Order matters.** BLAKE3 is deterministic, so the file row is
    /// inserted BEFORE `store_from_stream` runs. This closes a race in
    /// the shared test pool: Phase 1 of `garbage_collect()` deletes
    /// manifests with `NOT EXISTS (file referencing it)`. With the old
    /// order (store first, file second), a concurrent GC-invoking test
    /// (`garbage_collect_honours_grace_window_and_references`,
    /// `manifest_dereference_defers_chunk_reclamation_to_gc`) could
    /// reap our manifest in the microsecond window between the two
    /// statements, causing CI-flaky `RowNotFound` panics in producers
    /// like `hash_chunk_sequence_recomputes_and_validates_sizes`.
    async fn seed_owned_content(
        svc: &BlobHandler,
        pool: &PgPool,
        _user_id: Uuid,
        drive_id: Uuid,
        data: &[u8],
        label: &str,
    ) -> (String, Vec<String>, Uuid) {
        let file_hash = blake3::hash(data).to_hex().to_string();

        // Post-D7: `user_id` omitted — column is nullable and unused on
        // new rows.
        let file_id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files (name, drive_id, blob_hash, size)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(format!(
            "rust-test-delta-{label}-{}",
            &Uuid::new_v4().to_string()[..8]
        ))
        .bind(drive_id)
        .bind(&file_hash)
        .bind(data.len() as i64)
        .fetch_one(pool)
        .await
        .expect("file row");

        let source = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::copy_from_slice(data))]);
        let stored = svc
            .store_from_stream(source, Some("application/octet-stream".into()))
            .await
            .expect("store");
        assert_eq!(
            stored.hash(),
            file_hash,
            "pre-computed BLAKE3 must match CDC-store output"
        );

        let chunks: Vec<String> = sqlx::query_scalar(
            "SELECT UNNEST(chunk_hashes) FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(&file_hash)
        .fetch_all(pool)
        .await
        .expect("chunks");

        (file_hash, chunks, file_id)
    }

    async fn blob_ref(pool: &PgPool, hash: &str) -> Option<i32> {
        sqlx::query_scalar("SELECT ref_count FROM storage.blobs WHERE hash = $1")
            .bind(hash)
            .fetch_optional(pool)
            .await
            .expect("blob query")
    }

    /// Is this hash sitting in the deletion queue?
    ///
    /// Reclamation is two phases now: `garbage_collect` deletes the row and
    /// records the intent in the SAME transaction, and `backend_reclaim` unlinks
    /// the object. So "the row is gone" no longer implies "the bytes are gone",
    /// and a test asserting the second immediately after GC is asserting the old
    /// contract.
    async fn queued_for_deletion(pool: &PgPool, hash: &str) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM storage.pending_actions
                             WHERE hash = $1 AND action = 'deletion')",
        )
        .bind(hash)
        .fetch_one(pool)
        .await
        .expect("pending_actions query")
    }

    /// Drain one hash through the REAL `backend_reclaim` settle path.
    ///
    /// Deliberately not a test-local "unlink then delete the row": that would
    /// pass while production diverged from it, and the whole point of the settle
    /// path is the re-verify and the row lock it does on the way.
    async fn drain_one(svc: &BlobHandler, pool: &Arc<PgPool>, hash: &str) {
        use crate::infrastructure::services::backend_reclaim_service::BackendReclaim;
        let reclaim = BackendReclaim::new(pool.clone(), svc.backend().clone());
        reclaim.settle_one(hash, None).await;
    }

    async fn cleanup(pool: &PgPool, file_hash: &str, file_id: Uuid, extra_hashes: &[String]) {
        let chunks: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT chunk_hashes FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(file_hash)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);
        let _ = sqlx::query("DELETE FROM storage.files WHERE id = $1")
            .bind(file_id)
            .execute(pool)
            .await;
        let _ = sqlx::query("DELETE FROM storage.chunk_manifests WHERE file_hash = $1")
            .bind(file_hash)
            .execute(pool)
            .await;
        let mut to_drop = chunks.unwrap_or_default();
        to_drop.push(file_hash.to_string());
        to_drop.extend_from_slice(extra_hashes);
        let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
            .bind(&to_drop)
            .execute(pool)
            .await;
    }

    fn content(len: usize, salt: u8) -> Vec<u8> {
        let mut data: Vec<u8> = (0..len)
            .map(|i| {
                ((i % 251) as u8)
                    .wrapping_add(salt)
                    .wrapping_add((i / 7919) as u8)
            })
            .collect();
        data.extend_from_slice(Uuid::new_v4().as_bytes());
        data
    }

    // ── Entitlement: claimable vs pin ────────────────────────────
    #[tokio::test]
    async fn claim_and_pin_respect_ownership_and_orphans() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        // Owned content (multi-chunk), one foreign chunk (ref 1, no file
        // row for this user), one orphan (ref 0), one unknown hash.
        let data = content(3 * 1024 * 1024, 21);
        let (file_hash, owned_chunks, file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "claim").await;
        assert!(owned_chunks.len() >= 3, "3 MiB must split into ≥3 chunks");

        let foreign = blake3::hash(format!("foreign-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();
        let orphan = blake3::hash(format!("orphan-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();
        // Stamp `orphaned_at = now()` on the ref-0 row so it sits inside the
        // GC grace window for the duration of this test. Without it,
        // `orphaned_at IS NULL` is treated by `garbage_collect` as
        // "pre-migration, immediately reapable" — and any sibling test in
        // the shared pool that calls `garbage_collect()` (e.g.
        // `garbage_collect_respects_grace_and_cross_checks`) would race
        // with the pin below and delete the row first.
        sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count, orphaned_at) VALUES
                ($1, 10, 1, NULL),
                ($2, 10, 0, now())",
        )
        .bind(&foreign)
        .bind(&orphan)
        .execute(pool.as_ref())
        .await
        .expect("seed foreign+orphan");
        let unknown = blake3::hash(format!("unknown-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();

        let mut probe: Vec<String> = owned_chunks.clone();
        probe.push(foreign.clone());
        probe.push(orphan.clone());
        probe.push(unknown.clone());

        // claimable: only the owned chunks (advisory view — orphans are
        // intentionally NOT advertised; the commit pin may still take them).
        let claimable = svc.claimable_chunks(user, &probe).await.expect("claimable");
        for c in &owned_chunks {
            assert!(claimable.contains(c), "owned chunk {c} must be claimable");
        }
        assert!(
            !claimable.contains(&foreign),
            "foreign chunk must not be claimable"
        );
        assert!(
            !claimable.contains(&unknown),
            "unknown chunk must not be claimable"
        );

        // pin: owned + orphan succeed; foreign and unknown are refused.
        let pinned = svc.pin_claimable_chunks(user, &probe).await.expect("pin");
        for c in &owned_chunks {
            assert!(pinned.contains(c), "owned chunk {c} must pin");
        }
        assert!(
            pinned.contains(&orphan),
            "ref-0 orphan must pin (just-uploaded state)"
        );
        assert!(
            !pinned.contains(&foreign),
            "foreign owned chunk must NOT pin"
        );
        assert!(!pinned.contains(&unknown), "unknown hash must NOT pin");

        // Ref counts moved exactly where they should.
        assert_eq!(blob_ref(&pool, &orphan).await, Some(1), "orphan 0→1");
        assert_eq!(
            blob_ref(&pool, &foreign).await,
            Some(1),
            "foreign untouched"
        );
        assert_eq!(
            blob_ref(&pool, &owned_chunks[0]).await,
            Some(2),
            "owned chunk 1→2 (manifest + pin)"
        );

        // Release restores the original counts (clamped at 0).
        let pinned_vec: Vec<String> = pinned.into_iter().collect();
        svc.release_pinned_chunks(&pinned_vec).await;
        assert_eq!(blob_ref(&pool, &orphan).await, Some(0));
        assert_eq!(blob_ref(&pool, &owned_chunks[0]).await, Some(1));

        cleanup(&pool, &file_hash, file_id, &[foreign, orphan]).await;
    }

    // ── Loose chunk store ────────────────────────────────────────
    #[tokio::test]
    async fn loose_chunks_register_as_orphans_without_touching_existing_refs() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        // An owned chunk that the client redundantly re-uploads.
        let data = content(100 * 1024, 22);
        let (file_hash, owned_chunks, file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "loose").await;
        let owned_chunk_bytes = {
            let mut stream = svc.read_blob_stream(&file_hash).await.expect("stream");
            let mut out = Vec::new();
            while let Some(part) = stream.next().await {
                out.extend_from_slice(&part.expect("part"));
            }
            out
        };

        let fresh = content(50 * 1024, 23);
        let frames = stream::iter(vec![
            Ok::<_, DomainError>(Bytes::from(fresh.clone())),
            Ok(Bytes::from(fresh.clone())), // duplicate frame
            Ok(Bytes::from(owned_chunk_bytes.clone())), // already-referenced chunk
        ]);

        let received = svc.store_loose_chunks(frames).await.expect("store loose");
        assert_eq!(received.len(), 3, "every frame is answered, in order");
        assert_eq!(
            received[0].0, received[1].0,
            "duplicate frames share a hash"
        );
        let fresh_hash = received[0].0.clone();

        assert_eq!(
            blob_ref(&pool, &fresh_hash).await,
            Some(0),
            "fresh chunk lands as an unreferenced orphan"
        );
        assert_eq!(
            blob_ref(&pool, &owned_chunks[0]).await,
            Some(1),
            "re-uploading an existing chunk must not disturb its refs"
        );

        // The orphan's bytes are really there and addressable.
        assert!(
            svc.backend().blob_exists(&fresh_hash).await.unwrap(),
            "orphan chunk bytes must exist in the backend"
        );

        cleanup(&pool, &file_hash, file_id, &[fresh_hash]).await;
    }

    // ── Garbage collection: grace window + reference cross-checks ─
    #[tokio::test]
    async fn garbage_collect_honours_grace_window_and_references() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        // (A) An aged orphan (orphaned well past the grace window) with no
        //     references → must be collected (row + backing file).
        // (B) A freshly orphaned blob (orphaned_at = now()) → must survive: a
        //     concurrent uploader could still be about to pin it.
        let aged = blake3::hash(format!("aged-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();
        let fresh = blake3::hash(format!("fresh-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();
        for h in [&aged, &fresh] {
            svc.backend()
                .put_blob_from_bytes_unsynced(h, Bytes::from_static(b"xyz"))
                .await
                .expect("write blob");
        }
        svc.backend()
            .sync_blobs(&[aged.clone(), fresh.clone()])
            .await
            .expect("sync");
        sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count, orphaned_at) VALUES
                ($1, 3, 0, now() - interval '2 hours'),
                ($2, 3, 0, now())",
        )
        .bind(&aged)
        .bind(&fresh)
        .execute(pool.as_ref())
        .await
        .expect("seed orphans");

        // (C) A chunk still listed by a live file's manifest, but whose
        //     blobs.ref_count has drifted to 0 and aged past the grace window.
        //     The manifest cross-check must keep it (and its bytes) alive — a
        //     stale ref_count must never delete referenced content.
        let data = content(3 * 1024 * 1024, 71);
        let (file_hash, owned_chunks, file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "gc").await;
        let referenced = owned_chunks[0].clone();
        sqlx::query(
            "UPDATE storage.blobs
                SET ref_count = 0, orphaned_at = now() - interval '2 hours'
              WHERE hash = $1",
        )
        .bind(&referenced)
        .execute(pool.as_ref())
        .await
        .expect("drift referenced chunk");

        let (deleted, _bytes) = svc.garbage_collect().await.expect("gc");
        assert!(deleted >= 1, "the aged orphan must be collected");

        // Aged orphan fully gone.
        assert!(
            blob_ref(&pool, &aged).await.is_none(),
            "aged orphan row removed"
        );
        // Two phases: GC records the intent, the drain does the unlink. Asserting
        // the bytes are gone right after GC would be asserting the old contract —
        // and the queue exists precisely so a failed unlink survives to be
        // retried instead of stranding bytes with no row.
        assert!(
            queued_for_deletion(&pool, &aged).await,
            "aged orphan queued for reclamation"
        );
        assert!(
            svc.backend().blob_exists(&aged).await.unwrap(),
            "bytes stay until the drain runs"
        );
        drain_one(&svc, &pool, &aged).await;
        assert!(
            !svc.backend().blob_exists(&aged).await.unwrap(),
            "aged orphan file unlinked by the drain"
        );
        assert!(
            !queued_for_deletion(&pool, &aged).await,
            "queue row cleared once the object is gone"
        );
        // Fresh orphan preserved by the grace window.
        assert_eq!(
            blob_ref(&pool, &fresh).await,
            Some(0),
            "fresh orphan survives the grace window"
        );
        assert!(
            svc.backend().blob_exists(&fresh).await.unwrap(),
            "fresh orphan bytes kept"
        );
        // Referenced chunk preserved by the manifest cross-check despite ref 0.
        assert_eq!(
            blob_ref(&pool, &referenced).await,
            Some(0),
            "referenced chunk row kept"
        );
        assert!(
            svc.backend().blob_exists(&referenced).await.unwrap(),
            "referenced chunk bytes kept"
        );

        let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
            .bind(vec![aged, fresh])
            .execute(pool.as_ref())
            .await;
        cleanup(&pool, &file_hash, file_id, &[]).await;
    }

    // ── Batched manifest GC: shared + repeated chunk accounting ───
    #[tokio::test]
    async fn garbage_collect_batches_shared_and_repeated_chunk_decrements() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        // A live CDC file supplies a chunk shared by two synthetic orphan
        // manifests. Its file row keeps the live manifest out of phase 1.
        let data = content(3 * 1024 * 1024, 83);
        let (live_hash, live_chunks, live_file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "gc-batch-live").await;
        let shared = live_chunks
            .first()
            .expect("live content has chunks")
            .clone();

        let orphan_a = blake3::hash(Uuid::new_v4().as_bytes()).to_hex().to_string();
        let orphan_b = blake3::hash(Uuid::new_v4().as_bytes()).to_hex().to_string();
        let unique_a = blake3::hash(Uuid::new_v4().as_bytes()).to_hex().to_string();
        let unique_b = blake3::hash(Uuid::new_v4().as_bytes()).to_hex().to_string();

        // `shared` owns one reference from the live manifest plus one from
        // each orphan manifest. Manifest A repeats it twice in its ordered
        // chunk list, but ingest accounting owns only one DISTINCT reference
        // per manifest — the batched decrement must therefore be 2, not 3.
        sqlx::query("UPDATE storage.blobs SET ref_count = ref_count + 2 WHERE hash = $1")
            .bind(&shared)
            .execute(pool.as_ref())
            .await
            .expect("add orphan refs to shared chunk");
        sqlx::query(
            "INSERT INTO storage.blobs (hash, size, ref_count)
             VALUES ($1, 1, 1), ($2, 1, 1)",
        )
        .bind(&unique_a)
        .bind(&unique_b)
        .execute(pool.as_ref())
        .await
        .expect("seed unique orphan chunks");
        sqlx::query(
            "INSERT INTO storage.chunk_manifests
                 (file_hash, chunk_hashes, chunk_sizes, total_size,
                  chunk_count, content_type, ref_count, referenced_at)
             VALUES
                 ($1, $2, $3, 3, 3, 'application/octet-stream', 0, now() - interval '2 hours'),
                 ($4, $5, $6, 2, 2, 'application/octet-stream', 0, now() - interval '2 hours')",
        )
        .bind(&orphan_a)
        .bind(vec![shared.clone(), shared.clone(), unique_a.clone()])
        .bind(vec![1i64, 1, 1])
        .bind(&orphan_b)
        .bind(vec![shared.clone(), unique_b.clone()])
        .bind(vec![1i64, 1])
        .execute(pool.as_ref())
        .await
        .expect("seed orphan manifests");

        svc.garbage_collect().await.expect("batched GC");

        let remaining_orphans: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM storage.chunk_manifests
              WHERE file_hash = ANY($1)",
        )
        .bind(vec![orphan_a, orphan_b])
        .fetch_one(pool.as_ref())
        .await
        .expect("orphan manifest count");
        assert_eq!(remaining_orphans, 0, "both orphan manifests removed");

        let live_manifest_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM storage.chunk_manifests WHERE file_hash = $1
             )",
        )
        .bind(&live_hash)
        .fetch_one(pool.as_ref())
        .await
        .expect("live manifest lookup");
        assert!(live_manifest_exists, "file-backed live manifest preserved");
        assert_eq!(
            blob_ref(&pool, &shared).await,
            Some(1),
            "shared chunk decremented once per orphan manifest, not per occurrence"
        );
        assert_eq!(blob_ref(&pool, &unique_a).await, Some(0));
        assert_eq!(blob_ref(&pool, &unique_b).await, Some(0));

        let stamped: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM storage.blobs
              WHERE hash = ANY($1) AND orphaned_at IS NOT NULL",
        )
        .bind(vec![unique_a.clone(), unique_b.clone()])
        .fetch_one(pool.as_ref())
        .await
        .expect("orphan stamps");
        assert_eq!(stamped, 2, "newly orphaned chunks start their GC grace");

        cleanup(&pool, &live_hash, live_file_id, &[unique_a, unique_b]).await;
    }

    // ── Manifest dereference defers chunk reclamation to GC ──────
    #[tokio::test]
    async fn manifest_dereference_defers_chunk_reclamation_to_gc() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        // Single-owner multi-chunk CDC file → its chunks are uniquely owned.
        let data = content(3 * 1024 * 1024, 91);
        let (file_hash, chunks, file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "deref").await;
        assert!(chunks.len() >= 3, "3 MiB must split into ≥3 chunks");

        // The delete_file_permanently sequence: drop the file row (PG trigger)
        // then dereference the manifest.
        sqlx::query("DELETE FROM storage.files WHERE id = $1")
            .bind(file_id)
            .execute(pool.as_ref())
            .await
            .expect("delete file row");
        assert!(
            svc.remove_reference(&file_hash).await.expect("deref"),
            "last reference removed"
        );

        // Manifest is gone immediately…
        let manifest_rc: Option<i32> = sqlx::query_scalar(
            "SELECT ref_count FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(&file_hash)
        .fetch_optional(pool.as_ref())
        .await
        .expect("manifest query");
        assert!(manifest_rc.is_none(), "manifest deleted");

        // …but the chunk rows + bytes survive at ref_count 0: no inline unlink
        // that could race a concurrent re-upload of the same chunk.
        for c in &chunks {
            assert_eq!(
                blob_ref(&pool, c).await,
                Some(0),
                "chunk dereferenced, not yet deleted"
            );
            assert!(
                svc.backend().blob_exists(c).await.unwrap(),
                "chunk bytes kept until GC reclaims them"
            );
        }

        // Age the orphans past the grace window; GC then reclaims rows + files.
        sqlx::query(
            "UPDATE storage.blobs SET orphaned_at = now() - interval '2 hours' WHERE hash = ANY($1)",
        )
        .bind(&chunks)
        .execute(pool.as_ref())
        .await
        .expect("age orphans");
        svc.garbage_collect().await.expect("gc");
        for c in &chunks {
            assert!(blob_ref(&pool, c).await.is_none(), "chunk row reclaimed");
            // GC records the intent; the drain unlinks. See the comment in
            // `garbage_collect_honours_grace_window_and_references`.
            assert!(
                queued_for_deletion(&pool, c).await,
                "chunk queued for reclamation"
            );
        }
        for c in &chunks {
            drain_one(&svc, &pool, c).await;
            assert!(
                !svc.backend().blob_exists(c).await.unwrap(),
                "chunk file reclaimed by the drain"
            );
        }

        cleanup(&pool, &file_hash, file_id, &[]).await;
    }

    // ── Verification read ────────────────────────────────────────
    #[tokio::test]
    async fn hash_chunk_sequence_recomputes_and_validates_sizes() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let svc = local_svc(&pool, &dir).await;
        let (user, drive_id) = seed_user(&pool).await;

        let data = content(2 * 1024 * 1024 + 137, 24);
        let (file_hash, _chunks, file_id) =
            seed_owned_content(&svc, &pool, user, drive_id, &data, "verify").await;

        let manifest: (Vec<String>, Vec<i64>) = sqlx::query_as(
            "SELECT chunk_hashes, chunk_sizes FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(&file_hash)
        .fetch_one(pool.as_ref())
        .await
        .expect("manifest");
        let sequence: Vec<(String, u64)> = manifest
            .0
            .iter()
            .cloned()
            .zip(manifest.1.iter().map(|s| *s as u64))
            .collect();

        let (computed, head) = svc
            .hash_chunk_sequence(sequence.clone(), 16)
            .await
            .expect("verification read");
        assert_eq!(computed, file_hash, "recomputed hash must match");
        assert_eq!(
            &head[..],
            &data[..16],
            "sniff head must be the file's first bytes"
        );

        // A wrong declared size must be rejected — Range arithmetic
        // depends on manifest sizes being true.
        let mut lying = sequence.clone();
        lying[0].1 += 1;
        assert!(
            svc.hash_chunk_sequence(lying, 0).await.is_err(),
            "size lie must fail verification"
        );

        cleanup(&pool, &file_hash, file_id, &[]).await;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Who decides a manifest is dead: the counter, or the reference registry?
//
// **The registry, and only the registry.** `manifest_reap_sql` asks
// `WHERE <no registered source references it>` and does not mention
// `ref_count` at all.
//
// It used to read `ref_count <= 0 OR <unreferenced>`. Each arm covered a
// real deletion path — the single-file path decrements the counter via
// `cleanup_if_orphaned`, bulk paths (user cascade, empty_trash) only fire the
// `storage.blobs` trigger — so the disjunction looked like belt and braces.
// It was the opposite: with OR, either signal alone deletes, so a counter
// that under-reported made live content collectible and the registry that
// knew better was never consulted.
//
// Not hypothetical. `storage.copy_folder_tree` used to take references with
// `UPDATE storage.blobs … WHERE hash = blob_hash`, which matches nothing for
// a CDC file — whose `blob_hash` names a manifest, not a chunk — so it took
// no reference at all. Copy a folder, delete the original, and the copy's
// bytes were reaped. Both copy paths now go through
// `storage.add_blob_references`, but that fix relied on getting the counter
// right, and there are two implementations of the reference contract
// (`storage.add_blob_references` in SQL, `BlobHandler::add_reference` in
// Rust) that must agree forever. Removing the counter's authority is what
// makes a future disagreement a leak rather than data loss.
//
// The two tests pin both directions, and they are only meaningful together:
//
//   * `gc_spares_a_manifest_with_a_live_referrer` — a wrong-LOW counter must
//     not delete. This is the fix.
//   * `gc_reaps_an_unreferenced_manifest_despite_a_high_refcount` — a
//     wrong-HIGH counter must not veto. This is the coverage the removed arm
//     used to provide, and dropping it must not have traded one failure for
//     the other.
//
// See `docs/plan/derived-blobs.md`. Gated on `--features integration_tests` like
// the other PG suites.
// ─────────────────────────────────────────────────────────────────────────────
// `allow(dead_code)`: the module is gated on a cfg flag, not on `test`, so a
// plain `cargo build --features integration_tests` compiles the helpers while
// `#[tokio::test]` drops their only callers. Same reason the rechunk suite
// above carries it.
#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod gc_reference_authority_integration_tests {
    use super::*;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::Row;
    use sqlx::postgres::PgPoolOptions;
    use tempfile::TempDir;
    use uuid::Uuid;

    async fn test_pool() -> Arc<PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        Arc::new(pool)
    }

    async fn seed_user(pool: &PgPool) -> Uuid {
        sqlx::query("SELECT d.id AS drive_id FROM storage.drives d WHERE d.default_for_user IS NOT NULL LIMIT 1")
            .fetch_one(pool)
            .await
            .map(|r| r.get::<Uuid, _>("drive_id"))
            .expect("storage.drives must be seeded (init-test-schema.sh)")
    }

    async fn local_svc(pool: &Arc<PgPool>, dir: &TempDir) -> BlobHandler {
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        BlobHandler::new(backend, pool.clone(), pool.clone())
    }

    /// Unique, poorly-compressible content of `len` bytes. The random tail
    /// keeps every invocation's hash distinct, so rows left behind by a
    /// panicking run can never collide with the current one.
    fn content(len: usize) -> Vec<u8> {
        let mut data: Vec<u8> = (0..len)
            .map(|i| ((i % 251) as u8).wrapping_add((i / 7919) as u8))
            .collect();
        data.extend_from_slice(Uuid::new_v4().as_bytes());
        data
    }

    /// A stored CDC blob plus a live `storage.files` row referencing it.
    ///
    /// The file row is inserted BEFORE the store, deliberately: phase 1 of
    /// `garbage_collect` reaps manifests no source references, so with the
    /// opposite order a concurrent GC from another test could reap ours in
    /// the window between the two statements. BLAKE3 is deterministic, so
    /// the hash is known in advance and the order costs nothing.
    ///
    /// Returns `(file_hash, chunk_hashes, file_id)`.
    async fn seed_referenced_cdc_blob(
        svc: &BlobHandler,
        pool: &PgPool,
        drive_id: Uuid,
        data: &[u8],
        label: &str,
    ) -> (String, Vec<String>, Uuid) {
        let file_hash = blake3::hash(data).to_hex().to_string();

        let file_id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files (name, drive_id, blob_hash, size)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(format!(
            "rust-test-gcauth-{label}-{}",
            &Uuid::new_v4().to_string()[..8]
        ))
        .bind(drive_id)
        .bind(&file_hash)
        .bind(data.len() as i64)
        .fetch_one(pool)
        .await
        .expect("file row");

        let source = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::copy_from_slice(data))]);
        let stored = svc
            .store_from_stream(source, Some("application/octet-stream".into()))
            .await
            .expect("store");
        assert_eq!(
            stored.hash(),
            file_hash,
            "pre-computed BLAKE3 must match CDC-store output"
        );

        let chunks: Vec<String> = sqlx::query_scalar(
            "SELECT UNNEST(chunk_hashes) FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(&file_hash)
        .fetch_all(pool)
        .await
        .expect("chunks");

        // Fixture premise. A single-chunk blob has `file_hash == chunk_hash`
        // (both BLAKE3 over the same bytes), which is the aliasing case the
        // reference contract carries a `NOT EXISTS` guard for. This suite is
        // about the multi-chunk shape — the one the copy bug broke, where
        // `blob_hash` names a manifest that `storage.blobs` has no row for —
        // so assert we actually got it rather than silently testing the easy
        // case if CDC parameters change.
        assert!(
            chunks.len() > 1,
            "fixture must be multi-chunk to exercise the manifest level, got {} \
             chunk(s) for {} bytes (CDC_AVG_CHUNK = {CDC_AVG_CHUNK})",
            chunks.len(),
            data.len()
        );

        (file_hash, chunks, file_id)
    }

    async fn manifest_exists(pool: &PgPool, file_hash: &str) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(file_hash)
        .fetch_one(pool)
        .await
        .expect("count manifests")
            > 0
    }

    /// Simulate a reference that was never taken: the file row is live, the
    /// counter says nothing needs the content. Exactly the state the
    /// `copy_folder_tree` bug produced, and the state any future divergence
    /// between the SQL and Rust reference contracts would produce.
    async fn force_zero_manifest_refcount(pool: &PgPool, file_hash: &str) {
        let updated =
            sqlx::query("UPDATE storage.chunk_manifests SET ref_count = 0 WHERE file_hash = $1")
                .bind(file_hash)
                .execute(pool)
                .await
                .expect("zero the manifest refcount")
                .rows_affected();
        assert_eq!(updated, 1, "expected exactly one manifest for {file_hash}");
    }

    /// Push `referenced_at` past the phase-1 grace window.
    async fn age_manifest(pool: &PgPool, file_hash: &str) {
        let updated = sqlx::query(
            "UPDATE storage.chunk_manifests
                SET referenced_at = now() - interval '2 hours'
              WHERE file_hash = $1",
        )
        .bind(file_hash)
        .execute(pool)
        .await
        .expect("age the manifest")
        .rows_affected();
        assert_eq!(updated, 1, "expected exactly one manifest for {file_hash}");
    }

    async fn store(svc: &BlobHandler, data: &[u8]) -> String {
        let source = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::copy_from_slice(data))]);
        svc.store_from_stream(source, Some("application/octet-stream".into()))
            .await
            .expect("store")
            .hash()
            .to_string()
    }

    async fn manifest_chunks(pool: &PgPool, file_hash: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT UNNEST(chunk_hashes) FROM storage.chunk_manifests WHERE file_hash = $1",
        )
        .bind(file_hash)
        .fetch_all(pool)
        .await
        .expect("chunks")
    }

    /// #917: GC between `attach_manifest` and the files-row insert reaped the
    /// new manifest; the upload reported success for unreadable content.
    #[tokio::test]
    async fn gc_spares_the_manifest_of_an_upload_in_flight() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let dir = TempDir::new().expect("tempdir");
        let svc = local_svc(&pool, &dir).await;

        // Stored, no files row yet.
        let file_hash = store(&svc, &content(2 * 1024 * 1024)).await;
        let chunks = manifest_chunks(&pool, &file_hash).await;

        svc.garbage_collect().await.expect("gc");
        let survived = manifest_exists(&pool, &file_hash).await;
        let readable = svc.read_blob_stream(&file_hash).await.is_ok();
        cleanup(&pool, &file_hash, Uuid::nil(), &chunks).await;

        assert!(
            survived,
            "GC reaped the manifest of an upload whose file row had not \
             committed yet — phase 1 must honour the referenced_at grace"
        );
        assert!(readable, "in-flight upload content unreadable after GC");
    }

    /// #917, dedup hit: re-uploading content of an old unreferenced manifest
    /// bumps it; the bump must restart the grace (trigger).
    #[tokio::test]
    async fn gc_spares_an_old_manifest_just_re_referenced_by_an_upload() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let dir = TempDir::new().expect("tempdir");
        let svc = local_svc(&pool, &dir).await;

        let data = content(2 * 1024 * 1024);
        let file_hash = store(&svc, &data).await;
        let chunks = manifest_chunks(&pool, &file_hash).await;
        age_manifest(&pool, &file_hash).await;
        assert_eq!(store(&svc, &data).await, file_hash);

        svc.garbage_collect().await.expect("gc");
        let survived = manifest_exists(&pool, &file_hash).await;
        cleanup(&pool, &file_hash, Uuid::nil(), &chunks).await;

        assert!(
            survived,
            "a ref bump on an aged manifest must restart its grace — the \
             referenced_at trigger did not fire"
        );
    }

    async fn cleanup(pool: &PgPool, file_hash: &str, file_id: Uuid, chunks: &[String]) {
        let _ = sqlx::query("DELETE FROM storage.files WHERE id = $1")
            .bind(file_id)
            .execute(pool)
            .await;
        let _ = sqlx::query(
            "DELETE FROM storage.files
              WHERE blob_hash = $1 AND name LIKE 'rust-test-gcauth-%'",
        )
        .bind(file_hash)
        .execute(pool)
        .await;
        let _ = sqlx::query("DELETE FROM storage.chunk_manifests WHERE file_hash = $1")
            .bind(file_hash)
            .execute(pool)
            .await;
        let mut to_drop = chunks.to_vec();
        to_drop.push(file_hash.to_string());
        let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
            .bind(&to_drop)
            .execute(pool)
            .await;
    }

    /// The coverage that dropping the `ref_count` arm had to preserve.
    ///
    /// Bulk-delete paths (user cascade, `empty_trash`) remove
    /// `storage.files` rows via a trigger that only touches `storage.blobs`,
    /// so the manifest's counter is left **stuck high** with no referrers.
    /// Under the old `OR` predicate the registry arm collected those. Now
    /// that the registry is the sole authority it still does — a high counter
    /// no longer keeps dead content alive, just as a zero one no longer kills
    /// live content.
    ///
    /// This is the direction the counter can still be wrong in, and it is the
    /// benign one: a leak, detected by the refcount recompute, not data loss.
    #[tokio::test]
    async fn gc_reaps_an_unreferenced_manifest_despite_a_high_refcount() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let drive_id = seed_user(&pool).await;
        let dir = TempDir::new().expect("tempdir");
        let svc = local_svc(&pool, &dir).await;

        let data = content(2 * 1024 * 1024);
        let (file_hash, chunks, file_id) =
            seed_referenced_cdc_blob(&svc, &pool, drive_id, &data, "stuckhigh").await;

        // Simulate the bulk path: referrer gone, counter untouched.
        sqlx::query("DELETE FROM storage.files WHERE id = $1")
            .bind(file_id)
            .execute(pool.as_ref())
            .await
            .expect("drop the referrer");
        let bumped =
            sqlx::query("UPDATE storage.chunk_manifests SET ref_count = 7 WHERE file_hash = $1")
                .bind(&file_hash)
                .execute(pool.as_ref())
                .await
                .expect("inflate the refcount")
                .rows_affected();
        assert_eq!(bumped, 1, "expected exactly one manifest for {file_hash}");
        age_manifest(&pool, &file_hash).await;

        // Plain GC, NOT `garbage_collect_force`. Forcing it would
        // bypass the CHUNK-level grace for the whole shared test database and
        // reap sibling tests' just-uploaded orphans; that is exactly how this
        // suite first broke `claim_and_pin_respect_ownership_and_orphans`.
        svc.garbage_collect().await.expect("gc");

        let survived = manifest_exists(&pool, &file_hash).await;
        cleanup(&pool, &file_hash, file_id, &chunks).await;

        assert!(
            !survived,
            "GC left a manifest nothing references, because its ref_count was \
             above zero. Removing the `ref_count <= 0` arm must not have made \
             the counter able to VETO collection either — the registry is the \
             authority in both directions."
        );
    }

    /// **The contract.** A manifest with a live `storage.files` referrer
    /// survives GC no matter what its counter says.
    ///
    /// This failed until `manifest_reap_sql` dropped its `ref_count <= 0`
    /// arm. The counter was a second, independent licence to delete, so a
    /// reference that was never taken — the `copy_folder_tree` bug — destroyed
    /// the copy's content rather than merely mis-reporting a number.
    #[tokio::test]
    async fn gc_spares_a_manifest_with_a_live_referrer() {
        let _gc_test_guard = GC_TEST_SERIALIZER.lock().await;
        let pool = test_pool().await;
        let drive_id = seed_user(&pool).await;
        let dir = TempDir::new().expect("tempdir");
        let svc = local_svc(&pool, &dir).await;

        let data = content(2 * 1024 * 1024);
        let (file_hash, chunks, file_id) =
            seed_referenced_cdc_blob(&svc, &pool, drive_id, &data, "spare").await;

        force_zero_manifest_refcount(&pool, &file_hash).await;
        age_manifest(&pool, &file_hash).await;

        // The file row is still there — this is the whole premise, so assert
        // it rather than trusting that nothing else reaped it concurrently.
        let referrers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM storage.files WHERE id = $1")
            .bind(file_id)
            .fetch_one(pool.as_ref())
            .await
            .expect("count referrers");
        assert_eq!(
            referrers, 1,
            "fixture file row must still reference the blob"
        );

        // Plain GC — see the sibling test for why `force` is wrong here.
        svc.garbage_collect().await.expect("gc");

        let survived = manifest_exists(&pool, &file_hash).await;
        let readable = svc.read_blob_stream(&file_hash).await.is_ok();
        cleanup(&pool, &file_hash, file_id, &chunks).await;

        assert!(
            survived,
            "GC reaped a manifest that storage.files still references. \
             ref_count was 0 and something let that alone decide — check \
             whether `manifest_reap_sql` has regained a `ref_count` clause. \
             FilesReferenceSource is registered and knows the row is live; it \
             must be the only authority on collectibility."
        );
        assert!(
            readable,
            "manifest survived but its content is unreadable — chunk-level \
             reclamation followed the same zero counter"
        );
    }
}

/// Enoiko #193: a row in `storage.blobs` was taken as proof that the active storage
/// has the bytes, so an upload after a switch of the storage was dropped.
#[cfg(all(test, feature = "integration_tests"))]
#[allow(dead_code)]
mod missing_content_integration_tests {
    use super::*;
    use crate::application::ports::blob_storage_ports::StorageHealthStatus;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use futures::future::BoxFuture;
    use sqlx::postgres::PgPoolOptions;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use tempfile::TempDir;
    use uuid::Uuid;

    /// A local directory that calls itself remote, counts the existence checks
    /// and can refuse to answer them.
    struct Probe {
        inner: LocalBlobBackend,
        prefetch: usize,
        asked: AtomicUsize,
        broken: AtomicBool,
    }

    type Fut<'a, T> = BoxFuture<'a, Result<T, DomainError>>;

    impl BlobStorageBackend for Probe {
        fn initialize(&self) -> Fut<'_, ()> {
            self.inner.initialize()
        }
        fn put_blob(&self, hash: &str, path: &Path) -> Fut<'_, u64> {
            self.inner.put_blob(hash, path)
        }
        fn put_blob_from_bytes(&self, hash: &str, data: Bytes) -> Fut<'_, u64> {
            self.inner.put_blob_from_bytes(hash, data)
        }
        fn get_blob_stream(&self, hash: &str) -> Fut<'_, BlobStream> {
            self.inner.get_blob_stream(hash)
        }
        fn get_blob_range_stream(
            &self,
            hash: &str,
            start: u64,
            end: Option<u64>,
        ) -> Fut<'_, BlobStream> {
            self.inner.get_blob_range_stream(hash, start, end)
        }
        fn delete_blob(&self, hash: &str) -> Fut<'_, ()> {
            self.inner.delete_blob(hash)
        }
        fn blob_exists(&self, hash: &str) -> Fut<'_, bool> {
            self.asked.fetch_add(1, SeqCst);
            if self.broken.load(SeqCst) {
                return Box::pin(async {
                    Err(DomainError::internal_error(
                        "Blob",
                        "storage does not answer",
                    ))
                });
            }
            self.inner.blob_exists(hash)
        }
        fn blob_size(&self, hash: &str) -> Fut<'_, u64> {
            self.inner.blob_size(hash)
        }
        fn health_check(&self) -> Fut<'_, StorageHealthStatus> {
            self.inner.health_check()
        }
        fn backend_type(&self) -> &'static str {
            "probe"
        }
        fn read_prefetch(&self) -> usize {
            self.prefetch
        }
        fn local_blob_path(&self, hash: &str) -> Option<PathBuf> {
            self.inner.local_blob_path(hash)
        }
    }

    struct Fixture {
        pool: Arc<PgPool>,
        probe: Arc<Probe>,
        svc: BlobHandler,
        data: Vec<u8>,
        _dir: TempDir,
    }

    async fn fixture(prefetch: usize) -> Fixture {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB");
        ensure_clean_test_db(&pool).await;
        let pool = Arc::new(pool);
        let dir = TempDir::new().unwrap();
        let probe = Arc::new(Probe {
            inner: LocalBlobBackend::new(&dir.path().join("blobs")),
            prefetch,
            asked: AtomicUsize::new(0),
            broken: AtomicBool::new(false),
        });
        probe.initialize().await.expect("init backend");
        // Several chunks, different in every run.
        let mut seed = blake3::Hasher::new();
        seed.update(Uuid::new_v4().as_bytes());
        let mut data = vec![0u8; 3 * CDC_MAX_CHUNK];
        seed.finalize_xof().fill(&mut data);
        Fixture {
            svc: BlobHandler::new(probe.clone(), pool.clone(), pool.clone()),
            pool,
            probe,
            data,
            _dir: dir,
        }
    }

    impl Fixture {
        async fn store(&self) -> Result<String, DomainError> {
            let data = Bytes::from(self.data.clone());
            self.svc
                .store_from_stream(stream::once(async move { Ok(data) }), None)
                .await
                .map(|stored| stored.hash().to_string())
        }

        async fn chunks(&self, file_hash: &str) -> Vec<String> {
            let (chunks, _) = self
                .svc
                .manifest_chunk_list(file_hash)
                .await
                .expect("lookup")
                .expect("manifest");
            chunks.into_iter().map(|(hash, _)| hash).collect()
        }

        async fn lose(&self, chunks: &[String]) {
            for chunk in chunks {
                self.probe.delete_blob(chunk).await.expect("delete object");
            }
        }

        async fn refs(&self, file_hash: &str, chunks: &[String]) -> (i32, Vec<i32>) {
            let manifest = sqlx::query_scalar(
                "SELECT ref_count FROM storage.chunk_manifests WHERE file_hash = $1",
            )
            .bind(file_hash)
            .fetch_one(self.pool.as_ref())
            .await
            .expect("manifest row");
            let blobs = sqlx::query_scalar(
                "SELECT ref_count FROM storage.blobs WHERE hash = ANY($1) ORDER BY hash",
            )
            .bind(chunks)
            .fetch_all(self.pool.as_ref())
            .await
            .expect("blob rows");
            (manifest, blobs)
        }

        async fn cleanup(&self, file_hash: &str, chunks: &[String]) {
            let _ = sqlx::query("DELETE FROM storage.chunk_manifests WHERE file_hash = $1")
                .bind(file_hash)
                .execute(self.pool.as_ref())
                .await;
            let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = ANY($1)")
                .bind(chunks)
                .execute(self.pool.as_ref())
                .await;
        }
    }

    #[tokio::test]
    async fn an_upload_stores_known_content_the_storage_lost() {
        let f = fixture(2).await;
        let hash = f.store().await.expect("first upload");
        let chunks = f.chunks(&hash).await;
        assert!(chunks.len() > 1, "wants several chunks");
        // One chunk survives: only the missing ones may be written.
        f.lose(&chunks[1..]).await;
        assert!(f.svc.read_blob_bytes(&hash).await.is_err());

        assert_eq!(f.store().await.expect("second upload"), hash);

        assert_eq!(f.svc.read_blob_bytes(&hash).await.expect("read"), f.data);
        assert_eq!(f.refs(&hash, &chunks).await, (2, vec![1; chunks.len()]));
        f.cleanup(&hash, &chunks).await;
    }

    /// A storage that does not answer proves nothing: no success, and the
    /// references are as before.
    #[tokio::test]
    async fn an_upload_fails_when_the_storage_does_not_answer() {
        let f = fixture(2).await;
        let hash = f.store().await.expect("first upload");
        let chunks = f.chunks(&hash).await;

        f.probe.broken.store(true, SeqCst);
        assert!(f.store().await.is_err());
        let claimed = f.svc.add_reference_if_stored(&hash).await.unwrap_err();
        assert_ne!(
            claimed.kind,
            ErrorKind::NotFound,
            "an outage is not absence"
        );

        assert_eq!(f.refs(&hash, &chunks).await, (1, vec![1; chunks.len()]));
        f.cleanup(&hash, &chunks).await;
    }

    #[tokio::test]
    async fn a_claim_without_bytes_needs_the_stored_content() {
        let f = fixture(2).await;
        let hash = f.store().await.expect("upload");
        let chunks = f.chunks(&hash).await;
        f.svc.add_reference_if_stored(&hash).await.expect("stored");

        f.lose(&chunks[..1]).await;
        let refused = f.svc.add_reference_if_stored(&hash).await.unwrap_err();
        assert_eq!(refused.kind, ErrorKind::NotFound);
        assert_eq!(f.refs(&hash, &chunks).await.0, 2, "only the first claim");
        f.cleanup(&hash, &chunks).await;
    }

    /// The first upload came from a client that cuts chunks its own way, so
    /// none of its lost chunks is among those of the second upload.
    #[tokio::test]
    async fn a_manifest_that_is_cut_differently_gets_the_stored_chunks() {
        let f = fixture(2).await;
        let frames: Vec<_> = f
            .data
            .chunks(700_000)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let (old, sizes): (Vec<String>, Vec<u64>) = f
            .svc
            .store_loose_chunks(stream::iter(frames))
            .await
            .expect("loose chunks")
            .into_iter()
            .unzip();
        sqlx::query(
            "UPDATE storage.blobs SET ref_count = 1, orphaned_at = NULL WHERE hash = ANY($1)",
        )
        .bind(&old)
        .execute(f.pool.as_ref())
        .await
        .expect("hold the chunks");
        let hash = blake3::hash(&f.data).to_hex().to_string();
        f.svc
            .attach_manifest(&hash, &old, &sizes, f.data.len() as u64, None, &old)
            .await
            .expect("attach");

        // Complete: the second upload keeps the list and hands its chunks back.
        assert_eq!(f.store().await.expect("second upload"), hash);
        assert_eq!(f.chunks(&hash).await, old);
        assert_eq!(f.refs(&hash, &old).await, (2, vec![1; old.len()]));

        f.lose(&old).await;
        assert_eq!(f.store().await.expect("third upload"), hash);
        let new = f.chunks(&hash).await;
        assert_ne!(new, old);
        assert_eq!(f.svc.read_blob_bytes(&hash).await.expect("read"), f.data);
        assert_eq!(f.refs(&hash, &new).await, (3, vec![1; new.len()]));
        assert_eq!(f.refs(&hash, &old).await.1, vec![0; old.len()]);
        f.cleanup(&hash, &[old, new].concat()).await;
    }

    /// Files from before chunking point at one blob with the whole content. If
    /// that is lost, the new manifest serves all of them and must outlive each.
    #[tokio::test]
    async fn a_lost_whole_file_blob_hands_its_references_over() {
        let f = fixture(2).await;
        let hash = blake3::hash(&f.data).to_hex().to_string();
        sqlx::query("INSERT INTO storage.blobs (hash, size, ref_count) VALUES ($1, $2, 3)")
            .bind(&hash)
            .bind(f.data.len() as i64)
            .execute(f.pool.as_ref())
            .await
            .expect("three old files");

        // A failed check must not leave a manifest that counts too little.
        f.probe.broken.store(true, SeqCst);
        assert!(f.store().await.is_err());
        f.probe.broken.store(false, SeqCst);

        assert_eq!(f.store().await.expect("upload"), hash);
        let chunks = f.chunks(&hash).await;
        assert_eq!(f.refs(&hash, &chunks).await, (4, vec![1; chunks.len()]));
        assert_eq!(
            f.refs(&hash, std::slice::from_ref(&hash)).await.1,
            Vec::<i32>::new()
        );

        assert!(!f.svc.remove_reference(&hash).await.expect("one file goes"));
        assert_eq!(f.svc.read_blob_bytes(&hash).await.expect("read"), f.data);
        f.cleanup(&hash, &[chunks, vec![hash.clone()]].concat())
            .await;
    }

    /// The price on S3: one request per known chunk, once an hour.
    #[tokio::test]
    async fn a_remote_storage_is_asked_once_per_chunk() {
        let f = fixture(8).await;
        let hash = f.store().await.expect("first upload");
        let chunks = f.chunks(&hash).await;
        assert_eq!(f.probe.asked.load(SeqCst), 0, "new chunks are just written");
        f.store().await.expect("second upload");
        assert_eq!(f.probe.asked.load(SeqCst), chunks.len());
        f.store().await.expect("third upload");
        assert_eq!(f.probe.asked.load(SeqCst), chunks.len());

        // Gone behind our back: the failed download is what tells us.
        f.lose(&chunks).await;
        assert!(f.svc.read_blob_bytes(&hash).await.is_err());
        f.store().await.expect("fourth upload");
        assert!(f.probe.blob_exists(&chunks[0]).await.unwrap());
        f.cleanup(&hash, &chunks).await;
    }
}
