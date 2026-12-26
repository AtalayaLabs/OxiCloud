use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use dashmap::{DashMap, Entry};
use tokio::fs;
use uuid::Uuid;

use crate::common::errors::{DomainError, ErrorKind, Result};
use crate::infrastructure::services::chunked_upload_service::SESSION_EXPIRATION;

/// In-RAM running byte counter per upload session (`user/upload_id` →
/// bytes accepted so far). The per-chunk quota gate used to recompute
/// this by listing the whole session directory and stat-ing every chunk
/// on EVERY chunk PUT — O(k) stats for chunk k, O(N²/2) over an upload
/// (~500k stats for a 10 GB / 1000-chunk upload). The counter makes the
/// gate O(1); a cache miss (process restart, eviction) lazily rebuilds
/// from the directory listing, so crash-correctness is unchanged
/// (benches/NC-CHUNK-GATE.md). Sessions are forgotten on cleanup; the
/// TTL reaps counters for sessions the client abandoned.
fn build_session_bytes_cache() -> moka::sync::Cache<String, u64> {
    moka::sync::Cache::builder()
        .max_capacity(100_000)
        .time_to_idle(Duration::from_secs(24 * 3600))
        .build()
}

#[derive(Clone)]
pub struct NextcloudChunkedUploadService {
    pub base_dir: PathBuf,
    /// See [`build_session_bytes_cache`]. Cloning the service shares the
    /// counter (moka `Cache` clones are handles to the same store).
    session_bytes: moka::sync::Cache<String, u64>,
}

impl NextcloudChunkedUploadService {
    /// Where the sessions live below the shared chunk root.
    pub const SUBDIR: &'static str = "nextcloud";

    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            session_bytes: build_session_bytes_cache(),
        }
    }

    pub fn new_stub() -> Self {
        Self {
            base_dir: PathBuf::from("./storage/.uploads/nextcloud"),
            session_bytes: build_session_bytes_cache(),
        }
    }

    fn bytes_key(user: &str, upload_id: &str) -> String {
        format!("{user}/{upload_id}")
    }

    /// Session bytes accepted so far, if the counter is warm.
    /// `None` = rebuild from the directory listing and call
    /// [`Self::set_session_bytes`].
    pub fn cached_session_bytes(&self, user: &str, upload_id: &str) -> Option<u64> {
        self.session_bytes.get(&Self::bytes_key(user, upload_id))
    }

    /// Seed / overwrite the session counter (post-rebuild or on MKCOL).
    pub fn set_session_bytes(&self, user: &str, upload_id: &str, bytes: u64) {
        self.session_bytes
            .insert(Self::bytes_key(user, upload_id), bytes);
    }

    /// Add an accepted chunk's bytes to the counter (no-op when cold —
    /// the next gate rebuilds from disk). Two racing PUTs on one session
    /// could drop an increment; the counter is a gate hint, and the
    /// MOVE-time quota check stays authoritative.
    pub fn bump_session_bytes(&self, user: &str, upload_id: &str, delta: u64) {
        let key = Self::bytes_key(user, upload_id);
        if let Some(current) = self.session_bytes.get(&key) {
            self.session_bytes
                .insert(key, current.saturating_add(delta));
        }
    }

    /// Drop the counter (session cleanup, or a chunk overwrite made the
    /// running total untrustworthy — rebuilt lazily on next use).
    pub fn forget_session_bytes(&self, user: &str, upload_id: &str) {
        self.session_bytes
            .invalidate(&Self::bytes_key(user, upload_id));
    }

    /// Validate that a path component contains no traversal characters.
    fn validate_path_component(name: &str, label: &str) -> Result<()> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name == "."
        {
            return Err(DomainError::validation_error(format!(
                "ChunkedUpload: invalid {}: contains path traversal characters",
                label
            )));
        }
        Ok(())
    }

    /// Build a session directory path and verify it's inside base_dir.
    fn safe_session_dir(&self, user: &str, upload_id: &str) -> Result<PathBuf> {
        Self::validate_path_component(user, "username")?;
        Self::validate_path_component(upload_id, "upload_id")?;
        if upload_id.starts_with('.') {
            return Err(DomainError::validation_error(
                "ChunkedUpload: upload_id must not start with a dot",
            ));
        }
        Ok(self.base_dir.join(user).join(upload_id))
    }

    /// Create a new upload session directory.
    pub async fn create_session(&self, user: &str, upload_id: &str) -> Result<()> {
        let session_dir = self.safe_session_dir(user, upload_id)?;
        let _claim = SessionClaim::new(&session_dir).ok_or_else(|| busy(upload_id))?;
        fs::create_dir_all(self.base_dir.join(user))
            .await
            .map_err(io_error)?;
        // Not over an existing one: its chunks would end up in the new file.
        fs::create_dir(&session_dir)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => DomainError::operation_not_supported(
                    "ChunkedUpload",
                    "This upload session already exists",
                ),
                _ => io_error(e),
            })?;
        self.set_session_bytes(user, upload_id, 0);
        Ok(())
    }

    /// Resolve and validate the filesystem path for a chunk file.
    ///
    /// Public so the interface layer can stream an HTTP body straight into
    /// the chunk file without copying through the service. The service
    /// retains responsibility for path-component validation; the caller
    /// owns the I/O (open, write, fsync, size enforcement, cleanup on
    /// failure). All three `validate_path_component` calls run before the
    /// path is constructed, so a returned `PathBuf` is always inside
    /// `base_dir/{user}/{upload_id}`.
    pub fn safe_chunk_path(
        &self,
        user: &str,
        upload_id: &str,
        chunk_name: &str,
    ) -> Result<PathBuf> {
        Self::validate_path_component(chunk_name, "chunk_name")?;
        Ok(self.safe_session_dir(user, upload_id)?.join(chunk_name))
    }

    /// Store a chunk in the session directory. Buffers `data` in memory —
    /// use [`safe_chunk_path`](Self::safe_chunk_path) + the
    /// `interfaces/upload_ingest::stream_body_to_path` helper to stream the
    /// HTTP body directly to disk and avoid materialising the whole chunk
    /// in RAM.
    ///
    /// Uses `tokio::fs::write` (single `spawn_blocking` around
    /// `std::fs::write`) rather than manually driving
    /// `create + write_all` and letting the tokio handle drop close the
    /// fd. The manual shape leaked a race: `tokio::fs::File::drop`
    /// dispatches `close(2)` to the blocking pool without awaiting it,
    /// and until close completes the dirent update may not be visible
    /// to a subsequent `read_dir` — on macOS APFS routinely, on Linux
    /// under I/O contention. In practice that turned into
    /// `ordered_chunk_paths` silently missing a just-uploaded chunk;
    /// the NC assembly path (`handle_assemble` → `ordered_chunk_paths`)
    /// would then produce a truncated file with no error to the client.
    /// `std::fs::write` opens, writes, and synchronously closes before
    /// returning, so the dirent is guaranteed visible on `.await`.
    pub async fn store_chunk(
        &self,
        user: &str,
        upload_id: &str,
        chunk_name: &str,
        data: &[u8],
    ) -> Result<()> {
        let chunk_path = self.safe_chunk_path(user, upload_id, chunk_name)?;
        let overwrite = fs::metadata(&chunk_path).await.is_ok();
        fs::write(&chunk_path, data)
            .await
            .map_err(|e| DomainError::internal_error("ChunkedUpload", e.to_string()))?;
        if overwrite {
            // Retried chunk — running total is stale; rebuild lazily.
            self.forget_session_bytes(user, upload_id);
        } else {
            self.bump_session_bytes(user, upload_id, data.len() as u64);
        }
        Ok(())
    }

    /// Keep every other request away from the session, to assemble or delete it.
    /// An assembly that ran into a deletion stored what was left of the chunks.
    ///
    /// `NotFound` = no such session, `AlreadyExists` = another request has it.
    pub async fn claim_session(&self, user: &str, upload_id: &str) -> Result<SessionClaim> {
        let dir = self.safe_session_dir(user, upload_id)?;
        let claim = SessionClaim::new(&dir).ok_or_else(|| busy(upload_id))?;
        if !fs::try_exists(&dir).await.map_err(io_error)? {
            return Err(DomainError::not_found("Upload session", upload_id));
        }
        self.forget_session_bytes(user, upload_id);
        Ok(claim)
    }

    /// Put a received chunk in its place. Refused while the session is claimed:
    /// the assembly has listed its chunks and would leave this one out.
    pub fn place_chunk(
        &self,
        user: &str,
        upload_id: &str,
        chunk_name: &str,
        part: tempfile::TempPath,
    ) -> Result<()> {
        let chunk = self.safe_chunk_path(user, upload_id, chunk_name)?;
        self.unless_claimed(user, upload_id, || {
            part.persist(&chunk).map_err(|e| e.error)
        })
    }

    /// Delete one chunk of a session.
    pub fn delete_chunk(&self, user: &str, upload_id: &str, chunk_name: &str) -> Result<()> {
        let chunk = self.safe_chunk_path(user, upload_id, chunk_name)?;
        self.unless_claimed(user, upload_id, || std::fs::remove_file(&chunk))?;
        self.forget_session_bytes(user, upload_id);
        Ok(())
    }

    /// Run one quick file operation; nobody can claim the session meanwhile.
    fn unless_claimed(
        &self,
        user: &str,
        upload_id: &str,
        operation: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<()> {
        match CLAIMED.entry(self.safe_session_dir(user, upload_id)?) {
            Entry::Occupied(_) => Err(busy(upload_id)),
            // Holds the lock of the entry until it is dropped.
            Entry::Vacant(_free) => operation().map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => DomainError::not_found("Upload", upload_id),
                _ => io_error(e),
            }),
        }
    }

    /// Delete the upload session. One that does not exist is no error.
    pub async fn cleanup(&self, user: &str, upload_id: &str) -> Result<()> {
        match self.claim_session(user, upload_id).await {
            Ok(claim) => claim.remove().await.map_err(io_error),
            Err(e) if e.kind == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Remove sessions under `base_dir` with no activity for
    /// [`SESSION_EXPIRATION`]; returns `(removed, failures)`.
    ///
    /// Activity is the newest mtime of the directory and its chunks, so a
    /// long upload or a client that resumes within the window is kept.
    /// Anything that cannot be read is kept and counted as a failure.
    pub async fn sweep_abandoned(base_dir: &Path) -> (u64, u64) {
        let (mut removed, mut failures) = (0, 0);
        let users = match subdirs(base_dir).await {
            Ok(users) => users,
            // No NextCloud client ever uploaded in chunks.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (0, 0),
            Err(e) => {
                sweep_failed(base_dir, &e);
                return (0, 1);
            }
        };
        for user_dir in users {
            let sessions = match subdirs(&user_dir).await {
                Ok(sessions) => sessions,
                Err(e) => {
                    sweep_failed(&user_dir, &e);
                    failures += 1;
                    continue;
                }
            };
            for session in sessions {
                let result = match remove_if_abandoned(&session).await {
                    Ok(false) => continue,
                    Ok(true) => Ok(()),
                    Err(e) => Err(e),
                };
                match result {
                    Ok(()) => {
                        removed += 1;
                        tracing::info!("🧹 Removed abandoned NC upload: {}", session.display());
                    }
                    // Completed or aborted by its client in the meantime.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        sweep_failed(&session, &e);
                        failures += 1;
                    }
                }
            }
        }
        (removed, failures)
    }

    /// Check if a session directory exists.
    pub async fn session_exists(&self, user: &str, upload_id: &str) -> bool {
        self.safe_session_dir(user, upload_id)
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    /// Enumerate the chunks already stored in a session, plus the
    /// session directory's own mtime. Used by the PROPFIND handler
    /// to drive NextCloud's resume-upload flow — the Android client
    /// (and several mobile clients) issue PROPFIND on the session
    /// URL to discover which chunks are already uploaded, then only
    /// PUT the missing ones.
    ///
    /// Returns `None` when the session directory doesn't exist
    /// (handler maps to 404). The `.file` and `.assembled` markers
    /// are filtered out — they're internal bookkeeping, not real
    /// chunks the client uploaded.
    pub async fn list_chunks(&self, user: &str, upload_id: &str) -> Result<Option<SessionListing>> {
        let session_dir = self.safe_session_dir(user, upload_id)?;
        if !session_dir.exists() {
            return Ok(None);
        }

        let session_meta = fs::metadata(&session_dir)
            .await
            .map_err(|e| DomainError::internal_error("ChunkedUpload", e.to_string()))?;
        let session_mtime = session_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let chunks = chunks_in(&session_dir).await?;

        Ok(Some(SessionListing {
            session_mtime,
            chunks,
        }))
    }
}

/// Sessions that one request has for itself, by directory. In memory only:
/// after a crash nothing is claimed and the client can complete its upload.
static CLAIMED: LazyLock<DashMap<PathBuf, ()>> = LazyLock::new(DashMap::new);

/// Prefix of a session directory that is being deleted. A client cannot reach
/// it, no upload_id starts with a dot.
const REMOVED_PREFIX: &str = ".removed-";

fn busy(upload_id: &str) -> DomainError {
    DomainError::already_exists("Completion or removal of upload", upload_id)
}

fn io_error(e: std::io::Error) -> DomainError {
    DomainError::internal_error("ChunkedUpload", e.to_string())
}

/// The exclusive right to a session, given back on drop.
#[derive(Debug)]
pub struct SessionClaim {
    dir: PathBuf,
}

impl SessionClaim {
    fn new(dir: &Path) -> Option<Self> {
        match CLAIMED.entry(dir.to_path_buf()) {
            Entry::Occupied(_) => None,
            Entry::Vacant(free) => {
                free.insert(());
                Some(Self {
                    dir: dir.to_path_buf(),
                })
            }
        }
    }

    /// The chunk files in assembly order, and their total size.
    pub async fn chunks(&self) -> Result<(Vec<PathBuf>, u64)> {
        let chunks = chunks_in(&self.dir).await?;
        // The claim holds in this process only. Whoever deletes a session
        // renames it first: still here means the list is complete.
        if !fs::try_exists(&self.dir).await.map_err(io_error)? {
            let id = self.dir.file_name().unwrap_or_default().to_string_lossy();
            return Err(DomainError::not_found("Upload session", id));
        }
        let total = chunks.iter().map(|c| c.size).sum();
        let paths = chunks.iter().map(|c| self.dir.join(&c.name)).collect();
        Ok((paths, total))
    }

    /// Delete the session. Renamed first, so a deletion that stops half way
    /// never leaves a session with holes. After an error the sweep tries again.
    pub async fn remove(self) -> std::io::Result<()> {
        let removed = self
            .dir
            .with_file_name(format!("{REMOVED_PREFIX}{}", Uuid::new_v4()));
        std::fs::rename(&self.dir, &removed)?;
        fs::remove_dir_all(&removed).await
    }
}

impl Drop for SessionClaim {
    fn drop(&mut self) {
        CLAIMED.remove(&self.dir);
    }
}

/// Every chunk in a session directory, in assembly order.
async fn chunks_in(dir: &Path) -> Result<Vec<ChunkInfo>> {
    let mut chunks: Vec<ChunkInfo> = Vec::new();
    let mut entries = fs::read_dir(dir)
        .await
        .map_err(|e| DomainError::internal_error("ChunkedUpload", e.to_string()))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| DomainError::internal_error("ChunkedUpload", e.to_string()))?
    {
        let name = entry.file_name().to_string_lossy().to_string();
        // Filter internal markers — `.file` is the NC-protocol
        // assembly trigger target (it never reaches the disk
        // because MOVE redirects it), `.assembled` is the staging
        // file pre-streaming releases wrote (kept for sessions in
        // flight across an upgrade). Surfacing either to the
        // client would confuse its chunk-count check.
        if is_internal_name(&name) {
            continue;
        }
        let meta = entry
            .metadata()
            .await
            .map_err(|e| DomainError::internal_error("ChunkedUpload", e.to_string()))?;
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        chunks.push(ChunkInfo { name, size, mtime });
    }
    // Sort by chunk name so PROPFIND output is deterministic
    // (clients don't strictly require this, but reproducible
    // listings make debugging from logs much easier).
    chunks.sort_by(|a, b| compare_chunk_names(&a.name, &b.name));
    Ok(chunks)
}

/// Real subdirectories only: `file_type` does not follow symlinks.
async fn subdirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut entries = fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// `false` = in use. Looks before it claims, a claim refuses the requests of a
/// running upload, and once more after it.
async fn remove_if_abandoned(session: &Path) -> std::io::Result<bool> {
    if !is_abandoned(session).await? {
        return Ok(false);
    }
    let Some(claim) = SessionClaim::new(session) else {
        return Ok(false);
    };
    if !is_abandoned(session).await? {
        return Ok(false);
    }
    claim.remove().await?;
    Ok(true)
}

async fn is_abandoned(session: &Path) -> std::io::Result<bool> {
    let mut last_activity = fs::metadata(session).await?.modified()?;
    let mut entries = fs::read_dir(session).await?;
    while let Some(entry) = entries.next_entry().await? {
        last_activity = last_activity.max(entry.metadata().await?.modified()?);
    }
    // An mtime in the future is not old.
    Ok(last_activity
        .elapsed()
        .is_ok_and(|idle| idle > SESSION_EXPIRATION))
}

fn sweep_failed(path: &Path, error: &std::io::Error) {
    tracing::warn!(
        target: "audit",
        event = "uploads_cleanup.unlink_failed",
        reason = "nc_session_sweep_failed",
        path = %path.display(),
        error = %error,
        "👮🏻‍♂️ could not sweep an abandoned NextCloud upload; the next pass retries it",
    );
}

/// One chunk file inside an upload session.
#[derive(Debug, Clone)]
pub struct ChunkInfo {
    pub name: String,
    pub size: u64,
    pub mtime: u64,
}

/// What `list_chunks` returns: the session's own mtime (for the
/// collection's `<d:getlastmodified>`) plus the list of stored
/// chunks.
#[derive(Debug, Clone)]
pub struct SessionListing {
    pub session_mtime: u64,
    pub chunks: Vec<ChunkInfo>,
}

/// Prefix of a chunk that is still being received.
pub const PART_PREFIX: &str = ".part-";

/// Names in a session directory that are not chunks.
pub fn is_internal_name(name: &str) -> bool {
    name == ".file" || name == ".assembled" || name.starts_with(PART_PREFIX)
}

/// Assembly order of two chunk names. NextCloud chunking v2 names chunks
/// by their integer position (`1`..`10000`); the desktop client zero-pads
/// them but other clients send `1`, `2`, … `10`, `11`, where a plain string
/// sort would assemble `1, 10, 11, 2, …` and silently corrupt the file.
/// Integer names therefore compare numerically, ahead of any non-integer
/// name; ties (`1` vs `01`) and non-integer names fall back to string order.
fn compare_chunk_names(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_service() -> (NextcloudChunkedUploadService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let svc = NextcloudChunkedUploadService::new(dir.path().to_path_buf());
        (svc, dir)
    }

    #[tokio::test]
    async fn test_create_session() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-001").await.unwrap();
        assert!(svc.session_exists("alice", "upload-001").await);
    }

    #[tokio::test]
    async fn test_session_not_exists_before_create() {
        let (svc, _dir) = test_service();
        assert!(!svc.session_exists("alice", "upload-999").await);
    }

    /// Concatenate the session's chunk files in assembly order — mirrors
    /// what `upload_ingest::stream_from_files` feeds the CDC store.
    async fn concat_chunks(svc: &NextcloudChunkedUploadService, user: &str, id: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let claim = svc.claim_session(user, id).await.unwrap();
        for path in claim.chunks().await.unwrap().0 {
            out.extend_from_slice(&fs::read(&path).await.unwrap());
        }
        out
    }

    #[tokio::test]
    async fn test_store_and_order_chunks() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-002").await.unwrap();

        svc.store_chunk("alice", "upload-002", "00001", b"Hello, ")
            .await
            .unwrap();
        svc.store_chunk("alice", "upload-002", "00002", b"World!")
            .await
            .unwrap();

        assert_eq!(
            concat_chunks(&svc, "alice", "upload-002").await,
            b"Hello, World!"
        );
    }

    #[tokio::test]
    async fn test_chunk_paths_sorted_regardless_of_upload_order() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-003").await.unwrap();

        // Store out of order.
        svc.store_chunk("alice", "upload-003", "00003", b"C")
            .await
            .unwrap();
        svc.store_chunk("alice", "upload-003", "00001", b"A")
            .await
            .unwrap();
        svc.store_chunk("alice", "upload-003", "00002", b"B")
            .await
            .unwrap();

        // Chunks were stored in order 3,1,2 but must concatenate as "ABC".
        assert_eq!(concat_chunks(&svc, "alice", "upload-003").await, b"ABC");
    }

    /// #907: unpadded chunk names `1..11` were string-sorted, so the file
    /// was assembled as `1,10,11,2,…,9` and the MOVE still answered 201.
    #[tokio::test]
    async fn test_unpadded_chunk_names_assemble_in_numeric_order() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-006").await.unwrap();

        for i in 1..=11 {
            svc.store_chunk(
                "alice",
                "upload-006",
                &i.to_string(),
                format!("[{i}]").as_bytes(),
            )
            .await
            .unwrap();
        }

        assert_eq!(
            concat_chunks(&svc, "alice", "upload-006").await,
            b"[1][2][3][4][5][6][7][8][9][10][11]"
        );

        let listed: Vec<String> = svc
            .list_chunks("alice", "upload-006")
            .await
            .unwrap()
            .unwrap()
            .chunks
            .into_iter()
            .map(|c| c.name)
            .collect();
        let expected: Vec<String> = (1..=11).map(|i| i.to_string()).collect();
        assert_eq!(listed, expected);
    }

    #[tokio::test]
    async fn test_internal_markers_excluded_from_chunk_paths() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-005").await.unwrap();

        svc.store_chunk("alice", "upload-005", "00001", b"data")
            .await
            .unwrap();
        // Stale staging file from a pre-streaming release.
        svc.store_chunk("alice", "upload-005", ".assembled", b"old")
            .await
            .unwrap();
        // A chunk another request is still receiving.
        svc.store_chunk("alice", "upload-005", ".part-1", b"ha")
            .await
            .unwrap();

        let claim = svc.claim_session("alice", "upload-005").await.unwrap();
        let (paths, total) = claim.chunks().await.unwrap();
        assert_eq!(total, 4);
        assert_eq!(paths.len(), 1, "markers must be filtered out");
        assert!(paths[0].ends_with("00001"));
        let listed = svc.list_chunks("alice", "upload-005").await.unwrap();
        assert_eq!(listed.unwrap().chunks.len(), 1);
    }

    /// A MOVE sent twice, or a DELETE during the MOVE: the second request read a
    /// directory the first one was deleting and stored a shorter file.
    #[tokio::test]
    async fn only_one_request_gets_a_session() {
        let (svc, dir) = test_service();
        let part = || {
            let path = dir.path().join("alice/up/.part-1");
            std::fs::write(&path, b"more").unwrap();
            tempfile::TempPath::try_from_path(path).unwrap()
        };
        let busy = |r: Result<()>| assert_eq!(r.unwrap_err().kind, ErrorKind::AlreadyExists);
        svc.create_session("alice", "up").await.unwrap();
        svc.place_chunk("alice", "up", "00001", part()).unwrap();

        let claim = svc.claim_session("alice", "up").await.unwrap();
        busy(svc.claim_session("alice", "up").await.map(|_| ()));
        busy(svc.cleanup("alice", "up").await);
        busy(svc.create_session("alice", "up").await);
        busy(svc.place_chunk("alice", "up", "00002", part()));
        busy(svc.delete_chunk("alice", "up", "00001"));
        assert_eq!(claim.chunks().await.unwrap().1, 4);

        // Not completed: everything is still there for the next attempt.
        drop(claim);
        let again = svc.create_session("alice", "up").await;
        assert_eq!(again.unwrap_err().kind, ErrorKind::UnsupportedOperation);
        let claim = svc.claim_session("alice", "up").await.unwrap();
        assert_eq!(claim.chunks().await.unwrap().1, 4);
        claim.remove().await.unwrap();
        let gone = svc.claim_session("alice", "up").await;
        assert_eq!(gone.unwrap_err().kind, ErrorKind::NotFound);
        let user_dir = dir.path().join("alice");
        assert_eq!(std::fs::read_dir(user_dir).unwrap().count(), 0);
        assert!(svc.create_session("alice", ".removed-1").await.is_err());
    }

    #[tokio::test]
    async fn test_cleanup_removes_session() {
        let (svc, _dir) = test_service();
        svc.create_session("alice", "upload-004").await.unwrap();
        assert!(svc.session_exists("alice", "upload-004").await);

        svc.cleanup("alice", "upload-004").await.unwrap();
        assert!(!svc.session_exists("alice", "upload-004").await);
    }

    #[tokio::test]
    async fn test_cleanup_nonexistent_session_is_ok() {
        let (svc, _dir) = test_service();
        // Should not error.
        svc.cleanup("alice", "nonexistent").await.unwrap();
    }
}
