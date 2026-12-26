//! Outbound ports for the collaborative-doc-sessions substrate (Phase A C1).
//!
//! One row per file that has ever hosted a collab session lives in
//! `collab.doc_sessions` — see the migration `20261027000000_collab_doc_sessions.sql`
//! and the plan doc [`docs/plan/markdown-collab.md`] § Data model.
//!
//! This module declares three narrow ports so the
//! [`crate::application::services::collab_session_service::CollabSessionService`]
//! can be exercised without a live database or a live
//! `FileManagementService`:
//!
//! - [`DocSessionRepository`] — CRDT-state persistence. Load / save /
//!   delete a `collab.doc_sessions` row keyed on `file_id`.
//! - [`DocContentReader`] — reads the current file blob text on FIRST
//!   attach, seeding a fresh CRDT doc when no session row exists yet.
//! - [`DocContentWriter`] — writes the current CRDT text back to the
//!   file blob on debounced flush.
//!
//! The reader / writer traits deliberately DON'T pull `FileManagementService`
//! into the port layer; the concrete impl bridges to it in the
//! infrastructure crate. This keeps unit tests over the CRDT lifecycle
//! (apply → compact → flush) trivially mockable.
//!
//! # Phase A scope
//!
//! C1 (this file's consumer, `CollabSessionService`) only exercises the
//! actor + persistence. Bus fan-out and WS binary-frame routing land in
//! C2 — those live in `interfaces/api/handlers/rt_ws.rs` and don't
//! touch these ports.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::common::errors::DomainError;
use crate::domain::services::authorization::Permission;

/// One `collab.doc_sessions` row. Reconstituted by the service on
/// attach to seed the in-memory `yrs::Doc` actor.
#[derive(Debug, Clone)]
pub struct StoredDocSession {
    pub file_id: Uuid,
    /// Serialised `yrs::Doc` snapshot — the persistent CRDT state
    /// baseline. Non-compacted updates ride on top and are folded in
    /// at compaction time (see `updates_since_snapshot`).
    pub state: Vec<u8>,
    /// Yjs state vector snapshot, cached alongside `state` so
    /// reconnect probes get a sync-step-1 reply without re-parsing the
    /// doc every time.
    pub state_vector: Vec<u8>,
    /// Count of `apply_update` calls layered on top of `state` since
    /// the last compaction. The service compacts (re-serialises `state`
    /// as a single snapshot) when this passes the configured threshold.
    pub updates_since_snapshot: i32,
    /// Content hash of the text that is known to be in the file: the seed,
    /// then every successful flush. Compared against the
    /// current CRDT text hash to short-circuit no-op flushes.
    pub last_flushed_content_hash: Option<String>,
    /// The file blob `state` was seeded from or last flushed to. `None` on
    /// rows older than the column.
    pub blob_hash: Option<String>,
    pub last_flushed_at: Option<DateTime<Utc>>,
    pub last_activity_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// Persistence port for `collab.doc_sessions`.
///
/// Reads are used on session attach (load-or-seed); writes are the
/// service's snapshot-compaction and flush-metadata updates.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DocSessionRepository: Send + Sync + 'static {
    /// Load the persisted CRDT state for `file_id`. Returns `None`
    /// when the row is absent (first-ever attach — caller seeds a
    /// fresh doc from the blob text).
    async fn load(&self, file_id: Uuid) -> Result<Option<StoredDocSession>, DomainError>;

    /// Upsert the CRDT snapshot (state + state_vector) for `file_id`
    /// and reset `updates_since_snapshot` to 0. Called after
    /// compaction — the whole snapshot rotates atomically. Bumps
    /// `last_activity_at` to `NOW()`.
    async fn save_snapshot<'a>(
        &self,
        file_id: Uuid,
        state: &[u8],
        state_vector: &[u8],
        blob_hash: Option<&'a str>,
    ) -> Result<(), DomainError>;

    /// Bump `updates_since_snapshot` and `last_activity_at`. Called
    /// after every applied update to keep the "when was this doc last
    /// touched" clock honest — the idle-GC scan uses `last_activity_at`.
    async fn touch_after_update(&self, file_id: Uuid) -> Result<(), DomainError>;

    /// Stamp `last_flushed_content_hash` + `last_flushed_at` after a
    /// successful blob write. Elides on the flush path when the CRDT
    /// text hash matches the stamped value (no-op flush).
    async fn record_flush<'a>(
        &self,
        file_id: Uuid,
        content_hash: &str,
        blob_hash: Option<&'a str>,
    ) -> Result<(), DomainError>;

    /// Put text aside that cannot go into its file. Idempotent per text.
    async fn keep_unsaved_text(
        &self,
        file_id: Uuid,
        text_hash: &str,
        text: &str,
    ) -> Result<(), DomainError>;

    /// The oldest text put aside for this file, with its hash.
    async fn oldest_unsaved_text(
        &self,
        file_id: Uuid,
    ) -> Result<Option<(String, String)>, DomainError>;

    /// `false` = there is no such text (any more).
    async fn drop_unsaved_text(&self, file_id: Uuid, text_hash: &str) -> Result<bool, DomainError>;

    /// Remove the row for `file_id`. Called by idle-GC after a final
    /// flush, and by the file-delete cascade path (though the FK's
    /// `ON DELETE CASCADE` already handles the latter — this method
    /// exists for the GC and for tests).
    async fn delete(&self, file_id: Uuid) -> Result<(), DomainError>;

    /// Enumerate `file_id`s whose `last_activity_at` is older than the
    /// given cutoff. Used by the idle-GC scheduled job to find rows
    /// eligible for a final flush + drop. Bounded by `limit` so a
    /// backlog doesn't blow up the scan; the job re-fires per tick,
    /// so a partial sweep this run finishes next run.
    ///
    /// Ordering is `last_activity_at ASC` (oldest first) so a
    /// truncated sweep still evicts the coldest rows on this pass —
    /// the migration's index on `last_activity_at` makes this cheap.
    async fn list_stale(
        &self,
        older_than: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<Uuid>, DomainError>;
}

/// Reads the current file blob text. Used ONLY on the first-ever
/// attach when no `collab.doc_sessions` row exists yet — the service
/// seeds a fresh CRDT doc with the current file content.
///
/// Subsequent reads never hit this port; the CRDT actor is authoritative
/// once seeded.
///
/// The `caller_id` parameter is required by `FileManagementService`'s
/// AuthZ layer — the concrete impl passes it through so the read is
/// audited as "collab-service on behalf of user X". C1's unit tests
/// use a stub that ignores it.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DocContentReader: Send + Sync + 'static {
    /// `Ok(None)` when the content is larger than `max_bytes`. Must check the
    /// recorded size before reading, and must never buffer past the limit
    /// even when the recorded size is wrong.
    async fn read_content(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, DomainError>;

    /// The blob hash the file row currently points at, without
    /// streaming the content.
    ///
    /// Read once at seed time so the actor knows which blob its CRDT
    /// was derived from. That value is what the flush passes as
    /// `expected_blob_hash`, turning the write into a compare-and-swap
    /// against the row — see [`DocContentWriter::write_content`].
    ///
    /// `Ok(None)` means "hash unknown" (a file row with no blob yet).
    /// The flush treats that as "cannot prove safety" and writes
    /// blind, matching the pre-CAS behaviour rather than refusing to
    /// save at all.
    async fn current_blob_hash(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<Option<String>, DomainError>;
}

/// Writes the current CRDT text back to the file blob on debounced
/// flush. The concrete impl bridges to `FileManagementService::write_content`
/// (or its equivalent) so dedup, versioning, quota, and audit all
/// stay in the normal file-write pipeline.
///
/// Returns the blob hash the file row now points at, so the caller can
/// carry it into the NEXT flush's `expected_blob_hash` and keep the
/// compare-and-swap chain unbroken.
///
/// `expected_blob_hash`: when `Some`, the swap only lands if the row
/// still points at that blob; a mismatch fails with
/// [`ErrorKind::PreconditionFailed`] and leaves the row untouched.
///
/// This is what stops a debounced flush from silently destroying a
/// write that arrived from outside the collab session — a WebDAV PUT,
/// a WOPI PutFile, a re-upload. Such a write does fire
/// `CollabEvictLifecycleHook`, but that hook is a `tokio::spawn`
/// fire-and-forget: the external write returns while eviction is still
/// queued, and the actor's debounce tick can fire in that gap. The
/// flush would then write CRDT text derived from the PRE-write content
/// straight over the new blob, with no error and no audit trail.
/// Eviction narrows the window; the precondition closes it.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DocContentWriter: Send + Sync + 'static {
    async fn write_content(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        content: Vec<u8>,
        expected_blob_hash: Option<String>,
    ) -> Result<String, DomainError>;
}

/// Narrow AuthZ port for the collab service.
///
/// The full [`crate::application::ports::authorization_ports::AuthorizationEngine`]
/// trait isn't dyn-compatible (async default methods, generic in some
/// helper positions), so `AppState.authorization` holds the concrete
/// `Arc<PgAclEngine>`. `CollabSessionService` needs to check one
/// permission per binary frame and needs to stay unit-testable
/// without a live database, so we take a narrow dyn-compatible port
/// here instead of the concrete engine.
///
/// The infra crate provides a blanket impl for `PgAclEngine` that
/// delegates to `AuthorizationEngine::require` — so the engine's own
/// `authz.denied` audit line still fires, and no denial goes
/// unrecorded on either side of the adapter.
///
/// Semantics match `AuthorizationEngine::require`: `Ok(())` = granted;
/// `Err(_)` = denied for any reason (missing role, DB blip, hidden
/// resource — the same anti-enumeration collapse).
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait CollabAuthzGate: Send + Sync + 'static {
    async fn require(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        permission: Permission,
    ) -> Result<(), DomainError>;
}
