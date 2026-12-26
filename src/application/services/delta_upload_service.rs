//! Delta-upload protocol — "upload only what changed".
//!
//! The CDC dedup store already shares unchanged chunks between file
//! versions *after* the bytes arrive; this protocol moves that detection
//! to the client side so unchanged bytes never cross the wire:
//!
//! 1. `negotiate`: the client sends the chunk hashes that compose its
//!    file; the server answers which of them it cannot claim — only those
//!    need uploading.
//! 2. `chunks`: the client uploads the missing chunks (raw frames). The
//!    server recomputes every hash itself and registers the chunks as
//!    unreferenced (`ref_count = 0`) orphans — pinned by the commit that
//!    follows, or swept by the periodic GC if the client never returns.
//! 3. `commit`: the server pins one reference per distinct chunk (only
//!    chunks the caller owns or unreferenced orphans — see the security
//!    notes in `blob_handler.rs`), **re-reads the proposed sequence and
//!    recomputes the whole-file BLAKE3** (a declared hash is never
//!    trusted: a forged manifest would poison future whole-file dedup
//!    hits for other users), attaches the manifest with the same
//!    accounting as the streaming ingest, and creates or updates the
//!    file row.
//!
//! Stateless by design: there is no session table. Every step re-derives
//! its facts from the chunk store, and the GC reclaims anything a client
//! abandons mid-protocol.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_ports::{FileUploadUseCase, StoredBlob};
use crate::application::ports::storage_ports::{FileReadPort, StorageUsagePort};
use crate::application::services::file_upload_service::FileUploadService;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::DomainError;
use crate::common::mime_detect::{MAGIC_BYTES_LEN, refine_content_type};
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::infrastructure::repositories::pg::FileBlobReadRepository;
use crate::infrastructure::services::blob_handler::{BlobHandler, CDC_MAX_CHUNK, CDC_MIN_CHUNK};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

// ── Wire DTOs ────────────────────────────────────────────────────────────────

/// One chunk reference: `h` = BLAKE3 hex (64 chars), `s` = size in bytes.
/// Field names are deliberately terse — a 10 GB file is ~40 000 of these.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeltaChunkRef {
    /// BLAKE3 hash of the chunk (64 hex chars).
    pub h: String,
    /// Chunk size in bytes (1 ..= 1 MiB).
    pub s: u64,
}

/// Request body of `POST /api/files/delta/negotiate`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DeltaNegotiateRequest {
    /// The file's chunks, in order (duplicates allowed — repeated content).
    pub chunks: Vec<DeltaChunkRef>,
}

/// Response of `POST /api/files/delta/negotiate`.
#[derive(Debug, Serialize, ToSchema)]
pub struct DeltaNegotiateResponse {
    /// Distinct chunk hashes the caller must upload (first-occurrence order).
    pub missing: Vec<String>,
}

/// Response of `PUT /api/files/delta/chunks` — the server-computed identity
/// of every received frame, in wire order. Clients compare against their
/// own hashes to detect corruption before committing.
#[derive(Debug, Serialize, ToSchema)]
pub struct DeltaChunksResponse {
    pub received: Vec<DeltaChunkRef>,
}

/// Request body of `POST /api/files/delta/commit`.
///
/// Exactly one of (`name` + `folder_id`) or `file_id` selects the mode:
/// create a new file, or replace an existing file's content.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DeltaCommitRequest {
    /// BLAKE3 of the complete file (verified server-side, never trusted).
    pub file_hash: String,
    /// Full chunk sequence, in file order (per occurrence).
    pub chunks: Vec<DeltaChunkRef>,
    /// Create mode: file name (basename).
    pub name: Option<String>,
    /// Create mode: target folder (caller needs Create permission).
    pub folder_id: Option<String>,
    /// Update mode: file whose content is replaced (caller needs Write).
    pub file_id: Option<String>,
    /// §9 — the browser's `File.lastModified`, epoch **milliseconds**.
    ///
    /// Optional; absent means "stamp `NOW()`". Same unit and trust bounds
    /// as the multipart `source_modified_at` and the by-hash field: the
    /// server rounds half-up and refuses implausible values with a 400.
    ///
    /// This path needs its own slot because the SPA chooses delta purely
    /// by size — everything at or above `DELTA_UPLOAD_MIN_SIZE` (8 MiB)
    /// comes here and never reaches the multipart handler. Without it the
    /// capability was size-dependent: small uploads kept their mtime and
    /// large ones silently lost it.
    #[serde(default)]
    pub source_modified_at: Option<i64>,
    /// Create mode conflict policy (`fail` by default; `rename` to elect `stem (2).ext`).
    #[serde(default)]
    pub on_conflict: ConflictPolicy,
    /// Update mode optional compare-and-swap guard: current expected whole-file
    /// BLAKE3 hash (64 hex chars). Mismatch returns `412 PreconditionFailed`.
    #[serde(default)]
    pub expected_hash: Option<String>,
}

/// Response of `GET /api/files/{id}/manifest` — the recipe to rebuild the
/// file from chunks. Immutable for a given `file_hash`, so clients cache
/// it keyed by hash (the endpoint also serves it with `ETag: file_hash`).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeltaManifestResponse {
    /// BLAKE3 of the whole file (verify the local reassembly against it).
    pub file_hash: String,
    /// Total size in bytes.
    pub total_size: u64,
    /// Full chunk sequence, in file order (per occurrence).
    pub chunks: Vec<DeltaChunkRef>,
}

/// Request body of `POST /api/files/delta/download` — distinct chunk
/// hashes to fetch, served back as `[u32 BE length][bytes]` frames in
/// request order (the same wire format the upload direction uses).
#[derive(Debug, Deserialize, ToSchema)]
pub struct DeltaDownloadRequest {
    pub hashes: Vec<String>,
}

/// Outcome of a chunk-download authorization.
pub enum DeltaDownloadOutcome {
    /// Every requested chunk is servable: `(hash, size)` in request order.
    Ready(Vec<(String, u64)>),
    /// Some chunks are not available to this caller (not reachable through
    /// their files, or unknown — deliberately indistinguishable).
    NotAvailable(Vec<String>),
}

/// Resolved commit mode after request validation.
enum CommitMode {
    Create { name: String, folder_id: String },
    Update { file_id: String },
}

/// Outcome of a commit attempt.
// `Done` carries a full `FileDto` (~297 B) while `StillMissing` is tiny; the
// size gap trips `clippy::large_enum_variant` under Rust 1.93's stricter lint.
// The value is short-lived (returned once per commit), so the gap isn't worth
// boxing — silence the lint rather than complicate the call sites.
#[allow(clippy::large_enum_variant)]
pub enum DeltaCommitOutcome {
    /// The file row exists; `created` distinguishes 201 from 200.
    Done { file: FileDto, created: bool },
    /// Some chunks could not be pinned (GC race, skipped negotiate, or
    /// chunks the caller may not claim). The client uploads exactly these
    /// and retries the same commit.
    StillMissing(Vec<String>),
}

// ── Service ──────────────────────────────────────────────────────────────────

/// Orchestrates the three delta-upload steps. All authorization lives here
/// (service layer), per the project's AuthZ rule; handlers only
/// authenticate, rate-limit and translate the wire format.
pub struct DeltaUploadService {
    dedup: Arc<BlobHandler>,
    uploads: Arc<FileUploadService>,
    file_read: Arc<FileBlobReadRepository>,
    quota: Arc<StorageUsageService>,
    authz: Arc<PgAclEngine>,
    /// Whole-file ceiling — same `max_upload_size` that bounds byte uploads.
    max_total_size: u64,
    /// Per-request ceiling for batched chunk downloads — same budget as
    /// the chunk-upload requests (`chunk_max_bytes`).
    max_download_batch: u64,
    /// Per-caller bytes uploaded but not committed yet.
    // ponytail: in memory, so a restart forgets it (the GC still reclaims the
    // chunks) and each replica counts alone; move to a table if that matters.
    loose_chunks: moka::sync::Cache<Uuid, Arc<Mutex<LooseChunks>>>,
}

/// How long an uncommitted chunk counts: the GC grace plus slack for the
/// sweep that follows it.
const LOOSE_CHUNK_TTL: Duration = Duration::from_secs(2 * BlobHandler::GC_ORPHAN_GRACE_SECS as u64);

/// Uncommitted bytes one caller may hold. Two whole files, because the web
/// client uploads two at a time; less when their quota could never take it.
/// A refused client falls back to a plain upload, so the cap is not a dead end.
fn loose_chunk_cap(max_file_size: u64, user_quota: i64) -> u64 {
    let two_files = max_file_size.saturating_mul(2);
    match u64::try_from(user_quota) {
        Ok(quota) if quota > 0 => two_files.min(quota),
        _ => two_files,
    }
}

/// Uploaded-but-uncommitted chunks of one caller.
#[derive(Default)]
struct LooseChunks {
    chunks: HashMap<String, (u64, Instant)>,
    total: u64,
}

impl LooseChunks {
    /// Count one chunk; `false` when it would exceed `cap`. A chunk already
    /// counted is free (a retried PUT stores nothing new). Small chunks count
    /// as `CDC_MIN_CHUNK`, which also bounds rows and this map.
    fn charge(&mut self, hash: String, size: u64, cap: u64, now: Instant) -> bool {
        let live = |at: &Instant| now.saturating_duration_since(*at) < LOOSE_CHUNK_TTL;
        if self.chunks.get(&hash).is_some_and(|(_, at)| live(at)) {
            return true;
        }
        let size = size.max(CDC_MIN_CHUNK as u64);
        if self.total.saturating_add(size) > cap {
            self.chunks.retain(|_, (_, at)| live(at));
            self.total = self.chunks.values().map(|(s, _)| s).sum();
            if self.total.saturating_add(size) > cap {
                return false;
            }
        }
        if let Some((old, _)) = self.chunks.insert(hash, (size, now)) {
            self.total -= old;
        }
        self.total += size;
        true
    }

    fn release(&mut self, hashes: &[String]) {
        for hash in hashes {
            if let Some((size, _)) = self.chunks.remove(hash) {
                self.total -= size;
            }
        }
    }
}

/// Charge every frame before it is stored, so an aborted request counts too.
fn meter_frames<S>(
    frames: S,
    budget: Arc<Mutex<LooseChunks>>,
    cap: u64,
    caller_id: Uuid,
) -> impl Stream<Item = Result<Bytes, DomainError>> + Send
where
    S: Stream<Item = Result<Bytes, DomainError>> + Send,
{
    frames.map(move |frame| {
        let data = frame?;
        let hash = blake3::hash(&data).to_hex().to_string();
        let accepted = budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .charge(hash, data.len() as u64, cap, Instant::now());
        if accepted {
            return Ok(data);
        }
        tracing::info!(
            target: "audit",
            event = "delta_upload.rejected",
            reason = "uncommitted_chunks_over_cap",
            caller_id = %caller_id,
            cap_bytes = cap,
            "👮🏻‍♂️ Delta chunks rejected: too many uploaded bytes wait for a commit",
        );
        Err(DomainError::quota_exceeded(
            "Too many uploaded chunks are waiting for a commit",
        ))
    })
}

impl DeltaUploadService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dedup: Arc<BlobHandler>,
        uploads: Arc<FileUploadService>,
        file_read: Arc<FileBlobReadRepository>,
        quota: Arc<StorageUsageService>,
        authz: Arc<PgAclEngine>,
        max_total_size: u64,
        max_download_batch: u64,
    ) -> Self {
        Self {
            dedup,
            uploads,
            file_read,
            quota,
            authz,
            max_total_size,
            max_download_batch,
            loose_chunks: moka::sync::Cache::builder()
                .time_to_idle(LOOSE_CHUNK_TTL)
                .build(),
        }
    }

    /// Most chunks a single request may reference: the whole-file ceiling
    /// divided by the smallest possible CDC chunk, with headroom for
    /// fixed-size client chunkers.
    fn max_chunk_count(&self) -> usize {
        (self.max_total_size as usize
            / crate::infrastructure::services::blob_handler::CDC_MIN_CHUNK)
            .saturating_mul(2)
            .max(1024)
    }

    /// Shape-validate a chunk list: hash format, per-chunk size bounds,
    /// count and total ceilings. Returns the total size.
    fn validate_chunk_list(&self, chunks: &[DeltaChunkRef]) -> Result<u64, DomainError> {
        if chunks.len() > self.max_chunk_count() {
            return Err(DomainError::validation_error(format!(
                "Too many chunks: {} (maximum {})",
                chunks.len(),
                self.max_chunk_count()
            )));
        }
        let mut total: u64 = 0;
        for chunk in chunks {
            if !is_valid_hash(&chunk.h) {
                return Err(DomainError::validation_error(
                    "Invalid chunk hash format. Expected BLAKE3 (64 hex characters)",
                ));
            }
            if chunk.s == 0 || chunk.s > CDC_MAX_CHUNK as u64 {
                return Err(DomainError::validation_error(format!(
                    "Chunk size {} out of bounds (1 ..= {CDC_MAX_CHUNK})",
                    chunk.s
                )));
            }
            total = total.saturating_add(chunk.s);
        }
        if total > self.max_total_size {
            return Err(DomainError::validation_error(format!(
                "Declared total of {total} bytes exceeds the {}-byte upload ceiling",
                self.max_total_size
            )));
        }
        Ok(total)
    }

    /// Step 1: which of these chunks must the caller upload?
    ///
    /// Purely advisory and user-scoped — the commit re-checks entitlement
    /// atomically, so a stale answer can never leak content.
    pub async fn negotiate_with_perms(
        &self,
        caller_id: Uuid,
        request: &DeltaNegotiateRequest,
    ) -> Result<DeltaNegotiateResponse, DomainError> {
        self.validate_chunk_list(&request.chunks)?;

        let distinct = distinct_hashes(&request.chunks);
        let claimable = self.dedup.claimable_chunks(caller_id, &distinct).await?;
        let missing = distinct
            .into_iter()
            .filter(|h| !claimable.contains(h))
            .collect();
        Ok(DeltaNegotiateResponse { missing })
    }

    /// Step 2: store uploaded chunk frames. Hashes are computed
    /// server-side; chunks land as unreferenced orphans awaiting a commit.
    ///
    /// No file row exists yet, so no drive can be charged; what is bounded
    /// is how much the caller may have waiting for a commit.
    pub async fn receive_chunks<S>(
        &self,
        caller_id: Uuid,
        frames: S,
    ) -> Result<DeltaChunksResponse, DomainError>
    where
        S: Stream<Item = Result<Bytes, DomainError>> + Send,
    {
        // Imported here: #1042 drops the import at the top of the file.
        use crate::application::ports::storage_ports::StorageUsagePort as _;
        let (_, quota) = self.quota.get_user_storage_info(caller_id).await?;
        let cap = loose_chunk_cap(self.max_total_size, quota);
        let budget = self.loose_chunks.get_with(caller_id, Default::default);
        let frames = meter_frames(frames, budget, cap, caller_id);
        let received = self.dedup.store_loose_chunks(frames).await?;
        Ok(DeltaChunksResponse {
            received: received
                .into_iter()
                .map(|(h, s)| DeltaChunkRef { h, s })
                .collect(),
        })
    }

    /// Step 3: pin → verify → attach manifest → create/update the file row.
    pub async fn commit_with_perms(
        &self,
        caller_id: Uuid,
        request: DeltaCommitRequest,
    ) -> Result<DeltaCommitOutcome, DomainError> {
        // ── Shape ─────────────────────────────────────────────────
        if !is_valid_hash(&request.file_hash) {
            return Err(DomainError::validation_error(
                "Invalid file_hash format. Expected BLAKE3 (64 hex characters)",
            ));
        }
        let total_size = self.validate_chunk_list(&request.chunks)?;

        // §9 — round the client's milliseconds to seconds, then apply the
        // same trust bounds every other client-asserted mtime gets. Refuse
        // rather than clamp, so a wrong client clock is visible to whoever
        // can fix it instead of being absorbed into stored data.
        //
        // Validated here in the service rather than in the handler: this is
        // where the rest of the commit's input validation already lives, and
        // a `validation_error` maps to the 400 the handler returns for every
        // other malformed field.
        let source_modified_at = match request.source_modified_at {
            None => None,
            Some(millis) => {
                let secs =
                    crate::application::dtos::timestamp_helpers::millis_to_seconds_rounded(millis);
                match crate::application::dtos::timestamp_helpers::validate_client_mtime(
                    secs,
                    chrono::Utc::now().timestamp(),
                ) {
                    Ok(valid) => Some(valid),
                    Err(rejection) => {
                        tracing::info!(
                            target: "audit",
                            event = "delta_commit.source_mtime_rejected",
                            reason = rejection.reason(),
                            asserted_millis = millis,
                            user_id = %caller_id,
                            "👮🏻‍♂️ rejected client-asserted source_modified_at on delta commit: {}",
                            rejection.message(),
                        );
                        return Err(DomainError::validation_error(rejection.message()));
                    }
                }
            }
        };

        let mode = resolve_commit_mode(&request)?;

        // ── AuthZ first: nothing is pinned for callers who may not write ──
        match &mode {
            CommitMode::Create { folder_id, .. } => {
                let folder_uuid = Uuid::parse_str(folder_id)
                    .map_err(|_| DomainError::not_found("Folder", folder_id.clone()))?;
                self.authz
                    .require(
                        Subject::User(caller_id),
                        Permission::Create,
                        Resource::Folder(folder_uuid),
                    )
                    .await?;
            }
            CommitMode::Update { file_id } => {
                let file_uuid = Uuid::parse_str(file_id)
                    .map_err(|_| DomainError::not_found("File", file_id.clone()))?;
                self.authz
                    .require(
                        Subject::User(caller_id),
                        Permission::Update,
                        Resource::File(file_uuid),
                    )
                    .await?;
            }
        }

        // ── Quota check: full size on Create, net growth on Update ──
        match &mode {
            CommitMode::Create { folder_id, .. } => {
                self.quota
                    .check_storage_quota(caller_id, total_size)
                    .await?;
                let folder_uuid = Uuid::parse_str(folder_id)
                    .map_err(|_| DomainError::not_found("Folder", folder_id.clone()))?;
                self.quota
                    .check_drive_quota_by_folder(folder_uuid, total_size)
                    .await?;
            }
            CommitMode::Update { file_id } => {
                let existing = self.file_read.get_file(file_id).await?;
                if let Some(ref expected) = request.expected_hash
                    && !expected.eq_ignore_ascii_case(existing.content_hash())
                {
                    return Err(DomainError::precondition_failed(
                        "File",
                        "content was modified concurrently",
                    ));
                }
                let growth = total_size.saturating_sub(existing.size());
                if growth > 0 {
                    self.quota.check_storage_quota(caller_id, growth).await?;
                    if let Some(folder_uuid) =
                        existing.folder_id().and_then(|s| Uuid::parse_str(s).ok())
                    {
                        self.quota
                            .check_drive_quota_by_folder(folder_uuid, growth)
                            .await?;
                    }
                }
            }
        }

        // ── Whole-file fast path: caller already owns this exact content ──
        // Mirrors the instant-upload endpoint: a reference bump, no chunk
        // work at all. Ownership is required — an existing-but-foreign
        // manifest must be earned through the pin + verify path below.
        if self
            .dedup
            .user_owns_blob_reference(&request.file_hash, &caller_id.to_string())
            .await
            && let Some(metadata) = self.dedup.get_blob_metadata(&request.file_hash).await
        {
            self.dedup.add_reference(&request.file_hash).await?;
            let blob = StoredBlob {
                hash: request.file_hash.clone(),
                size: metadata.size,
                is_new_blob: false,
            };
            let file = self
                .register_row(
                    caller_id,
                    &mode,
                    metadata.content_type,
                    blob,
                    source_modified_at,
                    request.on_conflict,
                    request.expected_hash.as_deref(),
                )
                .await?;
            return Ok(DeltaCommitOutcome::Done {
                file,
                created: matches!(mode, CommitMode::Create { .. }),
            });
        }

        // ── Pin: atomically take one reference per distinct entitled chunk ──
        let distinct = distinct_hashes(&request.chunks);
        let pinned = self
            .dedup
            .pin_claimable_chunks(caller_id, &distinct)
            .await?;
        if pinned.len() != distinct.len() {
            let still_missing: Vec<String> = distinct
                .iter()
                .filter(|h| !pinned.contains(*h))
                .cloned()
                .collect();
            let pinned_vec: Vec<String> = pinned.into_iter().collect();
            self.dedup.release_pinned_chunks(&pinned_vec).await;
            tracing::debug!(
                "Delta commit: {} of {} chunks not claimable — client must upload them",
                still_missing.len(),
                distinct.len()
            );
            return Ok(DeltaCommitOutcome::StillMissing(still_missing));
        }

        // ── Verify: the declared file_hash is recomputed from the pinned
        //    bytes before any manifest row can exist. ──
        let verification = self
            .dedup
            .hash_chunk_sequence(
                request
                    .chunks
                    .iter()
                    .map(|c| (c.h.clone(), c.s))
                    .collect::<Vec<_>>(),
                MAGIC_BYTES_LEN,
            )
            .await;
        let (computed_hash, head) = match verification {
            Ok(v) => v,
            Err(e) => {
                self.dedup.release_pinned_chunks(&distinct).await;
                tracing::info!(
                    target: "audit",
                    event = "delta_upload.rejected",
                    reason = "chunk_verification_failed",
                    caller_id = %caller_id,
                    file_hash = %request.file_hash,
                    "👮🏻‍♂️ Delta commit rejected: chunk sequence failed verification read",
                );
                return Err(e);
            }
        };
        if computed_hash != request.file_hash {
            self.dedup.release_pinned_chunks(&distinct).await;
            tracing::info!(
                target: "audit",
                event = "delta_upload.rejected",
                reason = "file_hash_mismatch",
                caller_id = %caller_id,
                declared_hash = %request.file_hash,
                computed_hash = %computed_hash,
                "👮🏻‍♂️ Delta commit rejected: declared file_hash does not match the chunk sequence",
            );
            return Err(DomainError::validation_error(
                "file_hash does not match the chunk sequence",
            ));
        }

        // ── Attach the manifest (shared accounting with the byte path) ──
        let display_name = match &mode {
            CommitMode::Create { name, .. } => name.clone(),
            CommitMode::Update { file_id } => file_id.clone(),
        };
        // No empty-string guard here any more: `refine_content_type` owns
        // that fallback, so the one upload path that lacked it is covered
        // too rather than this one being covered twice.
        let content_type = refine_content_type(&head, &display_name, "");
        // `request.chunks` is owned and dead after this line (only
        // `request.file_hash` is read below), so move the hashes out instead of
        // cloning each 64-char hash a third time — the distinct set and the
        // verification tuple already materialized it twice (benches/ROUND25.md §M2).
        let (chunk_hashes, chunk_sizes): (Vec<String>, Vec<u64>) =
            request.chunks.into_iter().map(|c| (c.h, c.s)).unzip();
        let attached = self
            .dedup
            .attach_manifest(
                &request.file_hash,
                &chunk_hashes,
                &chunk_sizes,
                total_size,
                Some(content_type.clone()),
                &distinct,
            )
            .await?;

        let blob = StoredBlob {
            hash: request.file_hash.clone(),
            size: attached.size(),
            is_new_blob: !attached.was_deduplicated(),
        };
        let file = self
            .register_row(
                caller_id,
                &mode,
                Some(content_type),
                blob,
                source_modified_at,
                request.on_conflict,
                request.expected_hash.as_deref(),
            )
            .await?;
        // Only a new manifest keeps these chunks: when the content already
        // existed, a differently cut upload stays an orphan until the GC.
        if !attached.was_deduplicated()
            && let Some(loose) = self.loose_chunks.get(&caller_id)
        {
            loose
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .release(&distinct);
        }
        Ok(DeltaCommitOutcome::Done {
            file,
            created: matches!(mode, CommitMode::Create { .. }),
        })
    }

    // ── Delta download ("download only what changed") ────────────

    /// The chunk recipe of a file the caller owns — step 1 of a delta
    /// download. Owner-scoped like the rest of the delta protocol (shared
    /// files use the regular download endpoints); a non-owned or unknown
    /// file is `NotFound`, and the denial is audited.
    pub async fn file_manifest_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
    ) -> Result<DeltaManifestResponse, DomainError> {
        let file_uuid = Uuid::parse_str(file_id)
            .map_err(|_| DomainError::not_found("File", file_id.to_string()))?;
        // Engine check first (Read on the file): owners always pass and
        // the engine audits denials; the ownership constraint below is the
        // chunk layer's own entitlement standard.
        self.authz
            .require(
                Subject::User(caller_id),
                Permission::Read,
                Resource::File(file_uuid),
            )
            .await?;

        let file = self.file_read.get_file(file_id).await?;
        let file_hash = file.content_hash().to_string();
        if !self
            .dedup
            .user_owns_blob_reference(&file_hash, &caller_id.to_string())
            .await
        {
            // Read permission without ownership (e.g. a grant): the delta
            // surface is owner-scoped — the regular download endpoints
            // serve shared content.
            tracing::info!(
                target: "audit",
                event = "delta_download.rejected",
                reason = "manifest_not_owner",
                caller_id = %caller_id,
                file_id = %file_id,
                "👮🏻‍♂️ Delta download rejected: manifest requested by a non-owner",
            );
            return Err(DomainError::not_found("File", file_id.to_string()));
        }

        let Some((chunks, total_size)) = self.dedup.manifest_chunk_list(&file_hash).await? else {
            return Err(DomainError::not_found("File", file_id.to_string()));
        };
        Ok(DeltaManifestResponse {
            file_hash,
            total_size,
            chunks: chunks
                .into_iter()
                .map(|(h, s)| DeltaChunkRef { h, s })
                .collect(),
        })
    }

    /// Authorize a batched chunk download — step 2. Every hash must be
    /// reachable through the caller's own files; otherwise the full list of
    /// unavailable hashes is returned (the same information N individual
    /// requests would reveal, in one round-trip). The total payload is
    /// bounded by the per-request budget so clients split large deltas.
    pub async fn authorize_chunk_download_with_perms(
        &self,
        caller_id: Uuid,
        request: &DeltaDownloadRequest,
    ) -> Result<DeltaDownloadOutcome, DomainError> {
        if request.hashes.is_empty() {
            return Err(DomainError::validation_error("hashes must not be empty"));
        }
        if request.hashes.len() > self.max_chunk_count() {
            return Err(DomainError::validation_error(format!(
                "Too many chunks: {} (maximum {})",
                request.hashes.len(),
                self.max_chunk_count()
            )));
        }
        // foldhash::quality::RandomState — a fast, per-instance random-seeded
        // hasher, DoS-safe for these attacker-controlled client hashes (up to
        // max_chunk_count() of them per request) — benches/ROUND26.md §G1.
        let mut distinct_seen: HashSet<&str, foldhash::quality::RandomState> = HashSet::default();
        for hash in &request.hashes {
            if !is_valid_hash(hash) {
                return Err(DomainError::validation_error(
                    "Invalid chunk hash format. Expected BLAKE3 (64 hex characters)",
                ));
            }
            if !distinct_seen.insert(hash.as_str()) {
                return Err(DomainError::validation_error(
                    "Duplicate hashes in download request",
                ));
            }
        }

        let entitled = self
            .dedup
            .claimable_chunks(caller_id, &request.hashes)
            .await?;
        let not_available: Vec<String> = request
            .hashes
            .iter()
            .filter(|h| !entitled.contains(*h))
            .cloned()
            .collect();
        if !not_available.is_empty() {
            tracing::info!(
                target: "audit",
                event = "delta_download.rejected",
                reason = "chunks_not_owned",
                caller_id = %caller_id,
                requested = request.hashes.len(),
                denied = not_available.len(),
                "👮🏻‍♂️ Delta download rejected: caller requested chunks outside their files",
            );
            return Ok(DeltaDownloadOutcome::NotAvailable(not_available));
        }

        let sizes = self.dedup.chunk_sizes(&request.hashes).await?;
        let mut ordered = Vec::with_capacity(request.hashes.len());
        let mut total: u64 = 0;
        for hash in &request.hashes {
            // Entitled implies indexed; a vanished row between the two
            // queries surfaces as unavailable rather than a 500.
            let Some(size) = sizes.get(hash) else {
                return Ok(DeltaDownloadOutcome::NotAvailable(vec![hash.clone()]));
            };
            total = total.saturating_add(*size);
            ordered.push((hash.clone(), *size));
        }
        if total > self.max_download_batch {
            return Err(DomainError::validation_error(format!(
                "Requested chunks total {total} bytes; the per-request ceiling is {} —                  split the download into smaller batches",
                self.max_download_batch
            )));
        }
        Ok(DeltaDownloadOutcome::Ready(ordered))
    }

    /// Backend-recommended read-ahead depth for multi-chunk drains
    /// (see `BlobHandler::read_prefetch`).
    pub fn read_prefetch(&self) -> usize {
        self.dedup.read_prefetch()
    }

    /// Stream one authorized chunk's bytes (entitlement was established by
    /// [`authorize_chunk_download_with_perms`]).
    pub async fn chunk_stream(
        &self,
        hash: &str,
    ) -> Result<
        std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
        DomainError,
    > {
        self.dedup.chunk_stream(hash).await
    }

    /// Create or update the file row against a blob reference the commit
    /// already holds (the registration paths release it on failure).
    #[allow(clippy::too_many_arguments)]
    async fn register_row(
        &self,
        caller_id: Uuid,
        mode: &CommitMode,
        content_type: Option<String>,
        blob: StoredBlob,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
        expected_hash: Option<&str>,
    ) -> Result<FileDto, DomainError> {
        match mode {
            CommitMode::Create { name, folder_id } => {
                let content_type =
                    content_type.unwrap_or_else(|| "application/octet-stream".to_string());
                self.uploads
                    .upload_file_streaming_on_conflict(
                        name.clone(),
                        Some(folder_id.clone()),
                        content_type,
                        blob,
                        caller_id,
                        source_modified_at,
                        on_conflict,
                    )
                    .await
            }
            CommitMode::Update { file_id } => {
                self.uploads
                    .update_file_content_by_id_with_perms(
                        caller_id,
                        file_id,
                        blob,
                        source_modified_at,
                        expected_hash,
                    )
                    .await
            }
        }
    }
}

/// Validate `DeltaCommitRequest` mode selection (`name + folder_id` vs
/// `file_id`) and ensure create-only / update-only conflict options do not cross.
fn resolve_commit_mode(request: &DeltaCommitRequest) -> Result<CommitMode, DomainError> {
    match (&request.name, &request.folder_id, &request.file_id) {
        (Some(name), Some(folder_id), None) => {
            if request.expected_hash.is_some() {
                return Err(DomainError::validation_error(
                    "expected_hash is only valid when updating an existing file by file_id",
                ));
            }
            let name = sanitize_file_name(name)?;
            Ok(CommitMode::Create {
                name,
                folder_id: folder_id.clone(),
            })
        }
        (None, None, Some(file_id)) => {
            if request.on_conflict == ConflictPolicy::Rename {
                return Err(DomainError::validation_error(
                    "on_conflict=rename is only valid when creating a new file",
                ));
            }
            if let Some(ref exp) = request.expected_hash
                && !is_valid_hash(exp)
            {
                return Err(DomainError::validation_error(
                    "Invalid expected_hash format. Expected BLAKE3 (64 hex characters)",
                ));
            }
            Ok(CommitMode::Update {
                file_id: file_id.clone(),
            })
        }
        _ => Err(DomainError::validation_error(
            "Provide either name + folder_id (create) or file_id (update)",
        )),
    }
}

/// 64 lowercase/uppercase hex characters.
fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())
}

/// Basename only — same path-traversal guard as the upload handlers.
fn sanitize_file_name(name: &str) -> Result<String, DomainError> {
    let base = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .rsplit('\\')
        .next()
        .unwrap_or(name)
        .trim();
    if base.is_empty() {
        return Err(DomainError::validation_error("File name must not be empty"));
    }
    Ok(base.to_string())
}

/// Distinct hashes in first-occurrence order.
fn distinct_hashes(chunks: &[DeltaChunkRef]) -> Vec<String> {
    // foldhash::quality::RandomState — fast, per-instance random-seeded and thus
    // DoS-safe for these attacker-controlled client hashes (benches/ROUND26.md §G1).
    let mut seen: HashSet<&str, foldhash::quality::RandomState> = HashSet::default();
    chunks
        .iter()
        .filter(|c| seen.insert(c.h.as_str()))
        .map(|c| c.h.clone())
        .collect()
}

#[cfg(test)]
mod delta_commit_validation_tests {
    use super::*;

    fn valid_hash() -> String {
        "a".repeat(64)
    }

    #[test]
    fn delta_commit_deserialization_defaults_conflict_policy_and_expected_hash() {
        let json = serde_json::json!({
            "file_hash": valid_hash(),
            "chunks": [],
            "name": "doc.pdf",
            "folder_id": "00000000-0000-0000-0000-000000000001"
        });
        let req: DeltaCommitRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(req.on_conflict, ConflictPolicy::Fail);
        assert!(req.expected_hash.is_none());
    }

    #[test]
    fn resolve_commit_mode_rejects_cross_mode_flags_and_malformed_expected_hash() {
        let create_with_expected = DeltaCommitRequest {
            file_hash: valid_hash(),
            chunks: vec![],
            name: Some("a.bin".into()),
            folder_id: Some("f1".into()),
            file_id: None,
            source_modified_at: None,
            on_conflict: ConflictPolicy::Fail,
            expected_hash: Some(valid_hash()),
        };
        assert!(resolve_commit_mode(&create_with_expected).is_err());

        let update_with_rename = DeltaCommitRequest {
            file_hash: valid_hash(),
            chunks: vec![],
            name: None,
            folder_id: None,
            file_id: Some("file-1".into()),
            source_modified_at: None,
            on_conflict: ConflictPolicy::Rename,
            expected_hash: None,
        };
        assert!(resolve_commit_mode(&update_with_rename).is_err());

        let update_with_bad_hash = DeltaCommitRequest {
            file_hash: valid_hash(),
            chunks: vec![],
            name: None,
            folder_id: None,
            file_id: Some("file-1".into()),
            source_modified_at: None,
            on_conflict: ConflictPolicy::Fail,
            expected_hash: Some("not-blake3".into()),
        };
        assert!(resolve_commit_mode(&update_with_bad_hash).is_err());
    }

    /// Chunk uploads took no caller at all, so anyone could fill the disk
    /// with chunks that never become a file.
    #[tokio::test]
    async fn uncommitted_chunks_are_refused_over_the_cap() {
        const CHUNK: usize = CDC_MIN_CHUNK;
        let budget = Arc::new(Mutex::new(LooseChunks::default()));
        let cap = 2 * CHUNK as u64;
        let send = |fills: &[u8]| {
            let frames: Vec<Result<Bytes, DomainError>> = fills
                .iter()
                .map(|b| Ok(Bytes::from(vec![*b; CHUNK])))
                .collect();
            meter_frames(
                futures::stream::iter(frames),
                budget.clone(),
                cap,
                Uuid::nil(),
            )
            .collect::<Vec<_>>()
        };

        assert!(send(&[1, 2]).await.iter().all(Result::is_ok));
        // A retried PUT is free, one more chunk is not.
        let retry = send(&[1, 2, 3]).await;
        assert!(retry[0].is_ok() && retry[1].is_ok());
        assert_eq!(
            retry[2].as_ref().unwrap_err().kind,
            crate::common::errors::ErrorKind::QuotaExceeded
        );

        // A commit frees its chunks for the next file.
        let committed = blake3::hash(&[1; CHUNK]).to_hex().to_string();
        budget.lock().unwrap().release(&[committed]);
        assert!(send(&[3]).await[0].is_ok());
    }

    #[test]
    fn uncommitted_chunks_expire_and_tiny_ones_count_as_the_minimum() {
        let min = CDC_MIN_CHUNK as u64;
        let start = Instant::now();
        let mut loose = LooseChunks::default();
        assert!(loose.charge("a".into(), 1, min, start));
        assert!(!loose.charge("b".into(), 1, min, start));
        assert!(loose.charge("b".into(), 1, min, start + LOOSE_CHUNK_TTL));
        assert_eq!(loose.total, min);
    }

    #[test]
    fn the_cap_leaves_room_for_two_parallel_files() {
        assert_eq!(loose_chunk_cap(100, 0), 200);
        assert_eq!(loose_chunk_cap(100, 1000), 200);
        assert_eq!(loose_chunk_cap(100, 150), 150);
    }

    #[test]
    fn resolve_commit_mode_accepts_create_rename_and_update_cas() {
        let create_rename = DeltaCommitRequest {
            file_hash: valid_hash(),
            chunks: vec![],
            name: Some("sub/report.pdf".into()),
            folder_id: Some("f1".into()),
            file_id: None,
            source_modified_at: None,
            on_conflict: ConflictPolicy::Rename,
            expected_hash: None,
        };
        match resolve_commit_mode(&create_rename).expect("valid create rename") {
            CommitMode::Create { name, folder_id } => {
                assert_eq!(name, "report.pdf");
                assert_eq!(folder_id, "f1");
            }
            CommitMode::Update { .. } => panic!("expected create"),
        }

        let update_cas = DeltaCommitRequest {
            file_hash: valid_hash(),
            chunks: vec![],
            name: None,
            folder_id: None,
            file_id: Some("file-1".into()),
            source_modified_at: None,
            on_conflict: ConflictPolicy::Fail,
            expected_hash: Some("b".repeat(64)),
        };
        match resolve_commit_mode(&update_cas).expect("valid update cas") {
            CommitMode::Update { file_id } => assert_eq!(file_id, "file-1"),
            CommitMode::Create { .. } => panic!("expected update"),
        }
    }
}
