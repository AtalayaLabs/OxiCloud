//! Collaborative document sessions — Phase A C1.
//!
//! One long-lived Tokio task per open file that hosts a `yrs::Doc`. The
//! service is the registry that spawns / looks up / shuts down these
//! actors. WebSocket binary-frame routing and bus fan-out land in C2
//! (`interfaces/api/handlers/rt_ws.rs`) — this file's scope is:
//!
//! - Actor lifecycle (spawn on first attach, idle-GC after last socket)
//! - CRDT state management (load-or-seed, apply updates, compact snapshots)
//! - Debounced flush-to-blob (currently gated on a [`DocContentWriter`] port;
//!   the actual `FileManagementService` bridge lands in a follow-up)
//!
//! # Actor model
//!
//! `yrs::Doc` is not `Send + Sync` — the correct pattern is one owning
//! task per doc, with a Tokio channel inbox. Every operation on the doc
//! (apply an update, extract text for flush, serialise a snapshot)
//! flows through the actor's `run` loop; concurrent WS handlers post
//! messages and await replies via oneshot channels. This eliminates any
//! locking on the `Doc` itself.
//!
//! ```text
//! WS handler ──ApplyUpdate──▶ inbox ──▶  ┌──────────────────────┐
//! WS handler ──AttachSocket─▶ inbox ──▶  │ CollabSession::run   │
//! WS handler ──DetachSocket─▶ inbox ──▶  │ (owns yrs::Doc,      │
//!                                        │ HashSet<SocketId>,   │
//! GC scan   ──MaybeIdleShut─▶ inbox ──▶  │ update counter, …)  │
//!                                        └──────────────────────┘
//! ```
//!
//! # C1 scope boundaries
//!
//! - **In scope:** actor lifecycle, `yrs::Doc` load-or-seed, apply-update,
//!   snapshot compaction after N updates, unit tests over the CRDT
//!   convergence.
//! - **Out of scope (C2):** bus fan-out of `MessageBusEvent::CrdtUpdate`,
//!   binary-frame routing in the WS handler, `Topic::Collab` variant on the
//!   port.
//! - **Out of scope (C7):** real flush-to-blob wiring (a `DocContentWriter`
//!   port is declared; the concrete `FileManagementService` bridge waits
//!   for the write-content API surface — see
//!   [`docs/plan/markdown-collab.md`] § Flush-to-blob).
//! - **Out of scope (later):** WebDAV out-of-band write eviction,
//!   malformed-frame handling.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, GetString, ReadTxn, StateVector, Text, Transact, Update};

use crate::application::ports::collab_ports::{
    CollabAuthzGate, DocContentReader, DocContentWriter, DocSessionRepository, StoredDocSession,
};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::services::authorization::Permission;

/// Opaque socket identifier — matches the WS handler's per-connection
/// id. C1 doesn't use it beyond ref-counting (`HashSet<SocketId>`);
/// C2's fan-out uses it to skip the sender's own socket when
/// broadcasting an update.
pub type SocketId = u64;

/// One fan-out item on a session's outbox — a wire-kind byte plus the
/// payload bytes ready for `encode_binary_frame`. Three kinds ride
/// the channel:
///
///   * `kind::UPDATE` (0x01) — Yjs update blob; server-authoritative
///     CRDT apply already happened, this fires the broadcast for
///     other sockets to catch up.
///   * `kind::AWARENESS` (0x02) — presence bytes (cursor position,
///     user handle, colour). NOT persisted; not applied to the CRDT.
///     Fan-out only.
///   * [`INTERNAL_KIND_EVICTED`] (0xFE) — server-only control signal
///     for "this session is going away". Payload is a UTF-8 reason
///     string (`resource_deleted`, `external_write`, …). The WS
///     forwarder catches this kind BEFORE `encode_binary_frame` —
///     it never reaches the wire as binary; instead the forwarder
///     synthesizes an `rt.revoked` text frame and unwinds.
///
/// Sharing one channel keeps ordering natural — a peer's UPDATE and
/// the AWARENESS bump that reflects the caret motion arrive on the
/// receiver in the same order the actor accepted them.
pub type CollabBroadcast = (u8, Vec<u8>);

/// Server-only kind marker for "session evicted" control messages
/// on the outbox. Deliberately outside the [`kind::*`] wire vocabulary
/// so a stray publish can never reach a client as a valid binary
/// frame — the WS forwarder catches this value and turns it into a
/// JSON `rt.revoked` notification instead.
pub const INTERNAL_KIND_EVICTED: u8 = 0xFE;

/// Eviction reason: the session held text the file will never get.
pub const CONFLICT_REASON: &str = "external_write_conflict";

/// Configuration knobs. Defaults track the plan doc's § Limits &
/// guardrails table. Wired from `AppConfig::collab` in the DI layer
/// (not yet — C1 lands with defaults only).
#[derive(Debug, Clone, Copy)]
pub struct CollabLimits {
    /// Compact the CRDT snapshot after this many updates layered on
    /// top of the persisted `state`. Higher = cheaper writes, more
    /// expensive reconnect catch-up. Plan default: 200.
    pub snapshot_after_updates: i32,
    /// Capacity of the per-actor broadcast channel that fans updates
    /// out to attached sockets. A slow subscriber that falls this many
    /// updates behind is dropped by the broadcast layer (with a
    /// `RecvError::Lagged` on the receiver side, which the WS
    /// forwarder handles by terminating the socket — clean recovery
    /// via reconnect + sync-step-1 catches the client up). Sized for
    /// bursts a few hundred keystrokes deep; defaults to 256.
    pub broadcast_capacity: usize,
    /// Debounced flush-to-blob: fire when no update has arrived for
    /// this long. Bounds "how quiet does the doc need to be before
    /// we materialise CRDT → blob" — matches Y-Sweet's default and
    /// the plan spec. Default 15 s.
    pub debounce_idle: Duration,
    /// Debounced flush-to-blob: fire regardless of activity when this
    /// long has elapsed since the FIRST dirty update. Bounds
    /// staleness for non-collab consumers (WebDAV, download, search
    /// index) on a doc that stays continuously edited. Default 60 s.
    pub debounce_max: Duration,
    /// How often the actor wakes to check whether a debounce
    /// threshold has been crossed. Not user-tunable in principle;
    /// exists so tests can shrink it to millisecond scales without
    /// waiting on the default. Default 1 s.
    pub debounce_tick: Duration,
    /// Ceiling on the actor's encoded Yjs state size, in bytes.
    /// Enforced before every `apply_update`: if applying the
    /// incoming update WOULD push the running total over this cap,
    /// the update is rejected with [`CollabError::DocTooLarge`].
    ///
    /// The running total is a conservative over-estimate — it sums
    /// each applied update's raw byte length (which the CRDT can
    /// then internally compress on snapshot). A snapshot resets the
    /// estimate to the compacted state's real encoded size, so
    /// long-running sessions self-correct after each compaction.
    ///
    /// Default 10 MB. Rationale: text collaboration on markdown /
    /// code is well under this; a caller trying to grow the doc
    /// past 10 MB is either a bug (loop uploading via UPDATE) or
    /// a resource-exhaustion attempt. Both cases should be refused
    /// at the wire, not applied. When operators need bigger docs
    /// (say a legitimate long-form workflow), override via
    /// `OXICLOUD_COLLAB_MAX_DOC_BYTES` in the env.
    pub max_doc_bytes: usize,
}

impl Default for CollabLimits {
    fn default() -> Self {
        Self {
            snapshot_after_updates: 200,
            broadcast_capacity: 256,
            debounce_idle: Duration::from_secs(15),
            debounce_max: Duration::from_secs(60),
            debounce_tick: Duration::from_secs(1),
            max_doc_bytes: 10 * 1024 * 1024,
        }
    }
}

/// Errors surfaced to WS handlers when a session interaction fails.
/// Callers translate these into wire-level responses (JSON-RPC error
/// object for control-plane failures; WS close frames for session-fatal
/// classes).
#[derive(Debug, thiserror::Error)]
pub enum CollabError {
    #[error("session actor is gone (shut down mid-request)")]
    SessionGone,
    #[error("CRDT decode failed: {0}")]
    BadUpdate(String),
    #[error("storage error: {0}")]
    Storage(#[from] DomainError),
    /// The caller passed the socket-level auth but lacks the required
    /// permission on the file for this specific frame class (write
    /// vs read). The WS handler closes the socket with a
    /// `collab.write_denied` / `collab.read_denied` audit line — same
    /// shape as protocol-violation, since a client that legitimately
    /// only has Read shouldn't be sending UPDATE frames at all.
    #[error("authz denied: {permission} on file {file_id}")]
    AuthzDenied {
        permission: &'static str,
        file_id: Uuid,
    },
    /// Applying the incoming update would push the actor's running
    /// encoded-doc-bytes total over [`CollabLimits::max_doc_bytes`].
    /// The WS binary router turns this into a graceful `rt.write_denied`
    /// with `reason: "doc_too_large"` and keeps the socket alive —
    /// symmetric with the AuthzDenied write-path treatment
    /// introduced in the graceful-write-denied slice.
    #[error("doc size cap ({limit_bytes} B) exceeded on file {file_id}")]
    DocTooLarge { file_id: Uuid, limit_bytes: usize },
    /// The client still holds the document from before the file was replaced.
    /// Syncing would show both texts in one editor.
    #[error("client holds a document from before the file was replaced")]
    OtherDocument,
}

// ════════════════════════════════════════════════════════════════════════════
// Actor inbox
// ════════════════════════════════════════════════════════════════════════════

/// Messages the actor accepts on its inbox channel. Every mutation to
/// the owned `yrs::Doc` flows through here; the actor's `run` loop is
/// the only writer.
enum SessionMsg {
    /// See [`CollabSession::end_if_unwatched`].
    EndIfUnwatched {
        reply: oneshot::Sender<bool>,
    },
    AttachSocket {
        socket_id: SocketId,
        reply: oneshot::Sender<()>,
    },
    DetachSocket {
        socket_id: SocketId,
        remaining_sockets: oneshot::Sender<usize>,
    },
    ApplyUpdate {
        caller_id: Uuid,
        bytes: Vec<u8>,
        reply: oneshot::Sender<Result<(), CollabError>>,
    },
    /// Broadcast an awareness (presence) blob to other subscribers.
    /// No CRDT apply, no debouncer arm — just a fan-out. Reply is
    /// `()`: awareness has no failure mode beyond "actor is gone",
    /// which surfaces via the reply-drop path like every other
    /// message here.
    ApplyAwareness {
        bytes: Vec<u8>,
        reply: oneshot::Sender<()>,
    },
    /// Force a flush of the CRDT text to the file's blob. Called
    /// automatically by the debouncer's tick branch when idle/max
    /// thresholds are crossed; also exposed on the public handle for
    /// tests, idle-GC, and any future admin/explicit-save endpoint.
    /// Reply is `Ok(true)` if a write happened, `Ok(false)` if the
    /// hash matched and the call short-circuited.
    FlushToBlob {
        reply: oneshot::Sender<Result<bool, CollabError>>,
    },
    /// Extract the current CRDT text as UTF-8 bytes. C1 tests use this
    /// to assert convergence; C2's flush loop uses it before writing
    /// to a blob.
    GetText {
        reply: oneshot::Sender<String>,
    },
    /// Force-serialise the current doc to a snapshot and persist. The
    /// actor calls this itself when `updates_since_snapshot` crosses
    /// the threshold; external callers use it for tests + graceful
    /// shutdown.
    Snapshot {
        reply: oneshot::Sender<Result<(), CollabError>>,
    },
    /// Yjs sync-step-1: the client sends its state vector; the server
    /// replies with the diff (sync-step-2) that brings the client up
    /// to date. Called on every attach and on reconnect. The reply
    /// payload is the raw bytes clients pass to `Y.applyUpdate` — no
    /// additional framing here (the WS handler wraps it in a `0x03`
    /// binary frame per the wire spec).
    SyncStep1 {
        client_state_vector: Vec<u8>,
        reply: oneshot::Sender<Result<Vec<u8>, CollabError>>,
    },
    /// Return a fresh `broadcast::Receiver` on the actor's update
    /// outbox. Every subsequent `ApplyUpdate` re-broadcasts its raw
    /// bytes to every live receiver; the WS handler forwards those
    /// bytes as `0x01` binary frames to the socket it forwards for.
    /// Yjs semantics are idempotent — a sender that receives its own
    /// update back applies it with no visible effect — so the fan-out
    /// deliberately does NOT filter by origin. Simpler wire, one
    /// fewer piece of per-socket state, and matches the y-websocket
    /// reference server's behaviour.
    SubscribeUpdates {
        reply: oneshot::Sender<broadcast::Receiver<CollabBroadcast>>,
    },
    /// Publish an [`INTERNAL_KIND_EVICTED`] control message on the
    /// outbox, then break the actor loop. Ordering matters: the
    /// eviction bytes hit the broadcast channel BEFORE `RecvError::Closed`
    /// fires on any forwarder, so every attached socket sees the
    /// `rt.revoked` signal before its channel drops. Emitted from
    /// [`CollabSessionService::evict_sessions_for_file`] on external
    /// invalidation events (file deleted, out-of-band write, admin
    /// forced-eject) — the actor's own idle-GC shutdown path uses
    /// plain [`SessionMsg::Shutdown`] without an eviction signal,
    /// because idle sockets don't need a UI banner.
    Evict {
        reason: &'static str,
    },
    Shutdown,
}

/// The per-file actor handle held in [`CollabSessionService`]'s
/// registry. Cheap to clone (just an mpsc sender + a couple of Arcs).
#[derive(Clone)]
pub struct CollabSession {
    inbox: mpsc::Sender<SessionMsg>,
}

impl CollabSession {
    pub async fn attach_socket(&self, socket_id: SocketId) -> Result<(), CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::AttachSocket {
                socket_id,
                reply: tx,
            })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)
    }

    /// Detach a socket. Returns the number of sockets still attached
    /// after the removal — 0 means the caller can request idle-GC.
    pub async fn detach_socket(&self, socket_id: SocketId) -> Result<usize, CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::DetachSocket {
                socket_id,
                remaining_sockets: tx,
            })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)
    }

    /// Broadcast an awareness (presence) blob. Fire-and-await the
    /// actor's confirmation that it enqueued the fan-out. Doesn't
    /// touch the CRDT.
    pub async fn apply_awareness(&self, bytes: Vec<u8>) -> Result<(), CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::ApplyAwareness { bytes, reply: tx })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)?;
        Ok(())
    }

    pub async fn apply_update(&self, caller_id: Uuid, bytes: Vec<u8>) -> Result<(), CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::ApplyUpdate {
                caller_id,
                bytes,
                reply: tx,
            })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)?
    }

    /// Flush the CRDT text to the file's blob. Idempotent — a call
    /// with unchanged content since the previous flush short-circuits
    /// via `last_flushed_content_hash`. Reply is `Ok(true)` on a
    /// real write, `Ok(false)` on the short-circuit path.
    ///
    /// The actor's debouncer calls this automatically; external
    /// callers use it for tests, idle-GC, and admin/explicit-save
    /// paths.
    pub async fn flush_to_blob(&self) -> Result<bool, CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::FlushToBlob { reply: tx })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)?
    }

    pub async fn get_text(&self) -> Result<String, CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::GetText { reply: tx })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)
    }

    /// End the session unless a client has the document open or it holds text
    /// not flushed yet. Decided by the actor, so nobody can subscribe in
    /// between. `true` = it has ended.
    async fn end_if_unwatched(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        let sent = self.inbox.send(SessionMsg::EndIfUnwatched { reply: tx });
        if sent.await.is_ok() && rx.await == Ok(false) {
            return false;
        }
        self.inbox.closed().await;
        true
    }

    pub async fn force_snapshot(&self) -> Result<(), CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::Snapshot { reply: tx })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)?
    }

    /// Handle a client's sync-step-1 (state vector) by returning the
    /// sync-step-2 diff bytes the client needs to catch up. The WS
    /// handler wraps the reply in a `0x03` binary frame per the wire
    /// spec.
    ///
    /// If the client's state vector fails to decode, returns
    /// [`CollabError::BadUpdate`] — the caller closes the socket with
    /// a protocol-violation reason (WS 1002).
    pub async fn sync_step_1(&self, client_state_vector: Vec<u8>) -> Result<Vec<u8>, CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::SyncStep1 {
                client_state_vector,
                reply: tx,
            })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)?
    }

    pub async fn shutdown(&self) {
        // Best-effort — the actor may already be gone.
        let _ = self.inbox.send(SessionMsg::Shutdown).await;
    }

    /// Publish an eviction control signal on the outbox and terminate
    /// the actor. Every attached forwarder receives the signal via
    /// its `subscribe_updates` channel before the channel closes, so
    /// downstream sockets can synthesize a distinct `rt.revoked` frame
    /// (see [`INTERNAL_KIND_EVICTED`]). Best-effort — a lost actor is
    /// already gone as far as the client is concerned; the next
    /// subscribe attempt gets a fresh session with fresh seeding, or
    /// a denial if the underlying file no longer exists.
    pub async fn evict(&self, reason: &'static str) {
        let _ = self.inbox.send(SessionMsg::Evict { reason }).await;
    }

    /// Subscribe to this session's update stream. Each `apply_update`
    /// re-broadcasts its raw bytes to every live receiver; the WS
    /// handler wraps each broadcast in a `0x01` binary frame and
    /// forwards it to its socket. Callers must poll the receiver
    /// continuously — a receiver that falls `broadcast_capacity`
    /// updates behind starts returning `RecvError::Lagged`; the
    /// forwarder recovers by tearing down the socket, and the client
    /// reconnects and catches up via sync-step-1.
    pub async fn subscribe_updates(
        &self,
    ) -> Result<broadcast::Receiver<CollabBroadcast>, CollabError> {
        let (tx, rx) = oneshot::channel();
        self.inbox
            .send(SessionMsg::SubscribeUpdates { reply: tx })
            .await
            .map_err(|_| CollabError::SessionGone)?;
        rx.await.map_err(|_| CollabError::SessionGone)
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Actor state — the per-file task's owned mutable state
// ════════════════════════════════════════════════════════════════════════════

/// Well-known Yjs root type name for the doc's text content. Kept
/// stable across the codebase — clients must use the exact same key
/// or their `Y.Text` handle will point at a different (empty) type.
const ROOT_TEXT_NAME: &str = "content";

/// Beyond this, doubling buys nothing and only delays recovery once the backend
/// comes back.
const MAX_FLUSH_BACKOFF: Duration = Duration::from_secs(300);

/// Exponential backoff before the next flush attempt, derived from the tick
/// interval and capped at [`MAX_FLUSH_BACKOFF`].
///
/// Capped rather than unbounded because this must never become "give up": the
/// document is still accepting keystrokes that exist only in memory, so the write
/// has to keep being retried until it succeeds or the actor is evicted. The cap
/// bounds how stale the on-disk copy stays after the backend recovers.
///
/// A free function so it is testable without building an `ActorState` — it is
/// pure arithmetic over two inputs and never needed `self`.
fn flush_backoff(tick: Duration, failures: u32) -> Duration {
    // Shift is clamped well below `u32::BITS`: at tick = 1 s, 2^9 already exceeds
    // the cap, and an unclamped shift would be undefined behaviour territory once
    // a long outage pushed the count past 31.
    let factor = 1u32 << failures.min(9);
    (tick * factor).min(MAX_FLUSH_BACKOFF)
}

struct ActorState {
    file_id: Uuid,
    doc: Doc,
    /// Blob hash this actor believes the file row points at: observed
    /// at attach, then replaced with each successful flush's return.
    ///
    /// Passed as the flush's `expected_blob_hash`, which makes the
    /// write a compare-and-swap. `None` means the baseline could not
    /// be established, and the flush falls back to writing blind
    /// rather than refusing to save.
    last_known_blob_hash: Option<String>,
    attached: HashSet<SocketId>,
    updates_since_snapshot: i32,
    limits: CollabLimits,
    repo: Arc<dyn DocSessionRepository>,
    /// Fan-out channel for applied updates. Kept alive by the actor for
    /// the actor's lifetime; each successful `apply_update` publishes
    /// the raw update bytes here. `SubscribeUpdates` messages hand out
    /// fresh receivers on demand. Publishing to a channel with zero
    /// live receivers is not an error (`broadcast::Sender::send` just
    /// returns `Err(SendError)` which we silently drop) — the CRDT
    /// state stays authoritative on the server regardless of whether
    /// anyone is listening.
    outbox: broadcast::Sender<CollabBroadcast>,
    /// Flush-to-blob writer. Called by the debouncer with the last
    /// human writer's `caller_id` — that stamps §14 provenance on the
    /// underlying `update_file_content_with_blob` call.
    writer: Arc<dyn DocContentWriter>,
    /// The most recent human whose UPDATE frame reached
    /// `apply_update`. `None` until the first `0x01` is applied. Used
    /// as the flush's `caller_id` — the last actual editor gets the
    /// audit / recent-items credit. Grant revocation between write
    /// and flush is out of scope: the update already went into the
    /// CRDT under authorization at write time.
    last_writer_id: Option<Uuid>,
    /// `Instant` at which the doc went from clean to dirty. `Some`
    /// while unflushed edits exist; cleared to `None` on successful
    /// flush. Bounds the "how long since the FIRST dirty edit"
    /// deadline via `limits.debounce_max`.
    first_dirty_at: Option<Instant>,
    /// `Instant` of the most recent `apply_update`. `Some` while
    /// unflushed edits exist; cleared to `None` on successful flush.
    /// Bounds the "how quiet has the doc been" deadline via
    /// `limits.debounce_idle`.
    last_dirty_at: Option<Instant>,
    /// Consecutive non-terminal flush failures. Reset to 0 by any successful
    /// flush, including a no-op one — if the write path is healthy enough to
    /// short-circuit, it is healthy.
    flush_failures: u32,
    /// Earliest `Instant` at which another flush may be attempted.
    ///
    /// The retry budget that was missing: `RetryBlobBackend`'s three attempts are
    /// per CALL, so without this the next tick simply started a fresh budget and a
    /// sustained outage retried forever at tick cadence.
    flush_retry_not_before: Option<Instant>,
    /// In-memory mirror of `collab.doc_sessions.last_flushed_content_hash`
    /// — the content hash of the last successful blob write. Used to
    /// short-circuit no-op flushes (CRDT text unchanged since the
    /// previous materialisation). Loaded from the row on attach;
    /// stamped after each successful flush.
    last_flushed_content_hash: Option<String>,
    /// Running estimate of the encoded doc size in bytes. Compared
    /// against [`CollabLimits::max_doc_bytes`] before each apply to
    /// refuse updates that would push the doc over the cap.
    ///
    /// Conservative over-estimate — sums each applied update's raw
    /// bytes (which the CRDT can internally compress on snapshot).
    /// Reset to the real compacted size after every `snapshot()` so
    /// long-running sessions self-correct.
    doc_bytes: usize,
}

/// What a new actor starts from, see [`CollabSessionService::session_start`].
struct SessionStart {
    source: SessionSource,
    /// Precondition of the first flush.
    baseline_blob_hash: Option<String>,
    /// The saved text is not in the file yet. Holds the attaching user when
    /// they may write.
    unsaved_by: Option<Uuid>,
}

enum SessionSource {
    Saved(StoredDocSession),
    File(Vec<u8>),
}

fn doc_from_state(state: &[u8]) -> Result<Doc, CollabError> {
    let doc = Doc::new();
    let update =
        Update::decode_v1(state).map_err(|e| CollabError::BadUpdate(format!("load state: {e}")))?;
    doc.transact_mut()
        .apply_update(update)
        .map_err(|e| CollabError::BadUpdate(format!("apply loaded state: {e}")))?;
    Ok(doc)
}

fn doc_text(doc: &Doc) -> String {
    let text_ref = doc.get_or_insert_text(ROOT_TEXT_NAME);
    text_ref.get_string(&doc.transact())
}

/// Is the text of a saved session known to be in the file it belongs to?
fn is_flushed(row: &StoredDocSession, text: &str) -> bool {
    row.last_flushed_content_hash == Some(text_hash(text))
}

fn text_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

impl ActorState {
    /// Restore the saved session, or start a new document from the file text
    /// and save it so the next attach finds it.
    async fn load_or_seed(
        file_id: Uuid,
        repo: Arc<dyn DocSessionRepository>,
        writer: Arc<dyn DocContentWriter>,
        start: SessionStart,
        limits: CollabLimits,
    ) -> Result<Self, CollabError> {
        let SessionStart {
            source,
            baseline_blob_hash,
            unsaved_by,
        } = start;
        let (doc, updates_since_snapshot, last_flushed_content_hash) = match source {
            SessionSource::Saved(row) => (
                doc_from_state(&row.state)?,
                row.updates_since_snapshot,
                row.last_flushed_content_hash,
            ),
            SessionSource::File(content) => {
                // Empty content for a brand-new file reads as an empty
                // document, which is correct.
                let content_hash = blake3::hash(&content).to_hex().to_string();
                let text = String::from_utf8(content).map_err(|e| {
                    CollabError::Storage(DomainError::new(
                        ErrorKind::InvalidInput,
                        "collab",
                        format!("seed content is not valid UTF-8: {e}"),
                    ))
                })?;
                let doc = Doc::new();
                {
                    let text_ref = doc.get_or_insert_text(ROOT_TEXT_NAME);
                    let mut txn = doc.transact_mut();
                    text_ref.insert(&mut txn, 0, &text);
                }
                let snapshot = doc
                    .transact()
                    .encode_state_as_update_v1(&StateVector::default());
                let sv = doc.transact().state_vector().encode_v1();
                let blob_hash = baseline_blob_hash.as_deref();
                repo.save_snapshot(file_id, &snapshot, &sv, blob_hash)
                    .await?;
                repo.record_flush(file_id, &content_hash, blob_hash).await?;
                (doc, 0, Some(content_hash))
            }
        };
        let (outbox, _) = broadcast::channel(limits.broadcast_capacity);
        // Seed the `doc_bytes` running estimate from the compacted
        // state — whether we just loaded a snapshot from the repo or
        // seeded fresh from the blob, the encoded state's length is
        // the current doc size.
        let doc_bytes = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default())
            .len();
        // Let the debouncer finish the flush.
        let dirty_since = unsaved_by.map(|_| Instant::now());
        Ok(Self {
            file_id,
            doc,
            last_known_blob_hash: baseline_blob_hash,
            attached: HashSet::new(),
            updates_since_snapshot,
            limits,
            repo,
            outbox,
            writer,
            last_writer_id: unsaved_by,
            first_dirty_at: dirty_since,
            last_dirty_at: dirty_since,
            flush_failures: 0,
            flush_retry_not_before: None,
            last_flushed_content_hash,
            doc_bytes,
        })
    }

    fn text(&self) -> String {
        doc_text(&self.doc)
    }

    /// The file changed while this session held unsaved text. The text is put
    /// aside first, then the clients are told.
    async fn end_in_conflict(&mut self) {
        let text = doc_text(&self.doc);
        let kept = self
            .repo
            .keep_unsaved_text(self.file_id, &text_hash(&text), &text)
            .await;
        // Without the row the next open starts from the file. If the text could
        // not be put aside, the row has to carry it.
        let result = match kept {
            Ok(()) => self.repo.delete(self.file_id).await.map_err(Into::into),
            Err(e) => {
                let _ = self.snapshot().await;
                Err(CollabError::from(e))
            }
        };
        if let Err(e) = result {
            tracing::warn!(
                target: "oxicloud::collab",
                file_id = %self.file_id,
                error = %e,
                "unsaved collab text not put aside cleanly; the next open tries again",
            );
        }
        tracing::warn!(
            target: "audit",
            event = "collab.session_conflicted",
            reason = "external_write_conflict",
            file_id = %self.file_id,
            attached_sockets = self.attached.len(),
            "👮🏻‍♂️ collab session ended with unflushed edits: file changed outside the session",
        );
        let _ = self
            .outbox
            .send((INTERNAL_KIND_EVICTED, CONFLICT_REASON.as_bytes().to_vec()));
    }

    /// Apply an incoming Yjs update. Errors on malformed bytes; a
    /// successful apply bumps the update counter and MAY trigger a
    /// snapshot compaction. After a successful apply, the raw update
    /// bytes are broadcast on `outbox` so every subscribed WS forwarder
    /// can push them to its socket — this is the fan-out path.
    /// `send` errors when no receivers are live; that's expected on a
    /// solo session and silently dropped, since the authoritative
    /// state is already on the actor's `Doc`.
    ///
    /// Also arms the debouncer: `caller_id` is remembered as
    /// `last_writer_id` for the eventual flush, and the dirty
    /// timestamps advance so the tick branch of `run_actor` can decide
    /// whether the idle / max thresholds have been crossed.
    async fn apply_update(&mut self, caller_id: Uuid, bytes: Vec<u8>) -> Result<(), CollabError> {
        // Doc-size cap. `doc_bytes` is a running over-estimate that
        // gets reset to the compacted size after every snapshot, so
        // the check is conservative rather than paranoid. Reject
        // BEFORE apply so the offending update never enters the CRDT
        // — Yjs has no rollback in `yrs`, and applying-then-refusing
        // would leave the doc permanently over the cap.
        if self.doc_bytes.saturating_add(bytes.len()) > self.limits.max_doc_bytes {
            return Err(CollabError::DocTooLarge {
                file_id: self.file_id,
                limit_bytes: self.limits.max_doc_bytes,
            });
        }
        let update = Update::decode_v1(&bytes)
            .map_err(|e| CollabError::BadUpdate(format!("decode: {e}")))?;
        {
            let mut txn = self.doc.transact_mut();
            txn.apply_update(update)
                .map_err(|e| CollabError::BadUpdate(format!("apply: {e}")))?;
        }
        // Advance the running estimate now that the apply committed.
        // The next snapshot will recompute this to the compacted size,
        // so growth stays bounded by real doc size, not by the sum of
        // historical updates.
        self.doc_bytes = self.doc_bytes.saturating_add(bytes.len());
        // Debouncer bookkeeping. `first_dirty_at` sticks on the FIRST
        // update after a clean state; `last_dirty_at` advances on
        // every update. Together they drive the tick-branch decision.
        // Before anything that can fail: the text is in the doc now.
        let now = Instant::now();
        if self.first_dirty_at.is_none() {
            self.first_dirty_at = Some(now);
        }
        self.last_dirty_at = Some(now);
        self.last_writer_id = Some(caller_id);
        self.repo.touch_after_update(self.file_id).await?;
        self.updates_since_snapshot += 1;
        if self.updates_since_snapshot >= self.limits.snapshot_after_updates {
            self.snapshot().await?;
        }
        let _ = self.outbox.send((
            crate::application::services::collab_wire::kind::UPDATE,
            bytes,
        ));
        Ok(())
    }

    /// Fan out an awareness (presence) blob to other subscribers.
    /// Unlike [`Self::apply_update`], the actor's `Doc` is untouched
    /// — awareness is transient state (cursor position, user handle,
    /// colour). The debouncer isn't armed either; a cursor bump
    /// shouldn't extend the flush deadline. Publishing to a channel
    /// with zero live receivers is not an error (`Err(SendError)`
    /// silently dropped) — solo sessions never see their own
    /// awareness back, which is fine.
    fn broadcast_awareness(&self, bytes: Vec<u8>) {
        let _ = self.outbox.send((
            crate::application::services::collab_wire::kind::AWARENESS,
            bytes,
        ));
    }

    /// Serialise the current doc as one update-blob + state-vector and
    /// persist. Resets `updates_since_snapshot` to 0. Called
    /// automatically when the update counter hits threshold; also
    /// exposed to callers for graceful shutdown and tests.
    async fn snapshot(&mut self) -> Result<(), CollabError> {
        let snapshot = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let sv = self.doc.transact().state_vector().encode_v1();
        // Reset the running size estimate to the compacted doc's
        // real encoded length. `doc_bytes` was inflating with each
        // apply's raw bytes; the CRDT internally deduplicates on
        // snapshot so the compacted state is (usually much) smaller.
        // Keeps the cap check anchored to reality on long sessions.
        self.doc_bytes = snapshot.len();
        self.repo
            .save_snapshot(
                self.file_id,
                &snapshot,
                &sv,
                self.last_known_blob_hash.as_deref(),
            )
            .await?;
        self.updates_since_snapshot = 0;
        Ok(())
    }

    /// Yjs sync-step-1 handler: given the client's state vector, encode
    /// the diff that brings the client up to date. Read-only on the
    /// server doc — no persistence side-effects.
    fn sync_step_1(&self, client_sv_bytes: &[u8]) -> Result<Vec<u8>, CollabError> {
        let sv = StateVector::decode_v1(client_sv_bytes)
            .map_err(|e| CollabError::BadUpdate(format!("state-vector decode: {e}")))?;
        let txn = self.doc.transact();
        let ours = txn.state_vector();
        // Clients of the same document share at least the author of its seed.
        // A file that started empty has none: then this can be wrong, and
        // costs the client a copy, not its text.
        if !sv.is_empty() && !sv.iter().any(|(c, _)| ours.contains_client(c)) {
            return Err(CollabError::OtherDocument);
        }
        Ok(txn.encode_state_as_update_v1(&sv))
    }

    /// Return `true` when the debouncer's tick branch should fire a
    /// flush. Two conditions, either is enough:
    ///
    ///   * `now - last_dirty_at ≥ debounce_idle` — the doc has been
    ///     quiet long enough (idle threshold).
    ///   * `now - first_dirty_at ≥ debounce_max` — the doc has been
    ///     continuously dirty long enough (max age; bounds staleness
    ///     for non-collab consumers on a doc that never quiets down).
    ///
    /// A clean doc (`first_dirty_at.is_none()`) is never due.
    /// A doc in flush-failure backoff is not due until the backoff elapses,
    /// whatever the debounce thresholds say.
    ///
    /// Without this the retry budget RESETS every tick. `RetryBlobBackend` is
    /// correct inside one call — 3 attempts, 100→200→400 ms — but that budget is
    /// per call, and nothing above it decayed: when the three were exhausted this
    /// branch logged "will retry on next tick" and the next tick started a fresh
    /// budget from 100 ms. A sustained outage therefore had a dirty document
    /// retrying forever at tick cadence, three connection attempts a time, which
    /// reads in the logs as *accelerating* rather than backing off — the symptom
    /// observed during a deliberate network-outage test.
    fn flush_due(&self, now: Instant) -> bool {
        if matches!(self.flush_retry_not_before, Some(t) if now < t) {
            return false;
        }
        let (Some(first), Some(last)) = (self.first_dirty_at, self.last_dirty_at) else {
            return false;
        };
        now.duration_since(last) >= self.limits.debounce_idle
            || now.duration_since(first) >= self.limits.debounce_max
    }

    /// [`flush_backoff`] for this actor's tick interval.
    fn flush_backoff(&self, failures: u32) -> Duration {
        flush_backoff(self.limits.debounce_tick, failures)
    }

    /// Flush the CRDT text to the file's blob. Idempotent: a call with
    /// unchanged CRDT text since the last flush is a no-op. Returns
    /// `Ok(true)` if a write actually happened, `Ok(false)` if the
    /// hash matched and the call short-circuited.
    ///
    /// **Sequence** (mirrors `docs/plan/markdown-collab.md § Backend
    /// step 4`):
    ///   1. Force a snapshot so any in-memory-only updates hit
    ///      `collab.doc_sessions.state` BEFORE the blob write. Prevents
    ///      "blob newer than persisted CRDT" on a crash between step 3
    ///      and the next snapshot tick.
    ///   2. Extract `Y.Text` UTF-8 bytes. Compute BLAKE3 (via the dedup
    ///      pipeline inside the writer — no separate hash here).
    ///   3. Short-circuit if the CRDT text matches
    ///      `last_flushed_content_hash` (idempotency guard for the
    ///      "same content, timer fired anyway" case).
    ///   4. Delegate to `self.writer.write_content(caller_id, file_id,
    ///      bytes)` — the writer ingests via dedup, swaps the file's
    ///      blob, invalidates the content cache, fires the lifecycle
    ///      hook. Returns the new content hash.
    ///   5. Stamp `last_flushed_content_hash` (both in the DB via
    ///      `repo.record_flush` and in memory) so the next tick's
    ///      short-circuit works. Reset dirty timestamps.
    async fn flush_to_blob(&mut self) -> Result<bool, CollabError> {
        // Nothing to flush if nobody's written since attach — the
        // blob already matches the seed content.
        let Some(caller_id) = self.last_writer_id else {
            return Ok(false);
        };

        // 1. Force snapshot so CRDT state is durable before we touch
        //    the blob. Cheap when there's nothing new to snapshot.
        self.snapshot().await?;

        // 2. Extract text.
        let text = self.text();
        let bytes = text.into_bytes();

        // 3. Idempotency short-circuit. We compute the hash the same
        //    way the dedup pipeline would (BLAKE3 of the whole
        //    stream) via a peek at the dedup service — but that
        //    would double the cost. Simpler: compute BLAKE3 here and
        //    compare. If the writer's internal hashing disagrees
        //    with ours, dedup will still ref-count correctly; the
        //    only cost is a stale short-circuit-miss. Same tool the
        //    upload path uses (blake3 crate).
        let content_hash = blake3::hash(&bytes).to_hex().to_string();
        if self.last_flushed_content_hash.as_deref() == Some(content_hash.as_str()) {
            // Unchanged since last flush. Reset the debounce clock so
            // we don't re-tick on the same clean state.
            self.first_dirty_at = None;
            self.last_dirty_at = None;
            return Ok(false);
        }

        // 4. Delegate the blob write. The writer's returned hash may
        //    differ from `content_hash` (raw BLAKE3 of the text) —
        //    for a chunked file it's the manifest hash, not the raw
        //    content hash. We use OUR content_hash as the
        //    short-circuit key so the compare on next tick stays
        //    consistent regardless of chunking geometry; the writer's
        //    return is verified but not tracked.
        //    `last_known_blob_hash` rides along as the precondition:
        //    the swap lands only if the row still points at the blob
        //    this CRDT was derived from.
        let writer_hash = match self
            .writer
            .write_content(
                caller_id,
                self.file_id,
                bytes,
                self.last_known_blob_hash.clone(),
            )
            .await
        {
            Ok(h) => h,
            Err(e) if e.kind == ErrorKind::PreconditionFailed => {
                // Somebody wrote this file from outside the session —
                // WebDAV PUT, WOPI, a re-upload — after we seeded. The
                // blob on disk is NOT what our CRDT was derived from,
                // so writing our text would destroy their content
                // wholesale. Refuse, and leave the row exactly as the
                // external writer left it.
                //
                // Deliberately NOT retried with a refreshed baseline:
                // that is just the blind overwrite again, one round
                // trip later. `CollabEvictLifecycleHook` is already in
                // flight for this same write and will tear the session
                // down; every client then re-attaches and re-seeds
                // from the new blob.
                //
                // The dirty marks are left standing on purpose. They
                // are the record that this actor holds unflushed text,
                // and clearing them here would let the session go on
                // looking clean while its edits exist nowhere but RAM.
                tracing::warn!(
                    target: "audit",
                    event = "collab.flush_conflict",
                    reason = "external_write",
                    caller_id = %caller_id,
                    file_id = %self.file_id,
                    expected_blob_hash = ?self.last_known_blob_hash,
                    "👮🏻‍♂️ collab flush refused: file changed outside the session; not overwriting",
                );
                return Err(CollabError::Storage(e));
            }
            Err(e) => return Err(CollabError::Storage(e)),
        };

        // Carry the new blob hash forward as the next flush's
        // precondition, keeping the compare-and-swap chain unbroken.
        // Distinct from `content_hash` below: for a chunked file this
        // is the manifest hash, and it is what the file row actually
        // stores, so it is the only value a CAS can be built on.
        self.last_known_blob_hash = Some(writer_hash);

        // 5. Stamp DB + in-memory mirror WITH `content_hash` (the
        //    raw BLAKE3 of the text we just wrote). This matches
        //    what `last_flushed_content_hash` is designed to hold
        //    per the migration comment: "content hash of the last
        //    successful flush-to-blob write." Order matters: DB
        //    first, so a crash between DB stamp and in-memory update
        //    loses only the short-circuit optimisation on next boot.
        self.repo
            .record_flush(
                self.file_id,
                &content_hash,
                self.last_known_blob_hash.as_deref(),
            )
            .await?;
        self.last_flushed_content_hash = Some(content_hash);
        self.first_dirty_at = None;
        self.last_dirty_at = None;
        Ok(true)
    }
}

/// Run one session actor's message loop until every sender drops OR
/// a `Shutdown` message arrives. Called by [`CollabSessionService`]'s
/// spawn helper. Errors on messages surface via each message's own
/// reply channel — the loop itself doesn't propagate them.
///
/// The loop `select!`s over three sources:
///   * `inbox.recv()` — the primary event source (attach, apply,
///     sync, subscribe, shutdown).
///   * `tick.tick()` — the debouncer heartbeat (default 1 s,
///     configurable via `CollabLimits::debounce_tick`). On every
///     tick we check `state.flush_due(now)` and self-invoke
///     `flush_to_blob()` inline when it returns true. Inline (not
///     via a self-message) so the flush observes the current state
///     and no ApplyUpdate can interleave between the "due" check
///     and the flush proper.
///   * (implicit) shutdown — a `Shutdown` message OR the last
///     sender dropping breaks the loop cleanly.
async fn run_actor(mut state: ActorState, mut inbox: mpsc::Receiver<SessionMsg>) {
    let mut tick = tokio::time::interval(state.limits.debounce_tick);
    // Coalesce backlog if the runtime pauses under heavy load rather
    // than firing a burst of catch-up ticks when it recovers.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Discard the immediate first tick — the actor just spawned; a
    // freshly-seeded doc has no dirty bytes and would no-op anyway,
    // but the extra tick would waste a syscall on every actor birth.
    tick.tick().await;

    loop {
        tokio::select! {
            // biased: process control-plane messages before the tick
            // branch. A burst of applies + one flush deadline should
            // apply all updates first, then flush the accumulated
            // state — not flush mid-burst and re-arm.
            biased;

            msg = inbox.recv() => {
                let Some(msg) = msg else { break };
                match msg {
                    SessionMsg::AttachSocket { socket_id, reply } => {
                        state.attached.insert(socket_id);
                        let _ = reply.send(());
                    }
                    SessionMsg::DetachSocket {
                        socket_id,
                        remaining_sockets,
                    } => {
                        state.attached.remove(&socket_id);
                        let _ = remaining_sockets.send(state.attached.len());
                    }
                    SessionMsg::ApplyUpdate { caller_id, bytes, reply } => {
                        let result = state.apply_update(caller_id, bytes).await;
                        let _ = reply.send(result);
                    }
                    SessionMsg::ApplyAwareness { bytes, reply } => {
                        state.broadcast_awareness(bytes);
                        let _ = reply.send(());
                    }
                    SessionMsg::GetText { reply } => {
                        let _ = reply.send(state.text());
                    }
                    SessionMsg::EndIfUnwatched { reply } => {
                        // Dirty = an update came in after the sweep's flush.
                        let end = state.outbox.receiver_count() == 0
                            && state.first_dirty_at.is_none();
                        let _ = reply.send(end);
                        if end {
                            break;
                        }
                    }
                    SessionMsg::Snapshot { reply } => {
                        let _ = reply.send(state.snapshot().await);
                    }
                    SessionMsg::SyncStep1 {
                        client_state_vector,
                        reply,
                    } => {
                        let _ = reply.send(state.sync_step_1(&client_state_vector));
                    }
                    SessionMsg::SubscribeUpdates { reply } => {
                        // Hand out a fresh receiver on the actor's outbox.
                        // `broadcast::Sender::subscribe` produces a NEW receiver
                        // that only sees updates from this point forward —
                        // catch-up is Yjs's problem, not the broadcast
                        // channel's (clients issue sync-step-1 on attach).
                        let _ = reply.send(state.outbox.subscribe());
                    }
                    SessionMsg::FlushToBlob { reply } => {
                        let result = state.flush_to_blob().await;
                        let _ = reply.send(result);
                    }
                    SessionMsg::Evict { reason } => {
                        // Up to `debounce_max` of typing is not in the file yet.
                        if reason == "external_write" && state.first_dirty_at.is_some() {
                            state.end_in_conflict().await;
                            break;
                        }
                        // Best-effort broadcast — solo sessions (no
                        // live receivers) return `Err(SendError)` which
                        // is fine: nobody to notify. The kind byte is
                        // deliberately server-only ([`INTERNAL_KIND_EVICTED`]);
                        // the WS forwarder catches it and synthesizes
                        // an `rt.revoked` text frame rather than
                        // forwarding a bogus binary kind to clients.
                        let _ = state.outbox.send((
                            INTERNAL_KIND_EVICTED,
                            reason.as_bytes().to_vec(),
                        ));
                        break;
                    }
                    SessionMsg::Shutdown => break,
                }
            }

            _ = tick.tick() => {
                if state.flush_due(Instant::now()) {
                    // Fire-and-log. A flush failure (blob write blip,
                    // DB unavailability) leaves dirty_at set so the
                    // NEXT tick retries — no data loss, just deferred
                    // materialization. The audit line goes to the
                    // `oxicloud::collab` target so operators can spot
                    // sustained failures without an audit-channel
                    // false positive on every tick.
                    let flush_result = state.flush_to_blob().await;
                    if flush_result.is_ok() {
                        // Clear the backoff on ANY success, including a no-op
                        // short-circuit: if the path is healthy enough to compare
                        // hashes, it is healthy.
                        state.flush_failures = 0;
                        state.flush_retry_not_before = None;
                    }
                    if let Err(e) = flush_result {
                        // Non-recoverable classes shut the actor down
                        // rather than retry forever. Today the main
                        // one is "file row disappeared" — the DELETE
                        // cascade dropped `collab.doc_sessions` while
                        // this actor kept editing in-memory. The plan
                        // eviction path (AuthzChanged file-scoped) will
                        // pre-empt this once wired; until then, a
                        // NotFound stops the retry loop cleanly.
                        let terminal = matches!(
                            &e,
                            CollabError::Storage(de) if de.kind == crate::common::errors::ErrorKind::NotFound
                        );
                        // An external write replaced the blob. Our text
                        // can NEVER reach this file now — the baseline
                        // will not match again for the life of this
                        // actor, so every later tick would fail
                        // identically while the doc keeps accepting
                        // keystrokes it cannot persist.
                        //
                        // Stop immediately and say why. `flush_due`
                        // only fires on a dirty doc, so reaching here
                        // always means there IS unsaved work — which is
                        // exactly what separates this from the plain
                        // `external_write` eviction the lifecycle hook
                        // raises. Clients seeing this reason must
                        // preserve their buffer before re-attaching.
                        if matches!(
                            &e,
                            CollabError::Storage(de) if de.kind == crate::common::errors::ErrorKind::PreconditionFailed
                        ) {
                            state.end_in_conflict().await;
                            break;
                        }
                        // Arm the backoff before logging, so the log can state the
                        // real delay instead of the misleading "next tick".
                        let retry_in = if terminal {
                            Duration::ZERO
                        } else {
                            state.flush_failures = state.flush_failures.saturating_add(1);
                            let delay = state.flush_backoff(state.flush_failures);
                            state.flush_retry_not_before = Some(Instant::now() + delay);
                            delay
                        };
                        tracing::warn!(
                            target: "oxicloud::collab",
                            file_id = %state.file_id,
                            error = %e,
                            terminal,
                            consecutive_failures = state.flush_failures,
                            retry_in_secs = retry_in.as_secs(),
                            "🧵 debounced flush failed{}",
                            if terminal {
                                " (terminal — shutting actor down)".to_string()
                            } else {
                                format!("; retrying in {}s", retry_in.as_secs())
                            },
                        );
                        if terminal {
                            break;
                        }
                    }
                }
            }
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Service registry
// ════════════════════════════════════════════════════════════════════════════

/// Registry of live per-file collab actors. Held in `AppState` when
/// the collab feature is enabled; each `attach_file` call either
/// returns an existing actor or spawns a fresh one seeded from the
/// blob.
pub struct CollabSessionService {
    sessions: DashMap<Uuid, CollabSession>,
    repo: Arc<dyn DocSessionRepository>,
    reader: Arc<dyn DocContentReader>,
    #[allow(dead_code)] // C7 wires flush-to-blob
    writer: Arc<dyn DocContentWriter>,
    /// Per-frame AuthZ gate — `handle_binary_frame` calls
    /// `authz.require(caller, file_id, <perm>)` before applying
    /// UPDATE frames (Update permission) or replying to SYNC frames
    /// (Read permission). The concrete engine has its own decision
    /// cache, so this stays O(1) per keystroke after the first check
    /// per (caller, file) pair; no per-service cache needed.
    authz: Arc<dyn CollabAuthzGate>,
    limits: CollabLimits,
    /// Serialises starting and dropping a session per file. Striped, so there
    /// is nothing to clean up; two files on one stripe wait for each other.
    attach_locks: [tokio::sync::Mutex<()>; ATTACH_LOCKS],
}

const ATTACH_LOCKS: usize = 64;

/// A file of exactly `max_doc_bytes` encodes to slightly more than that; it
/// must reopen from its own snapshot.
const STATE_FRAMING_SLACK: usize = 1024;

/// Collect `stream` into memory, or `None` as soon as it exceeds `max_bytes`.
pub(crate) async fn collect_capped<E>(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, E>>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, E> {
    use futures::StreamExt;
    let mut stream = std::pin::pin!(stream);
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if out.len() + chunk.len() > max_bytes {
            return Ok(None);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Some(out))
}

impl CollabSessionService {
    pub fn new(
        repo: Arc<dyn DocSessionRepository>,
        reader: Arc<dyn DocContentReader>,
        writer: Arc<dyn DocContentWriter>,
        authz: Arc<dyn CollabAuthzGate>,
        limits: CollabLimits,
    ) -> Self {
        Self {
            sessions: DashMap::new(),
            repo,
            reader,
            writer,
            authz,
            limits,
            attach_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
        }
    }

    /// Return the actor for `file_id`, spawning one if none exists.
    /// The `caller_id` is passed through to `DocContentReader` when
    /// seeding a fresh doc so the read is audited as "collab on
    /// behalf of user X".
    pub async fn attach_file(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<CollabSession, CollabError> {
        // Read is required to attach AT ALL, because this is the chokepoint
        // every collab path funnels through and the only place that can
        // make the guarantee hold for a door nobody has written yet.
        //
        // Not redundant with the per-frame checks in `handle_binary_frame`:
        // those answer "may this caller send a frame of this KIND" (Update
        // for an update, Read for a sync), while this answers "may a
        // session for this file be materialised for this caller at all".
        // The AWARENESS hole was exactly that gap — the frame-kind question
        // was unasked on one arm, and nothing underneath re-asked it.
        //
        // The fast path below makes the gate load-bearing rather than
        // decorative: it hands back a LIVE session handle without reading
        // the file, so an ungated call needed no seed path to leak. An
        // ungated caller could take the handle of a session someone else
        // legitimately opened.
        self.require_perm(caller_id, file_id, Permission::Read, "read")
            .await?;
        // Fast path: session already spawned — clone the handle.
        // One whose actor has ended (a conflict) is replaced below.
        if let Some(existing) = self.sessions.get(&file_id)
            && !existing.inbox.is_closed()
        {
            return Ok(existing.clone());
        }
        // Slow path: one caller at a time per file. Two at once each started
        // their own document, and only one of them was kept.
        let _loading = self.lock_file(file_id).await;
        if let Some(existing) = self.sessions.get(&file_id)
            && !existing.inbox.is_closed()
        {
            return Ok(existing.clone());
        }
        let start = self.session_start(caller_id, file_id).await?;
        let state = ActorState::load_or_seed(
            file_id,
            self.repo.clone(),
            self.writer.clone(),
            start,
            self.limits,
        )
        .await?;
        let (tx, rx) = mpsc::channel::<SessionMsg>(64);
        tokio::spawn(run_actor(state, rx));
        let session = CollabSession { inbox: tx };
        // Under the lock: whatever is there has ended.
        self.sessions.insert(file_id, session.clone());
        Ok(session)
    }

    /// Held while a session starts and while the sweep drops its row.
    async fn lock_file(&self, file_id: Uuid) -> tokio::sync::MutexGuard<'_, ()> {
        self.attach_locks[file_id.as_bytes()[15] as usize % ATTACH_LOCKS]
            .lock()
            .await
    }

    /// Decide between the saved session and the file. The saved one counts only
    /// while the file still is what it was derived from: any other writer may
    /// have replaced the content, with or without telling us.
    async fn session_start(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<SessionStart, CollabError> {
        // The hash BEFORE the content. A write in between then fails the first
        // flush; read the other way round, that flush would overwrite it.
        // Not knowing the hash is an error: every later flush relies on it.
        let current = self.reader.current_blob_hash(caller_id, file_id).await?;
        let start = |source, baseline_blob_hash| SessionStart {
            source,
            baseline_blob_hash,
            unsaved_by: None,
        };

        let Some(row) = self.repo.load(file_id).await? else {
            let content = self.read_file(caller_id, file_id).await?;
            let content = content.ok_or_else(|| self.too_large(file_id))?;
            return Ok(start(SessionSource::File(content), current));
        };
        let text = doc_text(&doc_from_state(&row.state)?);
        let flushed = is_flushed(&row, &text);
        // From before the limit was applied or lowered. The size of the file
        // decides then, not that of its editing history.
        let oversized = row.state.len() > self.limits.max_doc_bytes + STATE_FRAMING_SLACK;
        // Unsaved text still opens, so that it reaches the file.
        if row.blob_hash.is_some() && row.blob_hash == current && !(flushed && oversized) {
            // A crash before the flush: finish it, or the file keeps the old
            // text until somebody types.
            let unsaved_by = if flushed {
                None
            } else {
                self.may_write(caller_id, file_id).await
            };
            return Ok(SessionStart {
                source: SessionSource::Saved(row),
                baseline_blob_hash: current,
                unsaved_by,
            });
        }

        // Another blob, a row from before `blob_hash` existed, or too much history.
        let content = self.read_file(caller_id, file_id).await?;
        let in_file = content.as_deref() == Some(text.as_bytes());
        if in_file && !oversized {
            // Our own flush, whose record was lost in a crash.
            self.repo
                .record_flush(file_id, &text_hash(&text), current.as_deref())
                .await?;
            return Ok(start(SessionSource::Saved(row), current));
        }
        // Unsaved text AND a changed file: the text waits apart, the file opens
        // as it is now. Before the size check: the text must be offered even
        // when the new file cannot be opened. Without unsaved text the file
        // simply moved on.
        if !flushed && !in_file {
            self.repo
                .keep_unsaved_text(file_id, &text_hash(&text), &text)
                .await?;
        }
        let Some(content) = content else {
            // Nobody replaces the row now. Left behind, it would offer the same
            // text again on every open.
            self.repo.delete(file_id).await?;
            return Err(self.too_large(file_id));
        };
        Ok(start(SessionSource::File(content), current))
    }

    /// `None` when the file is over the limit.
    async fn read_file(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<Option<Vec<u8>>, CollabError> {
        let max = self.limits.max_doc_bytes;
        Ok(self.reader.read_content(caller_id, file_id, max).await?)
    }

    fn too_large(&self, file_id: Uuid) -> CollabError {
        CollabError::DocTooLarge {
            file_id,
            limit_bytes: self.limits.max_doc_bytes,
        }
    }

    async fn may_write(&self, caller_id: Uuid, file_id: Uuid) -> Option<Uuid> {
        self.may_keep_unsaved_text(caller_id, file_id)
            .await
            .then_some(caller_id)
    }

    /// Test / graceful-shutdown helper. Drops the session's handle
    /// from the registry AND signals shutdown; the actor's `run` loop
    /// exits after any in-flight message completes.
    pub async fn shutdown(&self, file_id: Uuid) {
        if let Some((_, session)) = self.sessions.remove(&file_id) {
            session.shutdown().await;
        }
    }

    /// Number of live actors. Test/introspection only.
    pub fn live_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Evict the live collaborative session (if any) attached to
    /// `file_id`, notifying every attached socket via a control
    /// message on the actor's outbox. The WS forwarder translates
    /// that message into an `rt.revoked` JSON frame — the client
    /// sees a distinct terminal state (`SyncState::disconnected`
    /// with the given reason).
    ///
    /// Called from the file-mutation paths that invalidate an
    /// in-memory CRDT view:
    ///
    ///   * **`resource_deleted`** — file is being trashed / permanently
    ///     deleted. Continuing to edit would be pointless, and the
    ///     `collab.doc_sessions` row is about to cascade-delete via
    ///     the FK (see migration `20261029000001`).
    ///   * **`external_write`** — an out-of-band write (WebDAV PUT,
    ///     WOPI overwrite, REST upload replacing the file contents)
    ///     replaced the file's blob under the CRDT's feet; the actor's
    ///     doc is now stale relative to the on-disk truth. Re-attach
    ///     forces a fresh seed. (Wired on a follow-up slice.)
    ///
    /// Safe to call speculatively — a no-op if no session is live.
    /// Idempotent — repeat calls with the same reason drop cleanly.
    pub async fn evict_sessions_for_file(&self, file_id: Uuid, reason: &'static str) {
        let live = self.sessions.get(&file_id).map(|s| s.clone());
        if let Some(session) = live {
            session.evict(reason).await;
            // Registered until it has ended: it may still save unsaved text,
            // and a new session must not have started from the row by then.
            // A deleted file has no new session, and its caller waits for us.
            if reason == "external_write" {
                session.inbox.closed().await;
            }
            self.sessions
                .remove_if(&file_id, |_, s| s.inbox.same_channel(&session.inbox));
            tracing::info!(
                target: "audit",
                event = "collab.session_evicted",
                reason = reason,
                file_id = %file_id,
                "🚫 collab session evicted",
            );
        }
    }

    /// May `caller_id`'s client store the unsaved text of a conflicted session
    /// as a copy? A reader's may not: the text waits for somebody who may write.
    pub async fn may_keep_unsaved_text(&self, caller_id: Uuid, file_id: Uuid) -> bool {
        self.require_perm(caller_id, file_id, Permission::Update, "update")
            .await
            .is_ok()
    }

    /// Text that never reached the file because the file had changed, with its
    /// hash. Stays until [`Self::confirm_unsaved_text_with_perms`].
    pub async fn unsaved_text_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<Option<(String, String)>, DomainError> {
        self.authz
            .require(caller_id, file_id, Permission::Update)
            .await?;
        self.repo.oldest_unsaved_text(file_id).await
    }

    /// The caller has stored exactly the text with this hash elsewhere.
    pub async fn confirm_unsaved_text_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        text_hash: &str,
    ) -> Result<bool, DomainError> {
        self.authz
            .require(caller_id, file_id, Permission::Update)
            .await?;
        self.repo.drop_unsaved_text(file_id, text_hash).await
    }

    /// Idle-GC sweep: reap `collab.doc_sessions` rows whose
    /// `last_activity_at` is older than `older_than`, and drop the
    /// live actor (if any) for each. Called on a schedule by the
    /// `collab_idle_gc` job (see `docs/plan/markdown-collab.md
    /// § Backend step 5`). Returns the number of rows swept.
    ///
    /// A live actor flushes once more and ends, unless somebody has the
    /// document open. The row goes only when its text is in the file, so the
    /// next attach can seed from there. Whatever fails is retried on the next
    /// tick.
    pub async fn gc_stale(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<usize, CollabError> {
        let stale = self.repo.list_stale(older_than, limit).await?;
        let mut count = 0;
        for file_id in stale {
            let _loading = self.lock_file(file_id).await;
            // Step 1: final flush if we have a live actor.
            let live = self.sessions.get(&file_id).map(|s| s.clone());
            if let Some(session) = live.filter(|s| !s.inbox.is_closed()) {
                let flushed = session.flush_to_blob().await;
                if let Err(e) = &flushed {
                    tracing::warn!(
                        target: "oxicloud::collab",
                        file_id = %file_id,
                        error = %e,
                        "🧹 idle-GC: final flush failed; keeping the session",
                    );
                }
                // Idle, but open: a new session would not know the document
                // these clients edit, and what they type next would be lost.
                if flushed.is_err() || !session.end_if_unwatched().await {
                    self.repo.touch_after_update(file_id).await?;
                    continue;
                }
                self.sessions
                    .remove_if(&file_id, |_, s| s.inbox.same_channel(&session.inbox));
            }
            // The row can be the only place unsaved text exists. An unreadable
            // one stays too, and must not stop the sweep.
            if let Some(row) = self.repo.load(file_id).await? {
                let in_file = doc_from_state(&row.state)
                    .map(|doc| is_flushed(&row, &doc_text(&doc)))
                    .unwrap_or(false);
                if !in_file {
                    tracing::warn!(
                        target: "oxicloud::collab",
                        file_id = %file_id,
                        "🧹 idle-GC: session holds text that is not known to be in the file; keeping it",
                    );
                    self.repo.touch_after_update(file_id).await?;
                    continue;
                }
            }
            // Step 2: remove the DB row so the next attach re-seeds
            //         fresh from the blob (which now carries the CRDT text).
            if let Err(e) = self.repo.delete(file_id).await {
                tracing::warn!(
                    target: "oxicloud::collab",
                    file_id = %file_id,
                    error = %e,
                    "🧹 idle-GC: delete failed; will retry on next tick",
                );
            }
            count += 1;
        }
        Ok(count)
    }

    /// Route an incoming binary frame from the WS handler to the right
    /// per-file actor. The caller must have already passed the
    /// subscribe-time `Read` gate on `Topic::Collab(file_id)`; this
    /// method assumes that check succeeded.
    ///
    /// Return value:
    /// - `Ok(Some(reply_frame))` — a frame the caller must send back
    ///   on this socket (sync-step-2 reply to a client's sync-step-1).
    /// - `Ok(None)` — accepted, nothing to reply on this socket.
    ///   For a `0x01` UPDATE the bytes are ALSO broadcast on the
    ///   actor's outbox; every WS forwarder subscribed via
    ///   [`CollabSession::subscribe_updates`] will push the same
    ///   bytes to its socket as a `0x01` frame.
    /// - `Err(CollabError)` — protocol violation or CRDT-apply error;
    ///   the caller closes the socket with a `collab.protocol_violation`
    ///   audit line + WS close 1002.
    ///
    /// **Per-frame AuthZ:**
    /// - `0x01 UPDATE`  → `Permission::Update` (mutates the doc)
    /// - `0x03 SYNC`    → `Permission::Read`   (reveals doc content)
    /// - `0x02 AWARENESS` → NOT gated (presence-only: cursor position,
    ///   user handle, colour — does not leak doc content and does not
    ///   mutate state, so a viewer who cleared the subscribe-time
    ///   Read gate is allowed to show their cursor).
    ///
    /// Read is defensively re-checked on SYNC even though it was
    /// already gated at subscribe time: the WS handler accepts binary
    /// frames without requiring a prior subscribe, so a caller with a
    /// valid JWT but no Read grant could otherwise send SYNC and
    /// receive doc content.
    pub async fn handle_binary_frame(
        &self,
        caller_id: Uuid,
        frame: crate::application::services::collab_wire::BinaryFrame,
    ) -> Result<Option<Vec<u8>>, CollabError> {
        use crate::application::services::collab_wire::kind;
        let file_id = frame.file_id;
        match frame.kind {
            kind::UPDATE => {
                self.require_perm(caller_id, file_id, Permission::Update, "update")
                    .await?;
                let session = self.attach_file(caller_id, file_id).await?;
                session.apply_update(caller_id, frame.payload).await?;
                Ok(None)
            }
            kind::AWARENESS => {
                // Presence-only: not persisted, not applied to the CRDT,
                // and carries no doc bytes. Still gated on Read, because
                // "the subscribe-time gate is sufficient" — what this
                // comment used to say — is false: the WS handler
                // dispatches binary frames with
                // `handle_binary_frame(caller_id, frame)` and never
                // consults the socket's subscription set, so a frame can
                // arrive for a `file_id` the caller never subscribed to
                // and never passed a Read gate on.
                //
                // Without the check, a caller with a valid JWT but no
                // grant could make `attach_file` below seed a session
                // from a file they cannot read, and broadcast their
                // presence into the live sessions of users who can.
                //
                // The sibling arms already do this — `UPDATE` requires
                // `Update`, `SYNC` requires `Read`. This one was the odd
                // one out.
                self.require_perm(caller_id, file_id, Permission::Read, "read")
                    .await?;
                let session = self.attach_file(caller_id, file_id).await?;
                session.apply_awareness(frame.payload).await?;
                Ok(None)
            }
            kind::SYNC => {
                self.require_perm(caller_id, file_id, Permission::Read, "read")
                    .await?;
                let session = self.attach_file(caller_id, file_id).await?;
                // Client → server: sync-step-1 (state vector). Reply
                // with sync-step-2 (diff) bytes; the WS handler wraps
                // them in another 0x03 binary frame.
                let reply_payload = session.sync_step_1(frame.payload).await?;
                Ok(Some(reply_payload))
            }
            other => Err(CollabError::BadUpdate(format!(
                "unknown frame kind 0x{other:02x} (routed past parser?)"
            ))),
        }
    }

    /// Internal AuthZ helper for `handle_binary_frame`. Wraps
    /// `AuthorizationEngine::require` so a denial surfaces as
    /// [`CollabError::AuthzDenied`] rather than the engine's raw
    /// `DomainError`, which the WS handler would otherwise have to
    /// pattern-match on. The engine's own `authz.denied` audit line
    /// fires from inside `require`; the collab-side audit line
    /// (`collab.write_denied` / `collab.read_denied`) fires from the
    /// WS handler on `AuthzDenied`, so both sides of the denial trail
    /// are captured without duplication.
    async fn require_perm(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        permission: Permission,
        label: &'static str,
    ) -> Result<(), CollabError> {
        match self.authz.require(caller_id, file_id, permission).await {
            Ok(()) => Ok(()),
            Err(_) => Err(CollabError::AuthzDenied {
                permission: label,
                file_id,
            }),
        }
    }
}

// Yield helpers for tests + external callers that need to wait for
// the actor to drain a message. `tokio::task::yield_now()` alone
// isn't enough; the actor may be mid-`await` on the repo. This helper
// keeps that intent centralised.
#[allow(dead_code)]
pub(crate) async fn drain_tick() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

// ════════════════════════════════════════════════════════════════════════════
// Tests
// ════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::Utc;
    use std::sync::Mutex;
    use tokio::sync::RwLock;

    // ── Flush backoff ──────────────────────────────────────────────────

    /// The defect this exists for: `RetryBlobBackend`'s budget is per CALL, so
    /// before this the next tick started a fresh one and a sustained outage
    /// retried forever at tick cadence — three connection attempts a second,
    /// which reads as accelerating rather than backing off.
    #[test]
    fn flush_backoff_doubles_then_caps() {
        let tick = Duration::from_secs(1);

        // First failure waits one tick, not zero: retrying immediately is what
        // produced the observed behaviour.
        assert_eq!(flush_backoff(tick, 0), Duration::from_secs(1));
        assert_eq!(flush_backoff(tick, 1), Duration::from_secs(2));
        assert_eq!(flush_backoff(tick, 2), Duration::from_secs(4));
        assert_eq!(flush_backoff(tick, 5), Duration::from_secs(32));

        // Capped, and — the part worth pinning — it STAYS capped rather than
        // growing without bound or wrapping. A doc unsaved through a long outage
        // must still retry promptly once the backend returns.
        assert_eq!(flush_backoff(tick, 9), MAX_FLUSH_BACKOFF);
        assert_eq!(flush_backoff(tick, 50), MAX_FLUSH_BACKOFF);
        assert_eq!(flush_backoff(tick, u32::MAX), MAX_FLUSH_BACKOFF);
    }

    /// A longer tick must not multiply past the cap either — the shift is
    /// clamped on the exponent, so a large tick still has to be bounded by the
    /// `min`, not by the clamp.
    #[test]
    fn flush_backoff_cap_holds_for_a_long_tick() {
        let tick = Duration::from_secs(60);
        assert_eq!(flush_backoff(tick, 0), Duration::from_secs(60));
        assert_eq!(flush_backoff(tick, 2), Duration::from_secs(240));
        assert_eq!(flush_backoff(tick, 3), MAX_FLUSH_BACKOFF);
        assert_eq!(flush_backoff(tick, 9), MAX_FLUSH_BACKOFF);
    }

    // ── In-memory repo stub ────────────────────────────────────────────

    struct MemRepo {
        unsaved: Mutex<Vec<(Uuid, String, String)>>,
        rows: RwLock<std::collections::HashMap<Uuid, StoredDocSession>>,
    }
    impl MemRepo {
        fn new() -> Self {
            Self {
                rows: RwLock::new(Default::default()),
                unsaved: Mutex::default(),
            }
        }
    }
    #[async_trait]
    impl DocSessionRepository for MemRepo {
        async fn keep_unsaved_text(
            &self,
            file_id: Uuid,
            text_hash: &str,
            text: &str,
        ) -> Result<(), DomainError> {
            let mut all = self.unsaved.lock().unwrap();
            if !all.iter().any(|(f, h, _)| *f == file_id && h == text_hash) {
                all.push((file_id, text_hash.into(), text.into()));
            }
            Ok(())
        }
        async fn oldest_unsaved_text(
            &self,
            file_id: Uuid,
        ) -> Result<Option<(String, String)>, DomainError> {
            let all = self.unsaved.lock().unwrap();
            let found = all.iter().find(|(f, ..)| *f == file_id);
            Ok(found.map(|(_, h, t)| (h.clone(), t.clone())))
        }
        async fn drop_unsaved_text(
            &self,
            file_id: Uuid,
            text_hash: &str,
        ) -> Result<bool, DomainError> {
            let mut all = self.unsaved.lock().unwrap();
            let before = all.len();
            all.retain(|(f, h, _)| *f != file_id || h != text_hash);
            Ok(all.len() < before)
        }
        async fn load(&self, file_id: Uuid) -> Result<Option<StoredDocSession>, DomainError> {
            Ok(self.rows.read().await.get(&file_id).cloned())
        }
        async fn save_snapshot<'a>(
            &self,
            file_id: Uuid,
            state: &[u8],
            state_vector: &[u8],
            blob_hash: Option<&'a str>,
        ) -> Result<(), DomainError> {
            let now = Utc::now();
            let mut rows = self.rows.write().await;
            let existing = rows.remove(&file_id);
            rows.insert(
                file_id,
                StoredDocSession {
                    file_id,
                    state: state.to_vec(),
                    state_vector: state_vector.to_vec(),
                    updates_since_snapshot: 0,
                    last_flushed_content_hash: existing
                        .as_ref()
                        .and_then(|r| r.last_flushed_content_hash.clone()),
                    blob_hash: blob_hash.map(Into::into),
                    last_flushed_at: existing.as_ref().and_then(|r| r.last_flushed_at),
                    last_activity_at: now,
                    created_at: existing.map(|r| r.created_at).unwrap_or(now),
                },
            );
            Ok(())
        }
        async fn touch_after_update(&self, file_id: Uuid) -> Result<(), DomainError> {
            let mut rows = self.rows.write().await;
            if let Some(r) = rows.get_mut(&file_id) {
                r.updates_since_snapshot += 1;
                r.last_activity_at = Utc::now();
            }
            Ok(())
        }
        async fn record_flush<'a>(
            &self,
            file_id: Uuid,
            content_hash: &str,
            blob_hash: Option<&'a str>,
        ) -> Result<(), DomainError> {
            let mut rows = self.rows.write().await;
            if let Some(r) = rows.get_mut(&file_id) {
                r.last_flushed_content_hash = Some(content_hash.into());
                r.blob_hash = blob_hash.map(Into::into);
                r.last_flushed_at = Some(Utc::now());
            }
            Ok(())
        }
        async fn delete(&self, file_id: Uuid) -> Result<(), DomainError> {
            self.rows.write().await.remove(&file_id);
            Ok(())
        }
        async fn list_stale(
            &self,
            older_than: chrono::DateTime<chrono::Utc>,
            limit: i64,
        ) -> Result<Vec<Uuid>, DomainError> {
            let rows = self.rows.read().await;
            let mut stale: Vec<(chrono::DateTime<chrono::Utc>, Uuid)> = rows
                .iter()
                .filter(|(_, r)| r.last_activity_at < older_than)
                .map(|(id, r)| (r.last_activity_at, *id))
                .collect();
            stale.sort_by_key(|(t, _)| *t);
            Ok(stale
                .into_iter()
                .take(limit as usize)
                .map(|(_, id)| id)
                .collect())
        }
    }

    // ── Stub reader / writer ──────────────────────────────────────────

    struct StubReader {
        content: Mutex<Vec<u8>>,
        /// Baseline the actor reads at attach and uses as its first
        /// flush precondition. `None` models "hash unknown", which
        /// deliberately falls back to a blind write.
        blob_hash: Mutex<Option<String>>,
    }
    #[async_trait]
    impl DocContentReader for StubReader {
        async fn read_content(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, DomainError> {
            let content = self.content.lock().unwrap().clone();
            Ok((content.len() <= max_bytes).then_some(content))
        }

        async fn current_blob_hash(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
        ) -> Result<Option<String>, DomainError> {
            Ok(self.blob_hash.lock().unwrap().clone())
        }
    }

    struct StubWriter;
    #[async_trait]
    impl DocContentWriter for StubWriter {
        async fn write_content(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            _content: Vec<u8>,
            _expected_blob_hash: Option<String>,
        ) -> Result<String, DomainError> {
            Ok("b3-stub".into())
        }
    }

    /// Writer that models the repository's compare-and-swap: it holds
    /// the blob hash the "file row" currently points at, and refuses
    /// any write whose precondition no longer matches.
    struct CasWriter {
        /// What the row points at. `external_write` moves it, standing
        /// in for a WebDAV PUT / WOPI / re-upload landing mid-session.
        current: Mutex<Option<String>>,
        /// Preconditions seen, so a test can prove one was actually
        /// sent rather than the write being blind.
        seen_preconditions: Mutex<Vec<Option<String>>>,
        writes: Mutex<usize>,
    }

    impl CasWriter {
        fn new(initial: &str) -> Self {
            Self {
                current: Mutex::new(Some(initial.to_string())),
                seen_preconditions: Mutex::new(Vec::new()),
                writes: Mutex::new(0),
            }
        }
        /// Simulate a writer outside the collab session replacing the
        /// blob.
        fn external_write(&self, new_hash: &str) {
            *self.current.lock().unwrap() = Some(new_hash.to_string());
        }
        fn write_count(&self) -> usize {
            *self.writes.lock().unwrap()
        }
        fn current_hash(&self) -> Option<String> {
            self.current.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl DocContentWriter for CasWriter {
        async fn write_content(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            content: Vec<u8>,
            expected_blob_hash: Option<String>,
        ) -> Result<String, DomainError> {
            self.seen_preconditions
                .lock()
                .unwrap()
                .push(expected_blob_hash.clone());
            let mut current = self.current.lock().unwrap();
            if let Some(expected) = expected_blob_hash.as_deref()
                && current.as_deref() != Some(expected)
            {
                return Err(DomainError::new(
                    ErrorKind::PreconditionFailed,
                    "collab-test",
                    "blob hash moved",
                ));
            }
            let new_hash = format!("b3-collab-{}", blake3::hash(&content).to_hex());
            *current = Some(new_hash.clone());
            *self.writes.lock().unwrap() += 1;
            Ok(new_hash)
        }
    }

    /// Writer stub that records every `write_content` invocation so the
    /// debouncer test can assert on call count + bytes + caller_id.
    /// Returns a distinct hash per call so the actor's in-memory
    /// `last_flushed_content_hash` mirror stays honest across
    /// successive flushes.
    #[derive(Default)]
    struct RecordingWriter {
        writes: Mutex<Vec<(Uuid, Uuid, Vec<u8>)>>,
    }
    #[async_trait]
    impl DocContentWriter for RecordingWriter {
        async fn write_content(
            &self,
            caller_id: Uuid,
            file_id: Uuid,
            content: Vec<u8>,
            _expected_blob_hash: Option<String>,
        ) -> Result<String, DomainError> {
            let mut writes = self.writes.lock().unwrap();
            let hash = format!("b3-recorded-{}", writes.len());
            writes.push((caller_id, file_id, content));
            Ok(hash)
        }
    }

    // ── Stub authz gate ──────────────────────────────────────────
    //
    // Three shapes used by the tests:
    //   * `AllowAll`  — every check permitted; used by legacy tests
    //     that pre-date the gate and don't care about AuthZ.
    //   * `DenyAll`   — every check denied; used to prove the gate is
    //     actually consulted.
    //   * `ReadOnly`  — Read allowed, everything else denied; models
    //     a Viewer role for the mixed permission tests.

    struct AllowAll;
    #[async_trait]
    impl CollabAuthzGate for AllowAll {
        async fn require(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            _permission: Permission,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct DenyAll;
    #[async_trait]
    impl CollabAuthzGate for DenyAll {
        async fn require(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            _permission: Permission,
        ) -> Result<(), DomainError> {
            Err(DomainError::new(
                ErrorKind::AccessDenied,
                "collab-test",
                "deny-all gate".to_string(),
            ))
        }
    }

    struct ReadOnly;
    #[async_trait]
    impl CollabAuthzGate for ReadOnly {
        async fn require(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            permission: Permission,
        ) -> Result<(), DomainError> {
            if permission == Permission::Read {
                Ok(())
            } else {
                Err(DomainError::new(
                    ErrorKind::AccessDenied,
                    "collab-test",
                    format!("read-only gate: {permission:?}"),
                ))
            }
        }
    }

    fn service_with_seed(seed: &str, limits: CollabLimits) -> Arc<CollabSessionService> {
        service_with_seed_and_gate(seed, limits, Arc::new(AllowAll))
    }

    fn service_with_seed_and_gate(
        seed: &str,
        limits: CollabLimits,
        authz: Arc<dyn CollabAuthzGate>,
    ) -> Arc<CollabSessionService> {
        Arc::new(CollabSessionService::new(
            Arc::new(MemRepo::new()),
            Arc::new(StubReader {
                content: Mutex::new(seed.as_bytes().to_vec()),
                blob_hash: Mutex::new(None),
            }),
            Arc::new(StubWriter),
            authz,
            limits,
        ))
    }

    #[tokio::test]
    async fn first_attach_seeds_doc_from_blob_content() {
        let svc = service_with_seed("# Hello\nworld", CollabLimits::default());
        let session = svc.attach_file(Uuid::nil(), Uuid::new_v4()).await.unwrap();
        let text = session.get_text().await.unwrap();
        assert_eq!(text, "# Hello\nworld");
    }

    #[tokio::test]
    async fn two_clients_apply_updates_and_converge() {
        // Simulate two "clients" as two independent yrs::Doc instances
        // that talk to each other via the server-side session actor.
        // Convergence means: after every party has seen every update,
        // both clients + the server-side doc all show the same text.
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        // Client A appends "Hello ".
        let doc_a = Doc::new();
        {
            let ta = doc_a.get_or_insert_text(ROOT_TEXT_NAME);
            let mut tx = doc_a.transact_mut();
            ta.insert(&mut tx, 0, "Hello ");
        }
        let update_a = doc_a
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session
            .apply_update(Uuid::nil(), update_a.clone())
            .await
            .unwrap();

        // Client B (independent doc) appends "world".
        let doc_b = Doc::new();
        // B first sees A's update so its insert offset lines up
        // deterministically with A's — real Yjs clients get sync-step-2
        // on attach; this simulates that.
        {
            let update = Update::decode_v1(&update_a).unwrap();
            doc_b.transact_mut().apply_update(update).unwrap();
        }
        {
            let tb = doc_b.get_or_insert_text(ROOT_TEXT_NAME);
            let mut tx = doc_b.transact_mut();
            tb.insert(&mut tx, 6, "world");
        }
        // Send B's delta (what B added on top of what it received).
        let update_b = doc_b.transact().encode_state_as_update_v1(
            &StateVector::decode_v1(&doc_a.transact().state_vector().encode_v1()).unwrap(),
        );
        session.apply_update(Uuid::nil(), update_b).await.unwrap();

        let server_text = session.get_text().await.unwrap();
        assert_eq!(server_text, "Hello world");
    }

    #[tokio::test]
    async fn snapshot_compaction_triggers_at_threshold() {
        // Threshold 3 so we don't have to fire 200 updates in a test.
        let limits = CollabLimits {
            snapshot_after_updates: 3,
            ..CollabLimits::default()
        };
        let svc = service_with_seed("", limits);
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        // ONE client Doc that evolves across three iterations. On
        // each iteration we insert a character locally, then encode
        // the DELTA (state-as-update against the server's last seen
        // state vector) and send it. That's what a real Yjs client
        // does — send only what the server hasn't seen yet.
        //
        // IMPORTANT: never open a read txn while a write txn is
        // live on the same Doc — yrs locks a per-Doc RwLock and
        // nested reader-under-writer (or the reverse — reader
        // temporary evaluated as an argument to a call that already
        // took the writer) deadlocks with no timeout. Each txn
        // below lives in its own tight scope, and encoding is done
        // OUTSIDE any active mutation.
        let client = Doc::new();
        let mut server_sv = StateVector::default();
        for ch in ['a', 'b', 'c'] {
            // Local edit inside its own scope so the mut txn drops
            // BEFORE we open a read txn for encoding below.
            {
                let text = client.get_or_insert_text(ROOT_TEXT_NAME);
                let mut txn = client.transact_mut();
                let cur_len = text.get_string(&txn).chars().count() as u32;
                text.insert(&mut txn, cur_len, &ch.to_string());
            }
            // Encode the delta: what the server hasn't seen yet.
            let delta = client.transact().encode_state_as_update_v1(&server_sv);
            session.apply_update(Uuid::nil(), delta).await.unwrap();
            // Mirror the server's state vector locally so the next
            // delta is minimal.
            server_sv = client.transact().state_vector();
        }

        // Convergence: the server-side doc must show "abc" — same
        // string the client sees locally. Also proves compaction
        // fired (the actor's apply_update snapshots inline at
        // threshold), because get_text returning "abc" after 3
        // deltas would fail if the third apply had deadlocked.
        let text = session.get_text().await.unwrap();
        assert_eq!(text, "abc");
    }

    #[tokio::test]
    async fn attach_is_idempotent_across_calls() {
        let svc = service_with_seed("seed", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let s1 = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        let s2 = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        // Second attach must return the SAME actor — apply_update on
        // s1 must be visible via s2.
        let d = Doc::new();
        {
            let tr = d.get_or_insert_text(ROOT_TEXT_NAME);
            tr.insert(&mut d.transact_mut(), 0, "seed");
            tr.insert(&mut d.transact_mut(), 4, " + more");
        }
        let update = d
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        s1.apply_update(Uuid::nil(), update).await.unwrap();
        let via_s2 = s2.get_text().await.unwrap();
        assert!(via_s2.contains("seed"));
        assert!(via_s2.contains("more"));
        assert_eq!(svc.live_session_count(), 1);
    }

    #[tokio::test]
    async fn shutdown_drops_the_session_from_the_registry() {
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let _ = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        assert_eq!(svc.live_session_count(), 1);
        svc.shutdown(file_id).await;
        assert_eq!(svc.live_session_count(), 0);
    }

    // ── Binary-frame router (C2 slice 2) ──────────────────────────────

    use crate::application::services::collab_wire::{BinaryFrame, kind};

    #[tokio::test]
    async fn handle_binary_frame_update_applies_to_the_actor() {
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();

        // Build a valid Yjs update on a client-side Doc.
        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "hello");
        }
        let update_bytes = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());

        // Route as a 0x01 frame — router should apply + return None.
        let frame = BinaryFrame {
            kind: kind::UPDATE,
            file_id,
            payload: update_bytes,
        };
        let reply = svc.handle_binary_frame(Uuid::nil(), frame).await.unwrap();
        assert_eq!(reply, None, "update frames don't reply on this socket");

        // Server-side actor now reflects the client's edit.
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        assert_eq!(session.get_text().await.unwrap(), "hello");
    }

    #[tokio::test]
    async fn handle_binary_frame_awareness_is_a_no_op_on_server_state() {
        let svc = service_with_seed("seed", CollabLimits::default());
        let file_id = Uuid::new_v4();

        // 0x02 payload is opaque presence bytes; we don't decode.
        let frame = BinaryFrame {
            kind: kind::AWARENESS,
            file_id,
            payload: vec![0xAA, 0xBB, 0xCC],
        };
        let reply = svc.handle_binary_frame(Uuid::nil(), frame).await.unwrap();
        assert_eq!(reply, None);

        // Doc text unchanged — awareness is presence, not content.
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        assert_eq!(session.get_text().await.unwrap(), "seed");
    }

    #[tokio::test]
    async fn handle_binary_frame_sync_replies_with_diff_that_catches_client_up() {
        let svc = service_with_seed("hello world", CollabLimits::default());
        let file_id = Uuid::new_v4();

        // Client's state vector is empty — it wants everything.
        let empty_sv = StateVector::default().encode_v1();
        let frame = BinaryFrame {
            kind: kind::SYNC,
            file_id,
            payload: empty_sv,
        };
        let reply = svc
            .handle_binary_frame(Uuid::nil(), frame)
            .await
            .unwrap()
            .expect("SYNC frames reply with sync-step-2 bytes");

        // Applying the reply on a fresh client Doc reproduces the
        // server text — the whole point of sync-step-2.
        let client = Doc::new();
        {
            let update = Update::decode_v1(&reply).unwrap();
            client.transact_mut().apply_update(update).unwrap();
        }
        let text_on_client = {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            text.get_string(&client.transact())
        };
        assert_eq!(text_on_client, "hello world");
    }

    #[tokio::test]
    async fn handle_binary_frame_sync_with_current_state_vector_returns_empty_diff() {
        // Regression guard: a client whose state vector already
        // matches the server MUST get an empty(-ish) sync-step-2, not
        // a resend of the full doc. Yjs handles this internally by
        // returning a minimal update; the encoded bytes may be a
        // handful (framing only, no ops).
        let svc = service_with_seed("hello", CollabLimits::default());
        let file_id = Uuid::new_v4();

        // Seed a client, get it in sync, then re-issue sync-step-1.
        let client = Doc::new();
        // Client learns about the server's content first.
        let empty_sv = StateVector::default().encode_v1();
        let first_reply = svc
            .handle_binary_frame(
                Uuid::nil(),
                BinaryFrame {
                    kind: kind::SYNC,
                    file_id,
                    payload: empty_sv,
                },
            )
            .await
            .unwrap()
            .unwrap();
        {
            let update = Update::decode_v1(&first_reply).unwrap();
            client.transact_mut().apply_update(update).unwrap();
        }
        // Now client's SV should match the server's.
        let client_sv_now = client.transact().state_vector().encode_v1();
        let second_reply = svc
            .handle_binary_frame(
                Uuid::nil(),
                BinaryFrame {
                    kind: kind::SYNC,
                    file_id,
                    payload: client_sv_now,
                },
            )
            .await
            .unwrap()
            .unwrap();
        // The diff must NOT include the original insert — Yjs encodes
        // "no work" as a very small blob. Reasonable heuristic:
        // considerably smaller than the first (which contained the
        // full content) is enough proof.
        assert!(
            second_reply.len() < first_reply.len(),
            "in-sync client's diff ({} B) must be smaller than the initial catch-up ({} B)",
            second_reply.len(),
            first_reply.len()
        );
    }

    #[tokio::test]
    async fn handle_binary_frame_malformed_update_bytes_error() {
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let frame = BinaryFrame {
            kind: kind::UPDATE,
            file_id,
            payload: vec![0xFF, 0xFF, 0xFF],
        };
        match svc.handle_binary_frame(Uuid::nil(), frame).await {
            Err(CollabError::BadUpdate(_)) => {} // expected
            other => panic!("expected BadUpdate, got {:?}", other),
        }
    }

    // ── Fan-out via broadcast outbox (C2 slice 3) ──────────────────────
    //
    // These tests exercise the actor-side of fan-out — the WS handler's
    // forwarder task lives in `rt_ws.rs` and is covered by the api-test
    // scenario S18. Here we assert on the service surface:
    //   * `subscribe_updates` hands out a receiver, and a subsequent
    //     `apply_update` reaches it verbatim (same bytes).
    //   * Multiple concurrent subscribers each see the same update
    //     — the fan-out is a broadcast, not a queue.
    //   * A receiver taken BEFORE an update sees it; a receiver taken
    //     AFTER an update does NOT see the past one (broadcast::Sender
    //     semantics — the receiver's stream starts at "now").

    #[tokio::test]
    async fn subscribe_updates_receives_bytes_from_a_subsequent_apply() {
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        let mut rx = session.subscribe_updates().await.unwrap();

        // Build a valid Yjs update on a client-side Doc.
        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "fan-out");
        }
        let update_bytes = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());

        session
            .apply_update(Uuid::nil(), update_bytes.clone())
            .await
            .unwrap();

        // The receiver sees the same bytes we applied, tagged as an
        // UPDATE frame (0x01) on the shared (kind, bytes) channel.
        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast delivery within 1s")
            .expect("no lag / no close");
        assert_eq!(
            received.0,
            crate::application::services::collab_wire::kind::UPDATE
        );
        assert_eq!(received.1, update_bytes);
    }

    #[tokio::test]
    async fn subscribe_updates_broadcasts_to_every_live_receiver() {
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        let mut rx1 = session.subscribe_updates().await.unwrap();
        let mut rx2 = session.subscribe_updates().await.unwrap();
        let mut rx3 = session.subscribe_updates().await.unwrap();

        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "hi");
        }
        let update_bytes = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session
            .apply_update(Uuid::nil(), update_bytes.clone())
            .await
            .unwrap();

        for rx in [&mut rx1, &mut rx2, &mut rx3] {
            let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("broadcast delivery within 1s")
                .expect("no lag / no close");
            assert_eq!(
                received.0,
                crate::application::services::collab_wire::kind::UPDATE
            );
            assert_eq!(received.1, update_bytes);
        }
    }

    #[tokio::test]
    async fn subscribe_updates_does_not_replay_past_updates() {
        // Newcomer subscribes AFTER an update was applied — must NOT
        // see it. Yjs sync-step-1 is how a late joiner catches up on
        // history, NOT the broadcast channel; keeping these disjoint
        // avoids double-application on reconnect.
        let svc = service_with_seed("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "before");
        }
        let past_bytes = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session.apply_update(Uuid::nil(), past_bytes).await.unwrap();

        // NOW subscribe. Should time out on the past update.
        let mut rx = session.subscribe_updates().await.unwrap();
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Err(_elapsed) => {} // expected: no replay
            Ok(other) => panic!("expected timeout, got {other:?}"),
        }
    }

    // ── Per-frame AuthZ gate (C2 slice 4) ──────────────────────────────
    //
    // These tests assert on `handle_binary_frame`'s behaviour with a
    // stub gate that permits/denies per Permission. Real end-to-end
    // enforcement (across the WS wire) lives in the api-test S19; the
    // service-level tests here guard the dispatch and error shape.

    #[tokio::test]
    async fn update_frame_denied_when_gate_rejects_update() {
        // ReadOnly gate ⇒ Permission::Update is refused → UPDATE frame
        // must return AuthzDenied and NOT reach the actor's Doc.
        let svc = service_with_seed_and_gate("", CollabLimits::default(), Arc::new(ReadOnly));
        let file_id = Uuid::new_v4();

        // Build a legit Yjs update — the point is that the gate rejects
        // BEFORE decode/apply, so even a well-formed update is refused.
        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "unauthorized write");
        }
        let update_bytes = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());

        let frame = BinaryFrame {
            kind: kind::UPDATE,
            file_id,
            payload: update_bytes,
        };
        match svc.handle_binary_frame(Uuid::nil(), frame).await {
            Err(CollabError::AuthzDenied {
                permission: "update",
                file_id: fid,
            }) if fid == file_id => {}
            other => {
                panic!("expected AuthzDenied{{permission:\"update\", file_id}}, got {other:?}")
            }
        }

        // Doc must be untouched — an authorized caller reading via SYNC
        // sees the seed (empty) text, not "unauthorized write".
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        assert_eq!(session.get_text().await.unwrap(), "");
    }

    #[tokio::test]
    async fn attach_file_itself_requires_read() {
        // The chokepoint gate. Every collab path funnels through
        // `attach_file`, so gating it is what makes the guarantee hold for
        // a door nobody has written yet — the per-frame checks only cover
        // the doors that remember to ask.
        //
        // It also closed a sentinel: the subscribe forwarder used to
        // attach as `Uuid::nil()`, a magic value meaning "skip authz",
        // which is the pattern `AdmittedCaller` replaced on the session
        // path. A sentinel cannot be denied or audited and reads as a real
        // user id downstream. The forwarder now attaches as the real
        // subscriber.
        let svc = service_with_seed_and_gate("secret", CollabLimits::default(), Arc::new(DenyAll));
        let file_id = Uuid::new_v4();

        match svc.attach_file(Uuid::nil(), file_id).await {
            Err(CollabError::AuthzDenied {
                permission: "read",
                file_id: fid,
            }) if fid == file_id => {}
            Err(other) => panic!("expected AuthzDenied{{permission:\"read\"}}, got {other:?}"),
            // `CollabSession` has no `Debug`, so the Ok arm cannot print the
            // value — the fact that it is Ok is the whole failure anyway.
            Ok(_) => panic!("attach succeeded against a deny-all gate"),
        }
        assert!(
            svc.sessions.is_empty(),
            "a refused attach still spawned an actor",
        );
    }

    #[tokio::test]
    async fn attach_file_fast_path_is_gated_too() {
        // The fast path returns a LIVE handle without reading the file, so
        // an ungated caller needed no seed path to leak: it could take the
        // handle of a session someone else legitimately opened. Attach once
        // through a permissive gate, then prove a denied caller cannot pick
        // up the session that now exists.
        let svc = service_with_seed("secret", CollabLimits::default());
        let file_id = Uuid::new_v4();
        svc.attach_file(Uuid::new_v4(), file_id)
            .await
            .expect("permissive gate attaches");
        assert_eq!(svc.sessions.len(), 1, "fixture: a session is now live");

        let denied =
            service_with_seed_and_gate("secret", CollabLimits::default(), Arc::new(DenyAll));
        // Same file id, a service whose gate refuses. Spawn one live
        // session there too so the fast path is the branch under test
        // rather than the seed path.
        denied
            .sessions
            .insert(file_id, svc.sessions.get(&file_id).unwrap().clone());
        match denied.attach_file(Uuid::nil(), file_id).await {
            Err(CollabError::AuthzDenied {
                permission: "read", ..
            }) => {}
            Err(other) => panic!("expected AuthzDenied{{permission:\"read\"}}, got {other:?}"),
            // `CollabSession` has no `Debug`, so the Ok arm cannot print
            // the value — that it is Ok at all is the failure.
            Ok(_) => panic!("fast path handed a live session to a denied caller"),
        }
    }

    #[tokio::test]
    async fn awareness_frame_denied_when_gate_rejects_read() {
        // The AWARENESS arm carried NO permission check, on the reasoning
        // that the subscribe-time Read gate covered it. It did not: the WS
        // handler dispatches binary frames as
        // `handle_binary_frame(caller_id, frame)` and never consults the
        // socket's subscription set, so a frame naming any `file_id` is
        // routed whether or not that socket ever subscribed.
        //
        // The hole: a caller with a valid JWT but no grant sends an
        // awareness frame for a file they cannot read. `attach_file` takes
        // the slow path and SEEDS A SESSION FROM THAT FILE'S CONTENT, and
        // the sender's presence fans out into the live sessions of users
        // who legitimately hold the file. Presence frames carry no doc
        // bytes, which is what made the arm look safe — the leak is the
        // materialisation and the fan-out, not the payload.
        //
        // Pinned at the service layer because that is where the gate
        // lives; reaching it over the wire would need the binary frame
        // format and would assert the same thing less precisely. Its two
        // sibling arms were always gated (`UPDATE` → `Update`, `SYNC` →
        // `Read`), so this pin also fixes AWARENESS as the arm that must
        // not drift back to being the odd one out.
        let svc = service_with_seed_and_gate("secret", CollabLimits::default(), Arc::new(DenyAll));
        let file_id = Uuid::new_v4();

        let frame = BinaryFrame {
            kind: kind::AWARENESS,
            file_id,
            payload: vec![0xAA, 0xBB, 0xCC],
        };
        match svc.handle_binary_frame(Uuid::nil(), frame).await {
            Err(CollabError::AuthzDenied {
                permission: "read",
                file_id: fid,
            }) if fid == file_id => {}
            other => {
                panic!("expected AuthzDenied{{permission:\"read\", file_id}}, got {other:?}")
            }
        }

        // The refusal must land BEFORE `attach_file`. Asserting on the
        // error alone would still pass if the session had been spawned and
        // seeded first, which is the half that actually leaks.
        assert!(
            svc.sessions.is_empty(),
            "refused awareness frame still materialised a session from file content",
        );
    }

    #[tokio::test]
    async fn sync_frame_denied_when_gate_rejects_read() {
        // DenyAll gate ⇒ even Read is refused. A caller with a valid
        // socket but no Read grant must NOT be able to pull doc content
        // via SYNC (defense-in-depth: subscribe-time Read gate is the
        // primary check, this closes the "binary bypass" gap).
        let svc = service_with_seed_and_gate(
            "secret content",
            CollabLimits::default(),
            Arc::new(DenyAll),
        );
        let file_id = Uuid::new_v4();

        let empty_sv = StateVector::default().encode_v1();
        let frame = BinaryFrame {
            kind: kind::SYNC,
            file_id,
            payload: empty_sv,
        };
        match svc.handle_binary_frame(Uuid::nil(), frame).await {
            Err(CollabError::AuthzDenied {
                permission: "read",
                file_id: fid,
            }) if fid == file_id => {}
            other => panic!("expected AuthzDenied{{permission:\"read\", file_id}}, got {other:?}"),
        }
    }

    // `awareness_frame_bypasses_the_gate` lived here and asserted the
    // bypass as intended behaviour — "deny-all here proves the per-frame
    // gate isn't consulted on 0x02" — on the same false premise as the
    // arm's comment, that subscribe-time Read covers it. It does not:
    // nothing requires a subscribe before a binary frame is dispatched.
    //
    // Removed rather than inverted, because
    // `awareness_frame_denied_when_gate_rejects_read` above is its
    // inverse and `handle_binary_frame_awareness_is_a_no_op_on_server_state`
    // already covers the reply shape it also asserted.

    // ── Debounced flush-to-blob (C7 slice 2) ───────────────────────────
    //
    // These tests assert the actor's tick branch fires flushes on the
    // configured schedule. Sub-second thresholds keep the wall-clock
    // cost trivial. The `RecordingWriter` captures every call so we
    // can assert on invocations count, caller_id (§14 provenance),
    // and payload bytes.

    fn service_with_recording_writer(
        seed: &str,
        limits: CollabLimits,
    ) -> (Arc<CollabSessionService>, Arc<RecordingWriter>) {
        let writer = Arc::new(RecordingWriter::default());
        let svc = Arc::new(CollabSessionService::new(
            Arc::new(MemRepo::new()),
            Arc::new(StubReader {
                content: Mutex::new(seed.as_bytes().to_vec()),
                blob_hash: Mutex::new(None),
            }),
            writer.clone(),
            Arc::new(AllowAll),
            limits,
        ));
        (svc, writer)
    }

    // ── External-write conflict (compare-and-swap on flush) ───────────
    //
    // A file can be replaced from outside the collab session — WebDAV
    // PUT, WOPI PutFile, a re-upload. `CollabEvictLifecycleHook` tears
    // the session down when that happens, but it dispatches through
    // `tokio::spawn`: the external write returns while eviction is
    // still queued, and the actor's debounce tick can fire in that
    // gap. The flush would then materialise a CRDT seeded from the
    // PRE-write content straight over the new blob — silent data loss,
    // no error, no audit line.
    //
    // These drive `flush_to_blob` directly rather than through the
    // debouncer, so they assert the guard itself and not a race.

    fn service_with_cas_writer(
        seed: &str,
        baseline: &str,
    ) -> (Arc<CollabSessionService>, Arc<CasWriter>) {
        let writer = Arc::new(CasWriter::new(baseline));
        let svc = Arc::new(CollabSessionService::new(
            Arc::new(MemRepo::new()),
            Arc::new(StubReader {
                content: Mutex::new(seed.as_bytes().to_vec()),
                blob_hash: Mutex::new(Some(baseline.to_string())),
            }),
            writer.clone(),
            Arc::new(AllowAll),
            CollabLimits::default(),
        ));
        (svc, writer)
    }

    /// Make the session dirty so a flush has something to write.
    async fn dirty(session: &CollabSession, caller: Uuid, text: &str) {
        let client = Doc::new();
        {
            let t = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            t.insert(&mut txn, 0, text);
        }
        let update = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session.apply_update(caller, update).await.unwrap();
    }

    #[tokio::test]
    async fn flush_passes_the_baseline_blob_hash_as_precondition() {
        let (svc, writer) = service_with_cas_writer("hello", "blob-v1");
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();
        dirty(&session, caller, " world").await;

        assert!(session.flush_to_blob().await.unwrap());

        // Without a precondition the write is blind and the conflict
        // test below could never fail — this is the positive control.
        let seen = writer.seen_preconditions.lock().unwrap().clone();
        assert_eq!(seen, vec![Some("blob-v1".to_string())]);
        assert_eq!(writer.write_count(), 1);
    }

    #[tokio::test]
    async fn flush_refuses_to_overwrite_a_write_from_outside_the_session() {
        let (svc, writer) = service_with_cas_writer("hello", "blob-v1");
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();
        dirty(&session, caller, " world").await;

        // Somebody PUTs the file while the session holds unflushed text.
        writer.external_write("blob-from-webdav");

        let err = session.flush_to_blob().await.unwrap_err();
        assert!(
            matches!(&err, CollabError::Storage(e) if e.kind == ErrorKind::PreconditionFailed),
            "expected a precondition failure, got {err:?}",
        );

        // The point of the whole exercise: their bytes are still there.
        assert_eq!(writer.write_count(), 0, "nothing may be written");
        assert_eq!(writer.current_hash().as_deref(), Some("blob-from-webdav"));
    }

    #[tokio::test]
    async fn flush_chains_the_precondition_across_successive_writes() {
        let (svc, writer) = service_with_cas_writer("hello", "blob-v1");
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();

        dirty(&session, caller, "one").await;
        assert!(session.flush_to_blob().await.unwrap());
        let after_first = writer.current_hash().unwrap();

        dirty(&session, caller, "two").await;
        assert!(
            session.flush_to_blob().await.unwrap(),
            "second flush must succeed — the actor's own write is not a conflict",
        );

        // The second precondition must be the hash the FIRST write
        // returned. Keeping the stale baseline would make every flush
        // after the first fail against the session's own work.
        let seen = writer.seen_preconditions.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], Some(after_first));
    }

    #[tokio::test]
    async fn flush_writes_blind_when_no_baseline_could_be_established() {
        // `current_blob_hash` returning None models a file row with no
        // blob yet. Refusing to save there would be worse than the
        // race we are guarding: the user's text would have nowhere to
        // go at all.
        let writer = Arc::new(CasWriter::new("blob-v1"));
        let svc = Arc::new(CollabSessionService::new(
            Arc::new(MemRepo::new()),
            Arc::new(StubReader {
                content: Mutex::new(b"hello".to_vec()),
                blob_hash: Mutex::new(None),
            }),
            writer.clone(),
            Arc::new(AllowAll),
            CollabLimits::default(),
        ));
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();
        dirty(&session, caller, " world").await;

        assert!(session.flush_to_blob().await.unwrap());
        assert_eq!(
            writer.seen_preconditions.lock().unwrap().clone(),
            vec![None]
        );
    }

    #[tokio::test]
    async fn conflicted_flush_evicts_with_a_reason_that_says_work_is_unsaved() {
        let limits = CollabLimits {
            debounce_idle: Duration::from_millis(50),
            debounce_max: Duration::from_millis(500),
            debounce_tick: Duration::from_millis(20),
            ..CollabLimits::default()
        };
        let writer = Arc::new(CasWriter::new("blob-v1"));
        let svc = Arc::new(CollabSessionService::new(
            Arc::new(MemRepo::new()),
            Arc::new(StubReader {
                content: Mutex::new(b"hello".to_vec()),
                blob_hash: Mutex::new(Some("blob-v1".to_string())),
            }),
            writer.clone(),
            Arc::new(AllowAll),
            limits,
        ));
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();
        let mut rx = session.subscribe_updates().await.unwrap();

        dirty(&session, caller, " world").await;
        writer.external_write("blob-from-webdav");

        // Drain until the control frame: the dirtying update is
        // broadcast first and is not what this test is about.
        let reason = loop {
            let (kind, payload) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("a control frame within 2s")
                .expect("channel open until the actor drops");
            if kind == INTERNAL_KIND_EVICTED {
                break String::from_utf8(payload).unwrap();
            }
        };

        // Distinct from the lifecycle hook's plain `external_write`:
        // this one promises there IS unflushed text, which is what
        // tells the client to preserve its buffer as a conflict copy
        // instead of silently reloading.
        assert_eq!(reason, "external_write_conflict");
        assert_eq!(writer.write_count(), 0);
        assert_eq!(writer.current_hash().as_deref(), Some("blob-from-webdav"));
    }

    #[tokio::test]
    async fn debouncer_fires_after_idle_threshold() {
        // 50 ms idle, 500 ms max, 20 ms tick — the idle path should
        // fire first, ~50 ms after the last apply.
        let limits = CollabLimits {
            debounce_idle: Duration::from_millis(50),
            debounce_max: Duration::from_millis(500),
            debounce_tick: Duration::from_millis(20),
            ..CollabLimits::default()
        };
        let (svc, writer) = service_with_recording_writer("", limits);
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();

        // Apply one update.
        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "flush me");
        }
        let update = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session.apply_update(caller, update).await.unwrap();

        // Wait past idle threshold + one tick — give the actor time to
        // observe and fire the flush.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Recording writer received exactly one write with the caller
        // and the UTF-8 text bytes.
        let writes = writer.writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "expected one flush, got {}", writes.len());
        assert_eq!(writes[0].0, caller, "§14 caller_id must match last writer");
        assert_eq!(writes[0].1, file_id);
        assert_eq!(&writes[0].2, b"flush me");
    }

    #[tokio::test]
    async fn debouncer_short_circuits_on_unchanged_content() {
        // Two flushes back-to-back with no new updates between: the
        // second must be a no-op via `last_flushed_content_hash`.
        let limits = CollabLimits {
            debounce_idle: Duration::from_millis(30),
            debounce_max: Duration::from_millis(500),
            debounce_tick: Duration::from_millis(10),
            ..CollabLimits::default()
        };
        let (svc, writer) = service_with_recording_writer("", limits);
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();

        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "once");
        }
        let update = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session.apply_update(caller, update).await.unwrap();

        // Explicit flush + wait for the tick's idempotent flush.
        let first = session.flush_to_blob().await.unwrap();
        assert!(first, "first flush wrote");
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Explicit second flush after settling.
        let second = session.flush_to_blob().await.unwrap();
        assert!(!second, "second flush was a no-op (hash unchanged)");

        let writes = writer.writes.lock().unwrap();
        assert_eq!(
            writes.len(),
            1,
            "only one write reached the writer (short-circuit worked)"
        );
    }

    #[tokio::test]
    async fn debouncer_fires_by_max_deadline_under_continuous_edits() {
        // Constant edits every 20 ms: idle threshold never trips
        // (edits keep pushing last_dirty_at forward). The max
        // deadline MUST fire on its own — this is what bounds
        // staleness on a never-quiet doc.
        let limits = CollabLimits {
            debounce_idle: Duration::from_secs(60), // idle path can't win
            debounce_max: Duration::from_millis(150), // max path wins
            debounce_tick: Duration::from_millis(20),
            ..CollabLimits::default()
        };
        let (svc, writer) = service_with_recording_writer("", limits);
        let file_id = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let session = svc.attach_file(caller, file_id).await.unwrap();

        // Fire small deltas from ONE Doc so state vectors line up
        // across the sequence (see snapshot_compaction_triggers_at_threshold
        // for the pattern's rationale).
        let client = Doc::new();
        let mut server_sv = StateVector::default();
        for ch in ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j'] {
            {
                let text = client.get_or_insert_text(ROOT_TEXT_NAME);
                let mut txn = client.transact_mut();
                let cur_len = text.get_string(&txn).chars().count() as u32;
                text.insert(&mut txn, cur_len, &ch.to_string());
            }
            let delta = client.transact().encode_state_as_update_v1(&server_sv);
            session.apply_update(caller, delta).await.unwrap();
            server_sv = client.transact().state_vector();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 10 edits × 20 ms = 200 ms of continuous editing. Max
        // deadline (150 ms) should have fired at least once mid-run;
        // wait a couple more ticks to make sure the tick branch saw
        // its `flush_due` return true.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let writes = writer.writes.lock().unwrap();
        assert!(
            !writes.is_empty(),
            "max-deadline flush never fired under continuous edits"
        );
    }

    // ── Awareness fan-out (C6) ─────────────────────────────────────────
    //
    // AWARENESS frames must ride the shared broadcast channel so peer
    // WS forwarders push them to their sockets. They must NOT touch
    // the CRDT (`get_text()` unchanged), must NOT arm the debouncer
    // (writer stays quiet), and must NOT require Update permission
    // (subscribe-time Read is sufficient for presence).

    #[tokio::test]
    async fn awareness_broadcasts_to_subscribers_without_touching_the_doc() {
        let (svc, writer) = service_with_recording_writer("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        let mut rx = session.subscribe_updates().await.unwrap();

        // Opaque presence bytes — the actor doesn't decode.
        let presence = vec![0xAA, 0xBB, 0xCC, 0xDD];
        session.apply_awareness(presence.clone()).await.unwrap();

        // Receiver sees the same bytes, tagged as AWARENESS (0x02).
        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast delivery within 1s")
            .expect("no lag / no close");
        assert_eq!(
            received.0,
            crate::application::services::collab_wire::kind::AWARENESS
        );
        assert_eq!(received.1, presence);

        // Doc text unchanged — awareness is presence, not content.
        assert_eq!(session.get_text().await.unwrap(), "");

        // No flush fired — awareness must not arm the debouncer.
        // (No wait here; the debouncer's tick interval is 1s by
        // default and the test doesn't sleep past it.)
        assert!(writer.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn awareness_frame_via_binary_router_broadcasts() {
        // End-to-end through `handle_binary_frame` — the WS handler's
        // real entry point — so we assert the AWARENESS branch calls
        // `apply_awareness` and the broadcast lands on peer receivers.
        // `ReadOnly` keeps this test's actual claim — awareness is NOT
        // gated on Update, so a viewer's cursor is legitimate — while
        // satisfying the Read gate the arm now applies. It used `DenyAll`
        // when the arm was ungated entirely; that gate would now refuse
        // at the door and the test would assert nothing about broadcast.
        let svc = service_with_seed_and_gate("", CollabLimits::default(), Arc::new(ReadOnly));
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        let mut rx = session.subscribe_updates().await.unwrap();

        let presence = vec![0x11, 0x22, 0x33];
        let frame = BinaryFrame {
            kind: kind::AWARENESS,
            file_id,
            payload: presence.clone(),
        };
        let reply = svc.handle_binary_frame(Uuid::nil(), frame).await.unwrap();
        assert_eq!(reply, None, "awareness has no per-socket reply");

        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast delivery within 1s")
            .expect("no lag / no close");
        assert_eq!(
            received.0,
            crate::application::services::collab_wire::kind::AWARENESS
        );
        assert_eq!(received.1, presence);
    }

    // Eviction control message: `evict_sessions_for_file` puts one
    // `(INTERNAL_KIND_EVICTED, reason_bytes)` tuple on the outbox
    // BEFORE the actor drops (and the channel closes with
    // `RecvError::Closed`). This wire ordering is what the WS forwarder
    // depends on to translate the eviction into an `rt.revoked` text
    // frame — a broken order would look silent to the client.
    #[tokio::test]
    async fn evict_sessions_for_file_broadcasts_control_then_closes() {
        let (svc, _writer) = service_with_recording_writer("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        let mut rx = session.subscribe_updates().await.unwrap();

        svc.evict_sessions_for_file(file_id, "resource_deleted")
            .await;

        // First recv: the eviction control tuple.
        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("eviction delivery within 1s")
            .expect("no lag / no close");
        assert_eq!(received.0, INTERNAL_KIND_EVICTED);
        assert_eq!(&received.1[..], b"resource_deleted");

        // Second recv: the channel closes as the actor drops.
        // `RecvError::Closed` is the wire signal for "actor gone".
        let closed = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
        assert!(
            matches!(
                closed,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed))
            ),
            "expected RecvError::Closed after eviction, got {closed:?}",
        );

        // Registry no longer knows about this file — a fresh attach
        // spawns a new actor with a fresh outbox, i.e. clients that
        // re-subscribe post-eviction see the current on-disk state
        // (or a denial, if the file was concurrently deleted).
        assert_eq!(svc.live_session_count(), 0);
    }

    #[tokio::test]
    async fn evict_sessions_for_file_is_a_no_op_when_no_session_attached() {
        // A speculative evict on a file with no live actor must be
        // safe — the delete path calls it unconditionally rather than
        // pre-checking, so this covers the common "delete of a file
        // no one had open" case.
        let (svc, _writer) = service_with_recording_writer("", CollabLimits::default());
        let file_id = Uuid::new_v4();
        svc.evict_sessions_for_file(file_id, "resource_deleted")
            .await;
        assert_eq!(svc.live_session_count(), 0);
    }

    // Doc-size cap enforcement: an UPDATE that would push the actor
    // over `max_doc_bytes` MUST be refused with `DocTooLarge` BEFORE
    // it enters the CRDT — Yjs has no rollback in `yrs`, so an
    // apply-then-refuse would leave the doc permanently over the cap.
    #[tokio::test]
    async fn apply_update_rejects_when_over_max_doc_bytes() {
        // Cap so tight that even the seeded fresh doc fits with room
        // for a modest first update, but a payload of a few hundred
        // bytes trips the check. Yjs update encoding has ~30 B of
        // framing overhead per insert, so a 500-char string encodes
        // to ~530-ish bytes and blows past a 200 B cap.
        let limits = CollabLimits {
            max_doc_bytes: 200,
            ..CollabLimits::default()
        };
        let svc = service_with_seed("", limits);
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        // Build a big update on a client Doc so the wire delta is
        // real Yjs-encoded bytes, not synthetic. 500 chars is
        // overkill vs 200 B cap.
        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, &"x".repeat(500));
        }
        let big_delta = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        assert!(
            big_delta.len() > 200,
            "test wants an update bigger than the cap; got {} B",
            big_delta.len()
        );

        let err = session
            .apply_update(Uuid::nil(), big_delta)
            .await
            .expect_err("over-cap update must be rejected");
        match err {
            CollabError::DocTooLarge {
                file_id: reported_id,
                limit_bytes,
            } => {
                assert_eq!(reported_id, file_id);
                assert_eq!(limit_bytes, 200);
            }
            other => panic!("expected DocTooLarge, got {other:?}"),
        }

        // Server doc must be unchanged — the reject-before-apply
        // ordering is the whole safety property. If the update had
        // slipped through, `get_text` would return 500 x's.
        assert_eq!(session.get_text().await.unwrap(), "");
    }

    /// The cap was only checked on updates, so opening any file pulled it
    /// into memory whole. At the limit it opens (and reopens from its own
    /// snapshot), one byte over it does not.
    #[tokio::test]
    async fn attach_refuses_a_file_over_max_doc_bytes() {
        let limits = CollabLimits {
            max_doc_bytes: 200,
            ..CollabLimits::default()
        };
        let file_id = Uuid::new_v4();

        let svc = service_with_seed(&"x".repeat(201), limits);
        assert!(matches!(
            svc.attach_file(Uuid::nil(), file_id).await,
            Err(CollabError::DocTooLarge {
                limit_bytes: 200,
                ..
            })
        ));
        assert_eq!(svc.live_session_count(), 0);

        let svc = service_with_seed(&"x".repeat(200), limits);
        svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        svc.shutdown(file_id).await;
        let again = svc.attach_file(Uuid::nil(), file_id).await.unwrap();
        assert_eq!(again.get_text().await.unwrap().len(), 200);
    }

    /// Reader that counts its calls and yields, so concurrent attaches overlap.
    #[derive(Default)]
    struct CountingReader(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl DocContentReader for CountingReader {
        async fn read_content(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
            _max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, DomainError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(Some(b"shared".to_vec()))
        }
        async fn current_blob_hash(
            &self,
            _caller_id: Uuid,
            _file_id: Uuid,
        ) -> Result<Option<String>, DomainError> {
            Ok(None)
        }
    }

    /// Twenty clients opening one document at once must read it once.
    #[tokio::test]
    async fn concurrent_attaches_read_the_file_once() {
        let reader = Arc::new(CountingReader::default());
        let svc = CollabSessionService::new(
            Arc::new(MemRepo::new()),
            reader.clone(),
            Arc::new(StubWriter),
            Arc::new(AllowAll),
            CollabLimits::default(),
        );
        let file_id = Uuid::new_v4();
        let attached =
            futures::future::join_all((0..20).map(|_| svc.attach_file(Uuid::nil(), file_id))).await;
        for session in attached {
            assert_eq!(session.unwrap().get_text().await.unwrap(), "shared");
        }
        assert_eq!(reader.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A blob longer than its recorded size must not be buffered past the
    /// cap: the stream is dropped at the first chunk that crosses it.
    #[tokio::test]
    async fn collect_capped_stops_at_the_limit() {
        let polled = std::cell::Cell::new(0);
        let chunks = |n: usize| {
            futures::stream::iter((0..n).map(|_| {
                polled.set(polled.get() + 1);
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"12345"))
            }))
        };
        assert!(collect_capped(chunks(1000), 12).await.unwrap().is_none());
        assert_eq!(polled.get(), 3);
        assert_eq!(
            collect_capped(chunks(2), 10).await.unwrap().as_deref(),
            Some(&b"1234512345"[..])
        );
    }

    #[tokio::test]
    async fn apply_update_within_cap_succeeds() {
        // Mirror of the previous test: same tight cap, but the update
        // is small enough that `doc_bytes + update.len()` stays under
        // the cap. Sanity-checks that the check doesn't over-reject
        // on legitimately-sized edits at boot.
        let limits = CollabLimits {
            max_doc_bytes: 200,
            ..CollabLimits::default()
        };
        let svc = service_with_seed("", limits);
        let file_id = Uuid::new_v4();
        let session = svc.attach_file(Uuid::nil(), file_id).await.unwrap();

        let client = Doc::new();
        {
            let text = client.get_or_insert_text(ROOT_TEXT_NAME);
            let mut txn = client.transact_mut();
            text.insert(&mut txn, 0, "hi");
        }
        let small_delta = client
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        session
            .apply_update(Uuid::nil(), small_delta)
            .await
            .expect("under-cap update must apply");
        assert_eq!(session.get_text().await.unwrap(), "hi");
    }

    // ── The file changes outside the session ─────────────────────────

    /// A file row: content plus hash, read and compare-and-swapped as one.
    struct FileStub {
        content: Mutex<Vec<u8>>,
        /// Content put in place right after the next hash read.
        write_after_hash_read: Mutex<Option<&'static str>>,
        hash_unreadable: Mutex<bool>,
    }
    impl FileStub {
        fn hash(&self) -> String {
            format!("blob-{}", blake3::hash(&self.content.lock().unwrap()))
        }
        fn put(&self, text: &str) {
            *self.content.lock().unwrap() = text.as_bytes().to_vec();
        }
        fn text(&self) -> String {
            String::from_utf8(self.content.lock().unwrap().clone()).unwrap()
        }
    }
    #[async_trait]
    impl DocContentReader for FileStub {
        async fn read_content(
            &self,
            _: Uuid,
            _: Uuid,
            max_bytes: usize,
        ) -> Result<Option<Vec<u8>>, DomainError> {
            let content = self.content.lock().unwrap().clone();
            Ok((content.len() <= max_bytes).then_some(content))
        }
        async fn current_blob_hash(&self, _: Uuid, _: Uuid) -> Result<Option<String>, DomainError> {
            if *self.hash_unreadable.lock().unwrap() {
                return Err(DomainError::internal_error("collab-test", "no database"));
            }
            let hash = self.hash();
            if let Some(text) = self.write_after_hash_read.lock().unwrap().take() {
                self.put(text);
            }
            Ok(Some(hash))
        }
    }
    #[async_trait]
    impl DocContentWriter for FileStub {
        async fn write_content(
            &self,
            _: Uuid,
            _: Uuid,
            content: Vec<u8>,
            expected: Option<String>,
        ) -> Result<String, DomainError> {
            if expected.is_some_and(|e| e != self.hash()) {
                return Err(DomainError::new(
                    ErrorKind::PreconditionFailed,
                    "collab-test",
                    "blob hash moved",
                ));
            }
            *self.content.lock().unwrap() = content;
            Ok(self.hash())
        }
    }

    struct World {
        repo: Arc<MemRepo>,
        file: Arc<FileStub>,
        id: Uuid,
        user: Uuid,
    }
    impl World {
        fn new(text: &str) -> Self {
            Self {
                repo: Arc::new(MemRepo::new()),
                file: Arc::new(FileStub {
                    content: Mutex::new(text.as_bytes().to_vec()),
                    write_after_hash_read: Mutex::new(None),
                    hash_unreadable: Mutex::new(false),
                }),
                id: Uuid::new_v4(),
                user: Uuid::new_v4(),
            }
        }
        /// A server process: a second call is a restart on the same database.
        fn boot(&self) -> CollabSessionService {
            self.boot_with(Arc::new(AllowAll))
        }
        fn boot_with(&self, gate: Arc<dyn CollabAuthzGate>) -> CollabSessionService {
            self.boot_limited(gate, CollabLimits::default().max_doc_bytes)
        }
        fn boot_limited(
            &self,
            gate: Arc<dyn CollabAuthzGate>,
            max_doc_bytes: usize,
        ) -> CollabSessionService {
            CollabSessionService::new(
                self.repo.clone(),
                self.file.clone(),
                self.file.clone(),
                gate,
                CollabLimits {
                    debounce_idle: Duration::from_millis(100),
                    debounce_max: Duration::from_millis(500),
                    debounce_tick: Duration::from_millis(20),
                    max_doc_bytes,
                    ..CollabLimits::default()
                },
            )
        }
        async fn open(&self, svc: &CollabSessionService) -> CollabSession {
            svc.attach_file(self.user, self.id).await.unwrap()
        }
        /// Leave a saved session behind whose text never reached the file.
        async fn crash_with_unsaved_text(&self) -> String {
            let session = self.open(&self.boot()).await;
            dirty(&session, self.user, "UNSAVED").await;
            session.force_snapshot().await.unwrap();
            let text = session.get_text().await.unwrap();
            session.shutdown().await;
            text
        }
    }

    async fn next_eviction(rx: &mut broadcast::Receiver<CollabBroadcast>) -> String {
        loop {
            let (kind, payload) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("an eviction within 2s")
                .expect("channel open until the eviction");
            if kind == INTERNAL_KIND_EVICTED {
                return String::from_utf8(payload).unwrap();
            }
        }
    }

    /// Open, close, change the file elsewhere, open again: the old text came
    /// back, and the next keystroke wrote it over the new file. Nothing here
    /// tells the service about the write, as after a crash.
    #[tokio::test]
    async fn reopening_shows_a_file_changed_elsewhere() {
        for edited in [false, true] {
            for restarted in [false, true] {
                let w = World::new("old");
                let mut svc = w.boot();
                let session = w.open(&svc).await;
                if edited {
                    dirty(&session, w.user, "x").await;
                    assert!(session.flush_to_blob().await.unwrap());
                }
                svc.shutdown(w.id).await;
                if restarted {
                    svc = w.boot();
                }
                w.file.put("new");

                let session = w.open(&svc).await;
                assert_eq!(session.get_text().await.unwrap(), "new");
                dirty(&session, w.user, "x").await;
                assert!(session.flush_to_blob().await.unwrap());
                assert!(w.file.text().contains("new"));
            }
        }
    }

    /// A crash after the blob swap, before its record: our own flush must not
    /// look like somebody else's, or clients on the old document lose touch.
    #[tokio::test]
    async fn own_flush_without_its_record_keeps_the_session() {
        let w = World::new("old");
        let text = w.crash_with_unsaved_text().await;
        w.file.put(&text);

        let before = w.repo.load(w.id).await.unwrap().unwrap().state;
        let session = w.open(&w.boot()).await;
        assert_eq!(session.get_text().await.unwrap(), text);
        let sv = doc_from_state(&before)
            .unwrap()
            .transact()
            .state_vector()
            .encode_v1();
        let diff = session.sync_step_1(sv).await.unwrap();
        assert!(diff.len() <= 2, "same document, nothing new: {diff:?}");
        dirty(&session, w.user, "x").await;
        assert!(session.flush_to_blob().await.unwrap());
    }

    /// The size check must not hide unsaved text: when the new file is too
    /// large to open, the text still has to be offered.
    #[tokio::test]
    async fn unsaved_text_is_offered_when_the_new_file_is_too_large() {
        let w = World::new("old");
        let text = w.crash_with_unsaved_text().await;
        w.file.put(&"x".repeat(5000));
        let svc = w.boot_limited(Arc::new(AllowAll), 100);
        assert!(matches!(
            svc.attach_file(w.user, w.id).await,
            Err(CollabError::DocTooLarge { .. })
        ));
        let offer = svc.unsaved_text_with_perms(w.user, w.id).await.unwrap();
        let (hash, offered) = offer.expect("the text is offered");
        assert_eq!(offered, text);

        // Confirmed once is enough: the refused open left its row behind, and
        // every further one offered the same text again.
        svc.confirm_unsaved_text_with_perms(w.user, w.id, &hash)
            .await
            .unwrap();
        assert!(svc.attach_file(w.user, w.id).await.is_err());
        let offer = svc.unsaved_text_with_perms(w.user, w.id).await.unwrap();
        assert!(offer.is_none(), "offered again: {offer:?}");
        // Nor does it come back over the restored original.
        w.file.put("old");
        let session = w.open(&w.boot()).await;
        assert_eq!(session.get_text().await.unwrap(), "old");
    }

    /// The limit is about the file. A long editing history must not close it.
    #[tokio::test]
    async fn a_small_file_with_a_long_history_opens() {
        let w = World::new("");
        w.open(&w.boot()).await;
        {
            let mut rows = w.repo.rows.write().await;
            let row = rows.get_mut(&w.id).unwrap();
            for _ in 0..90 {
                let doc = doc_from_state(&row.state).unwrap();
                let content = doc.get_or_insert_text(ROOT_TEXT_NAME);
                content.insert(&mut doc.transact_mut(), 0, "x");
                let txn = doc.transact();
                row.state = txn.encode_state_as_update_v1(&StateVector::default());
            }
            assert!(row.state.len() > 100 + STATE_FRAMING_SLACK);
            w.file.put(&"x".repeat(90));
            row.blob_hash = Some(w.file.hash());
            row.last_flushed_content_hash = Some(text_hash(&"x".repeat(90)));
        }
        let session = w.open(&w.boot_limited(Arc::new(AllowAll), 100)).await;
        assert_eq!(session.get_text().await.unwrap(), "x".repeat(90));
        let offer = w.boot().unsaved_text_with_perms(w.user, w.id).await;
        assert!(offer.unwrap().is_none());
    }

    /// A saved session over the limit, e.g. from before it applied to opening:
    /// refused while it is all in the file, opened while it holds unsaved text,
    /// and no obstacle once the file is small again.
    #[tokio::test]
    async fn a_saved_session_over_the_limit_never_costs_text_or_the_file() {
        let small = |w: &World| w.boot_limited(Arc::new(AllowAll), 100);

        let w = World::new(&"x".repeat(5000));
        w.boot().attach_file(w.user, w.id).await.unwrap();
        assert!(matches!(
            small(&w).attach_file(w.user, w.id).await,
            Err(CollabError::DocTooLarge { .. })
        ));
        w.file.put("short");
        let session = w.open(&small(&w)).await;
        assert_eq!(session.get_text().await.unwrap(), "short");

        let w = World::new(&"x".repeat(5000));
        let text = w.crash_with_unsaved_text().await;
        let session = w.open(&small(&w)).await;
        assert_eq!(session.get_text().await.unwrap(), text);
    }

    /// Unsaved text and a changed file: the file opens as it is, and the text
    /// waits until somebody confirms having stored it.
    #[tokio::test]
    async fn unsaved_text_over_a_changed_file_waits_for_a_confirmation() {
        for legacy in [false, true] {
            let w = World::new("old");
            let text = w.crash_with_unsaved_text().await;
            if legacy {
                let mut rows = w.repo.rows.write().await;
                let row = rows.get_mut(&w.id).unwrap();
                row.blob_hash = None;
                row.last_flushed_content_hash = None;
            }
            w.file.put("new");

            let mut hash = String::new();
            for _ in 0..2 {
                let svc = w.boot();
                let session = w.open(&svc).await;
                assert_eq!(session.get_text().await.unwrap(), "new");
                let offer = svc.unsaved_text_with_perms(w.user, w.id).await.unwrap();
                let offered;
                (hash, offered) = offer.expect("still there, nobody confirmed");
                assert_eq!(offered, text);
                svc.shutdown(w.id).await;
            }
            assert_eq!(w.file.text(), "new");

            let svc = w.boot();
            let wrong = text_hash("something else");
            for (hash, dropped) in [(&wrong, false), (&hash, true)] {
                let confirmed = svc
                    .confirm_unsaved_text_with_perms(w.user, w.id, hash)
                    .await;
                assert_eq!(confirmed.unwrap(), dropped);
                w.open(&svc).await;
                let left = svc.unsaved_text_with_perms(w.user, w.id).await.unwrap();
                assert_eq!(left.is_none(), dropped);
            }
        }
    }

    /// Rows from before the upgrade: a text hash if ever flushed, no blob hash.
    #[tokio::test]
    async fn sessions_saved_before_the_upgrade_follow_the_text() {
        for (on_disk, expected) in [("new", "new"), ("old", "old")] {
            let w = World::new("old");
            let svc = w.boot();
            w.open(&svc).await;
            svc.shutdown(w.id).await;
            w.repo.rows.write().await.get_mut(&w.id).unwrap().blob_hash = None;
            w.file.put(on_disk);

            let session = w.open(&w.boot()).await;
            assert_eq!(session.get_text().await.unwrap(), expected);
            dirty(&session, w.user, "x").await;
            assert!(session.flush_to_blob().await.unwrap());
            let row = w.repo.load(w.id).await.unwrap().unwrap();
            assert_eq!(row.blob_hash, Some(w.file.hash()));
        }
    }

    /// A reader opens the file as it is, and gets no hold of the other text.
    #[tokio::test]
    async fn a_reader_neither_sees_nor_drops_unsaved_text() {
        let w = World::new("old");
        let text = w.crash_with_unsaved_text().await;
        w.file.put("new");
        let svc = w.boot_with(Arc::new(ReadOnly));
        let session = w.open(&svc).await;
        assert_eq!(session.get_text().await.unwrap(), "new");
        assert!(svc.unsaved_text_with_perms(w.user, w.id).await.is_err());
        let confirmed = svc
            .confirm_unsaved_text_with_perms(w.user, w.id, &text_hash(&text))
            .await;
        assert!(confirmed.is_err());
        assert!(w.repo.oldest_unsaved_text(w.id).await.unwrap().is_some());
    }

    /// Without the hash every flush would be blind.
    #[tokio::test]
    async fn attach_fails_when_the_blob_hash_cannot_be_read() {
        let w = World::new("old");
        let svc = w.boot();
        *w.file.hash_unreadable.lock().unwrap() = true;
        assert!(svc.attach_file(w.user, w.id).await.is_err());
        *w.file.hash_unreadable.lock().unwrap() = false;
        w.open(&svc).await;
        svc.shutdown(w.id).await;
        *w.file.hash_unreadable.lock().unwrap() = true;
        assert!(svc.attach_file(w.user, w.id).await.is_err());
    }

    /// Hash and content are two reads. A write between them must fail the
    /// flush, not be overwritten by it.
    #[tokio::test]
    async fn a_write_between_the_attach_reads_is_not_overwritten() {
        let w = World::new("old");
        *w.file.write_after_hash_read.lock().unwrap() = Some("new");
        let session = w.open(&w.boot()).await;
        dirty(&session, w.user, "x").await;
        assert!(session.flush_to_blob().await.is_err());
        assert_eq!(w.file.text(), "new");
    }

    /// The hook ended a session with typing not yet flushed as if nothing was
    /// pending, so no client kept a copy.
    #[tokio::test]
    async fn eviction_by_an_external_write_reports_unsaved_text() {
        for (unsaved, reason) in [(true, "external_write_conflict"), (false, "external_write")] {
            let w = World::new("old");
            let svc = w.boot();
            let session = w.open(&svc).await;
            let mut rx = session.subscribe_updates().await.unwrap();
            if unsaved {
                dirty(&session, w.user, "x").await;
            }
            w.file.put("new");
            svc.evict_sessions_for_file(w.id, "external_write").await;
            assert_eq!(next_eviction(&mut rx).await, reason);
            // Put aside before the clients are told, so they can ask for it.
            let kept = w.repo.oldest_unsaved_text(w.id).await.unwrap();
            assert_eq!(kept.is_some(), unsaved);
            assert_eq!(w.open(&svc).await.get_text().await.unwrap(), "new");
        }
    }

    /// The sweep dropped saved text that had never reached the file.
    #[tokio::test]
    async fn idle_gc_keeps_text_that_is_not_in_the_file() {
        let w = World::new("old");
        let text = w.crash_with_unsaved_text().await;
        let svc = w.boot();
        let cutoff = Utc::now() + chrono::Duration::hours(1);
        assert_eq!(svc.gc_stale(cutoff, 10).await.unwrap(), 0);

        let session = w.open(&svc).await;
        assert_eq!(session.get_text().await.unwrap(), text);
        assert_eq!(svc.gc_stale(cutoff, 10).await.unwrap(), 1);
        assert_eq!(w.file.text(), text);
    }

    /// Never flushed before the upgrade, or not readable: not known to be in
    /// the file. One such row must not stop the sweep for the others either.
    #[tokio::test]
    async fn idle_gc_keeps_rows_it_cannot_judge() {
        for broken in [false, true] {
            let w = World::new("old");
            w.crash_with_unsaved_text().await;
            {
                let mut rows = w.repo.rows.write().await;
                let row = rows.get_mut(&w.id).unwrap();
                row.last_flushed_content_hash = None;
                if broken {
                    row.state = vec![0xff; 3];
                }
            }
            let svc = w.boot();
            let cutoff = Utc::now() + chrono::Duration::hours(1);
            assert_eq!(svc.gc_stale(cutoff, 10).await.unwrap(), 0);
            assert!(w.repo.load(w.id).await.unwrap().is_some());
        }
    }

    /// The server died before the flush. The editor showed the text as saved
    /// while the file kept the old one until somebody typed.
    #[tokio::test]
    async fn opening_finishes_a_flush_lost_in_a_crash() {
        let w = World::new("old");
        let text = w.crash_with_unsaved_text().await;
        let svc = w.boot();
        w.open(&svc).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(w.file.text(), text);
    }

    /// A client that slept through an external write came back with the old
    /// document: both texts appeared in one editor.
    #[tokio::test]
    async fn a_client_of_the_replaced_document_is_not_merged() {
        let w = World::new("old");
        let svc = w.boot();
        let sv_of = |state: Vec<u8>| {
            let doc = doc_from_state(&state).unwrap();
            let sv = doc.transact().state_vector();
            sv.encode_v1()
        };
        let empty = StateVector::default().encode_v1();
        let session = w.open(&svc).await;
        let old = sv_of(session.sync_step_1(empty.clone()).await.unwrap());
        assert!(session.sync_step_1(old.clone()).await.is_ok());
        for replaced_by in ["new", ""] {
            svc.shutdown(w.id).await;
            w.file.put(replaced_by);
            let session = w.open(&svc).await;
            assert!(matches!(
                session.sync_step_1(old.clone()).await,
                Err(CollabError::OtherDocument)
            ));
            assert!(session.sync_step_1(empty.clone()).await.is_ok());
        }
    }

    /// The sweep ended the session under an open editor. The next one did not
    /// know the document, so everything typed after a pause was lost.
    #[tokio::test]
    async fn idle_gc_leaves_an_open_document_alone() {
        let w = World::new("base");
        let svc = w.boot();
        let session = w.open(&svc).await;
        let rx = session.subscribe_updates().await.unwrap();
        let cutoff = Utc::now() + chrono::Duration::hours(1);
        assert_eq!(svc.gc_stale(cutoff, 10).await.unwrap(), 0);
        assert!(!session.inbox.is_closed());
        drop(rx);
        assert_eq!(svc.gc_stale(cutoff, 10).await.unwrap(), 1);
    }
}
