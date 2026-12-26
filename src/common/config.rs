use std::env;
use std::path::PathBuf;
use std::time::Duration;

use crate::infrastructure::services::timeout_blob_backend::TimeoutPolicy;

/// Cache configuration
#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// TTL for file cache entries (ms)
    pub file_ttl_ms: u64,
    /// TTL for directory cache entries (ms)
    pub directory_ttl_ms: u64,
    /// Maximum number of cache entries
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            file_ttl_ms: 60_000,       // 1 minute
            directory_ttl_ms: 120_000, // 2 minutes
            max_entries: 10_000,       // 10,000 entries
        }
    }
}

/// Timeout configuration for different operations
#[derive(Debug, Clone)]
pub struct TimeoutConfig {
    /// Timeout for file operations (ms)
    pub file_operation_ms: u64,
    /// Timeout for directory operations (ms)
    pub dir_operation_ms: u64,
    /// Timeout for lock acquisition (ms)
    pub lock_acquisition_ms: u64,
    /// Timeout for network operations (ms)
    pub network_operation_ms: u64,
    /// Timeout for thumbnail generation (ms)
    pub thumbnail_generation_ms: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            file_operation_ms: 10000,       // 10 seconds
            dir_operation_ms: 30000,        // 30 seconds
            lock_acquisition_ms: 5000,      // 5 seconds
            network_operation_ms: 15000,    // 15 seconds
            thumbnail_generation_ms: 30000, // 30 seconds
        }
    }
}

impl TimeoutConfig {
    /// Gets a Duration for file operations
    pub fn file_timeout(&self) -> Duration {
        Duration::from_millis(self.file_operation_ms)
    }

    /// Gets a Duration for file write operations
    pub fn file_write_timeout(&self) -> Duration {
        Duration::from_millis(self.file_operation_ms)
    }

    /// Gets a Duration for file read operations
    pub fn file_read_timeout(&self) -> Duration {
        Duration::from_millis(self.file_operation_ms)
    }

    /// Gets a Duration for file delete operations
    pub fn file_delete_timeout(&self) -> Duration {
        Duration::from_millis(self.file_operation_ms)
    }

    /// Gets a Duration for directory operations
    pub fn dir_timeout(&self) -> Duration {
        Duration::from_millis(self.dir_operation_ms)
    }

    /// Gets a Duration for lock acquisition
    pub fn lock_timeout(&self) -> Duration {
        Duration::from_millis(self.lock_acquisition_ms)
    }

    /// Gets a Duration for network operations
    pub fn network_timeout(&self) -> Duration {
        Duration::from_millis(self.network_operation_ms)
    }

    /// Gets a Duration for thumbnail generation operations
    pub fn thumbnail_timeout(&self) -> Duration {
        Duration::from_millis(self.thumbnail_generation_ms)
    }
}

/// Configuration for large resource handling
#[derive(Debug, Clone)]
pub struct ResourceConfig {
    /// Threshold in MB to consider a file as large
    pub large_file_threshold_mb: u64,
    /// Entry threshold to consider a directory as large
    pub large_dir_threshold_entries: usize,
    /// Chunk size for large file processing (bytes)
    pub chunk_size_bytes: usize,
    /// File size limit for loading into memory (MB)
    pub max_in_memory_file_size_mb: u64,
}

impl Default for ResourceConfig {
    fn default() -> Self {
        Self {
            large_file_threshold_mb: 100,      // 100 MB
            large_dir_threshold_entries: 1000, // 1000 entries
            chunk_size_bytes: 1024 * 1024,     // 1 MB
            max_in_memory_file_size_mb: 50,    // 50 MB
        }
    }
}

impl ResourceConfig {
    /// Converts a size in bytes to MB
    pub fn bytes_to_mb(&self, bytes: u64) -> u64 {
        bytes / (1024 * 1024)
    }

    /// Determines if a file is considered large
    pub fn is_large_file(&self, size_bytes: u64) -> bool {
        self.bytes_to_mb(size_bytes) >= self.large_file_threshold_mb
    }

    /// Determines if a file is large enough for parallel processing
    pub fn needs_parallel_processing(&self, size_bytes: u64, config: &ConcurrencyConfig) -> bool {
        self.bytes_to_mb(size_bytes) >= config.min_size_for_parallel_chunks_mb
    }

    /// Determines if a file can be fully loaded into memory
    pub fn can_load_in_memory(&self, size_bytes: u64) -> bool {
        self.bytes_to_mb(size_bytes) <= self.max_in_memory_file_size_mb
    }

    /// Determines if a directory is considered large
    pub fn is_large_directory(&self, entry_count: usize) -> bool {
        entry_count >= self.large_dir_threshold_entries
    }

    /// Calculates the number of chunks for parallel processing
    pub fn calculate_optimal_chunks(&self, size_bytes: u64, config: &ConcurrencyConfig) -> usize {
        // If the file is not large enough, return 1
        if !self.needs_parallel_processing(size_bytes, config) {
            return 1;
        }

        // Calculate the number of chunks based on size
        let chunk_count = (size_bytes as usize).div_ceil(config.parallel_chunk_size_bytes);

        // Limit to the maximum number of parallel chunks
        chunk_count.min(config.max_parallel_chunks)
    }

    /// Calculates the optimal size of each chunk for parallel processing
    pub fn calculate_chunk_size(&self, file_size: u64, chunk_count: usize) -> usize {
        if chunk_count <= 1 {
            return file_size as usize;
        }

        // Distribute the size evenly among the chunks
        (file_size as usize).div_ceil(chunk_count)
    }
}

/// Configuration for concurrent operations
#[derive(Debug, Clone)]
pub struct ConcurrencyConfig {
    /// Maximum concurrent file tasks
    pub max_concurrent_files: usize,
    /// Maximum concurrent directory tasks
    pub max_concurrent_dirs: usize,
    /// Maximum concurrent IO operations
    pub max_concurrent_io: usize,
    /// Maximum chunks to process in parallel per file
    pub max_parallel_chunks: usize,
    /// Minimum file size (MB) to apply parallel chunk processing
    pub min_size_for_parallel_chunks_mb: u64,
    /// Chunk size for parallel processing (bytes)
    pub parallel_chunk_size_bytes: usize,
}

impl Default for ConcurrencyConfig {
    fn default() -> Self {
        Self {
            max_concurrent_files: 10,
            max_concurrent_dirs: 5,
            max_concurrent_io: 20,
            max_parallel_chunks: 8,
            min_size_for_parallel_chunks_mb: 200,       // 200 MB
            parallel_chunk_size_bytes: 8 * 1024 * 1024, // 8 MB
        }
    }
}

/// Storage configuration
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// Root directory for storage
    pub root_dir: String,
    /// Chunk size for file processing
    pub chunk_size: usize,
    /// Threshold for parallel processing
    pub parallel_threshold: usize,
    /// Retention days for files in the trash
    pub trash_retention_days: u32,
    /// Retention days for the RFC 6578 `sync-collection` change log
    /// (`storage.folder_sync_changes`). A client whose sync-token predates
    /// this window gets HTTP 507 and must do a fresh initial sync.
    /// Default 30, matching `trash_retention_days`. Env:
    /// `OXICLOUD_SYNC_LOG_RETENTION_DAYS`.
    pub sync_log_retention_days: u32,
    /// How often the sync-log retention sweep runs, in hours. Default 1.
    /// Env: `OXICLOUD_SYNC_LOG_RETENTION_SWEEP_INTERVAL_HOURS`.
    pub sync_log_retention_sweep_interval_hours: u64,
    /// Row-count cap per collection in the RFC 6578 sync-collection change
    /// log, independent of `sync_log_retention_days`'s time-based cutoff —
    /// guards against a single pathologically churny collection ballooning
    /// the table within the retention window. Default 20_000. Env:
    /// `OXICLOUD_SYNC_LOG_MAX_ROWS_PER_COLLECTION`.
    pub sync_log_max_rows_per_collection: u32,
    /// Maximum upload file size in bytes (default: 10 GB).
    /// Applied as a hard limit to WebDAV PUT and streaming uploads.
    pub max_upload_size: usize,
    /// Maximum size of a single chunk in a chunked-upload session, in bytes
    /// (default: 100 MB). Distinct from [`max_upload_size`] (which bounds the
    /// total file size): NC desktop and other clients split large files into
    /// many smaller PUTs against `/dav/uploads/…`, so the per-chunk cap can
    /// be far tighter than the whole-file cap and prevents one HTTP request
    /// from monopolising server memory or disk. Env: `OXICLOUD_CHUNK_MAX_BYTES`.
    pub chunk_max_bytes: usize,
    /// Maximum size of a single non-chunked PUT body, in bytes (default:
    /// 1 GiB). Set below `max_upload_size` so files larger than this are
    /// pushed onto the chunked-upload protocol (`/api/uploads/…` or
    /// `/dav/uploads/…`) — which is resilient to mid-transfer failures,
    /// resumable, and bounded per-request by `chunk_max_bytes`. Without
    /// this cap a 10 GB direct PUT spools 10 GB to disk in a single
    /// request; a connection drop at 95 % loses everything. The server
    /// returns 413 with a "use chunked upload" hint when a direct PUT
    /// exceeds this cap. Env: `OXICLOUD_DIRECT_PUT_MAX_BYTES`.
    pub direct_put_max_bytes: usize,
    /// Root directory for chunked-upload sessions. When `Some`, chunks land
    /// under `{chunk_dir}/{upload_id}/` (REST) and
    /// `{chunk_dir}/nextcloud/{user}/{upload_id}/` (NC). When `None`, falls
    /// back to `{root_dir}/.uploads/`. Pointing this at the **same
    /// filesystem** as `.blobs/` keeps the final assembled-to-blob promotion
    /// an atomic `rename(2)` rather than a full cross-FS copy; pointing it
    /// at fast storage (NVMe) accelerates the chunk-write + assembly loop
    /// independently of where final blobs live. Env: `OXICLOUD_CHUNK_DIR`.
    pub chunk_dir: Option<PathBuf>,
    /// Interval (seconds) of the background sweep that reconciles every user's
    /// cached `storage_used_bytes` with the real sum of their files. Keeps the
    /// quota fresh for all mutations without recomputing on the request path.
    /// Default: 600 (10 min). Env: `OXICLOUD_STORAGE_USAGE_RECONCILE_SECS`.
    pub usage_reconcile_secs: u64,
    /// Interval (milliseconds) of the background job that drains
    /// `storage.tree_etag_dirty` and bumps folder `tree_modified_at`
    /// (collection ETags). Write paths only enqueue — this is the upper
    /// bound on how stale an ancestor folder's ETag can be after a change.
    /// Default: 500. Env: `OXICLOUD_TREE_ETAG_FLUSH_MS`.
    pub tree_etag_flush_ms: u64,
    /// Startup background migration that re-chunks legacy whole-file blobs
    /// (written before CDC chunking landed) into chunk manifests, so Range
    /// reads stop paying a full-blob read — and, with encryption enabled, a
    /// full-blob decrypt. Idempotent and incremental; a no-op (one COUNT
    /// query) once no legacy blobs remain. Disable on metered remote
    /// backends where the one-time re-read of every legacy blob should be
    /// scheduled deliberately. Default: true. Env: `OXICLOUD_LEGACY_RECHUNK`.
    pub legacy_rechunk_enabled: bool,
    /// Quotas stamped on accounts and shared drives at creation time.
    pub default_quotas: DefaultQuotas,
    /// Which blob storage backend to use (`local`, `s3`, or `azure`).
    pub backend: StorageBackendType,
    /// S3-compatible backend configuration (used when `backend == S3`).
    pub s3: Option<S3StorageConfig>,
    /// Azure Blob Storage configuration (used when `backend == Azure`).
    pub azure: Option<AzureStorageConfig>,
    /// Local disk cache for remote backends.
    pub cache: BlobCacheConfig,
    /// Client-side encryption.
    pub encryption: EncryptionConfig,
    /// Retry policy for remote backends.
    pub retry: RetryConfig,
    /// Wall-clock bounds on backend calls, so a stalled endpoint
    /// surfaces as a transient error instead of hanging indefinitely.
    pub timeout: TimeoutPolicy,
}

/// Quotas applied when none is given explicitly. One number for all three,
/// so an operator who never touches the knobs gets one figure to remember.
///
/// These are NOT the historical values — the comment here used to say they
/// were, which was the justification for the old ones. User went 1 GiB →
/// 10 GiB, admin 100 GiB → 10 GiB (the only one that shrank, and it was
/// already clamped to free disk space at creation, so 100 GiB mostly meant
/// "the disk"), and shared drives 0 → 10 GiB, which is a change of KIND:
/// they were unlimited before. `OXICLOUD_DEFAULT_SHARED_DRIVE_QUOTA_BYTES=0`
/// restores that.
///
/// Note what the user figure governs: a personal drive carries no quota of
/// its own, so the account's number caps the SUM across all of that user's
/// personal drives — 10 GiB total, not per drive. A shared drive carries its
/// own and counts against no account. See `docs/plan/drive.md` §7.
const DEFAULT_USER_QUOTA_BYTES: i64 = 10_737_418_240; // 10 GiB
const DEFAULT_ADMIN_QUOTA_BYTES: i64 = 10_737_418_240; // 10 GiB
const DEFAULT_SHARED_DRIVE_QUOTA_BYTES: i64 = 10_737_418_240; // 10 GiB

/// Default storage quotas, in bytes, for things created from now on.
///
/// `0` means unlimited, the same convention the quota checks already use.
/// Existing accounts and drives are never touched: these only decide what a
/// new row starts with, the admin quota endpoints stay the way to change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultQuotas {
    /// New non-admin accounts: self-registration, OIDC auto-provisioning,
    /// admin-created users without a quota, external → internal promotion.
    /// Env: `OXICLOUD_DEFAULT_USER_QUOTA_BYTES`.
    pub user_bytes: i64,
    /// New admin accounts. Env: `OXICLOUD_DEFAULT_ADMIN_QUOTA_BYTES`.
    pub admin_bytes: i64,
    /// New shared drives created without an explicit `quota_bytes`.
    /// Env: `OXICLOUD_DEFAULT_SHARED_DRIVE_QUOTA_BYTES`.
    pub shared_drive_bytes: i64,
}

impl Default for DefaultQuotas {
    fn default() -> Self {
        Self {
            user_bytes: DEFAULT_USER_QUOTA_BYTES,
            admin_bytes: DEFAULT_ADMIN_QUOTA_BYTES,
            shared_drive_bytes: DEFAULT_SHARED_DRIVE_QUOTA_BYTES,
        }
    }
}

/// Parses a quota knob. An empty value counts as unset (`Ok(None)`).
/// Anything else that is not a non-negative integer is an error, and boot
/// refuses to continue: falling back to the default would quietly leave a
/// misconfigured deployment with a quota the operator did not ask for.
fn parse_quota_bytes(raw: &str) -> Result<Option<i64>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse::<i64>() {
        Ok(bytes) if bytes >= 0 => Ok(Some(bytes)),
        _ => Err(format!(
            "{raw:?} is not a byte count (a non-negative integer, 0 = unlimited)"
        )),
    }
}

/// Which blob storage backend to use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StorageBackendType {
    /// Local filesystem (default).
    #[default]
    Local,
    /// Any S3-compatible object store (AWS, Backblaze B2, R2, MinIO, …).
    S3,
    /// Azure Blob Storage.
    Azure,
}

/// Configuration for an S3-compatible blob storage backend.
#[derive(Debug, Clone)]
pub struct S3StorageConfig {
    /// Custom endpoint URL (required for non-AWS providers).
    pub endpoint_url: Option<String>,
    /// S3 bucket name.
    pub bucket: String,
    /// AWS region (default: `us-east-1`).
    pub region: String,
    /// Access key ID.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: String,
    /// Force path-style access (required for MinIO, R2, some providers).
    pub force_path_style: bool,
}

/// Configuration for Azure Blob Storage.
#[derive(Debug, Clone)]
pub struct AzureStorageConfig {
    /// Azure storage account name.
    pub account_name: String,
    /// Azure storage account key.
    pub account_key: String,
    /// Container name.
    pub container: String,
    /// Optional SAS token (alternative to account key).
    pub sas_token: Option<String>,
    /// Optional custom endpoint (Azurite emulator, private deployments,
    /// benches). `None` = the public cloud URL derived from the account
    /// name. Mirrors S3's `endpoint_url`.
    pub endpoint_url: Option<String>,
}

/// LRU local disk cache configuration for remote blob backends.
#[derive(Debug, Clone)]
pub struct BlobCacheConfig {
    /// Enable the LRU disk cache. Default `true`, and inert on a local
    /// backend: `di.rs` only builds the decorator when the ACTIVE backend
    /// is non-local, so a local deployment gets no wrapper, no
    /// `.blob-cache` directory and no `backend_cache_cleanup` job.
    pub enabled: bool,
    /// Maximum cache size in bytes (default: 15 GiB).
    pub max_size_bytes: u64,
    /// Cache directory path (default: `{root_dir}/.blob-cache`).
    pub cache_path: Option<String>,
}

impl Default for BlobCacheConfig {
    fn default() -> Self {
        Self {
            // On by default. Safe to default because the decorator is
            // gated on the active backend being remote — see the field
            // doc — so this changes nothing for a local deployment and
            // saves a remote round-trip per blob read for everyone else.
            enabled: true,
            // 15 GiB, not the 50 GB this used to default to. 50 GB was
            // chosen while the cache was opt-in, where an operator
            // enabling it was consenting to that footprint. As a DEFAULT
            // it would claim up to 50 GB of local disk on exactly the
            // deployments that chose remote storage to avoid needing
            // local disk — and nothing here checks free space first.
            // 15 GiB holds a substantial hot set; operators with room to
            // spare raise it with `OXICLOUD_STORAGE_CACHE_MAX_SIZE`.
            max_size_bytes: 15 * 1024 * 1024 * 1024, // 15 GiB
            cache_path: None,
        }
    }
}

/// Client-side encryption configuration.
#[derive(Debug, Clone)]
pub struct EncryptionConfig {
    /// Enable AES-256-GCM encryption for blobs at rest.
    pub enabled: bool,
    /// Base64-encoded 32-byte encryption key.
    pub key_base64: Option<String>,
}

impl Default for EncryptionConfig {
    #[allow(clippy::derivable_impls)]
    fn default() -> Self {
        Self {
            enabled: false,
            key_base64: None,
        }
    }
}

/// Retry policy configuration for remote backends.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Enable retry with exponential backoff.
    pub enabled: bool,
    /// Maximum number of retry attempts.
    pub max_retries: u32,
    /// Initial backoff in milliseconds.
    pub initial_backoff_ms: u64,
    /// Maximum backoff in milliseconds.
    pub max_backoff_ms: u64,
    /// Backoff multiplier.
    pub backoff_multiplier: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            initial_backoff_ms: 100,
            max_backoff_ms: 10_000,
            backoff_multiplier: 2.0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// K1: pair-list encryption config (post-storage-multi-entry,
// pre-v1-header). See `docs/plan/storage-key-rotation.md`.
//
// [`CipherKind`], [`KeyPair`] and [`parse_encryption_pair_list`]
// replace the singular pre-K1 `EncryptionCipher` + `encryption_key_base64`
// + `encryption_cipher` model with a list-of-pairs model where the
// last pair wins on writes and every pair is a candidate for reads.
// The `none` cipher is a first-class citizen so plaintext ↔ encrypted
// transitions can be expressed as a single pair-list evolution.
//
// K1.2 wires the pair-list into `NamedStorageEntry`; K2 replaces the
// on-disk format (`.blob` → v1 header at same suffix) and the read
// path (magic-byte dispatch + `<key_fp>` lookup). See the plan.
// ─────────────────────────────────────────────────────────────────────

/// The AEAD (or absence of one) used by a single [`KeyPair`].
///
/// * `AesGcm256` — the only real AEAD OxiCloud ships today. On the
///   wire (v1 header): `[12-byte nonce] [ciphertext] [16-byte tag]`.
/// * `None` — no cipher. A pair with `CipherKind::None` says
///   "writes routed to this pair produce raw plaintext". This is
///   what makes the encrypt-a-plaintext-deployment and
///   decrypt-an-encrypted-deployment recipes expressible without a
///   second storage entry — see `docs/plan/storage-key-rotation.md`
///   §"Encrypting a previously-plaintext deployment" and the
///   symmetric decrypt recipe.
///
/// The type is carried by the v1 on-disk header's cipher field
/// (indirectly via `<version>` in v1, but explicitly if a future
/// v2 adds a cipher byte to the header — the enum grows without
/// touching call sites).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherKind {
    /// AES-256 in Galois/Counter Mode. 96-bit nonce + 128-bit tag.
    /// The only real AEAD OxiCloud ships today. On the wire (v1
    /// header): `[12-byte nonce] [ciphertext] [16-byte tag]`.
    AesGcm256,
    /// No cipher. Writes produce raw plaintext; reads return raw
    /// bytes. Used as the head pair for a plaintext-target rotation
    /// (`aes:K,none:`) or as a non-head legacy pair while an
    /// encrypt-in-place rotation is still upgrading old plaintext
    /// blobs (`none:,aes:K`). At most one `none` pair may appear in
    /// a list (parser-enforced).
    None,
}

impl CipherKind {
    /// Parse an env-var token: `"aes-256-gcm"` (with the `aes256gcm`
    /// alias kept for continuity with the pre-K1 spelling) or
    /// `"none"`. Case-insensitive.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "aes-256-gcm" | "aes256gcm" => Some(CipherKind::AesGcm256),
            "none" => Some(CipherKind::None),
            _ => None,
        }
    }

    /// Stable env-var-friendly name — the exact string the parser
    /// accepts back and the string admin surfaces render.
    pub fn as_str(self) -> &'static str {
        match self {
            CipherKind::AesGcm256 => "aes-256-gcm",
            CipherKind::None => "none",
        }
    }

    /// `true` iff this cipher carries key material. `false` for
    /// `CipherKind::None`. Used by the parser to enforce
    /// "no key after `none:`" and by K2's write path to skip the
    /// AEAD call.
    pub fn needs_key(self) -> bool {
        matches!(self, CipherKind::AesGcm256)
    }
}

/// One `<cipher>:<key>` pair from an `_ENCRYPTION_KEY` list.
///
/// List order carries semantics — the LAST pair is the write pair
/// (see `docs/plan/storage-key-rotation.md` §"The pair-list config").
/// `key_material` is `Some(bytes)` when `cipher.needs_key()`, else
/// `None`. Base64 is decoded once at parse time; downstream code
/// takes the raw bytes directly (no re-decoding on every read).
///
/// Deliberately not `Copy` — a 32-byte key isn't cheap enough to
/// silently `Copy` and cloning it in tests is a good deterrent
/// against accidental leaks into logs.
#[derive(Debug, Clone)]
pub struct KeyPair {
    /// Which AEAD (or none) this pair writes with.
    pub cipher: CipherKind,
    /// Raw 32-byte AES-256 key. Always `Some` for real ciphers,
    /// always `None` for `CipherKind::None`. This invariant is
    /// enforced at parse time; downstream can `unwrap()` when
    /// `cipher.needs_key()` returns `true`.
    pub key_material: Option<[u8; 32]>,
}

impl KeyPair {
    /// Construct a real-cipher pair with pre-decoded key material.
    /// Convenience for tests + the pre-multi-entry legacy synthesis
    /// path where the base64-decoded key is already in hand. New
    /// production code paths get their pairs from
    /// [`parse_encryption_pair_list`] which produces the same
    /// shape.
    pub fn new_aes_gcm(key: [u8; 32]) -> Self {
        Self {
            cipher: CipherKind::AesGcm256,
            key_material: Some(key),
        }
    }

    /// Construct a `none:` sentinel pair. Used by `entry_backend.rs`
    /// under the always-wrap rule to synthesise a 1-pair list for
    /// entries with no `_ENCRYPTION_KEY` declared, so those writes
    /// still get v1 headers (plaintext-v1 flavor).
    pub fn new_none() -> Self {
        Self {
            cipher: CipherKind::None,
            key_material: None,
        }
    }

    /// SSH-style colon-hex fingerprint of the key material — 8 bytes
    /// of SHA-256 truncation rendered as `xx:yy:zz:...`. Same
    /// truncation as the v1 header's `<key_fp>` field and the
    /// `head_key_fp` reported by `backend_rotate` on completion, so
    /// operators can cross-reference the boot log against a rotate
    /// report or the CLI's `oxicloud storage fingerprint <base64key>`
    /// output without any format conversion.
    ///
    /// Returns `None` for `CipherKind::None` (nothing to
    /// fingerprint) — callers render as `—` in that case.
    pub fn fingerprint_short(&self) -> Option<String> {
        use sha2::{Digest, Sha256};
        let mat = self.key_material.as_ref()?;
        let full = Sha256::digest(mat);
        Some(
            full[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":"),
        )
    }

    /// 8-byte SHA-256 truncation used as the v1 header's `<key_fp>`
    /// field on every encrypted blob. Read dispatch looks up the
    /// matching [`KeyPair`] in the pair list by this value in O(1),
    /// so a blob written under any pair in the list can be decrypted
    /// without falling through candidate keys.
    ///
    /// Semantic contract with the on-disk format:
    ///
    /// * `CipherKind::AesGcm256` pair → 8 bytes of `sha256(key)[..8]`.
    ///   Effectively unique per configured pair (2⁻⁶⁴ collision on
    ///   random keys — never in practice on the ~1-3 pairs a real
    ///   deployment has).
    /// * `CipherKind::None` pair → all-zero. This is what marks a
    ///   plaintext-v1 blob so the read path can dispatch "return
    ///   post-header raw bytes" without consulting a key. Real
    ///   ciphers cannot collide with all-zero: an
    ///   `sha256(key)[..8] == 0` real key is 2⁻⁶⁴ improbable AND
    ///   the parser wouldn't accept two pairs with the same fp
    ///   (uniqueness check on raw key material — same key = same
    ///   fp).
    ///
    /// Distinct truncation from [`Self::fingerprint_short`] on
    /// purpose: this is a raw byte string embedded in every
    /// encrypted blob (compactness matters), while the boot log
    /// wants a legible short-hex string.
    pub fn key_fp(&self) -> [u8; 8] {
        use sha2::{Digest, Sha256};
        let mut fp = [0u8; 8];
        if let Some(mat) = self.key_material.as_ref() {
            let full = Sha256::digest(mat);
            fp.copy_from_slice(&full[..8]);
        }
        fp
    }
}

/// Parse the `OXICLOUD_STORAGE_<name>_ENCRYPTION_KEY` env var value
/// into an ordered pair list.
///
/// Grammar (informal):
///
/// ```text
/// pair_list := pair ("," pair)*
/// pair      := (cipher ":")? material
/// cipher    := "aes-256-gcm" | "none"      (case-insensitive)
/// material  := base64_key                  (for real ciphers)
///            | ε                           (for `none:`)
/// ```
///
/// * Whitespace around commas / colons is tolerated.
/// * A pair without a colon defaults its cipher to `aes-256-gcm`
///   (since that's the only shipping AEAD today; new ciphers
///   MUST use the explicit `<cipher>:<key>` form).
/// * A `none` pair MUST use the explicit `none:` form (with the
///   trailing colon and empty material) — omitting the colon
///   would be ambiguous with a real key that happens to base64
///   to `none`.
///
/// Guaranteed non-empty on `Ok`. All error messages carry the
/// entry name so operators see which env var failed.
///
/// Errors:
/// * Empty list.
/// * Empty pair (leading / trailing / duplicate comma).
/// * Unknown cipher name.
/// * `none` pair with non-empty material.
/// * More than one `none` pair.
/// * Real-cipher pair with empty material.
/// * Non-base64 key material.
/// * Wrong-length key material (≠ 32 bytes).
/// * Duplicate key material (same 32 bytes twice).
pub fn parse_encryption_pair_list(entry_name: &str, raw: &str) -> Result<Vec<KeyPair>, String> {
    use base64::Engine;
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(format!(
            "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY is empty — set at least \
             one `<cipher>:<key>` pair, or omit the variable entirely for an \
             unencrypted entry."
        ));
    }

    let mut pairs: Vec<KeyPair> = Vec::new();
    let mut seen_none = false;
    let mut seen_keys: Vec<[u8; 32]> = Vec::new();

    for (idx0, pair_raw) in raw.split(',').enumerate() {
        let pos = idx0 + 1;
        let pair_raw = pair_raw.trim();
        if pair_raw.is_empty() {
            return Err(format!(
                "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY has an empty pair at \
                 position {pos} — remove leading/trailing/duplicate commas."
            ));
        }

        // `split_once(':')` gives us (cipher, key); no colon = key-only,
        // implicit AES-256-GCM (the only shipping real cipher).
        let (cipher_tok, key_b64) = match pair_raw.split_once(':') {
            Some((c, k)) => (c.trim(), k.trim()),
            None => ("aes-256-gcm", pair_raw),
        };

        let cipher = CipherKind::parse(cipher_tok).ok_or_else(|| {
            format!(
                "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY pair {pos} has unknown \
                 cipher `{cipher_tok}` — supported: `aes-256-gcm`, `none`."
            )
        })?;

        if !cipher.needs_key() {
            if !key_b64.is_empty() {
                return Err(format!(
                    "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY pair {pos} declares \
                     cipher `none` but has key material — use `none:` (trailing \
                     colon, empty key)."
                ));
            }
            if seen_none {
                return Err(format!(
                    "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY has more than one \
                     `none` pair — at most one is allowed."
                ));
            }
            seen_none = true;
            pairs.push(KeyPair {
                cipher,
                key_material: None,
            });
            continue;
        }

        // Real cipher — decode + length-check the key.
        if key_b64.is_empty() {
            return Err(format!(
                "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY pair {pos} has empty \
                 key material for cipher `{}`.",
                cipher.as_str()
            ));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(key_b64)
            .map_err(|e| {
                format!(
                    "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY pair {pos} is not \
                     valid base64: {e}"
                )
            })?;
        if decoded.len() != 32 {
            return Err(format!(
                "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY pair {pos} decodes to \
                 {} bytes; must be exactly 32 bytes (AES-256).",
                decoded.len()
            ));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&decoded);

        if seen_keys.iter().any(|k| k == &key) {
            return Err(format!(
                "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY has the same key \
                 material twice — each pair must be unique."
            ));
        }
        seen_keys.push(key);

        pairs.push(KeyPair {
            cipher,
            key_material: Some(key),
        });
    }

    // Belt-and-braces: the loop above rejects empty pairs, so this
    // can only fire if the whole raw input was pure whitespace, which
    // we already caught at the top. Kept as an invariant guard so a
    // future refactor can't silently produce an empty vec.
    if pairs.is_empty() {
        return Err(format!(
            "OXICLOUD_STORAGE_{entry_name}_ENCRYPTION_KEY produced no pairs after \
             parsing — this should never happen; please file a bug."
        ));
    }

    Ok(pairs)
}

/// One-shot helper that computes the SSH-style colon-hex fingerprint
/// of a base64-encoded AES-256 key.
///
/// Wraps [`KeyPair::new_aes_gcm`] + [`KeyPair::fingerprint_short`]
/// with the same base64 / length validation the pair-list parser
/// uses, so callers don't have to reimplement it.
///
/// Used by the `oxicloud storage fingerprint <base64>` CLI subcommand so
/// admins can identify which key in their `.env` corresponds to the
/// `head_key_fp` a `backend_rotate` run reported on completion —
/// see `docs/plan/storage-key-rotation.md`.
///
/// Errors on non-base64 input or on decoded length ≠ 32 bytes (the
/// AES-256 key size constraint).
pub fn fingerprint_from_base64_key(key_b64: &str) -> Result<String, String> {
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(key_b64.trim())
        .map_err(|e| format!("input is not valid base64: {e}"))?;
    if decoded.len() != 32 {
        return Err(format!(
            "decoded key is {} bytes; AES-256 requires exactly 32",
            decoded.len()
        ));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    Ok(KeyPair::new_aes_gcm(key)
        .fingerprint_short()
        .expect("aes_gcm pair always has key material"))
}

/// Emit a per-entry boot line summarising the pair-list — one line
/// per encrypted entry, with each pair's cipher and truncated
/// fingerprint, and a `←` marker on the head pair (the write pair).
///
/// The head-vs-non-head fingerprint comparison detects a rotation
/// window (operator added a new pair but the format-upgrade job
/// hasn't reconciled existing blobs yet). That's not an error — it's
/// the expected state during a live rotation — but it's worth a
/// prominent `warn!` line so operators can spot "we're mid-rotation"
/// at a glance during boot audits.
///
/// Unencrypted entries emit a single `info!` line at
/// `target: "oxicloud::storage"`, keeping the boot output symmetric.
///
/// The truncated fingerprint uses 12 hex chars (6 bytes of SHA-256)
/// — enough to distinguish keys within a small pair list, short
/// enough to keep the log line tight. The on-blob v1 header uses a
/// DIFFERENT truncation (8 bytes / 16 hex chars) — see
/// `KeyPair::fingerprint_short` for the rationale.
pub fn log_storage_encryption_summary(entries: &[NamedStorageEntry]) {
    for entry in entries {
        match &entry.encryption {
            None => {
                tracing::info!(
                    target: "oxicloud::storage",
                    entry = %entry.name,
                    "storage entry `{}` — unencrypted", entry.name
                );
            }
            Some(pairs) => {
                let head_idx = pairs.len() - 1;
                let rendered: Vec<String> = pairs
                    .iter()
                    .enumerate()
                    .map(|(i, kp)| {
                        let fp = kp.fingerprint_short().unwrap_or_else(|| "—".to_string());
                        let head_mark = if i == head_idx { " ← head" } else { "" };
                        format!("{}:{}{}", kp.cipher.as_str(), fp, head_mark)
                    })
                    .collect();

                tracing::info!(
                    target: "oxicloud::storage",
                    entry = %entry.name,
                    pairs = pairs.len(),
                    "storage entry `{}` — {} pair(s): {}",
                    entry.name,
                    pairs.len(),
                    rendered.join(", ")
                );

                // Warn on head-vs-other fingerprint divergence — the
                // signal for "rotation in progress, don't drop the
                // older key yet". Uses fingerprints (not raw
                // material) so the comparison stays cheap and the
                // log line reveals no key bytes.
                let head_fp = pairs[head_idx].fingerprint_short();
                let non_head_fps: Vec<Option<String>> = pairs[..head_idx]
                    .iter()
                    .map(|kp| kp.fingerprint_short())
                    .collect();
                if !non_head_fps.is_empty() && non_head_fps.iter().any(|fp| fp != &head_fp) {
                    tracing::warn!(
                        target: "oxicloud::storage",
                        entry = %entry.name,
                        head_fp = ?head_fp,
                        "storage entry `{}` has a rotation window open — head pair differs \
                         from at least one older pair. Existing blobs written under an older \
                         key stay readable, but keep the older pair in `.env` until the \
                         format-upgrade job has reconciled them.",
                        entry.name
                    );
                }
            }
        }
    }
}

/// One named storage entry declared in `.env`.
///
/// See `docs/plan/storage-multi-entry.md`. Each entry is a fully-realised
/// backend configuration that the admin can point the runtime at via
/// `admin_settings.storage.active_backend_name`. Migrations move blobs
/// between two entries; consistency audits can be scoped to any registered
/// entry via `?storage=<name>`.
///
/// Entries are parsed from env at boot and held on `AppConfig.storage_entries`.
/// The set is immutable per-deploy — adding/removing entries requires a
/// server restart. The DB pointer `active_backend_name` is the ONLY mutable
/// runtime storage-selection surface.
#[derive(Debug, Clone)]
pub struct NamedStorageEntry {
    /// Stable admin-authored identifier, `[a-z0-9_-]{1,32}`. Unique
    /// within the entry list. Referenced from
    /// `admin_settings.storage.active_backend_name` and from
    /// `?storage=<name>` on the audit APIs.
    pub name: String,
    /// Which backend type this entry uses.
    pub backend: StorageBackendType,
    /// Root directory for `Local`. `None` for `S3`/`Azure`.
    /// Defaults to `"storage"` when the entry is Local and no
    /// `_ROOT_DIR` is set (matches today's flat-var default).
    pub root_dir: Option<String>,
    /// S3 configuration for `S3`. `None` for other backends.
    pub s3: Option<S3StorageConfig>,
    /// Azure configuration for `Azure`. `None` for other backends.
    pub azure: Option<AzureStorageConfig>,
    /// Ordered list of `<cipher>:<key>` pairs from
    /// `OXICLOUD_STORAGE_<NAME>_ENCRYPTION_KEY`. `None` means the
    /// operator did not set the variable — the entry is
    /// unencrypted, writes and reads pass through the raw backend.
    ///
    /// `Some(pairs)` is guaranteed non-empty (parser rejects the
    /// empty-list case). The LAST pair is the write pair; every
    /// pair is a candidate for reads. See
    /// `docs/plan/storage-key-rotation.md` §"The pair-list config".
    ///
    /// Access this field through the [`Self::head_key_material`],
    /// [`Self::head_cipher`], [`Self::is_encrypted`], and
    /// [`Self::encryption_pairs`] helpers rather than pattern-matching
    /// directly — they encapsulate the "unencrypted vs `none:`-headed
    /// pair-list" distinction and keep call sites stable across
    /// future K2 changes.
    pub encryption: Option<Vec<KeyPair>>,
}

impl NamedStorageEntry {
    /// Head pair — the one used for writes (K1) and, once K2 wires
    /// the header, for read-dispatch of blobs whose header advertises
    /// the head pair's `key_fp`.
    ///
    /// `None` when the entry has no `_ENCRYPTION_KEY` at all OR when
    /// the head pair is `none:` (writes produce plaintext, so no key
    /// material to hand to the AEAD).
    pub fn head_key_material(&self) -> Option<&[u8; 32]> {
        self.encryption
            .as_ref()
            .and_then(|pairs| pairs.last())
            .and_then(|kp| kp.key_material.as_ref())
    }

    /// Head pair's cipher choice. `None` when the entry has no
    /// `_ENCRYPTION_KEY` at all. `Some(CipherKind::None)` when the
    /// head pair is explicitly `none:` — semantically distinct from
    /// "unconfigured", useful during decrypt-in-place migrations.
    pub fn head_cipher(&self) -> Option<CipherKind> {
        self.encryption
            .as_ref()
            .and_then(|pairs| pairs.last())
            .map(|kp| kp.cipher)
    }

    /// `true` iff writes to this entry produce ciphertext right now.
    /// Distinct from "the operator has ever configured encryption" —
    /// during a decrypt-in-place migration this returns `false` (head
    /// is `none:`) even though older pairs in the list are real
    /// ciphers used to READ existing encrypted blobs.
    pub fn is_encrypted(&self) -> bool {
        self.head_cipher().is_some_and(|c| c != CipherKind::None)
    }

    /// The whole pair list, or an empty slice when the entry is
    /// unencrypted. Used by K2's read path to walk pairs and by
    /// `backend_rotate` to enumerate legacy pairs. Callers that only
    /// need the write pair should prefer [`Self::head_key_material`].
    pub fn encryption_pairs(&self) -> &[KeyPair] {
        self.encryption.as_deref().unwrap_or(&[])
    }
}

/// Validation for a `NamedStorageEntry.name`. Restricts to a safe subset
/// so that entry names embed cleanly in env-var suffixes without
/// escaping (`OXICLOUD_STORAGE_<NAME>_BACKEND=...`) and in query params
/// (`?storage=<name>`) without URL-encoding surprises.
///
/// Rules:
/// - 1 to 32 chars.
/// - Lowercase ASCII letters, digits, `_`, `-` only.
///
/// Deliberately no uppercase — the env-var expansion is
/// `OXICLOUD_STORAGE_<NAME>_...`, and mixing case would create confusing
/// same-looking-different-behaving variants (`_S3_` vs `_s3_`). Lowercase-
/// only keeps the surface unambiguous.
pub fn is_valid_entry_name(name: &str) -> bool {
    let len = name.len();
    if !(1..=32).contains(&len) {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Env-var names counted as "legacy flat storage-backend vars" — set that
/// triggers the conflict-with-`_ENTRIES` fail-fast. Kept in one place so
/// docs, error messages, and tests reference the same list.
///
/// **Not included**: `OXICLOUD_STORAGE_PATH` — that variable drives
/// multiple non-backend things (chunk-dir default, ambient storage path)
/// and remains valid alongside `_ENTRIES`. Per-entry `_ROOT_DIR` falls
/// back to it for Local entries when unset.
pub const LEGACY_STORAGE_BACKEND_VARS: &[&str] = &[
    "OXICLOUD_STORAGE_BACKEND",
    "OXICLOUD_S3_ENDPOINT_URL",
    "OXICLOUD_S3_BUCKET",
    "OXICLOUD_S3_REGION",
    "OXICLOUD_S3_ACCESS_KEY",
    "OXICLOUD_S3_SECRET_KEY",
    "OXICLOUD_S3_FORCE_PATH_STYLE",
    "OXICLOUD_AZURE_ACCOUNT_NAME",
    "OXICLOUD_AZURE_ACCOUNT_KEY",
    "OXICLOUD_AZURE_CONTAINER",
    "OXICLOUD_AZURE_SAS_TOKEN",
    "OXICLOUD_AZURE_ENDPOINT_URL",
    "OXICLOUD_STORAGE_ENCRYPTION_ENABLED",
    "OXICLOUD_STORAGE_ENCRYPTION_KEY",
    // Secret twins: a key given only as a file must not look like "no config".
    "OXICLOUD_S3_ACCESS_KEY_FILE",
    "OXICLOUD_S3_SECRET_KEY_FILE",
    "OXICLOUD_AZURE_ACCOUNT_KEY_FILE",
    "OXICLOUD_AZURE_SAS_TOKEN_FILE",
    "OXICLOUD_STORAGE_ENCRYPTION_KEY_FILE",
];

/// Parse the multi-entry storage config from env vars.
///
/// See `docs/plan/storage-multi-entry.md` for the full model. This
/// function encodes the four-cell decision matrix documented there:
///
/// | `_ENTRIES` set? | legacy vars present? | Return                                        |
/// |---|---|---|
/// | No  | No  | `Ok(vec![])` — no entries; caller uses framework defaults. |
/// | No  | Yes | `Ok(vec![synthesized_default])` — upgrade path.            |
/// | Yes | No  | `Ok(vec![entry_1, entry_2, …])` — the declared entries.    |
/// | Yes | Yes | `Err("legacy vars alongside _ENTRIES: …")` — fail-fast.    |
///
/// All fatal shapes return `Err`. Callers in the boot path
/// (`AppConfig::from_env`) `.expect(...)` on the result — an invalid
/// storage config must abort at startup, not silently degrade.
pub fn parse_storage_entries() -> Result<Vec<NamedStorageEntry>, String> {
    let entries_raw = env::var("OXICLOUD_STORAGE_ENTRIES").unwrap_or_default();
    let entries_raw = entries_raw.trim();
    let legacy_present: Vec<&&str> = LEGACY_STORAGE_BACKEND_VARS
        .iter()
        .filter(|v| env::var(v).is_ok())
        .collect();

    if entries_raw.is_empty() {
        // Cell (No, No) OR (No, Yes).
        if legacy_present.is_empty() {
            return Ok(Vec::new());
        }
        // Legacy synthesis: build one `default` entry from flat vars.
        // Same field-extraction logic AppConfig::from_env uses today
        // for `storage.backend` / `storage.s3` / `storage.azure` /
        // `storage.encryption`; centralised here so the new entry
        // model and the legacy path stay bit-identical.
        //
        // Emit a deprecation warning naming every legacy var we saw
        // so operators see the exact cleanup list in boot logs. Also
        // logs to `target: "audit"` so it lands on the operational
        // stream that gets watched by monitoring, not just the debug
        // channel. Removal target isn't fixed yet — legacy still
        // works — but the earlier operators start migrating, the
        // less churn when we do pull the plug.
        let names: Vec<&str> = legacy_present.iter().map(|v| **v).collect();
        tracing::warn!(
            target: "audit",
            event = "storage.legacy_flat_vars_deprecated",
            vars = ?names,
            "⚠️  DEPRECATED: booted with legacy flat storage vars ({vars:?}). \
             Migrate each var into `OXICLOUD_STORAGE_<NAME>_*` under an entry \
             declared in `OXICLOUD_STORAGE_ENTRIES`. See \
             docs/plan/storage-multi-entry.md §'Legacy flat-var interaction'.",
            vars = names,
        );
        return Ok(vec![synthesize_default_from_legacy_vars()?]);
    }

    // `_ENTRIES` is set.
    if !legacy_present.is_empty() {
        // Cell (Yes, Yes) — fail-fast. Name every legacy var found so
        // the operator sees the exact cleanup list, not a generic
        // "conflict" message.
        let names: Vec<String> = legacy_present.iter().map(|v| (**v).to_string()).collect();
        return Err(format!(
            "OXICLOUD_STORAGE_ENTRIES is set, but legacy storage-backend env vars are also \
             present: [{}]. In multi-entry mode these flat vars are ignored — remove them \
             from your environment / .env, or migrate their values into per-entry \
             OXICLOUD_STORAGE_<NAME>_* form. See docs/plan/storage-multi-entry.md \
             §'Legacy flat-var interaction'.",
            names.join(", ")
        ));
    }

    // Cell (Yes, No): validate the name list structure first (empty
    // names, invalid chars, duplicates), THEN parse each entry's
    // fields. Two-phase separation guarantees the operator sees the
    // structural problem — "you have a typo in `_ENTRIES` itself" —
    // before any per-entry field-missing message, which would be
    // more confusing than helpful when the underlying issue is the
    // list itself.
    let raw_names: Vec<&str> = entries_raw.split(',').map(str::trim).collect();
    let mut names_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in &raw_names {
        if name.is_empty() {
            return Err(format!(
                "OXICLOUD_STORAGE_ENTRIES contains an empty name (from `{entries_raw}`) — \
                 commas must separate non-empty names."
            ));
        }
        if !is_valid_entry_name(name) {
            return Err(format!(
                "OXICLOUD_STORAGE_ENTRIES: invalid entry name `{name}` — allowed characters \
                 are lowercase ASCII letters, digits, `_`, `-`; length 1-32."
            ));
        }
        if !names_seen.insert((*name).to_string()) {
            return Err(format!(
                "OXICLOUD_STORAGE_ENTRIES: duplicate name `{name}` — entry names must be unique."
            ));
        }
    }
    let mut out: Vec<NamedStorageEntry> = Vec::with_capacity(raw_names.len());
    for name in raw_names {
        out.push(parse_named_entry(name)?);
    }
    Ok(out)
}

/// Read the per-entry env vars for `name` and build a
/// [`NamedStorageEntry`]. Called by [`parse_storage_entries`] for each
/// declared name.
fn parse_named_entry(name: &str) -> Result<NamedStorageEntry, String> {
    let backend_raw = env::var(format!("OXICLOUD_STORAGE_{name}_BACKEND")).map_err(|_| {
        format!(
            "OXICLOUD_STORAGE_{name}_BACKEND is missing — every entry declared in \
             OXICLOUD_STORAGE_ENTRIES must specify its backend type (local / s3 / azure)."
        )
    })?;
    let backend = match backend_raw.to_lowercase().as_str() {
        "local" => StorageBackendType::Local,
        "s3" => StorageBackendType::S3,
        "azure" => StorageBackendType::Azure,
        other => {
            return Err(format!(
                "OXICLOUD_STORAGE_{name}_BACKEND=`{other}` is not a known backend type — \
                 expected one of: local, s3, azure."
            ));
        }
    };

    let mut root_dir = None;
    let mut s3 = None;
    let mut azure = None;

    match backend {
        StorageBackendType::Local => {
            // `_ROOT_DIR` optional; falls back to `OXICLOUD_STORAGE_PATH`,
            // then to the framework default at build time. The fallback
            // means a Local entry can be declared with just `_BACKEND=local`
            // in .env — matches the friction level of the flat-var world.
            root_dir = env::var(format!("OXICLOUD_STORAGE_{name}_ROOT_DIR"))
                .ok()
                .or_else(|| env::var("OXICLOUD_STORAGE_PATH").ok());
        }
        StorageBackendType::S3 => {
            let bucket = env::var(format!("OXICLOUD_STORAGE_{name}_S3_BUCKET"))
                .map_err(|_| {
                    format!(
                        "OXICLOUD_STORAGE_{name}_S3_BUCKET is required when \
                         OXICLOUD_STORAGE_{name}_BACKEND=s3."
                    )
                })?
                .trim()
                .to_string();
            if bucket.is_empty() {
                return Err(format!(
                    "OXICLOUD_STORAGE_{name}_S3_BUCKET is empty — bucket name is required for S3 \
                     backend entries."
                ));
            }
            s3 = Some(S3StorageConfig {
                endpoint_url: env::var(format!("OXICLOUD_STORAGE_{name}_S3_ENDPOINT_URL")).ok(),
                bucket,
                region: env::var(format!("OXICLOUD_STORAGE_{name}_S3_REGION"))
                    .unwrap_or_else(|_| "us-east-1".to_string()),
                access_key: env_or_file(&format!("OXICLOUD_STORAGE_{name}_S3_ACCESS_KEY"))
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                secret_key: env_or_file(&format!("OXICLOUD_STORAGE_{name}_S3_SECRET_KEY"))
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                force_path_style: env::var(format!("OXICLOUD_STORAGE_{name}_S3_FORCE_PATH_STYLE"))
                    .map(|v| v.parse::<bool>().unwrap_or(false))
                    .unwrap_or(false),
            });
        }
        StorageBackendType::Azure => {
            let container = env::var(format!("OXICLOUD_STORAGE_{name}_AZURE_CONTAINER"))
                .map_err(|_| {
                    format!(
                        "OXICLOUD_STORAGE_{name}_AZURE_CONTAINER is required when \
                         OXICLOUD_STORAGE_{name}_BACKEND=azure."
                    )
                })?
                .trim()
                .to_string();
            if container.is_empty() {
                return Err(format!(
                    "OXICLOUD_STORAGE_{name}_AZURE_CONTAINER is empty — container name is required \
                     for Azure backend entries."
                ));
            }
            azure = Some(AzureStorageConfig {
                account_name: env::var(format!("OXICLOUD_STORAGE_{name}_AZURE_ACCOUNT_NAME"))
                    .unwrap_or_default(),
                account_key: env_or_file(&format!("OXICLOUD_STORAGE_{name}_AZURE_ACCOUNT_KEY"))
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                container,
                sas_token: env_or_file(&format!("OXICLOUD_STORAGE_{name}_AZURE_SAS_TOKEN"))
                    .unwrap_or_else(|e| panic!("{}", e)),
                endpoint_url: env::var(format!("OXICLOUD_STORAGE_{name}_AZURE_ENDPOINT_URL")).ok(),
            });
        }
    }

    // Encryption — pair-list format. Parser accepts both the K1
    // shape (`aes-256-gcm:<K>` or bare `<K>`) and future shapes
    // (2-pair rotation, `none:` head, …). See
    // `docs/plan/storage-key-rotation.md`.
    let encryption = match env_or_file(&format!("OXICLOUD_STORAGE_{name}_ENCRYPTION_KEY"))? {
        Some(raw) if !raw.trim().is_empty() => Some(parse_encryption_pair_list(name, &raw)?),
        _ => None,
    };

    Ok(NamedStorageEntry {
        name: name.to_string(),
        backend,
        root_dir,
        s3,
        azure,
        encryption,
    })
}

/// Build the synthesized `default` entry from the pre-multi-entry flat
/// vars. Called only when `_ENTRIES` is unset AND at least one legacy
/// storage-backend var is present. Preserves the exact field-population
/// logic `AppConfig::from_env` used to run inline.
fn synthesize_default_from_legacy_vars() -> Result<NamedStorageEntry, String> {
    let backend = match env::var("OXICLOUD_STORAGE_BACKEND")
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "s3" => StorageBackendType::S3,
        "azure" => StorageBackendType::Azure,
        _ => StorageBackendType::Local,
    };

    let mut root_dir = None;
    let mut s3 = None;
    let mut azure = None;

    match backend {
        StorageBackendType::Local => {
            root_dir = env::var("OXICLOUD_STORAGE_PATH").ok();
        }
        StorageBackendType::S3 => {
            let bucket = env::var("OXICLOUD_S3_BUCKET").unwrap_or_default();
            if bucket.is_empty() {
                return Err(
                    "OXICLOUD_STORAGE_BACKEND=s3 but OXICLOUD_S3_BUCKET is not set — legacy \
                     synthesis requires the bucket name."
                        .to_string(),
                );
            }
            s3 = Some(S3StorageConfig {
                endpoint_url: env::var("OXICLOUD_S3_ENDPOINT_URL").ok(),
                bucket,
                region: env::var("OXICLOUD_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
                access_key: env_or_file("OXICLOUD_S3_ACCESS_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                secret_key: env_or_file("OXICLOUD_S3_SECRET_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                force_path_style: env::var("OXICLOUD_S3_FORCE_PATH_STYLE")
                    .map(|v| v.parse::<bool>().unwrap_or(false))
                    .unwrap_or(false),
            });
        }
        StorageBackendType::Azure => {
            let container = env::var("OXICLOUD_AZURE_CONTAINER").unwrap_or_default();
            if container.is_empty() {
                return Err(
                    "OXICLOUD_STORAGE_BACKEND=azure but OXICLOUD_AZURE_CONTAINER is not set — \
                     legacy synthesis requires the container name."
                        .to_string(),
                );
            }
            azure = Some(AzureStorageConfig {
                account_name: env::var("OXICLOUD_AZURE_ACCOUNT_NAME").unwrap_or_default(),
                account_key: env_or_file("OXICLOUD_AZURE_ACCOUNT_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                container,
                sas_token: env_or_file("OXICLOUD_AZURE_SAS_TOKEN")
                    .unwrap_or_else(|e| panic!("{}", e)),
                endpoint_url: env::var("OXICLOUD_AZURE_ENDPOINT_URL").ok(),
            });
        }
    }

    // Legacy synthesis path: the pre-multi-entry world had a single
    // `OXICLOUD_STORAGE_ENCRYPTION_KEY` (raw base64, no cipher/none
    // syntax). The pair-list parser accepts that shape as a
    // 1-pair `aes-256-gcm:<K>` after defaulting the cipher, so we
    // route through it and get the same validation for free.
    //
    // The legacy flat surface has no cipher variable, so no
    // agreement check is needed here.
    let encryption = match env_or_file("OXICLOUD_STORAGE_ENCRYPTION_KEY")? {
        Some(k) if !k.trim().is_empty() => Some(parse_encryption_pair_list("default", &k)?),
        _ => None,
    };

    Ok(NamedStorageEntry {
        name: "default".to_string(),
        backend,
        root_dir,
        s3,
        azure,
        encryption,
    })
}

impl Default for StorageConfig {
    fn default() -> Self {
        // Architecture-appropriate max upload size to avoid overflow on 32-bit systems
        const MAX_UPLOAD_SIZE: usize = if cfg!(target_pointer_width = "64") {
            10 * 1024 * 1024 * 1024 // 10 GB on 64-bit
        } else {
            1024 * 1024 * 1024 // 1 GB on 32-bit
        };
        Self {
            root_dir: "storage".to_string(),
            chunk_size: 1024 * 1024,               // 1 MB
            parallel_threshold: 100 * 1024 * 1024, // 100 MB
            trash_retention_days: 30,              // 30 days
            sync_log_retention_days: 30,
            sync_log_retention_sweep_interval_hours: 1,
            sync_log_max_rows_per_collection: 20_000,
            max_upload_size: MAX_UPLOAD_SIZE,
            chunk_max_bytes: 100 * 1024 * 1024, // 100 MB — sane upper bound for a single chunked-upload PUT
            direct_put_max_bytes: 1024 * 1024 * 1024, // 1 GiB — pushes larger uploads onto the chunked protocol
            chunk_dir: None,
            usage_reconcile_secs: 600, // 10 minutes
            tree_etag_flush_ms: 500,
            legacy_rechunk_enabled: true,
            default_quotas: DefaultQuotas::default(),
            backend: StorageBackendType::Local,
            s3: None,
            azure: None,
            cache: BlobCacheConfig::default(),
            encryption: EncryptionConfig::default(),
            retry: RetryConfig::default(),
            timeout: TimeoutPolicy::default(),
        }
    }
}

/// Database configuration
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub connection_string: String,
    pub max_connections: u32,
    pub min_connections: u32,
    pub connect_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub max_lifetime_secs: u64,
    /// Maximum connections for the maintenance pool (background/batch tasks).
    /// Defaults to 25% of `max_connections` (minimum 2).
    pub maintenance_max_connections: u32,
    /// Minimum connections for the maintenance pool.
    /// Defaults to 1.
    pub maintenance_min_connections: u32,
    /// Per-statement timeout (seconds) applied to the **primary** pool via
    /// `SET statement_timeout` on every connection. Bounds the worst-case query
    /// so a single runaway statement can't pin a pool slot and starve
    /// interactive requests (correlated tail-latency cliff). `0` disables it.
    /// The maintenance pool is always exempt — its batch jobs (integrity scans,
    /// GC) may legitimately run long. Env: `OXICLOUD_DB_STATEMENT_TIMEOUT_SECS`.
    pub statement_timeout_secs: u64,
    /// Interval (seconds) of the background watchdog that samples primary-pool
    /// saturation and logs a WARN when connections are near exhaustion (the
    /// signal to raise `max_connections` or hunt slow queries). `0` disables
    /// it. Default: 30. Env: `OXICLOUD_DB_POOL_MONITOR_INTERVAL_SECS`.
    pub pool_monitor_interval_secs: u64,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            // Updated connection string with default credentials that PostgreSQL often uses
            connection_string: "postgres://postgres:postgres@localhost:5432/oxicloud".to_string(),
            max_connections: 20,
            min_connections: 5,
            connect_timeout_secs: 10,
            idle_timeout_secs: 300,
            max_lifetime_secs: 1800,
            maintenance_max_connections: 5,
            maintenance_min_connections: 1,
            statement_timeout_secs: 30,
            pool_monitor_interval_secs: 30,
        }
    }
}

/// Authentication configuration
#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub access_token_expiry_secs: i64,
    pub refresh_token_expiry_secs: i64,
    /// How long a rotated-away refresh token stays acceptable when its
    /// replacement was never used — the window in which "my rotation's
    /// response never reached me" is treated as what it is instead of as
    /// token theft. `0` disables the grace and restores strict
    /// replay-detection-on-first-replay.
    ///
    /// The window ALSO closes early, the moment the replacement session is
    /// observed serving a request, so this is a cap rather than the whole
    /// mechanism. See `docs/plan/refresh-token-grace.md`.
    pub refresh_token_grace_secs: i64,
    /// Lifetime of a public-share (anonymous) session token.
    ///
    /// Separate from `access_token_expiry_secs` because an anonymous
    /// session **cannot refresh** — this value is the entire session, not
    /// the interval between silent renewals. At the 1 h access default a
    /// visitor browsing a large shared folder would simply stop working
    /// mid-browse, with no recovery except re-opening the link.
    ///
    /// Longer values cost little here: the token is strictly *weaker* than
    /// the share link that produced it, and anyone holding the link can mint
    /// a fresh one at will. The one case where it is a real window is a
    /// password-protected share — until the token expires, a visitor keeps
    /// access after the password changes. Revoking or deleting the share is
    /// immediate regardless, because the engine re-checks the token grant on
    /// every request.
    pub share_session_expiry_secs: i64,
    /// Argon2id memory cost in KiB (default 65536 = 64 MiB)
    pub hash_memory_cost: u32,
    /// Argon2id time cost / iterations (default 3)
    pub hash_time_cost: u32,
    /// Argon2id parallelism lanes (default 2)
    pub hash_parallelism: u32,
    /// `OXICLOUD_AUTHZ_ENGINE` as given; only `postgres` (or unset/empty)
    /// is implemented — DI panics on anything else.
    pub authz_engine: Option<String>,
    /// Rate limiting / account lockout configuration
    pub rate_limit: RateLimitConfig,
    /// Allowlist of email domains accepted on the public `POST
    /// /api/auth/register` endpoint. Empty = no restriction (any
    /// domain is allowed). Entries are lowercased and trimmed at
    /// load time; matching is case-insensitive exact-match on the
    /// post-`@` part of the address.
    ///
    /// This is DISTINCT from
    /// [`MagicLinkConfig::allowed_email_domains`], which gates who
    /// can be INVITED (email-typed grants + magic-link login for
    /// existing recipients). This list gates SELF-registration
    /// only. An operator can, for example, keep public registration
    /// open to `partner-a.com` and `partner-b.io` while allowing
    /// invitations to any domain — the two lists are independent.
    ///
    /// Example: `["partner-a.com", "partner-b.io"]` — only
    /// addresses `<anything>@partner-a.com` or
    /// `<anything>@partner-b.io` can self-register; everything else
    /// is rejected with 403 `RegistrationDomainNotAllowed`.
    ///
    /// Wildcards / subdomain semantics are intentionally out of
    /// scope (mirroring `MagicLinkConfig::allowed_email_domains`):
    /// `partner.com` does NOT match `eng.partner.com`. List every
    /// subdomain explicitly.
    ///
    /// Env: `OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS` (comma-
    /// separated).
    pub registration_allowed_email_domains: Vec<String>,
    /// Additive auth-policy toggles the operator has opted into.
    /// Distinct from `allowed_auth_methods` (which enables/disables a
    /// method wholesale) — this vector composes policy switches that
    /// tweak the default auth behaviour. Empty = pure defaults in
    /// effect, matching legacy behaviour.
    ///
    /// Vector shape (rather than one boolean per policy) so future
    /// switches can be added by appending a variant instead of
    /// growing the env-var surface — `OXICLOUD_AUTH_POLICIES=policy_a,policy_b`.
    /// Each variant's name carries its own polarity (`Permit...`,
    /// future `Require...` / `Deny...`); the field name stays neutral
    /// so a future deny-style policy reads correctly at the call site.
    ///
    /// Env: `OXICLOUD_AUTH_POLICIES` (comma-separated).
    ///
    /// Deprecated legacy alias: `OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS=true`
    /// still adds `PermitMagicLinkForPasswordUsers` to the vector for
    /// backwards compatibility; emits a startup warning encouraging
    /// migration to the vector form.
    pub auth_policies: Vec<AuthPolicy>,
    /// Allowlist of self-service auth methods offered on the login
    /// page and accepted by their respective endpoints. Empty (the
    /// default) = both methods allowed, matching legacy behaviour.
    /// OIDC is orthogonal — controlled via `OxidcConfig::enabled`.
    ///
    /// Semantics:
    ///   * `AuthMethod::Password` allowed → `POST /api/auth/login`
    ///     accepts credentials; password-based `register` works.
    ///   * `AuthMethod::MagicLink` allowed → `POST /api/auth/magic-
    ///     link/send` mints tokens; email-only `register` works.
    ///
    /// A method NOT in the list returns 403 with a specific
    /// `error_type` (`PasswordLoginDisabled`,
    /// `MagicLinkLoginDisabled`) so frontends can render a
    /// contextual message rather than a generic auth error.
    ///
    /// Startup guard: when `MagicLink` is in the list but
    /// `SmtpConfig::is_enabled()` is false, the server refuses to
    /// start. A magic-link policy without a mail sender is a
    /// misconfiguration that silently locks users out.
    ///
    /// Env: `OXICLOUD_AUTH_METHODS` (comma-separated:
    /// `password,magic_link,oidc`). Alias: the older
    /// `OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN=true` still removes
    /// Password from this list when set (backwards-compat).
    ///
    /// When the env var is unset entirely, `AppConfig::from_env`
    /// auto-populates the list to reflect what the deployment can
    /// actually serve (`password` always, plus `magic_link` iff SMTP
    /// is wired, plus `oidc` iff `OXICLOUD_OIDC_ENABLED=true`). The
    /// list is therefore NEVER empty at runtime — downstream code
    /// treats pure `contains(…)` membership as authoritative, with
    /// no `is_empty() → permissive` escape hatch anywhere.
    pub allowed_auth_methods: Vec<AuthMethod>,
    /// Minimum length (in UTF-8 bytes) enforced by every password-
    /// bearing endpoint: `POST /api/setup`, `POST /api/auth/register`,
    /// `POST /api/admin/users`, admin password reset, and self-service
    /// `PATCH /api/auth/me/password`. Advertised on `GET /api/config`
    /// so the SPA can gate submit on the same rule the server enforces
    /// — no drift possible, and users see the failure instantly rather
    /// than after a round-trip (see AtalayaLabs/OxiCloud#677).
    ///
    /// Under the current plaintext-then-argon2 register/setup flow the
    /// server always sees the password and can enforce this
    /// authoritatively. If setup ever moves to OPAQUE-native (client
    /// blinds the passphrase before it leaves the browser), the value
    /// is still meaningful — but only the client-side check runs,
    /// making /api/config the single source of truth even more
    /// important.
    ///
    /// Env: `OXICLOUD_AUTH_MIN_PASSWORD_LENGTH` (default `8`, the
    /// long-standing hardcoded threshold). Values below 8 are accepted
    /// but log a warning at boot — modern password guidelines put the
    /// practical floor at 8-12 bytes for interactive credentials.
    pub min_password_length: u8,

    /// Require the user's email to be verified before login is
    /// permitted. When `true`, `POST /api/auth/login` returns 403
    /// `EmailNotVerified` for any account whose `email_verified_at`
    /// is NULL. Users can prove control by clicking a magic-link
    /// (which stamps `email_verified_at`) — so this composes with
    /// `AuthMethod::MagicLink` in the allowlist above to provide a
    /// verification path.
    ///
    /// Admin-created users (`POST /api/admin/users`) and the
    /// first-run setup admin (`POST /api/setup`) get
    /// `email_verified_at = NOW()` at creation — admin fiat counts
    /// as verification, matching the OIDC-JIT convention.
    ///
    /// Env: `OXICLOUD_REQUIRE_VERIFIED_EMAIL` (default `false`).
    pub require_verified_email: bool,

    /// DPoP session-binding enforcement (RFC 9449). Bound sessions —
    /// those created with a `dpop_jkt` supplied at login — carry a
    /// browser-held keypair thumbprint; the middleware verifies a
    /// per-request signed proof so that stealing the session cookie
    /// alone is useless without the private key.
    ///
    /// Modes (see `DpopMode` enum):
    ///   * `Off` (default) — middleware is a pass-through; no
    ///     verification even when a proof is present. Ship-safe
    ///     default while the client rollout catches up.
    ///   * `Opportunistic` — verify when a proof is present, reject
    ///     mismatches; skip when absent. Warn on
    ///     `dpop.header_missing_but_session_bound`. Rollout mode.
    ///   * `Required` — bound sessions MUST present a valid proof.
    ///     Unbound sessions (`dpop_jkt IS NULL` — app passwords,
    ///     Nextcloud clients, legacy) remain exempt at the
    ///     middleware level.
    ///
    /// Env: `OXICLOUD_DPOP_MODE` in `{off,opportunistic,required}`
    /// (default `off`).
    pub dpop_mode: DpopMode,
}

/// DPoP session-binding enforcement mode. See `AuthConfig::dpop_mode`
/// and `docs/plan/dpop.md` for the rollout strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DpopMode {
    /// Middleware pass-through — DPoP header is neither required nor
    /// verified. Default: safe while clients roll out proof-signing.
    #[default]
    Off,
    /// Verify when present, allow when absent. Bound sessions still
    /// get a warning audit line when they arrive without a proof.
    Opportunistic,
    /// Bound sessions (`dpop_jkt IS NOT NULL`) MUST present a valid
    /// proof or 401. Unbound sessions remain exempt.
    Required,
}

impl DpopMode {
    pub fn from_env_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "opportunistic" => Some(Self::Opportunistic),
            "required" => Some(Self::Required),
            _ => None,
        }
    }
}

/// Self-service auth method. Exposed as `AuthConfig::allowed_auth_methods`
/// and parsed from `OXICLOUD_AUTH_METHODS` (comma-separated). OIDC is
/// a first-class allowlist token: `OXICLOUD_AUTH_METHODS=oidc` = OIDC
/// only (needs `OXICLOUD_OIDC_ENABLED=true` + a full OIDC config bucket
/// or the boot rejects — cross-validation lives in `AppConfig::from_env`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    Password,
    MagicLink,
    Oidc,
}

impl AuthMethod {
    /// Case-insensitive parse: accepts `password`, `magic_link`, and the
    /// dash form `magic-link` (some operators habitually use dashes),
    /// plus `oidc`. Unknown token returns `None`; the caller (env
    /// parser) treats that as a fatal boot error rather than a warning.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "password" => Some(Self::Password),
            "magic_link" | "magic-link" | "magiclink" => Some(Self::MagicLink),
            "oidc" | "sso" => Some(Self::Oidc),
            _ => None,
        }
    }
}

/// Additive auth-policy switches. Exposed as `AuthConfig::auth_policies`
/// and parsed from `OXICLOUD_AUTH_POLICIES` (comma-separated). Each
/// variant's name states its own polarity — `Permit...` grants an
/// exception, future `Require...` / `Deny...` variants restrict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPolicy {
    /// Allow magic-link login for accounts that ALSO have a password
    /// configured. Off by default — magic-link is otherwise gated by
    /// `magic_link_eligibility()` to users without a password
    /// (mailbox-strength should not shadow a stronger credential).
    /// Enabling this weakens the password to mailbox-strength for
    /// affected accounts; opt-in only.
    ///
    /// Deprecated legacy alias: `OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS=true`
    /// adds this variant to the vector with a startup warning.
    PermitMagicLinkForPasswordUsers,

    /// Allow magic-link login for OIDC-federated accounts. Off by
    /// default — the IdP is otherwise the sole security boundary for
    /// those users, and mailbox possession would silently bypass any
    /// MFA / step-up the IdP enforces. Operators enable this only
    /// when they treat mailbox as trust-equivalent to the IdP (e.g.
    /// the IdP also uses mailbox-only auth, so bypass is moot).
    ///
    /// Symmetric sibling of `PermitMagicLinkForPasswordUsers` —
    /// deployments can set either, both, or neither. See
    /// `magic_link_eligibility()` for the resulting matrix.
    PermitMagicLinkForOidcUsers,

    /// When OIDC is the ONLY auth method available (standalone SSO
    /// posture — no password + no magic-link), instruct the login SPA
    /// to auto-redirect to the OIDC authorize endpoint on page load
    /// instead of showing a click-to-continue button.
    ///
    /// Opt-in because:
    ///
    /// - Auto-redirect can create loops on IdP failure (login → IdP
    ///   error → back to login → auto-redirect again).
    /// - Logout followed by "visit login page" would bounce the user
    ///   right back into the app they just logged out of.
    ///
    /// Only takes effect when the effective allowlist is `[Oidc]`
    /// (or magic-link is off via the OIDC-master rule and password is
    /// disabled): if any other method is live the policy is a silent
    /// no-op (there's a choice to render, not a single path).
    AutoRedirectIfStandaloneOidc,
}

impl AuthPolicy {
    /// Case-insensitive parse: accepts `permit_magic_link_for_password_users`
    /// (canonical) and the dash form. Unknown token returns `None` so
    /// the caller can log-and-skip.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "permit_magic_link_for_password_users" | "permit-magic-link-for-password-users" => {
                Some(Self::PermitMagicLinkForPasswordUsers)
            }
            "permit_magic_link_for_oidc_users" | "permit-magic-link-for-oidc-users" => {
                Some(Self::PermitMagicLinkForOidcUsers)
            }
            "auto_redirect_if_standalone_oidc" | "auto-redirect-if-standalone-oidc" => {
                Some(Self::AutoRedirectIfStandaloneOidc)
            }
            _ => None,
        }
    }
}

/// Rate limiting and brute-force protection configuration.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Max login attempts per IP per window (default: 10)
    pub login_max_requests: u32,
    /// Login rate-limit window in seconds (default: 60)
    pub login_window_secs: u64,
    /// Max registration attempts per IP per window (default: 5)
    pub register_max_requests: u32,
    /// Registration rate-limit window in seconds (default: 3600)
    pub register_window_secs: u64,
    /// Max FAILED NextCloud/DAV auth attempts per IP per window
    /// (default: 30).
    ///
    /// Counts failures only, so a healthy client never approaches it: once
    /// configured, NextCloud clients send Basic credentials preemptively
    /// and succeed. A client that has LOST its credential — a refused or
    /// expired pairing — retries its sync loop at around ten requests a
    /// second indefinitely, because Login Flow v2 gives it no way to learn
    /// it was refused. Answering 429 with `Retry-After` is the only signal
    /// that makes it back off.
    ///
    /// Generous on purpose. A tight limit borrowed from the login path
    /// would lock a client out for the whole window after a transient
    /// blip, and this limiter sits in front of file sync rather than a
    /// human typing a password.
    pub auth_failure_max_requests: u32,
    /// Window for the DAV auth-failure limiter, seconds (default: 60)
    pub auth_failure_window_secs: u64,
    /// Max token refresh attempts per IP per window (default: 20)
    pub refresh_max_requests: u32,
    /// Refresh rate-limit window in seconds (default: 60)
    pub refresh_window_secs: u64,
    /// Consecutive failed logins before account lockout (default: 5)
    pub lockout_max_failures: u32,
    /// Account lockout duration in seconds (default: 900 = 15 min)
    pub lockout_duration_secs: u64,

    // ── Per-caller limits ────────────────────────────────────────────
    //
    // Keyed on `caller_id`, not IP: these guard an authenticated user
    // against exhausting a shared resource, whereas the three above
    // guard the unauthenticated front door against an attacker.
    //
    // The distinction matters when several actors share one identity —
    // an automated test suite, a CI job, an integration bot. They then
    // share one bucket, and a ceiling that is generous for one human
    // is easily exceeded. That is exactly what made the e2e suite emit
    // 81 × 429 in a single run, all as the same `admin`.
    /// Max user-profile lookups per caller per window (default: 60).
    ///
    /// Guards the visibility query behind `GET /api/users/{id}`, which
    /// touches `access_grants` — the rate check runs BEFORE it so an
    /// attacker cannot exhaust it by hammering random UUIDs.
    pub user_profile_max_requests: u32,
    /// User-profile lookup window in seconds (default: 60).
    pub user_profile_window_secs: u64,
    /// Max delta-upload requests per caller per window (default: 240).
    ///
    /// Generous for a real client — chunk PUTs carry up to 100 MB each
    /// — while stopping pin/negotiate floods.
    pub delta_upload_max_requests: u32,
    /// Delta-upload window in seconds (default: 60).
    pub delta_upload_window_secs: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            login_max_requests: 10,
            login_window_secs: 60,
            register_max_requests: 5,
            register_window_secs: 3600,
            refresh_max_requests: 20,
            refresh_window_secs: 60,
            auth_failure_max_requests: 30,
            auth_failure_window_secs: 60,
            lockout_max_failures: 5,
            lockout_duration_secs: 900,
            // Unchanged from the literals these replaced in `di.rs`, so
            // an operator who sets nothing sees no behaviour change.
            user_profile_max_requests: 60,
            user_profile_window_secs: 60,
            delta_upload_max_requests: 240,
            delta_upload_window_secs: 60,
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            // SECURITY: This default is intentionally insecure to force operators
            // to set OXICLOUD_JWT_SECRET in production. The from_env() method
            // will validate this and warn/panic if not configured.
            jwt_secret: String::new(),
            access_token_expiry_secs: 3600,    // 1 hour
            refresh_token_expiry_secs: 604800, // 7 days — with rotation, active sessions auto-renew
            // 60s. On by default: the grace closes as soon as the new token
            // is used, so replay detection survives, while off-by-default
            // would ship a known spurious logout (a refresh response lost to
            // a navigation or a dropped connection) that only operators who
            // read release notes would fix.
            refresh_token_grace_secs: 60,
            // 4 hours. No refresh, so this is the whole visit; long enough
            // to browse and download a large shared folder without dying
            // mid-way, short enough to bound the password-change window.
            share_session_expiry_secs: 14400,
            hash_memory_cost: 65536, // 64 MiB
            hash_time_cost: 3,
            hash_parallelism: 2,
            authz_engine: None,
            rate_limit: RateLimitConfig::default(),
            registration_allowed_email_domains: Vec::new(),
            auth_policies: Vec::new(),
            // Empty = sentinel for "operator didn't set AUTH_METHODS";
            // `AppConfig::from_env` auto-populates this from the
            // resolved wiring (always password, plus magic_link if SMTP
            // is wired, plus oidc if OIDC is enabled) BEFORE returning
            // the config, so `is_*_login_allowed()` + /api/config read a
            // complete list without needing an "empty = permissive"
            // escape hatch anywhere downstream.
            allowed_auth_methods: vec![],
            require_verified_email: false,
            min_password_length: 8,
            dpop_mode: DpopMode::Off,
        }
    }
}

impl AuthConfig {
    /// True iff `method` is enabled (or the allowlist is empty — meaning
    /// "all methods allowed", matching pre-`OXICLOUD_AUTH_METHODS`
    /// behaviour when the operator hasn't opted in yet).
    pub fn is_method_allowed(&self, method: AuthMethod) -> bool {
        // No `is_empty()` escape hatch — `AppConfig::from_env`
        // auto-populates the list when the operator didn't set
        // AUTH_METHODS, so an empty vec here would indicate a
        // programming bug rather than "all allowed". Pure membership
        // keeps the policy auditable.
        self.allowed_auth_methods.contains(&method)
    }

    /// True iff `policy` has been opted into via `OXICLOUD_AUTH_POLICIES`
    /// (or its legacy alias). Default policies are OFF — the vector is
    /// additive only, no invert / defaults.
    pub fn has_policy(&self, policy: AuthPolicy) -> bool {
        self.auth_policies.contains(&policy)
    }
}

/// OpenID Connect (OIDC) configuration
#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// Whether OIDC authentication is enabled
    pub enabled: bool,
    /// OIDC Issuer URL (e.g. https://authentik.example.com/application/o/oxicloud/)
    pub issuer_url: String,
    /// OIDC Client ID
    pub client_id: String,
    /// OIDC Client Secret
    pub client_secret: String,
    /// Redirect URI after OIDC authentication (must match IdP config)
    pub redirect_uri: String,
    /// OIDC scopes to request
    pub scopes: String,
    /// Frontend URL to redirect after successful OIDC login (tokens appended as fragment)
    pub frontend_url: String,
    /// Whether to auto-create users on first OIDC login (JIT provisioning)
    pub auto_provision: bool,
    /// Comma-separated list of OIDC groups that map to admin role
    pub admin_groups: String,
    /// Whether to disable password-based login entirely
    pub disable_password_login: bool,
    /// OIDC provider display name (shown in UI)
    pub provider_name: String,
    /// When TRUE (default), an OIDC login whose subject doesn't match
    /// any existing user AUTO-LINKS to the local user with the same
    /// verified email address (if any). Requires `email_verified=true`
    /// from the IdP. See docs/plan/oidc-account-linking.md § Auto-link.
    ///
    /// Set FALSE for compliance postures that require explicit consent
    /// for every OIDC linkage. Self-service link flow still works
    /// regardless of this flag.
    pub auto_link_email_match: bool,
}

impl Default for OidcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer_url: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: "http://localhost:8086/api/auth/oidc/callback".to_string(),
            scopes: "openid profile email".to_string(),
            frontend_url: "http://localhost:8086".to_string(),
            auto_provision: true,
            admin_groups: String::new(),
            disable_password_login: false,
            provider_name: "SSO".to_string(),
            auto_link_email_match: true,
        }
    }
}

/// Path every non-primary redirect entry must end in; the part before it is
/// that origin's frontend base (#117).
const OIDC_CALLBACK_PATH: &str = "/api/auth/oidc/callback";

/// One entry of `OXICLOUD_OIDC_REDIRECT_URI` (#117).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcRedirect {
    /// Exact `redirect_uri` sent to the IdP.
    pub uri: String,
    /// `scheme://host[:port]` the entry serves.
    pub origin: String,
    /// Where the callback sends the browser afterwards.
    pub frontend_url: String,
    pub is_primary: bool,
}

fn url_origin(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

/// Normalise a request's `scheme` + `host[:port]` to the form of
/// [`OidcRedirect::origin`] (lower-case host, default port dropped).
pub fn normalize_origin(scheme: &str, host: &str) -> Option<String> {
    url::Url::parse(&format!("{scheme}://{host}/"))
        .ok()
        .map(|u| url_origin(&u))
}

impl OidcConfig {
    /// Parse `redirect_uri` as a comma-separated list. The first entry is the
    /// primary and keeps `frontend_url`; the others derive theirs from the
    /// entry. Errors name the bad entry so startup can refuse it.
    pub fn redirects(&self) -> Result<Vec<OidcRedirect>, String> {
        let entries: Vec<&str> = self
            .redirect_uri
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if entries.is_empty() {
            return Err("OXICLOUD_OIDC_REDIRECT_URI is empty".into());
        }
        entries
            .iter()
            .enumerate()
            .map(|(i, raw)| {
                let url = url::Url::parse(raw)
                    .map_err(|e| format!("OXICLOUD_OIDC_REDIRECT_URI entry '{raw}': {e}"))?;
                if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                    return Err(format!(
                        "OXICLOUD_OIDC_REDIRECT_URI entry '{raw}' must be an http(s) URL"
                    ));
                }
                let frontend_url = if i == 0 {
                    self.frontend_url.trim_end_matches('/').to_string()
                } else {
                    raw.strip_suffix(OIDC_CALLBACK_PATH)
                        .ok_or_else(|| {
                            format!(
                                "OXICLOUD_OIDC_REDIRECT_URI entry '{raw}' must end in {OIDC_CALLBACK_PATH}"
                            )
                        })?
                        .to_string()
                };
                Ok(OidcRedirect {
                    uri: raw.to_string(),
                    origin: url_origin(&url),
                    frontend_url,
                    is_primary: i == 0,
                })
            })
            .collect()
    }

    /// Entry whose origin equals `origin`, else the primary. The request
    /// origin only selects among listed entries, never becomes a URL.
    pub fn redirect_for_origin(&self, origin: Option<&str>) -> OidcRedirect {
        let list = self.redirects().unwrap_or_default();
        origin
            .and_then(|o| list.iter().find(|r| r.origin == o))
            .or_else(|| list.first())
            .cloned()
            // Unparseable config is refused at startup; keep today's value here.
            .unwrap_or_else(|| OidcRedirect {
                uri: self.redirect_uri.clone(),
                origin: String::new(),
                frontend_url: self.frontend_url.trim_end_matches('/').to_string(),
                is_primary: true,
            })
    }
}

#[cfg(test)]
mod oidc_redirect_tests {
    use super::*;

    fn cfg(uris: &str) -> OidcConfig {
        OidcConfig {
            redirect_uri: uris.into(),
            frontend_url: "https://cloud.example.com/".into(),
            ..OidcConfig::default()
        }
    }

    const PRIMARY: &str = "https://cloud.example.com/api/auth/oidc/callback";
    const LAN: &str = "http://192.168.1.10:8086/api/auth/oidc/callback";

    #[test]
    fn single_entry_is_todays_behaviour() {
        let r = cfg(PRIMARY).redirects().unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].uri, PRIMARY);
        assert_eq!(r[0].origin, "https://cloud.example.com");
        assert_eq!(r[0].frontend_url, "https://cloud.example.com");
        assert!(r[0].is_primary);
    }

    #[test]
    fn two_entries_parse_with_own_frontend_base() {
        let r = cfg(&format!("{PRIMARY} , {LAN},")).redirects().unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].uri, LAN);
        assert_eq!(r[1].origin, "http://192.168.1.10:8086");
        assert_eq!(r[1].frontend_url, "http://192.168.1.10:8086");
        assert!(!r[1].is_primary);
    }

    #[test]
    fn base_path_stays_in_frontend_base() {
        let r = cfg(&format!(
            "{PRIMARY},https://lan.example/oxi/api/auth/oidc/callback"
        ))
        .redirects()
        .unwrap();
        assert_eq!(r[1].frontend_url, "https://lan.example/oxi");
    }

    #[test]
    fn bad_entries_are_refused() {
        for bad in [
            "",
            "not a url",
            "ftp://cloud.example.com/api/auth/oidc/callback",
            &format!("{PRIMARY},https://lan.example/wrong/path"),
            &format!("{PRIMARY},nonsense"),
        ] {
            assert!(cfg(bad).redirects().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn for_origin_matches_exactly_and_port_matters() {
        let c = cfg(&format!("{PRIMARY},{LAN}"));
        assert_eq!(
            c.redirect_for_origin(Some("http://192.168.1.10:8086")).uri,
            LAN
        );
        assert_eq!(
            c.redirect_for_origin(Some("http://192.168.1.10:9999")).uri,
            PRIMARY
        );
        assert_eq!(
            c.redirect_for_origin(Some("https://192.168.1.10:8086")).uri,
            PRIMARY
        );
    }

    #[test]
    fn for_origin_falls_back_to_primary_never_to_request_host() {
        let c = cfg(&format!("{PRIMARY},{LAN}"));
        let r = c.redirect_for_origin(Some("https://evil.example"));
        assert_eq!(r.uri, PRIMARY);
        assert!(r.is_primary);
        assert_eq!(c.redirect_for_origin(None).uri, PRIMARY);
    }

    #[test]
    fn normalize_origin_matches_entry_form() {
        assert_eq!(
            normalize_origin("https", "Cloud.Example.com:443").as_deref(),
            Some("https://cloud.example.com")
        );
        assert_eq!(
            normalize_origin("http", "192.168.1.10:8086").as_deref(),
            Some("http://192.168.1.10:8086")
        );
        let c = cfg(&format!("{PRIMARY},{LAN}"));
        let o = normalize_origin("https", "CLOUD.example.com").unwrap();
        assert!(c.redirect_for_origin(Some(&o)).is_primary);
    }
}

/// OPAQUE aPAKE configuration (RFC 9807, Phase 0 substrate).
///
/// OPAQUE is a zero-knowledge password-authenticated key exchange: the
/// passphrase never leaves the client. This struct carries the runtime
/// knobs the server needs (mode, ciphersuite version, persisted
/// [`ServerSetup`] blob) plus the client-side KSF params the SPA reads
/// out of `/api/health` to configure its Argon2.
///
/// **The KSF params are client-side.** RFC 9807 runs Argon2 on the client
/// before the OPRF exchange; the server never invokes it. The params live
/// here so the operator has one source of truth and the SPA can fetch
/// them at page load — changing them requires re-registration for
/// affected users.
#[derive(Debug, Clone)]
pub struct OpaqueConfig {
    /// Runtime mode gate. See
    /// [`crate::infrastructure::services::opaque_service::OpaqueMode`]
    /// for the state-machine and the phase-plan mapping.
    ///
    /// Env: `OXICLOUD_AUTH_OPAQUE_MODE` (`off` | `migrate` | `opaque_only`).
    /// Default: `off`.
    pub mode: crate::infrastructure::services::opaque_service::OpaqueMode,
    /// Base64-encoded [`opaque_ke::ServerSetup`] blob. Generated once
    /// per deployment and persisted verbatim — rotating this invalidates
    /// every user's registration. Runbook: on first boot with
    /// `OXICLOUD_AUTH_OPAQUE_MODE != off`, if this is unset, print a fatal
    /// message with a fresh setup for the operator to paste into their
    /// env, then exit.
    ///
    /// Env: `OXICLOUD_AUTH_OPAQUE_SERVER_SETUP`. No default.
    pub server_setup_b64: Option<String>,
    /// Ciphersuite version stamped into `auth.users.opaque_ciphersuite_version`
    /// on registration. Bumping this without changing the actual
    /// ciphersuite type alias in the service module is meaningless;
    /// bumping this WITH a type change invalidates all envelopes.
    ///
    /// Env: not exposed. Compile-time constant, currently `1`.
    pub ciphersuite_version: i16,
    /// Client-side Argon2id memory cost in KiB. Published to the SPA so
    /// the client can construct a matching `argon2::Argon2` before
    /// running `ClientRegistration::start` / `ClientLogin::start`.
    ///
    /// **The KSF runs client-side, twice per login** (once each in
    /// OPAQUE's `start` and `finish` steps), inside a synchronous WASM
    /// call on the main thread. So the interactive login latency the
    /// user perceives is roughly `2 × Argon2(memory, iterations)`.
    ///
    /// Default: `47104` KiB (46 MiB) — matches the OWASP recommendation
    /// for interactive password-based KDF. Rationale in
    /// `docs/config/authentication.md § OPAQUE — KSF parameters`.
    ///
    /// Env: `OXICLOUD_AUTH_OPAQUE_KSF_MEMORY_KIB`.
    pub ksf_memory_kib: u32,
    /// Client-side Argon2id iteration count.
    ///
    /// Env: `OXICLOUD_AUTH_OPAQUE_KSF_ITERATIONS`. Default: `1`
    /// (OWASP recommendation for interactive auth).
    pub ksf_iterations: u32,
    /// Client-side Argon2id parallelism (lanes).
    ///
    /// Env: `OXICLOUD_AUTH_OPAQUE_KSF_PARALLELISM`. Default: `1`
    /// (OWASP recommendation). Higher values only help on multi-core
    /// hardware and hurt single-core / older mobile devices.
    pub ksf_parallelism: u32,
}

impl Default for OpaqueConfig {
    fn default() -> Self {
        Self {
            mode: crate::infrastructure::services::opaque_service::OpaqueMode::Off,
            server_setup_b64: None,
            ciphersuite_version: 1,
            // OWASP recommended interactive-auth Argon2id parameters
            // (2024 password-storage cheat sheet): 46 MiB / 1 iter /
            // 1 lane. Keeps interactive login usable on older /
            // low-end / mobile devices where a heavier memory budget
            // either takes tens of seconds OR fails to allocate WASM
            // heap outright (iOS Safari + old Android WebView cap).
            // Full rationale in docs/config/authentication.md.
            //
            // Changing these values does NOT invalidate existing
            // envelopes — the KSF params are effectively baked into
            // the envelope at register time. Silent-migration
            // re-mints under the current params on the user's next
            // password change.
            ksf_memory_kib: 47_104,
            ksf_iterations: 1,
            ksf_parallelism: 1,
        }
    }
}

impl OpaqueConfig {
    /// Load OPAQUE configuration from environment variables. Mirrors the
    /// pattern used by [`OidcConfig::from_env`] — every field falls back
    /// to the [`Default`] impl when unset, so the config is safe to
    /// construct even in `Off` mode.
    pub fn from_env() -> Self {
        use std::env;
        let mut cfg = Self::default();
        if let Ok(v) = env::var("OXICLOUD_AUTH_OPAQUE_MODE") {
            match crate::infrastructure::services::opaque_service::OpaqueMode::parse(&v) {
                Some(m) => cfg.mode = m,
                None => {
                    tracing::warn!(
                        target: "oxicloud::config",
                        value = %v,
                        "OXICLOUD_AUTH_OPAQUE_MODE has an unrecognised value — keeping default (off). \
                         Accepted: off | migrate | opaque_only"
                    );
                }
            }
        }
        if let Ok(v) = env::var("OXICLOUD_AUTH_OPAQUE_SERVER_SETUP") {
            cfg.server_setup_b64 = Some(v);
        }
        if let Ok(v) = env::var("OXICLOUD_AUTH_OPAQUE_KSF_MEMORY_KIB")
            && let Ok(n) = v.parse::<u32>()
        {
            cfg.ksf_memory_kib = n;
        }
        if let Ok(v) = env::var("OXICLOUD_AUTH_OPAQUE_KSF_ITERATIONS")
            && let Ok(n) = v.parse::<u32>()
        {
            cfg.ksf_iterations = n;
        }
        if let Ok(v) = env::var("OXICLOUD_AUTH_OPAQUE_KSF_PARALLELISM")
            && let Ok(n) = v.parse::<u32>()
        {
            cfg.ksf_parallelism = n;
        }
        cfg
    }

    /// Runtime mode after cross-checking against the auth-method allowlist.
    ///
    /// OPAQUE is fundamentally a **password** mechanism — its only reason
    /// to exist is to replace `POST /api/auth/login`. An operator running
    /// OIDC-only or magic-link-only (`OXICLOUD_AUTH_METHODS=oidc` or
    /// `=magic_link`) has no password path for OPAQUE to shadow; any
    /// non-`Off` mode would be a no-op that still nagged them for
    /// `OXICLOUD_AUTH_OPAQUE_SERVER_SETUP` at boot.
    ///
    /// This helper resolves the misconfig quietly: if password isn't in
    /// the allowlist AND OPAQUE mode is non-`Off`, we downgrade to `Off`
    /// and emit an audit-channel INFO explaining why (so it shows up in
    /// operator log tailing without being a startup warning that fails
    /// health checks). Every OPAQUE-facing caller — the DI factory, the
    /// endpoint router, the migration hook — MUST read this and never
    /// touch `self.mode` directly.
    pub fn effective_mode(
        &self,
        auth: &AuthConfig,
    ) -> crate::infrastructure::services::opaque_service::OpaqueMode {
        use crate::infrastructure::services::opaque_service::OpaqueMode;
        if self.mode == OpaqueMode::Off {
            return OpaqueMode::Off;
        }
        if !auth.is_method_allowed(AuthMethod::Password) {
            tracing::info!(
                target: "audit",
                event = "opaque.mode_downgraded",
                reason = "password_auth_disabled",
                configured_mode = ?self.mode,
                "OXICLOUD_AUTH_OPAQUE_MODE is configured but password auth is disabled \
                 via OXICLOUD_AUTH_METHODS — treating OPAQUE as off. \
                 OPAQUE only replaces the password login path; enable password \
                 in OXICLOUD_AUTH_METHODS to make this setting take effect."
            );
            return OpaqueMode::Off;
        }
        self.mode
    }
}

impl OidcConfig {
    /// Load OIDC configuration from environment variables only
    pub fn from_env() -> Self {
        use std::env;
        let mut cfg = Self::default();
        if let Ok(v) = env::var("OXICLOUD_OIDC_ENABLED") {
            cfg.enabled = v.parse::<bool>().unwrap_or(false);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_ISSUER_URL") {
            cfg.issuer_url = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_CLIENT_ID") {
            cfg.client_id = v;
        }
        // Supports OXICLOUD_OIDC_CLIENT_SECRET or OXICLOUD_OIDC_CLIENT_SECRET_FILE (Docker Secrets style)
        match env_or_file("OXICLOUD_OIDC_CLIENT_SECRET") {
            Err(e) => panic!("{}", e),
            Ok(Some(v)) => cfg.client_secret = v,
            _ => {}
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_REDIRECT_URI") {
            cfg.redirect_uri = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_SCOPES") {
            cfg.scopes = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_FRONTEND_URL") {
            cfg.frontend_url = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_AUTO_PROVISION") {
            cfg.auto_provision = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_AUTO_LINK_EMAIL_MATCH") {
            cfg.auto_link_email_match = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_ADMIN_GROUPS") {
            cfg.admin_groups = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN") {
            cfg.disable_password_login = v.parse::<bool>().unwrap_or(false);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_PROVIDER_NAME") {
            cfg.provider_name = v;
        }
        cfg
    }
}

/// WOPI (Web Application Open Platform Interface) configuration
#[derive(Debug, Clone)]
pub struct WopiConfig {
    /// Whether WOPI integration is enabled
    pub enabled: bool,
    /// URL to the WOPI client's discovery endpoint
    /// e.g., "http://collabora:9980/hosting/discovery"
    pub discovery_url: String,
    /// Secret key for signing WOPI access tokens
    /// Falls back to JWT secret if empty
    pub secret: String,
    /// Access token TTL in seconds (default: 86400 = 24 hours)
    pub token_ttl_secs: i64,
    /// Lock expiration in seconds (default: 1800 = 30 minutes)
    pub lock_ttl_secs: u64,
    /// URL the editor uses to call back into `/wopi/*`
    /// (`OXICLOUD_WOPI_BASE_URL`). `None` = derive at wiring time.
    pub base_url: Option<String>,
    /// URL the browser uses for the host page and `postMessage` origin
    /// (`OXICLOUD_WOPI_PUBLIC_BASE_URL`). `None` = derive at wiring time.
    pub public_base_url: Option<String>,
}

impl Default for WopiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            discovery_url: String::new(),
            secret: String::new(),
            token_ttl_secs: 86400,
            lock_ttl_secs: 1800,
            base_url: None,
            public_base_url: None,
        }
    }
}

/// Nextcloud compatibility configuration
#[derive(Debug, Clone)]
pub struct NextcloudConfig {
    /// Whether the Nextcloud compatibility layer is enabled
    pub enabled: bool,
    /// Instance ID suffix for oc:id formatting (e.g., "ocnca")
    pub instance_id: String,
    /// Emulated Nextcloud version (major.minor.patch).
    /// Clients use this to decide which features to enable.
    pub emulated_version: (u32, u32, u32),
    /// Login Flow v2 token TTL in seconds (default: 600 = 10 minutes)
    pub login_flow_ttl_secs: u64,
}

impl Default for NextcloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: "ocnca".to_string(),
            emulated_version: (28, 0, 4),
            login_flow_ttl_secs: 600,
        }
    }
}

impl NextcloudConfig {
    /// Version string, e.g. "28.0.4".
    pub fn version_string(&self) -> String {
        let (maj, min, pat) = self.emulated_version;
        format!("{}.{}.{}", maj, min, pat)
    }
}

/// Transport encryption mode for the SMTP relay. Picked at startup
/// from `OXICLOUD_SMTP_TLS=starttls|tls|none`. The default for an
/// unconfigured deployment is `Starttls` (port 587 with `STARTTLS`),
/// matching the most common modern submission setup.
///
/// `None` is allowed for development against MailHog / a local
/// netcat trap. Production deployments using `None` get a startup
/// `WARN` log so the choice is visible in operational telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpTlsMode {
    /// Plain submission with `STARTTLS` upgrade (RFC 3207). Standard
    /// for port 587.
    Starttls,
    /// Implicit TLS from the first byte (RFC 8314). Standard for
    /// port 465.
    Tls,
    /// No encryption. Development only.
    None,
}

impl SmtpTlsMode {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "starttls" => Some(Self::Starttls),
            "tls" | "implicit" | "smtps" => Some(Self::Tls),
            "none" | "plain" => Some(Self::None),
            _ => None,
        }
    }
}

/// Outbound SMTP transport configuration. Sourced exclusively from
/// `OXICLOUD_SMTP_*` env vars. `host` empty means the feature is
/// disabled — every endpoint that needs email returns 503 in that
/// state so admins notice misconfiguration immediately rather than
/// silently dropping mail.
#[derive(Debug, Clone)]
pub struct SmtpConfig {
    /// SMTP server hostname or IP. Empty string disables the feature.
    pub host: String,
    /// Submission port (typically 587 for STARTTLS, 465 for implicit
    /// TLS, 25 for relay-to-relay).
    pub port: u16,
    /// SASL username. Empty = no authentication (anonymous relay).
    pub user: String,
    /// SASL password. Logged as `***` redacted in startup banner.
    pub pass: String,
    /// `From:` mailbox. Either a bare address (`noreply@example.com`)
    /// or RFC 5322 name-address (`OxiCloud <noreply@example.com>`).
    pub from: String,
    /// Transport encryption mode. See [`SmtpTlsMode`].
    pub tls: SmtpTlsMode,
    /// `OXICLOUD_SMTP_MOCK=true` — capture outbound mail in-process
    /// instead of sending it. Test harness only, never in production.
    pub mock: bool,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 587,
            user: String::new(),
            pass: String::new(),
            from: String::new(),
            tls: SmtpTlsMode::Starttls,
            mock: false,
        }
    }
}

impl SmtpConfig {
    /// `true` iff `OXICLOUD_SMTP_HOST` was set to a non-empty value.
    /// Used by DI to decide whether to construct an `EmailSender`.
    pub fn is_enabled(&self) -> bool {
        !self.host.is_empty()
    }
}

/// Magic-link authentication configuration. Knobs that are specific to
/// the invite-by-email / login-via-email flow.
#[derive(Debug, Clone)]
pub struct MagicLinkConfig {
    /// TTL for **login-via-email** tokens (the ones a user requests
    /// themselves from their own browser). Short by design — the user
    /// just clicked the button moments before; if they take >10 minutes
    /// to click the link, something's wrong. Combined with the per-
    /// request challenge cookie (PR 22), this bounds the window for
    /// mailbox compromise to turn into a session.
    ///
    /// Default: 10 minutes.
    pub login_ttl_minutes: u64,
    /// TTL for **invitation** tokens (the ones a sharer mints via
    /// `POST /api/grants` for a recipient who has no prior browser
    /// context with the server). Long because the recipient may not
    /// check their email for hours or days. Cross-device by design;
    /// no challenge cookie.
    ///
    /// Default: 24 hours. The legacy `OXICLOUD_MAGIC_LINK_TTL_HOURS`
    /// env var is a deprecated alias that writes here.
    pub invite_ttl_hours: u64,
    /// Kill switch for the whole magic-link flow. When `false`:
    /// - `POST /api/grants` rejects `subject.type = "email"` for unknown
    ///   email addresses (no lazy external-user creation).
    /// - `POST /api/auth/magic-link/send` returns the uniform stub
    ///   response without actually issuing a token.
    ///
    /// This is the coarser "turn it all off" switch; the fine-grained
    /// version is [`allowed_email_domains`] below.
    pub allow_external_users: bool,
    /// Allowlist of email domains accepted when minting a new external
    /// user. Empty = no restriction (any domain is allowed, subject to
    /// [`allow_external_users`]). Entries are lowercased and trimmed
    /// at load time; matching is case-insensitive exact-match on the
    /// post-`@` part of the address.
    ///
    /// Example: `["partner-a.com", "partner-b.io"]` — only addresses
    /// `<anything>@partner-a.com` or `<anything>@partner-b.io` can be
    /// invited; everything else is rejected with 403.
    ///
    /// Wildcards / subdomain semantics are intentionally out of scope:
    /// `partner.com` does NOT match `eng.partner.com`. List every
    /// subdomain explicitly.
    pub allowed_email_domains: Vec<String>,
    /// Per-sharer ceiling on email-typed grant invitations from
    /// `POST /api/grants`. Keyed on `caller_id`. Exceeding the ceiling
    /// returns 429. Default: 50/hour.
    pub invite_per_caller_per_hour: u32,
    /// Per-target-email ceiling on `POST /api/auth/magic-link/send`,
    /// keyed on the normalised recipient address. Anti-bombing.
    /// Exceeding the ceiling is silently absorbed (uniform 200) so
    /// the response shape can't be used as an enumeration oracle.
    /// Default: 5/hour.
    pub send_per_email_per_hour: u32,
    /// Per-source-IP backstop on `POST /api/auth/magic-link/send`,
    /// keyed on the trusted client IP. Bounds the cost of an attacker
    /// spreading low per-email volume across many target addresses.
    /// Default: 200/hour.
    pub send_per_ip_per_hour: u32,
    /// Policy switch: whether magic-link is offered to users who
    /// already have a password configured.
    ///
    /// - `false` (default, strict): users with a password get
    ///   audit-logged `has_password` and no mail. Their password is
    ///   the only authentication path; magic-link would weaken it to
    ///   "mailbox compromise = account compromise".
    /// - `true` (lenient): users with a password can also request a
    ///   magic-link as a sign-in path. Aligns with modern SaaS UX
    ///   (Slack, Notion, etc.) — operators who treat email as the
    ///   canonical recovery channel anyway pick this.
    ///
    /// OIDC-linked users are gated SEPARATELY by
    /// `open_to_oidc_users` below — same operator-opt-in shape so the
    /// matrix stays symmetric. See `magic_link_eligibility()` for the
    /// precedence ladder.
    pub open_to_password_users: bool,

    /// Operator-level permission for OIDC-federated users to also log
    /// in via a magic link.
    ///
    /// Defaults to **false** (strict): a user whose account is linked
    /// to an OIDC identity cannot receive a magic-link token — any
    /// `POST /api/auth/magic-link/send` for that user is suppressed
    /// and (feat/registration onwards) replaced with a coaching email
    /// telling them to sign in via SSO. Rationale: the IdP may
    /// enforce MFA / step-up policies that mailbox possession would
    /// silently bypass.
    ///
    /// `true` (lenient): OIDC users can also request a magic link.
    /// Operators pick this when they treat the mailbox as a
    /// trust-equivalent factor to the IdP (e.g. the IdP ALSO uses
    /// mailbox-only auth, so bypass is moot).
    ///
    /// Sourced from `OXICLOUD_AUTH_POLICIES=permit_magic_link_for_oidc_users`
    /// — the symmetric sibling of `permit_magic_link_for_password_users`.
    /// Both policies are independent: deployments can grant either,
    /// both, or neither.
    pub open_to_oidc_users: bool,
    /// Operator-level kill switch for plain-notification emails to
    /// internal users (PR N1). When `true` (default), users who can't
    /// receive a magic link (password users, OIDC users) get a "Hey,
    /// you got a new grant" mail with a `/login` deep link on every
    /// share. When `false`, the plain-notification arm is suppressed
    /// entirely — internal users discover shares only on next login.
    ///
    /// This is a coarser knob than the per-user
    /// `auth.users.notify_on_share` column: when this is `false`, the
    /// user-level opt-in does not matter. External-user magic-link
    /// invitations are NOT affected by this flag — those always send,
    /// because the link is the only way the recipient can claim the
    /// share for the first time.
    pub notify_internal_users_on_share: bool,
}

impl Default for MagicLinkConfig {
    fn default() -> Self {
        Self {
            login_ttl_minutes: 10,
            invite_ttl_hours: 24,
            allow_external_users: true,
            allowed_email_domains: Vec::new(),
            invite_per_caller_per_hour: 50,
            send_per_email_per_hour: 5,
            send_per_ip_per_hour: 200,
            open_to_password_users: false,
            open_to_oidc_users: false,
            notify_internal_users_on_share: true,
        }
    }
}

impl MagicLinkConfig {
    /// Whether an email address is allowed under the current allowlist.
    ///
    /// Returns `true` when the allowlist is empty (no restriction).
    /// Otherwise the domain part of `email` (lowercased) must match one
    /// of the allowlist entries exactly. Malformed addresses without an
    /// `@` always return `false` — fail closed so a typo in the
    /// upstream validator can't slip past this check.
    ///
    /// Caller is expected to have already passed `email` through the
    /// email regex / normaliser; this method does not re-validate. It
    /// only performs the domain comparison.
    pub fn is_email_allowed(&self, email: &str) -> bool {
        if self.allowed_email_domains.is_empty() {
            return true;
        }
        let Some((_, domain)) = email.rsplit_once('@') else {
            return false;
        };
        let domain_lc = domain.to_ascii_lowercase();
        self.allowed_email_domains
            .iter()
            .any(|d| d.as_str() == domain_lc.as_str())
    }
}

impl FeaturesConfig {
    /// Every feature flag ON, for generating the OpenAPI spec.
    ///
    /// The spec's policy markers come from the BUILT router, and
    /// `create_api_routes` branches on these flags — so a feature that is
    /// off while the spec is generated contributes no declarations, and
    /// its operations publish the default policy instead of the one the
    /// server would enforce with the feature on. The operation list is
    /// unaffected, since that comes from the `#[utoipa::path]` macros at
    /// compile time, which is what makes it easy to miss: the spec looks
    /// complete while a marker quietly reads as the default.
    ///
    /// Written as an EXHAUSTIVE literal on purpose — **do not add
    /// `..Default::default()`**. Adding a field to `FeaturesConfig` then
    /// fails to compile until it is listed here, so a new flag that
    /// defaults to off cannot silently reintroduce the problem. The
    /// non-flag fields below are the only ones taken from `Default`,
    /// because they are retention windows and a prefix, not features.
    pub fn all_enabled() -> Self {
        let base = Self::default();
        Self {
            enable_file_sharing: true,
            enable_trash: true,
            enable_search: true,
            enable_music: true,
            enable_photos: true,
            enable_recent_changes: true,
            enable_places: true,
            enable_faces: true,
            expose_system_users: true,
            enable_video_thumbnails: true,
            enable_external_mounts: true,
            enable_webdav: true,
            enable_caldav: true,
            enable_carddav: true,
            enable_calendars: true,
            enable_contacts: true,
            enable_nextcloud: true,
            enable_message_bus: true,
            enable_markdown_collab: true,
            enable_shared_worker_bus: true,
            webdav_drive_listing_prefix: base.webdav_drive_listing_prefix,
            grant_cleanup: base.grant_cleanup,
            app_password_lifecycle: base.app_password_lifecycle,
            notifications_retention_days: base.notifications_retention_days,
            file_touches_retention_days: base.file_touches_retention_days,
        }
    }
}

/// Feature configuration (feature flags)
#[derive(Debug, Clone)]
pub struct FeaturesConfig {
    pub enable_file_sharing: bool,
    pub enable_trash: bool,
    pub enable_search: bool,
    pub enable_music: bool,
    /// Photo library — gates `/api/photos` listing, the SPA's `/photos`
    /// route and the top-nav "Photos" entry. When off, the sub-features
    /// `enable_places` + `enable_faces` are moot even if left `true`.
    /// Env: `OXICLOUD_ENABLE_PHOTOS`. Default: true.
    pub enable_photos: bool,
    /// Recent changes — "who changed what lately", gating
    /// `GET /api/files/recent-changes`, the SPA's `/changes` route and its
    /// sidebar entry. When off the prefix is not mounted at all, so a
    /// non-SPA client sees a 404 rather than a surface the SPA merely hides.
    ///
    /// Content touches are recorded regardless (see
    /// `file_touches_retention_days`): operators may want the record for
    /// auditability, and a deployment enabling this later then has history
    /// from day one. "Off" therefore means NOT EXPOSED, not not collected.
    ///
    /// The flag exists because the view aggregates colleagues' activity
    /// across a shared drive. Every row is already accessible to the viewer,
    /// so it leaks nothing — but aggregated activity is a soft surveillance
    /// surface, and whether an organisation wants it is an operator's call.
    ///
    /// Env: `OXICLOUD_ENABLE_RECENT_CHANGES`. Default: true.
    pub enable_recent_changes: bool,
    /// Lists the user's geotagged photos on a map (GET /api/photos/geo).
    pub enable_places: bool,
    /// Face detection + identity clustering for the photo library ("People").
    /// Biometric data — OFF by default; opt-in per deployment/user.
    pub enable_faces: bool,
    /// Expose other OxiCloud users as a read-only "system" address book
    /// at GET /api/address-books. Set to false to hide the user directory.
    pub expose_system_users: bool,
    /// Generate video thumbnails server-side via `ffmpeg` on upload. When true
    /// (and ffmpeg is detected at startup) videos get a representative-frame
    /// thumbnail through the same WebP pipeline as photos; otherwise videos have
    /// no thumbnail. Env: `OXICLOUD_ENABLE_VIDEO_THUMBNAILS`.
    pub enable_video_thumbnails: bool,
    /// Expose admin-configured external filesystem mounts (raw host fs, …) as
    /// folders inside a user's drive. Contents are read live from the backend
    /// and are a deliberately limited, separate storage type (no dedup/sharing/
    /// trash/search). OFF by default — opt-in per deployment.
    /// Env: `OXICLOUD_ENABLE_EXTERNAL_MOUNTS`.
    pub enable_external_mounts: bool,
    /// WebDAV protocol surface (`/webdav/*`). When off the router is not
    /// mounted and non-SPA clients see 404. Default: true — operators
    /// who want browser-only OxiCloud without exposing WebDAV flip this
    /// off. Env: `OXICLOUD_ENABLE_WEBDAV`.
    pub enable_webdav: bool,
    /// CalDAV protocol surface (`/caldav/*` + `/.well-known/caldav`
    /// discovery). Default: true. Env: `OXICLOUD_ENABLE_CALDAV`.
    pub enable_caldav: bool,
    /// CardDAV protocol surface (`/carddav/*` + `/.well-known/carddav`
    /// discovery). Default: true. Env: `OXICLOUD_ENABLE_CARDDAV`.
    pub enable_carddav: bool,
    /// Calendars browse surface — the `/api/calendars` REST API and the
    /// SPA's `/calendars` page. Default: true.
    /// Env: `OXICLOUD_ENABLE_CALENDARS`.
    ///
    /// Distinct from [`Self::enable_caldav`] the same way
    /// [`Self::enable_contacts`] is distinct from [`Self::enable_carddav`]:
    /// that flag governs the CalDAV sync protocol a desktop client talks
    /// to, this one governs the browse UI and its REST backing. An
    /// operator can turn this off while keeping CalDAV on, or the reverse.
    pub enable_calendars: bool,
    /// Contacts browse surface — the `/api/contacts` REST API and the
    /// SPA's `/contacts` page. Default: true.
    /// Env: `OXICLOUD_ENABLE_CONTACTS`.
    ///
    /// Distinct from [`Self::enable_carddav`] on purpose: that one
    /// governs the *protocol* endpoint a desktop client syncs against,
    /// this one governs the *browse UI* and its REST backing. An
    /// operator who serves contacts only to CardDAV clients turns this
    /// off and keeps `enable_carddav` on; the reverse also makes sense
    /// for a deployment that wants the SPA page without exposing a DAV
    /// surface. Gating both on one flag would make either choice
    /// impossible.
    pub enable_contacts: bool,
    /// NextCloud compatibility surface (`/index.php`, `/remote.php`,
    /// `/ocs/`, `/status.php`, NC login flow v2, NC trashbin). Default:
    /// false — NC compat ships off because it changes the behaviour of
    /// `/status.php` + widens the auth surface, so operators have to
    /// opt in. Env: `OXICLOUD_ENABLE_NEXTCLOUD` (canonical name since
    /// feat/feature-flags); the legacy `OXICLOUD_NEXTCLOUD_ENABLED` env
    /// is still honoured as a deprecated alias with a WARN log at boot.
    /// Mirrors `NextcloudConfig.enabled` for backward compat with
    /// call-sites that still read the nextcloud config block directly.
    pub enable_nextcloud: bool,
    /// Native WebDAV path segment that lists the caller's drives.
    ///
    /// * Default `"@drive"` — bare `/webdav/` addresses the caller's
    ///   default personal drive (back-compat). Drive listing lives at
    ///   `/webdav/@drive/`; explicit drive at
    ///   `/webdav/@drive/<uuid|name>/…`.
    /// * `""` (empty) — no default-drive shortcut. Bare `/webdav/`
    ///   returns the drive listing; explicit drive at
    ///   `/webdav/<uuid|name>/…`. Operators who don't want a "default
    ///   drive" concept exposed via WebDAV pick this.
    /// * Any other string (e.g. `"drives"`) — same shape as the default,
    ///   just with that path segment. Loaded via `trim_matches('/')`
    ///   so operators can safely pass `"/drives/"`.
    ///
    /// Env: `OXICLOUD_WEBDAV_DRIVE_LISTING_PREFIX`.
    pub webdav_drive_listing_prefix: String,

    /// Message-bus master switch. When `false`, the WS route
    /// `/api/rt/ws` and the ticket endpoint `POST /api/rt/ticket`
    /// are **not registered** at boot — Axum returns 404 for both,
    /// no 5xx alerts, no ambiguity. Publish sites in the services
    /// stay unchanged (the in-process bus still runs, publishes to
    /// nobody are cheap no-ops), so no service code paths branch on
    /// this flag — the toggle is purely at the API surface.
    ///
    /// Clients discover this via `GET /api/config.features.message_bus`
    /// and skip WS setup entirely when false — no reconnect flood,
    /// no wasted round-trips.
    ///
    /// Env: `OXICLOUD_MESSAGEBUS_ENABLE` (default `true`).
    pub enable_message_bus: bool,

    /// Collaborative markdown / text editor (Yjs over the message bus).
    /// When `true` and `enable_message_bus` is also `true`, the WS
    /// handler routes binary Yjs frames to
    /// `CollabSessionService` and per-file actors host `yrs::Doc`
    /// state. When `false`, binary frames are silently dropped —
    /// clients that speak the collab protocol will time out their
    /// sync attempts and can fall back to read-only. Requires
    /// `enable_message_bus`: without it the WS endpoint doesn't exist
    /// and there's no transport for CRDT ops (boot refuses this
    /// combination — see the cross-flag check in `from_env`).
    ///
    /// Every C1-C7 phase has shipped as of 2026-09-21, including
    /// the robustness pass:
    ///
    ///   * Read/write bridges — `FileBlobDocContentReader` /
    ///     `FileBlobDocContentWriter` + debouncer (15 s idle /
    ///     60 s max), materialising CRDT → blob through the normal
    ///     dedup + lifecycle pipeline.
    ///   * Per-frame AuthZ — Read on SYNC, Update on UPDATE via
    ///     `CollabAuthzGate`.
    ///   * `CollabEditor.svelte` — CodeMirror 6 + `y-codemirror.next`
    ///     with awareness (peer cursors + names), dynamic-imported
    ///     language grammars, read-only compartment gated on the
    ///     subscribe-ack's `capabilities.can_write`.
    ///   * Idle-GC — `collab_idle_gc` scheduled job reaps stale
    ///     `collab.doc_sessions` rows (default 30 min TTL, 5 min
    ///     scan cadence).
    ///   * Eviction surface — `resource_deleted` (S24),
    ///     `grant_revoked` (S27), `external_write` (S28) all fire
    ///     `evict_sessions_for_file` and land as `rt.revoked` on the
    ///     collab topic.
    ///   * Graceful denials — Update-permission denial and
    ///     doc-size-cap trip emit `rt.write_denied` (reasons
    ///     `no_edit` / `doc_too_large`) and keep the socket alive;
    ///     the FE editor drops into read-only via the same
    ///     compartment path.
    ///   * Doc-size cap — [`CollabLimits::max_doc_bytes`], default
    ///     10 MB, env override `OXICLOUD_COLLAB_MAX_DOC_BYTES`.
    ///   * Hurl smoke coverage — 28 scenarios in `rt_bus_check.sh`,
    ///     six of them collab-specific (S20-S28).
    ///
    /// **On by default as of 2026-09-21.** The audit above lists the
    /// shipped surface; opt out with
    /// `OXICLOUD_ENABLE_MARKDOWN_COLLAB=false` for any deployment
    /// that specifically doesn't want live Yjs routing on the wire.
    ///
    /// Two non-blocking follow-ups worth mentioning in release notes:
    ///
    ///   1. Folder-scoped grant revoke does NOT proactively evict
    ///      collab sessions on descendant files (intentional — see
    ///      `docs/plan/markdown-collab.md § Eviction` for the
    ///      data-loss trade-off that motivated the skip). Per-frame
    ///      Update AuthZ + `rt.write_denied` catch the caller within
    ///      one keystroke.
    ///   2. Group-membership loss awaits the ReBAC migration. Wire
    ///      path is already in place — see
    ///      `[[project_collab_authz_eviction_pending]]`.
    ///
    /// Env: `OXICLOUD_ENABLE_MARKDOWN_COLLAB` (default `true`).
    pub enable_markdown_collab: bool,

    /// Shared-worker bus — one `/api/rt/ws` per BROWSER instead of
    /// one per tab.
    ///
    /// When `true`, the SPA attempts a `SharedWorker` + handshake
    /// probe at boot. On success, every tab in the same browser
    /// multiplexes topic subscriptions, binary collab frames, and
    /// JSON-RPC calls through one shared WebSocket. On failure
    /// (Safari < 16.4, enterprise CSP, iOS PWA quirks, 1 s
    /// handshake timeout) the SPA silently falls back to the per-
    /// tab client. The fallback is tested in Gate 2a's Vitest and
    /// cannot be disabled.
    ///
    /// When `false`, the SPA skips the detection + handshake and
    /// goes straight to the per-tab client — one WS per tab, same
    /// as before the shared-worker migration. Operators choose this
    /// explicitly: a specific instance where the SharedWorker is
    /// known to misbehave, or a workaround for an in-the-wild
    /// regression while the FE is still shipping fixes.
    ///
    /// **Default: `false` (opt-in).** The feature exists to reduce
    /// WS fan-out at scale (10k users × multiple tabs → 10k WS,
    /// not 50k+), but it is in an observation phase while production
    /// behaviour across browsers, extensions and tab-lifecycle quirks
    /// is still being gathered. Operators who want the fan-out
    /// reduction today opt in explicitly; everyone else gets the
    /// per-tab mode that has been in the field longest.
    ///
    /// The flip-direction trade-off is deliberate: on-by-default
    /// would reach the fan-out goal sooner but surfaces any
    /// shared-worker edge case on every operator at once. Off-by-
    /// default means the win is unrealised until each operator
    /// turns it on, and the mandatory handshake-tested fallback
    /// still bounds the blast radius for browsers that can't run
    /// shared mode (Safari < 16.4, enterprise CSP, iOS PWA).
    ///
    /// Server-side wire shape is identical in both modes. The flag
    /// gates FE behaviour only; `/api/rt/ws` + `/api/rt/ticket` are
    /// still registered (gated by `enable_message_bus`).
    ///
    /// Env: `OXICLOUD_ENABLE_SHARED_WORKER_BUS` (default `true`).
    /// Set it to `false` to put every tab back on its own WebSocket.
    /// See `docs/plan/message-bus-via-shared-worker.md`.
    pub enable_shared_worker_bus: bool,

    /// Background purge of expired `storage.role_grants` rows.
    ///
    /// The AuthZ engine already filters expired grants out of every
    /// permission check at read time (`expires_at IS NULL OR
    /// expires_at > NOW()`), so leaving the rows in place is a
    /// hygiene issue — not a security one. This purge deletes rows
    /// whose `expires_at` is more than [`GrantCleanupConfig::grace_days`]
    /// in the past, preserving the audit / support answer to
    /// "what happened to my access?" for the grace window.
    ///
    /// Enabled by default: expired-auth-row cleanup is a
    /// security-hygiene default, not opt-in.
    pub grant_cleanup: GrantCleanupConfig,

    /// When an app password goes stale, and when it is collected.
    ///
    /// Unlike grants, this is NOT only hygiene: the idle window is
    /// enforced in the Basic-auth queries, so it decides which
    /// credentials still authenticate. See
    /// [`AppPasswordLifecycleConfig`].
    pub app_password_lifecycle: AppPasswordLifecycleConfig,

    /// Retention window (in days) for read notification rows —
    /// `notif.notifications` with `read_at IS NOT NULL`. Unread rows
    /// are preserved unconditionally; the `notifications_cleanup`
    /// scheduled job deletes read rows older than this on a daily
    /// cadence.
    ///
    /// Env: `OXICLOUD_NOTIFICATIONS_RETENTION_DAYS` (default `30`).
    /// Minimum 1 (0 would delete every read row on every tick — the
    /// service clamps defensively).
    pub notifications_retention_days: u32,

    /// Retention window (in days) for `storage.file_content_touches` —
    /// the "who changed which file, and when" rows behind
    /// `GET /api/files/recent-changes`. The `file_touches_cleanup`
    /// scheduled job deletes rows older than this, daily.
    ///
    /// **Deliberately wider than the 90-day maximum the query accepts.**
    /// The window bounds what a caller may ask for; retention bounds what
    /// is kept. Setting them equal would let a request at the boundary
    /// read a half-pruned window.
    ///
    /// Swept regardless of `enable_recent_changes`: touches are written
    /// even when the view is disabled (operators may want the record for
    /// auditability, and enabling the view later then has history), so a
    /// deployment that never enables it must still not grow this table
    /// forever.
    ///
    /// Env: `OXICLOUD_FILE_TOUCHES_RETENTION_DAYS` (default `120`).
    /// Minimum 1 — 0 would purge every row on every tick, so the service
    /// clamps defensively.
    pub file_touches_retention_days: u32,
}

/// When an app password goes stale, and when the janitor removes it.
///
/// Plan: `docs/plan/app-password-lifecycle.md`.
#[derive(Debug, Clone)]
pub struct AppPasswordLifecycleConfig {
    /// Days a USED credential may stay quiet before it is refused,
    /// counted from `last_used_at`. Env:
    /// `OXICLOUD_APP_PASSWORD_IDLE_EXPIRY_DAYS` (default `180`).
    ///
    /// This is how app passwords normally die, rather than by a deadline:
    /// a working client renews itself simply by being used, while the
    /// credential on a device that was thrown away stops working on its
    /// own. Enforced in the Basic-auth queries, so a quiet credential is
    /// REFUSED rather than merely collected later.
    ///
    /// **Must exceed the Basic-auth cache TTL**, and boot rejects a value
    /// that does not: `last_used_at` is written on a cache MISS, so it
    /// cannot resolve finer than the cache, and a shorter window would
    /// expire credentials that are in active use.
    pub idle_expiry_days: u32,
    /// Days a credential NEVER used may survive, counted from
    /// `created_at`. Env: `OXICLOUD_APP_PASSWORD_UNUSED_EXPIRY_DAYS`
    /// (default `15`).
    ///
    /// Shorter than [`Self::idle_expiry_days`] on purpose: a credential
    /// that never once authenticated is a pairing abandoned mid-flow, and
    /// there is no client to inconvenience by removing it. The janitor
    /// deletes these without a grace period for the same reason.
    pub unused_expiry_days: u32,
    /// Days between being refused and being deleted. Env:
    /// `OXICLOUD_APP_PASSWORD_CLEANUP_GRACE_DAYS` (default `15`).
    ///
    /// The gap exists so a user can see WHY a client stopped working and
    /// re-enable or rotate, instead of finding the row gone. Does not
    /// apply to the never-used rule.
    pub cleanup_grace_days: u32,
    /// How often the janitor fires, in hours. Env:
    /// `OXICLOUD_APP_PASSWORD_CLEANUP_INTERVAL_HOURS` (default `24`).
    pub cleanup_interval_hours: u64,
}

impl AppPasswordLifecycleConfig {
    /// The refusal policy these settings describe.
    pub fn idle_policy(&self) -> crate::application::ports::auth_ports::IdlePolicy {
        crate::application::ports::auth_ports::IdlePolicy {
            idle_days: i32::try_from(self.idle_expiry_days).unwrap_or(i32::MAX),
            unused_days: i32::try_from(self.unused_expiry_days).unwrap_or(i32::MAX),
        }
    }
}

/// Config for the daily expired-grant purge (see
/// [`FeaturesConfig::grant_cleanup`]).
#[derive(Debug, Clone)]
pub struct GrantCleanupConfig {
    /// Master switch. Env: `OXICLOUD_GRANT_CLEANUP_ENABLED`
    /// (default `true`).
    pub enabled: bool,
    /// Days past a grant's `expires_at` before the row is eligible
    /// for deletion. Env: `OXICLOUD_GRANT_CLEANUP_GRACE_DAYS`
    /// (default `15`).
    ///
    /// The recommendation is `> 15` — enough to answer
    /// support/audit questions about recently-lapsed grants without
    /// keeping dead rows forever.
    pub grace_days: u32,
    /// How often the daemon fires, in hours. Env:
    /// `OXICLOUD_GRANT_CLEANUP_INTERVAL_HOURS` (default `24`).
    pub interval_hours: u64,
}

/// One job to dispatch once at startup, parsed from an entry of
/// `OXICLOUD_JOBS_STARTUP`.
///
/// **Why this exists.** Scheduled ticks deliberately never pass
/// `repair` — a job that deletes on its default setting is the thing
/// no-silent-auto-repair forbids. But that leaves the migration jobs in
/// a state where an operator who never opens the admin panel imports
/// forever and never drains: the sidecars are fully redundant, and
/// nothing removes them. Naming the job in configuration IS the
/// deliberate operator action; it just gets taken once, at boot,
/// instead of every time.
///
/// Not a general "run everything in repair mode" switch. Each job is
/// named individually, and the flags are per job.
/// Holds a [`JobRunArgs`] rather than re-listing its fields. They are
/// the same four flags with the same meanings, and a copy here would
/// have to be found and updated the next time the scheduler grows a
/// fifth — silently ignoring it in configuration until someone noticed.
#[derive(Debug, Clone, Default)]
pub struct StartupJob {
    /// Registered job name — must match `JobHandler::name`.
    pub name: String,
    /// Untyped `key=value` pairs, parsed against the job's declared
    /// parameters at dispatch. See [`parse_startup_job`] for why the
    /// typing cannot happen here.
    pub raw_params: Vec<(String, String)>,
}

/// Parse one `OXICLOUD_JOBS_STARTUP` entry: `name`, or
/// `name?repair=true&deep=true`.
///
/// The query syntax is the one an operator already types at
/// `POST /api/admin/jobs/{name}/trigger?repair=true`, so the value is
/// literally the request they would otherwise make by hand.
///
/// **Errors on anything it does not recognise**, rather than ignoring
/// it. A silently-dropped `?repare=true` typo would leave the job
/// running in discovery-only mode forever while the operator believed
/// the tier was draining — the failure would surface as "the migration
/// never finishes" months later, with nothing in the logs pointing at
/// the config. Same reasoning as fail-fast on any broken config.
fn parse_startup_job(raw: &str) -> Result<StartupJob, String> {
    let raw = raw.trim();
    let (name, query) = match raw.split_once('?') {
        Some((n, q)) => (n.trim(), q),
        None => (raw, ""),
    };
    if name.is_empty() {
        return Err("empty job name".to_string());
    }

    // Raw pairs only. Config is parsed long before the job registry
    // exists, so the declaration is not reachable here — typing and
    // validation happen at dispatch (`di.rs`), which is also where an
    // unknown job NAME is already caught with a boot panic. Both
    // failures therefore surface at the same moment and in the same
    // shape, rather than one at parse and one at dispatch.
    let mut raw_params = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("`{pair}` is not key=value (job `{name}`)"))?;
        raw_params.push((key.to_string(), value.to_string()));
    }

    Ok(StartupJob {
        name: name.to_string(),
        raw_params,
    })
}

/// What runs at boot when `OXICLOUD_JOBS_STARTUP` is unset.
///
/// **Both migration jobs, both in repair mode** — they import their
/// sidecars and then delete them. Chosen deliberately: an operator who
/// never edits `.env` is the normal case, and a migration nobody
/// triggers never finishes, so a default that only imports would leave
/// every untouched deployment carrying a fully-redundant `.thumbnails/`
/// forever.
///
/// This is a destructive default, which is a real exception to
/// no-silent-auto-repair, so what makes it safe has to hold:
///
/// * **Nothing is deleted before its replacement has been read back.**
///   `verify_and_unlink` imports, reads the blob back through the normal
///   stack, and only then unlinks. A store that reported success but
///   landed unreadable keeps its sidecar. That readback is the whole
///   safety argument — it matters most for `thumb_attached_import`,
///   whose bytes are user-uploaded previews with no render path, so a
///   wrong deletion there is permanent where a wrong deletion of a
///   server-rendered thumbnail costs only a re-render.
/// * **Sidecars whose source is gone are deleted without a readback**,
///   because there is nothing to read back and nothing can ever
///   reference them again. Unrecoverable and unreachable are different
///   things; these are both.
/// * **Every deletion is audited**, so an operator can reconstruct what
///   a boot removed and from which source.
///
/// The consequence to be aware of when changing this: an upgrade
/// deletes on first boot, in every deployment at once, with no operator
/// action. A regression in the readback path would therefore be
/// simultaneous and unrecoverable. Treat that code as load-bearing.
///
/// Set `OXICLOUD_JOBS_STARTUP=` (empty) to disable startup jobs
/// entirely; any explicit value replaces this list rather than adding
/// to it.
/// `transcode_import` joins them for the same reason and on the same
/// terms. Its artifacts are the most disposable of the three — a
/// transcode is a pure function of its source, so anything deleted in
/// error is recomputed on the next request — and its `.skip` markers
/// collapse to one row per distinct content, which is the saving that
/// only happens once the import runs.
/// `backend_rechunk` joins them because it replaces a boot-time background
/// task, and leaving it out would silently stop a migration that used to run
/// on every start.
///
/// It is the mildest member of the list: it deletes nothing an operator could
/// want back — the whole-file blob it frees has just been rewritten as chunks
/// and read back through the hash check — and it has no `repair` mode, because
/// converting IS the job. Its cost is a full read of every legacy blob, which
/// on a metered remote backend is real egress; that is what
/// `OXICLOUD_LEGACY_RECHUNK=false` used to buy, and while that variable is
/// deprecated it still removes this entry (see `startup_jobs_from_env`) so an
/// operator who deferred the sweep keeps deferring it.
const DEFAULT_STARTUP_JOBS: &str = "thumb_derived_import?repair=true,\
     thumb_attached_import?repair=true,\
     transcode_import?repair=true,\
     backend_rechunk";

/// Parse one `OXICLOUD_JOBS_STARTUP`-shaped value in isolation.
///
/// Used for the defaults and for the operator's value separately;
/// [`parse_startup_jobs_with_overrides`] combines them.
///
/// # Panics
///
/// On any malformed entry. A startup-job list that half-parses is worse
/// than one that fails: the server would come up looking healthy with a
/// migration that never runs.
/// Parse the operator's value and OVERRIDE the built-in defaults with it.
///
/// Same semantics as [`parse_scheduled_jobs_with_overrides`], and for the
/// same reason: `DEFAULT_STARTUP_JOBS` names four jobs —
/// `thumb_derived_import`, `thumb_attached_import` and `transcode_import`
/// all with `?repair=true`, plus `backend_rechunk`. Under the previous
/// replace semantics, an operator adding ONE entry stopped all four from
/// running at boot. Scheduling a geolocation refresh must not silently
/// disable thumbnail and transcode repair.
///
/// Keeping the two halves of job configuration identical in shape is
/// deliberate: an operator who learns one should not be surprised by the
/// other, and a difference here would be a trap rather than a feature.
///
/// * **unset** → the defaults alone.
/// * **empty** → NO startup jobs, defaults included. The explicit opt-out,
///   kept from the previous semantics.
/// * **non-empty** → the defaults, with these entries overriding them per
///   job name. An entry for a job the defaults name replaces its PARAMS,
///   which is how `?repair=true` is turned off without losing the job;
///   `name=off` removes that job from the boot list entirely.
fn parse_startup_jobs_with_overrides(raw: &str) -> Vec<StartupJob> {
    // Empty stays the full opt-out, not "override nothing" — an operator
    // who disabled startup jobs deliberately must keep that.
    if raw.trim().is_empty() {
        return Vec::new();
    }

    let mut merged = parse_startup_jobs(DEFAULT_STARTUP_JOBS);

    // `name=off` REMOVES that job from the boot list, and is handled here
    // rather than in `parse_startup_job` because the two halves of job
    // configuration must read the same way to an operator — scheduled
    // entries already take `name=off`.
    //
    // Removal is right for startup, where `off` means "do not dispatch at
    // boot" and there is nothing left to express. A SCHEDULED `off` is
    // deliberately different: the entry stays with no interval, so the job
    // keeps its admin-panel row and its Run button, which is why that one
    // un-schedules rather than removes.
    //
    // Without this an operator could not disable ONE default: override
    // replaces a default's params but still runs it, and the empty value
    // kills all four at once.
    let mut keep = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        match entry.strip_suffix("=off") {
            Some(name) => {
                let name = name.trim();
                if name.is_empty() {
                    panic!("OXICLOUD_JOBS_STARTUP: `=off` with no job name before it");
                }
                merged.retain(|j| j.name != name);
            }
            None => keep.push(entry),
        }
    }

    for entry in parse_startup_jobs(&keep.join(",")) {
        match merged.iter_mut().find(|j| j.name == entry.name) {
            Some(existing) => *existing = entry,
            None => merged.push(entry),
        }
    }
    merged
}

fn parse_startup_jobs(raw: &str) -> Vec<StartupJob> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            parse_startup_job(entry).unwrap_or_else(|e| {
                panic!("OXICLOUD_JOBS_STARTUP: {e}");
            })
        })
        .collect()
}

/// One entry of `OXICLOUD_JOBS_SCHEDULED`: a registered job, how often the
/// supervisor fires it, and the parameters each tick runs with.
///
/// Sibling of [`StartupJob`], and deliberately a different thing: that
/// one is a single dispatch at boot, this one is a cadence. The split
/// matters because of what each may carry — see [`parse_scheduled_job`].
#[derive(Debug, Clone)]
pub struct ScheduledJob {
    /// Registered job name — must match `JobHandler::name`.
    pub name: String,
    /// `None` — the `off` form: the supervisor never fires this job.
    /// Manual triggering from the admin panel is unaffected, which is
    /// what makes `off` a scheduling switch rather than a kill switch.
    pub interval: Option<Duration>,
    /// Untyped `key=value` pairs, validated against the job's declared
    /// parameters once the registry exists (`di.rs`) — same two-stage
    /// shape as [`StartupJob::raw_params`], for the same reason.
    pub raw_params: Vec<(String, String)>,
}

/// Parse one interval: `30s`, `5m`, `24h`, `7d`, or `off`.
///
/// A bare `0` is also `off`, but `0h` and friends are refused: an
/// interval of zero would spin the supervisor, and someone typing it
/// means "disabled", which has a spelling.
fn parse_schedule_interval(raw: &str, job: &str) -> Result<Option<Duration>, String> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("off") || s == "0" {
        return Ok(None);
    }
    let unit = s
        .chars()
        .last()
        .ok_or_else(|| format!("job `{job}`: empty interval (use `30s`, `24h`, `7d` or `off`)"))?;
    let secs_per = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => {
            return Err(format!(
                "job `{job}`: interval `{s}` must end in s, m, h or d (or be `off`)"
            ));
        }
    };
    let value: u64 = s[..s.len() - unit.len_utf8()]
        .parse()
        .map_err(|_| format!("job `{job}`: `{s}` is not a number followed by s, m, h or d"))?;
    if value == 0 {
        return Err(format!(
            "job `{job}`: a zero interval would never stop firing — use `off` to disable it"
        ));
    }
    Ok(Some(Duration::from_secs(value * secs_per)))
}

/// Parse one `OXICLOUD_JOBS_SCHEDULED` entry: `name=interval`, or
/// `name=interval?deep=true`.
///
/// **`repair` is refused here**, and that is the point of the function
/// rather than an incidental check. A scheduled tick that repairs deletes
/// on a cadence, with nobody consenting after the first time — the thing
/// no-silent-auto-repair exists to prevent. The deliberate-operator-act
/// spelling already exists and is a ONE-SHOT: `OXICLOUD_JOBS_STARTUP`.
/// The error says so, because an operator who typed it here wants
/// something, and silently dropping the flag would leave them believing
/// the repair was scheduled.
///
/// Read-only parameters are allowed — `deep=true` costs money but
/// changes nothing, and a weekly deep scan is a legitimate standing
/// choice.
fn parse_scheduled_job(raw: &str) -> Result<ScheduledJob, String> {
    let raw = raw.trim();
    let (name, rest) = raw
        .split_once('=')
        .ok_or_else(|| format!("`{raw}` is not name=interval"))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(format!("`{raw}`: empty job name"));
    }

    let (interval_raw, query) = match rest.split_once('?') {
        Some((i, q)) => (i, q),
        None => (rest, ""),
    };
    let interval = parse_schedule_interval(interval_raw, name)?;

    let mut raw_params = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("`{pair}` is not key=value (job `{name}`)"))?;
        if key.trim() == "repair" {
            return Err(format!(
                "job `{name}`: `repair` cannot be scheduled — a tick that repairs deletes \
                 on a cadence with no operator behind it. Name the job in \
                 OXICLOUD_JOBS_STARTUP instead, which runs it once, at boot, as a \
                 deliberate act"
            ));
        }
        raw_params.push((key.to_string(), value.to_string()));
    }

    Ok(ScheduledJob {
        name: name.to_string(),
        interval,
        raw_params,
    })
}

/// The outbound webhook transport — `OXICLOUD_WEBHOOK_*`.
///
/// Deliberately NOT scoped to jobs. This is a destination, in the same
/// sense `OXICLOUD_SMTP_*` is: job findings are its first consumer, and
/// whatever wants to post somewhere next should reuse it rather than
/// introduce a second URL. What each feature chooses to *send* is that
/// feature's own setting — see [`JobsNotifyConfig`].
#[derive(Debug, Clone, Default)]
pub struct WebhookConfig {
    /// Endpoint. `None` — no webhook configured.
    pub url: Option<String>,
    /// Payload shape: `generic`, `slack`, `discord`, `teams`, `telegram`,
    /// `ntfy`.
    pub format: crate::infrastructure::services::webhook_notification_sink::WebhookFormat,
    /// Recipient for the formats that carry it in the body rather than the
    /// URL — a Telegram chat id, an ntfy topic.
    pub target: Option<String>,
}

/// What job findings get sent out of band — the policy half, scoped to
/// jobs because the severities are a findings concept.
#[derive(Debug, Clone)]
pub struct JobsNotifyConfig {
    /// Lowest severity worth telling an operator about.
    ///
    /// Default `data_loss`. The strictest useful setting is the right
    /// default because the failure mode of a notification channel is
    /// being muted, and the fastest way to get muted is to fire on
    /// something the operator judges routine. Widen with
    /// `OXICLOUD_JOBS_NOTIFY_MIN_SEVERITY=inconsistent`.
    pub min_severity: crate::application::ports::notification_sink_ports::NotifyThreshold,

    /// Who gets findings by mail — `OXICLOUD_JOBS_NOTIFY_EMAIL_TO`,
    /// comma-separated. Empty disables the channel.
    ///
    /// **An explicit recipient, deliberately, rather than reusing
    /// `OXICLOUD_SMTP_*` as the switch.** SMTP is already configured on
    /// nearly every instance for magic links and password resets, so
    /// treating "SMTP works" as "and you now get data-loss mail" would
    /// turn an unrelated setting into a subscription nobody asked for.
    /// There is also no good implicit recipient: fanning out to every
    /// admin account mails people who never opted in, and the operator
    /// this feature exists for may have no account at all.
    pub email_to: Vec<String>,
}

impl Default for JobsNotifyConfig {
    fn default() -> Self {
        use crate::application::ports::notification_sink_ports::{NotifyThreshold, Severity};
        Self {
            min_severity: NotifyThreshold::AtLeast(Severity::DataLoss),
            email_to: Vec::new(),
        }
    }
}

/// Split and validate `OXICLOUD_JOBS_NOTIFY_EMAIL_TO`.
///
/// Rejects rather than drops a malformed entry: a typo'd address in a
/// comma-separated list would otherwise leave a channel an operator
/// believes in delivering to one of two people, and the one case it
/// matters is the one nobody is watching.
///
/// The check is deliberately shallow — an `@` with something either side
/// and no whitespace. Full RFC 5322 validation belongs to the SMTP server,
/// which will reject what it dislikes; this only catches the typo class a
/// human can see at a glance.
///
/// A dotless domain is accepted on purpose: `root@localhost` and
/// `ops@mailhost` are ordinary addresses on a self-hosted box relaying
/// locally, and rejecting them would fail exactly the deployment this
/// product targets.
fn parse_notify_emails(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let addr = entry.trim();
        if addr.is_empty() {
            continue;
        }
        let shaped_like_an_address = match addr.split_once('@') {
            Some((local, domain)) => {
                !local.is_empty()
                    && !domain.is_empty()
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
                    && !domain.contains('@')
            }
            None => false,
        };
        if !shaped_like_an_address || addr.chars().any(char::is_whitespace) {
            return Err(format!("`{addr}` is not an email address"));
        }
        out.push(addr.to_string());
    }
    Ok(out)
}

/// Cadences applied when `OXICLOUD_JOBS_SCHEDULED` is unset.
///
/// **Weekly, and the whole batch.** `consistency_batch` fans out to every
/// `*_consistency` child in sequence, so one entry schedules all of them
/// on a pool-friendly serial walk instead of seven jobs ticking at once.
///
/// Weekly rather than daily because the batch includes
/// `backend_consistency`, which enumerates the bucket and costs real money
/// on S3. A shallow weekly pass is the defensible default: `deep` and
/// `repair` both default to `false`, so a scheduled run reads metadata and
/// reports — it does not re-hash content and it does not delete.
///
/// An operator who does not want the bucket walk turns the batch off and
/// names the detectors they do want — the cheap DB-only pair, daily:
///
/// ```text
/// OXICLOUD_JOBS_SCHEDULED="consistency_batch=off,blobs_consistency=24h,satellites_consistency=24h"
/// ```
const DEFAULT_SCHEDULED_JOBS: &str = "consistency_batch=168h";

/// Parse one `OXICLOUD_JOBS_SCHEDULED`-shaped value in isolation.
///
/// Used for the defaults and for the operator's value separately;
/// [`parse_scheduled_jobs_with_overrides`] combines them and owns the
/// unset/empty/non-empty semantics.
///
/// # Panics
///
/// On a malformed entry, a refused `repair`, or a **duplicate job name**.
///
/// Duplicates are an error rather than last-wins because a job has one
/// run row — enforced by the `one_active_run_per_job` partial unique
/// index — and one cursor. Two cadences for one name would share them:
/// `backend_consistency=24h,backend_consistency=720h?deep=true` reads as
/// "shallow daily plus deep monthly", but the deep run's pause cursor
/// would be picked up by the next shallow tick. The way to get that is a
/// second job registered under its own name, which also gets its own run
/// history and findings.
/// Parse the operator's value and OVERRIDE the built-in defaults with it.
///
/// Override, not append: an entry for a job the defaults already name
/// REPLACES that job's cadence rather than adding a second one — a job has
/// one run row and one cursor, so two cadences cannot coexist, which is why
/// two entries in the same value still panic. An entry for a job the
/// defaults do not name is simply added.
///
/// Why override rather than wholesale replace, which is what this used to
/// do: the
/// defaults are the release's schedule, not a starter example.
/// `consistency_batch` registers with `interval: None` and takes its 168h
/// cadence ONLY from `DEFAULT_SCHEDULED_JOBS`, so an operator who set this
/// variable to schedule any other job silently stopped consistency
/// detection — the mechanism that finds corruption. Enabling a cosmetic
/// geolocation refresh must not disable that, and the old semantics made it
/// the default outcome rather than an accident.
///
/// It also makes the configuration evolutive, which is how Ed put it: a job
/// that gains a default cadence in a future release now reaches a
/// deployment that has already set this variable, instead of never running
/// there.
///
/// The three states, all explicit:
///
/// * **unset** → the defaults alone.
/// * **empty** → NOTHING scheduled, defaults included. The reset, kept from
///   the previous semantics precisely because override needs one: it is how an
///   operator says "ignore the release's opinion entirely".
/// * **non-empty** → the defaults, with these entries overriding them per
///   job name. `off` disables one default without naming the rest.
fn parse_scheduled_jobs_with_overrides(raw: &str) -> Vec<ScheduledJob> {
    // Empty is the full reset, NOT "override nothing". An operator who wrote
    // `OXICLOUD_JOBS_SCHEDULED=` to silence every job must keep getting
    // silence, or this change would turn their deliberate off into an on.
    if raw.trim().is_empty() {
        return Vec::new();
    }

    let mut merged = parse_scheduled_jobs(DEFAULT_SCHEDULED_JOBS);
    for entry in parse_scheduled_jobs(raw) {
        // The operator wins per job name. Not a duplicate — overriding a
        // default is the point — so this must not go through the
        // duplicate check, which still guards two entries in the SAME
        // value, where two cadences for one run row would genuinely
        // conflict.
        match merged.iter_mut().find(|j| j.name == entry.name) {
            Some(existing) => *existing = entry,
            None => merged.push(entry),
        }
    }
    merged
}

fn parse_scheduled_jobs(raw: &str) -> Vec<ScheduledJob> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            let job = parse_scheduled_job(entry).unwrap_or_else(|e| {
                panic!("OXICLOUD_JOBS_SCHEDULED: {e}");
            });
            if !seen.insert(job.name.clone()) {
                panic!(
                    "OXICLOUD_JOBS_SCHEDULED names `{}` twice. A job has one run row and one \
                     cursor, so two cadences would share them — a paused deep run would be \
                     continued by the next shallow tick. Register a second job under its own \
                     name if you need both.",
                    job.name
                );
            }
            job
        })
        .collect()
}

impl Default for GrantCleanupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            grace_days: 15,
            interval_hours: 24,
        }
    }
}

impl Default for AppPasswordLifecycleConfig {
    fn default() -> Self {
        Self {
            // Six months of silence. Long enough that a laptop used
            // occasionally keeps working, short enough that a device
            // someone disposed of stops being a live credential.
            idle_expiry_days: 180,
            // A pairing that never completed. Matches the janitor grace,
            // so an abandoned pairing and a lapsed credential leave on the
            // same timescale.
            unused_expiry_days: 15,
            cleanup_grace_days: 15,
            cleanup_interval_hours: 24,
        }
    }
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            enable_file_sharing: true,     // Enable file sharing by default
            enable_trash: true,            // Enable trash feature
            enable_search: true,           // Enable search feature
            enable_music: true,            // Enable music feature
            enable_photos: true,           // Photo library (/api/photos, /photos SPA route)
            enable_recent_changes: true,   // Recent changes feed (/api/files/recent-changes)
            enable_places: true,           // Photo map (GET /api/photos/geo + Places tab)
            enable_faces: false,           // People/faces (biometric) — opt-in, off by default
            expose_system_users: true,     // Expose OxiCloud users as address book by default
            enable_video_thumbnails: true, // Video thumbs via ffmpeg (if detected)
            enable_external_mounts: false, // External mounts — opt-in, off by default
            enable_webdav: true,           // WebDAV protocol surface
            enable_caldav: true,           // CalDAV protocol surface
            enable_carddav: true,          // CardDAV protocol surface
            enable_calendars: true,        // Calendars browse UI + /api/calendars
            enable_contacts: true,         // Contacts browse UI + /api/contacts
            enable_nextcloud: false,       // NextCloud compat — opt-in, off by default
            // Back-compat with pre-multi-drive clients — bare `/webdav/`
            // maps to the caller's default drive; drive listing is
            // reachable at `/webdav/@drive/`.
            webdav_drive_listing_prefix: "@drive".to_string(),
            enable_message_bus: true, // Message bus (WS + ticket) on by default
            // On by default as of 2026-09-21: every C1-C7 phase plus
            // the full eviction / graceful-denial / doc-size-cap
            // robustness pass has shipped and is covered by 28 hurl
            // scenarios. See the field doc-comment for the audit.
            // Requires enable_message_bus (which also defaults on);
            // the cross-flag boot check in `from_env` will refuse to
            // start if collab is on but the bus is off, so this
            // pair can only be inconsistent through an explicit
            // operator override.
            enable_markdown_collab: true,
            // Shared-worker bus — ON by default (opt-out). It shipped off
            // for an observation window, because shared-worker behaviour
            // varies across browsers, extensions and tab-lifecycle events;
            // that window has closed, so the default now matches what the
            // feature was built for: `active_ws_sessions` of roughly `U`
            // instead of `U × T`.
            //
            // Flipping the default is low-risk precisely because the
            // fallback was mandatory from the start: a browser without
            // `SharedWorker`, blocked by CSP, or failing the 1 s handshake
            // lands on the per-tab client with nothing user-visible. The
            // flag only decides whether to TRY shared mode.
            //
            // `OXICLOUD_ENABLE_SHARED_WORKER_BUS=false` restores per-tab
            // for an operator who needs it.
            enable_shared_worker_bus: true,
            grant_cleanup: GrantCleanupConfig::default(),
            app_password_lifecycle: AppPasswordLifecycleConfig::default(),
            notifications_retention_days: 30, // 30 days is the plan's default
            file_touches_retention_days: 120, // > the 90-day query maximum
        }
    }
}

/// Face-recognition (People) model configuration.
///
/// Only consulted when the `faces-onnx` cargo feature is compiled in *and*
/// [`FeaturesConfig::enable_faces`] is true; otherwise the inert
/// `NoopFaceAnalyzer` is used regardless of these values. The ONNX Runtime
/// dylib and both model files are operator-provided at runtime (never
/// committed) — when any is unset or fails to load, the People pipeline
/// silently falls back to the no-op analyzer and the server still boots.
#[derive(Debug, Clone)]
pub struct FacesConfig {
    /// `libonnxruntime.{so,dylib,dll}`. Falls back to the `ORT_DYLIB_PATH`
    /// environment variable when unset. Env: `OXICLOUD_FACES_ORT_DYLIB`.
    pub ort_dylib: Option<PathBuf>,
    /// SCRFD/RetinaFace detector model with 5-point landmarks.
    /// Env: `OXICLOUD_FACES_DETECTOR_MODEL`.
    pub detector_model: Option<PathBuf>,
    /// ArcFace embedder model (112×112 → 512-d).
    /// Env: `OXICLOUD_FACES_EMBEDDER_MODEL`.
    pub embedder_model: Option<PathBuf>,
    /// Detector square input size in pixels (default 640).
    /// Env: `OXICLOUD_FACES_DET_SIZE`.
    pub det_size: u32,
    /// Minimum detector confidence to keep a face (default 0.5).
    /// Env: `OXICLOUD_FACES_DET_THRESHOLD`.
    pub det_threshold: f32,
    /// IoU threshold for non-max suppression (default 0.4).
    /// Env: `OXICLOUD_FACES_NMS_THRESHOLD`.
    pub nms_threshold: f32,
    /// ONNX Runtime intra-op threads (0 = let ORT decide).
    /// Env: `OXICLOUD_FACES_INTRA_THREADS`.
    pub intra_threads: usize,
}

impl Default for FacesConfig {
    fn default() -> Self {
        Self {
            ort_dylib: None,
            detector_model: None,
            embedder_model: None,
            det_size: 640,
            det_threshold: 0.5,
            nms_threshold: 0.4,
            intra_threads: 0,
        }
    }
}

/// Content-search configuration (embedded Tantivy index over file names and
/// extracted file content).
///
/// The index is a derived artifact fed by a background worker on the
/// maintenance pool — none of these knobs affect request-path latency.
#[derive(Debug, Clone)]
pub struct ContentSearchConfig {
    /// Master switch. When disabled, search falls back to name-only SQL and
    /// a janitor keeps the (always-installed) dirty queue empty.
    /// Env: `OXICLOUD_ENABLE_CONTENT_SEARCH`.
    pub enabled: bool,
    /// Index directory. Default: `{storage_path}/.search-index`.
    /// Env: `OXICLOUD_CONTENT_INDEX_DIR`.
    pub index_dir: Option<PathBuf>,
    /// Worker drain cadence in milliseconds — the upper bound on how long a
    /// new upload takes to become content-searchable. Default: 1500.
    /// Env: `OXICLOUD_CONTENT_INDEX_FLUSH_MS`.
    pub flush_interval_ms: u64,
    /// Files larger than this are indexed by NAME only (no text extraction).
    /// Default: 32 MiB. Env: `OXICLOUD_CONTENT_INDEX_MAX_FILE_BYTES`.
    pub max_extract_file_bytes: u64,
    /// Hard cap on extracted text per blob fed to the index. Default: 1 MiB.
    /// Env: `OXICLOUD_CONTENT_INDEX_MAX_TEXT_BYTES`.
    pub max_text_bytes: usize,
}

impl Default for ContentSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            index_dir: None,
            flush_interval_ms: 1500,
            max_extract_file_bytes: 32 * 1024 * 1024,
            max_text_bytes: 1024 * 1024,
        }
    }
}

/// Search-results cache configuration — the per-user results-page cache
/// inside `SearchService`, not the Tantivy content index above.
///
/// The cache is **byte-bounded**: each entry is weighed by the approximate
/// heap size of its result page (see `search_results_entry_weight`) and moka
/// evicts once the summed weight exceeds `max_bytes` — the same byte-budget
/// pattern the file-content cache and the dedup manifest cache use. This
/// replaced an entry-count capacity: with cache keys spanning
/// user × query × offset × limit and up to 500 enriched rows per page, an
/// entry count said nothing about resident memory (1000 entries could pin
/// ~300 MB for the TTL). No entry-count knob is kept — bytes are the only
/// dimension that matters here.
#[derive(Debug, Clone)]
pub struct SearchCacheConfig {
    /// Byte budget for cached search-result pages. Default: 32 MiB.
    /// Env: `OXICLOUD_SEARCH_CACHE_MAX_BYTES`.
    pub max_bytes: u64,
}

impl Default for SearchCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

/// WASM plugin runtime configuration (M0 walking skeleton).
///
/// The runtime is doubly gated: it is only compiled when the `plugins` cargo
/// feature is enabled, and only activated when `enabled` is `true`. The limits
/// below are conservative starting defaults, not part of the plugin ABI — each
/// deployment may tune them.
#[derive(Debug, Clone)]
pub struct PluginConfig {
    /// Master switch. When disabled, no plugins are loaded and the lifecycle
    /// bridge hook is never registered. Env: `OXICLOUD_ENABLE_PLUGINS`.
    pub enabled: bool,
    /// Directory scanned for plugins at startup; each plugin is a subdirectory
    /// containing `plugin.toml` + its `.wasm`. Default: `{storage_path}/.plugins`.
    /// Env: `OXICLOUD_PLUGINS_DIR`.
    pub plugins_dir: Option<PathBuf>,
    /// Wall-clock timeout for a single `handle` invocation. A runaway plugin
    /// cannot stall the upload path beyond this. Default: 250.
    /// Env: `OXICLOUD_PLUGIN_TIMEOUT_MS`.
    pub invocation_timeout_ms: u64,
    /// Max linear memory per plugin instance, in WASM pages (64 KiB each).
    /// Default: 256 (≈ 16 MiB). Env: `OXICLOUD_PLUGIN_MAX_MEMORY_PAGES`.
    pub max_memory_pages: u32,
    /// Hard cap on the serialized event payload handed to a plugin. Default:
    /// 256 KiB. Env: `OXICLOUD_PLUGIN_MAX_INPUT_BYTES`.
    pub max_input_bytes: usize,
    /// Directory under which per-plugin log files live (one subdir per plugin id,
    /// holding `events.jsonl` + rotated `events.jsonl.<ts>.gz` + `retention.json`).
    /// Default: `{storage_path}/.plugin-logs`. Env: `OXICLOUD_PLUGIN_LOG_DIR`.
    pub log_dir: Option<PathBuf>,
    /// Size at which a plugin's active `events.jsonl` is rotated into a new gzip
    /// segment. Default: 5 MiB. Env: `OXICLOUD_PLUGIN_LOG_MAX_FILE_BYTES`.
    pub log_max_file_bytes: u64,
    /// Coarse ceiling on the number of rotated `.gz` segments kept per plugin
    /// (file-rotate `FileLimit::MaxFiles`); the real limits are the per-plugin
    /// retention sweep. Default: 10. Env: `OXICLOUD_PLUGIN_LOG_MAX_SEGMENTS`.
    pub log_max_segments: u32,
    /// Default age (in days) past which a plugin's rotated log segments are
    /// pruned by the maintenance sweep. Overridable per plugin via its
    /// `retention.json`. Default: 30. Env: `OXICLOUD_PLUGIN_LOG_RETENTION_DAYS`.
    pub log_retention_days: u32,
    /// Default aggregate byte cap on kept log segments for a single plugin; the
    /// sweep deletes oldest-first past this. Overridable per plugin. Default:
    /// 256 MiB. Env: `OXICLOUD_PLUGIN_LOG_TOTAL_MAX_BYTES`.
    pub log_total_max_bytes: u64,
    /// Max plugin invocations running concurrently across all plugins. Dispatch
    /// sheds load (drops the event, audit-logged) past this rather than
    /// unbounded `spawn_blocking`, so plugins can't starve the shared blocking
    /// pool. Default: 16. Env: `OXICLOUD_PLUGIN_MAX_CONCURRENT_INVOCATIONS`.
    pub max_concurrent_invocations: usize,
    /// Bounded depth of the log-store command channel. A flood past this drops
    /// the oldest-arriving log batch (never blocks dispatch). Default: 1024.
    /// Env: `OXICLOUD_PLUGIN_LOG_QUEUE_CAPACITY`.
    pub log_queue_capacity: usize,
    /// Idle window after which a plugin's cached compiled module is dropped to
    /// reclaim memory; the next event recompiles from wasmtime's on-disk cache.
    /// Default: 300 (5 min). Env: `OXICLOUD_PLUGIN_CACHE_IDLE_TTL_SECS`.
    pub cache_idle_ttl_secs: u64,
    /// Aggregate decompressed-byte ceiling enforced while unpacking an install
    /// bundle (zip-bomb guard; the install route also caps the compressed body).
    /// Default: 64 MiB. Env: `OXICLOUD_PLUGIN_MAX_BUNDLE_DECOMPRESSED_BYTES`.
    pub max_bundle_decompressed_bytes: u64,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            plugins_dir: None,
            invocation_timeout_ms: 250,
            max_memory_pages: 256,
            max_input_bytes: 256 * 1024,
            log_dir: None,
            log_max_file_bytes: 5 * 1024 * 1024,
            log_max_segments: 10,
            log_retention_days: 30,
            log_total_max_bytes: 256 * 1024 * 1024,
            max_concurrent_invocations: 16,
            log_queue_capacity: 1024,
            cache_idle_ttl_secs: 300,
            max_bundle_decompressed_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Global application configuration
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub themes: ThemesConfig,
    /// Path to a MaxMind-format (`.mmdb`) database used to resolve an IP
    /// address to a country, or `None` to leave the feature off.
    ///
    /// Operator-supplied on purpose: we ship no database and download none
    /// at boot. DB-IP Lite (CC BY 4.0) is the documented default, and
    /// MaxMind's GeoLite2 refreshed by the operator's own `geoipupdate`
    /// works identically — nothing in the reader is vendor-specific. See
    /// `docs/plan/ip-geolocation.md`.
    pub geoip_database_path: Option<PathBuf>,
    /// How old the loaded database may be before the admin panel advises an
    /// update, in days. `0` silences the advisory.
    ///
    /// Configurable because **we do not control the vendor's release
    /// cadence.** 35 days suits DB-IP's monthly publication; GeoLite2 has a
    /// different rhythm, and a vendor is free to slow down. A fixed
    /// threshold would then fire forever with nothing an operator can do,
    /// which is how a banner earns a permanent dismissal.
    pub geoip_stale_after_days: u32,
    /// Storage directory path
    pub storage_path: PathBuf,
    /// Static files directory path
    pub static_path: PathBuf,
    /// Directory for tier-1 temporary data — pure scratch, safe to
    /// lose at reboot. Backend `stream_to_tempfile` writes here so
    /// extractors that require a `&Path` (id3, mp3_duration,
    /// ffprobe, nom-exif video) can operate on a local file
    /// without the service ever seeing a raw blob path.
    ///
    /// Env: `OXICLOUD_TEMP_DIR`. Default: `std::env::temp_dir()`
    /// (respects `$TMPDIR`). On Linux this is typically `/tmp`,
    /// often mounted as tmpfs (RAM-backed); production
    /// deployments concerned about physical RAM under
    /// high concurrency should point this at a disk-backed
    /// directory (e.g. `/var/lib/oxicloud/tmp`).
    pub temp_dir: PathBuf,
    /// Server port
    pub server_port: u16,
    /// Server host
    pub server_host: String,
    /// URL path prefix the whole application is served under, e.g.
    /// `/oxicloud` when the public URL is `https://example.com/oxicloud`.
    ///
    /// Env: `OXICLOUD_BASE_PATH`. Empty (the default) = served at the
    /// origin root, exactly as before this knob existed. Normalized to
    /// start with `/` and carry no trailing `/`. The SvelteKit frontend
    /// bakes the same prefix in at build time (`BASE_PATH`), so the
    /// server verifies the two match at startup and refuses to boot on
    /// a mismatch.
    pub base_path: String,
    /// Prometheus `/metrics` listener address, or `None` to disable.
    ///
    /// Env: `OXICLOUD_METRICS_LISTEN` (e.g. `127.0.0.1:9090`).
    /// Unset / empty = no metrics recorder is installed and no
    /// `/metrics` endpoint is bound (default). When set, a separate
    /// axum listener on this address exposes the text-format scrape
    /// — deliberately NOT merged into the main API so operators can
    /// bind to loopback / a private interface without exposing
    /// metrics publicly.
    pub metrics_listen: Option<std::net::SocketAddr>,
    /// Jobs to dispatch once, in the background, after the scheduler is
    /// ready. Env: `OXICLOUD_JOBS_STARTUP` — comma-separated, each entry
    /// `name` or `name?repair=true`, mirroring the admin trigger URL.
    ///
    /// Empty by default. Intended for the migration jobs, whose
    /// scheduled ticks import but deliberately never delete: naming one
    /// here is the operator's standing consent to the deletion, given
    /// once in configuration instead of per run in the panel.
    ///
    /// Dispatch is non-blocking — readiness never waits on a job.
    pub startup_jobs: Vec<StartupJob>,

    /// Per-job cadences from `OXICLOUD_JOBS_SCHEDULED`, applied over what
    /// the registration sites hardcode.
    ///
    /// Exists because every interval was a constant compiled into the
    /// binary — an operator could neither slow down a sweep that was
    /// costing them nor turn one off, and "a sweep will find it" was the
    /// justification the storage design leaned on while nothing was
    /// scheduled at all.
    pub scheduled_jobs: Vec<ScheduledJob>,

    /// Outbound webhook destination. See [`WebhookConfig`].
    pub webhook: WebhookConfig,

    /// Which job findings are worth sending there. See
    /// [`JobsNotifyConfig`].
    pub jobs_notify: JobsNotifyConfig,
    /// `OXICLOUD_REUSE_PORT` — set `SO_REUSEPORT` on the listener so
    /// several processes can bind the same port (rolling restarts).
    pub reuse_port: bool,
    /// Video thumbnail (ffmpeg) extraction knobs.
    pub video_thumbnails: VideoThumbnailConfig,
    /// Tokio runtime pool sizing.
    pub runtime: RuntimeConfig,
    /// Cache configuration
    pub cache: CacheConfig,
    /// Timeout configuration
    pub timeouts: TimeoutConfig,
    /// Resource configuration
    pub resources: ResourceConfig,
    /// Concurrency configuration
    pub concurrency: ConcurrencyConfig,
    /// Storage configuration.
    ///
    /// **Legacy flat-var surface.** Populated from `OXICLOUD_STORAGE_*`,
    /// `OXICLOUD_S3_*`, `OXICLOUD_AZURE_*`, `OXICLOUD_STORAGE_ENCRYPTION_*`.
    /// Represents the single-backend model that predates
    /// `docs/plan/storage-multi-entry.md`. When that plan lands,
    /// runtime boot reads `active_backend_name` from DB and picks
    /// an entry from [`Self::storage_entries`] instead — but existing
    /// deployments and code paths that still consult this field keep
    /// working via the legacy-synthesis fallback (if `_ENTRIES` is
    /// empty, one entry named `default` is synthesized from these
    /// flat vars and mirrored here).
    pub storage: StorageConfig,
    /// Named storage entries declared in `.env` via
    /// `OXICLOUD_STORAGE_ENTRIES=name1,name2,...` plus per-entry
    /// `OXICLOUD_STORAGE_<NAME>_*` env vars. See
    /// `docs/plan/storage-multi-entry.md`.
    ///
    /// - Empty when neither `_ENTRIES` nor any legacy flat storage
    ///   var is set (fresh install without any explicit storage
    ///   config — the default is used, matching today's behaviour).
    /// - Exactly one synthesized `default` entry when `_ENTRIES` is
    ///   unset/empty but legacy flat vars are present (upgrade
    ///   path — existing deployments keep working without touching
    ///   `.env`).
    /// - N entries when `_ENTRIES` is set — one per name.
    ///
    /// Boot / migration / consistency-audit code looks entries up
    /// by name in this vec. Order is preserved from `_ENTRIES` for
    /// the "no active pointer yet, pick the first one" fallback.
    pub storage_entries: Vec<NamedStorageEntry>,
    /// Database configuration
    pub database: DatabaseConfig,
    /// Authentication configuration
    pub auth: AuthConfig,
    /// OPAQUE (RFC 9807) zero-knowledge password auth configuration.
    /// Substrate only in Phase 0 — endpoints are inert until
    /// `OXICLOUD_AUTH_OPAQUE_MODE != off`.
    pub opaque: OpaqueConfig,
    /// Feature configuration
    pub features: FeaturesConfig,
    /// OIDC configuration
    pub oidc: OidcConfig,
    /// WOPI configuration
    pub wopi: WopiConfig,
    /// Nextcloud compatibility configuration
    pub nextcloud: NextcloudConfig,
    /// Outbound SMTP configuration (magic-link invitations, etc.)
    pub smtp: SmtpConfig,
    /// Magic-link authentication configuration (TTL, external-users kill switch)
    pub magic_link: MagicLinkConfig,
    /// I18n configuration (default locale for server-rendered surfaces)
    pub i18n: I18nConfig,
    /// Content-search configuration (embedded full-text index)
    pub content_search: ContentSearchConfig,
    /// Search-results cache configuration (byte-bounded moka cache)
    pub search_cache: SearchCacheConfig,
    /// WASM plugin runtime configuration
    pub plugins: PluginConfig,
    /// Face-recognition (People) model configuration
    pub faces: FacesConfig,
}

/// Server-side i18n knobs.
///
/// Locale discovery itself is driven by `static/locales/*.json` at boot
/// (see [`crate::common::locale::LocaleRegistry`]) — no hardcoded list,
/// no `build.rs`. This struct only carries the configurable defaults
/// around that discovery.
#[derive(Debug, Clone)]
pub struct I18nConfig {
    /// Fallback locale used when:
    /// - an anonymous request's `Accept-Language` matches nothing in
    ///   the registry,
    /// - a user's `preferred_locale` is `NULL`,
    /// - an OIDC `locale` claim doesn't resolve.
    ///
    /// Must be present in `static/locales/`; the registry-build step
    /// errors at startup if this is set to a locale we don't ship.
    /// Defaults to `"en"`. Override via `OXICLOUD_DEFAULT_LOCALE`.
    pub default_locale: String,
}

impl Default for I18nConfig {
    fn default() -> Self {
        Self {
            default_locale: "en".to_string(),
        }
    }
}

/// Tokio runtime pool sizing.
///
/// Both fields hold the operator's explicit choice; `None` means "size it
/// from the CPU budget", which [`crate::common::runtime::pool_sizes`]
/// resolves. `build_runtime` is handed this struct, so the config is loaded
/// before the runtime it sizes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// `OXICLOUD_WORKER_THREADS` (or tokio's `TOKIO_WORKER_THREADS`).
    pub worker_threads: Option<usize>,
    /// `OXICLOUD_MAX_BLOCKING_THREADS`.
    pub max_blocking_threads: Option<usize>,
}

/// A thread count is only honoured when it parses and is positive; anything
/// else means "unset" and falls through to the CPU-derived default.
fn parse_thread_count(raw: Option<String>) -> Option<usize> {
    raw.and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0)
}

impl RuntimeConfig {
    /// Read the pool sizes from the environment.
    ///
    /// `OXICLOUD_WORKER_THREADS` takes precedence over tokio's native
    /// `TOKIO_WORKER_THREADS`: whichever is *set* first wins, and a value
    /// that does not parse falls back to the CPU-derived default rather
    /// than to the other variable.
    pub fn from_env() -> Self {
        Self {
            worker_threads: parse_thread_count(
                env::var("OXICLOUD_WORKER_THREADS")
                    .or_else(|_| env::var("TOKIO_WORKER_THREADS"))
                    .ok(),
            ),
            max_blocking_threads: parse_thread_count(
                env::var("OXICLOUD_MAX_BLOCKING_THREADS").ok(),
            ),
        }
    }
}

/// Server-side video thumbnail extraction (ffmpeg).
#[derive(Debug, Clone)]
pub struct VideoThumbnailConfig {
    /// ffmpeg binary (`OXICLOUD_FFMPEG_PATH`); default resolves on `PATH`.
    pub ffmpeg_path: String,
    /// Parallel extractions (`OXICLOUD_VIDEO_THUMBNAIL_CONCURRENCY`);
    /// `None` = half the available cores, at least 1.
    pub concurrency: Option<usize>,
    /// Per-video ffmpeg timeout (`OXICLOUD_VIDEO_THUMBNAIL_TIMEOUT_SECS`).
    pub timeout_secs: u64,
    /// Cap on bytes streamed to a temp file for extraction
    /// (`OXICLOUD_VIDEO_THUMBNAIL_MAX_MB`).
    pub max_mb: u64,
}

impl Default for VideoThumbnailConfig {
    fn default() -> Self {
        Self {
            ffmpeg_path: "ffmpeg".to_string(),
            concurrency: None,
            timeout_secs: 30,
            max_mb: 2048,
        }
    }
}

/// `Some(url)` without a trailing slash, or `None` for unset/empty.
fn non_empty_url(var: Result<String, env::VarError>) -> Option<String> {
    var.ok()
        .map(|v| v.trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
}

/// Docker-secrets style `*_FILE` env var support.
///
/// Implements the semantics:
/// - If `NAME_FILE` is set → read file, return contents (trailing `\r\n`/`\n` stripped)
/// - If `NAME` is set (and `NAME_FILE` is not) → return the value
/// - If both `NAME` and `NAME_FILE` are set → error (conflict)
/// - If neither is set → return None
/// - If `NAME_FILE` points to a missing/unreadable file → error
///
/// Returns `Ok(Some(value))` on success, `Ok(None)` if neither var is set,
/// or `Err(msg)` on conflict or file I/O failure.
fn env_or_file(name: &str) -> Result<Option<String>, String> {
    env_or_file_with(name, |k| env::var(k).ok())
}

/// True when `name` or its Docker-secrets twin `name_FILE` is set. Use this,
/// not a bare `env::var(name).is_ok()`, wherever "is this setting pinned by
/// the environment?" decides precedence (#556).
pub fn env_or_file_is_set(name: &str) -> bool {
    env::var(name).is_ok() || env::var(format!("{name}_FILE")).is_ok()
}

/// Serialises tests that mutate process env (edition 2024: `set_var` is
/// `unsafe` because concurrent readers race).
#[cfg(test)]
pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// [`env_or_file`] over an injectable lookup, so tests need no `set_var`.
fn env_or_file_with(
    name: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    let file_var = format!("{name}_FILE");
    match (lookup(name), lookup(&file_var)) {
        (Some(_), Some(_)) => Err(format!(
            "FATAL: both {name} and {file_var} are set; set only one."
        )),
        (Some(value), None) => Ok(Some(value)),
        (None, Some(path)) => std::fs::read_to_string(&path)
            // Strip exactly one trailing line ending; secrets may contain spaces.
            .map(|c| {
                let c = c.strip_suffix('\n').unwrap_or(&c);
                Some(c.strip_suffix('\r').unwrap_or(c).to_string())
            })
            .map_err(|e| format!("FATAL: {file_var} points to '{path}' but cannot read it: {e}")),
        (None, None) => Ok(None),
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            themes: ThemesConfig::default(),
            // Off unless an operator points us at a database.
            geoip_database_path: None,
            geoip_stale_after_days: 35,
            storage_path: PathBuf::from("./storage"),
            static_path: PathBuf::from("./static"),
            temp_dir: env::temp_dir(),
            server_port: 8086,
            server_host: "127.0.0.1".to_string(),
            base_path: String::new(),
            cache: CacheConfig::default(),
            timeouts: TimeoutConfig::default(),
            resources: ResourceConfig::default(),
            concurrency: ConcurrencyConfig::default(),
            storage: StorageConfig::default(),
            storage_entries: Vec::new(),
            database: DatabaseConfig::default(),
            auth: AuthConfig::default(),
            opaque: OpaqueConfig::default(),
            features: FeaturesConfig::default(),
            oidc: OidcConfig::default(),
            wopi: WopiConfig::default(),
            nextcloud: NextcloudConfig::default(),
            smtp: SmtpConfig::default(),
            magic_link: MagicLinkConfig::default(),
            i18n: I18nConfig::default(),
            content_search: ContentSearchConfig::default(),
            search_cache: SearchCacheConfig::default(),
            plugins: PluginConfig::default(),
            faces: FacesConfig::default(),
            metrics_listen: None,
            startup_jobs: parse_startup_jobs(DEFAULT_STARTUP_JOBS),
            scheduled_jobs: parse_scheduled_jobs(DEFAULT_SCHEDULED_JOBS),
            webhook: WebhookConfig::default(),
            jobs_notify: JobsNotifyConfig::default(),
            reuse_port: false,
            video_thumbnails: VideoThumbnailConfig::default(),
            runtime: RuntimeConfig::default(),
        }
    }
}

impl AppConfig {
    /// `true` when every blob backend this deployment can write to is the
    /// local filesystem — the legacy flat backend and every named entry.
    /// Any S3 or Azure entry makes it `false`, since the active entry can be
    /// switched at runtime. Gates the free-disk-space cap on default quotas.
    pub fn blob_storage_is_local_only(&self) -> bool {
        self.storage.backend == StorageBackendType::Local
            && self
                .storage_entries
                .iter()
                .all(|e| e.backend == StorageBackendType::Local)
    }

    pub fn from_env() -> Self {
        let mut config = Self {
            // Absent means the feature is off. A present-but-unusable path is
            // NOT tolerated — the service refuses to open it and boot fails,
            // because an operator who configured a path and silently got no
            // countries cannot tell that from "no match for this address".
            // 0 disables the advisory; anything unparseable falls back to the
            // default rather than silencing it, since a typo must not quietly
            // turn off a warning.
            geoip_stale_after_days: env::var("OXICLOUD_GEOIP_STALE_AFTER_DAYS")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(35),
            geoip_database_path: env::var("OXICLOUD_GEOIP_DATABASE_PATH")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            themes: ThemesConfig::parse(env::var("OXICLOUD_THEMES_PATH").ok())
                .and_then(|config| {
                    config.with_force_default(env::var("OXICLOUD_FORCE_DEFAULT_THEME").ok())
                })
                .unwrap_or_else(|error| panic!("Invalid themes configuration: {error}")),
            ..Self::default()
        };

        // Use environment variables to override default values
        if let Ok(storage_path) = env::var("OXICLOUD_STORAGE_PATH") {
            config.storage_path = PathBuf::from(storage_path);
        }

        if let Ok(static_path) = env::var("OXICLOUD_STATIC_PATH") {
            config.static_path = PathBuf::from(static_path);
        }

        if let Ok(temp_dir) = env::var("OXICLOUD_TEMP_DIR") {
            config.temp_dir = PathBuf::from(temp_dir);
        }

        if let Ok(server_port) = env::var("OXICLOUD_SERVER_PORT")
            && let Ok(port) = server_port.parse::<u16>()
        {
            config.server_port = port;
        }

        if let Ok(server_host) = env::var("OXICLOUD_SERVER_HOST") {
            config.server_host = server_host;
        }

        // URL path prefix for subpath deployments. Panics on a malformed
        // value rather than warning: the prefix shapes every URL the
        // server emits, so a silently-dropped value boots a server whose
        // links all 404 behind the prefixed proxy with nothing pointing
        // back at this config line.
        if let Ok(raw) = env::var("OXICLOUD_BASE_PATH") {
            config.base_path = parse_base_path(&raw);
        }

        // Prometheus /metrics listener — opt-in, off by default. Empty
        // string treated the same as unset (a common bare-word `=` shape
        // in .env files). Parse failure is a fatal-shaped warning so
        // operators don't silently ship without metrics they expected.
        if let Ok(raw) = env::var("OXICLOUD_METRICS_LISTEN")
            && !raw.trim().is_empty()
        {
            match raw.parse::<std::net::SocketAddr>() {
                Ok(addr) => config.metrics_listen = Some(addr),
                Err(err) => tracing::warn!(
                    "OXICLOUD_METRICS_LISTEN={raw:?} is not a valid socket address ({err}) \
                     — metrics endpoint will NOT be exposed"
                ),
            }
        }

        // Jobs to fire once at boot. Unset keeps DEFAULT_STARTUP_JOBS (set
        // by `Default`); any explicit value REPLACES it, and an empty value
        // is the opt-out.
        //
        // Panics on a malformed entry rather than warning: unlike metrics,
        // a startup job that silently fails to parse leaves a migration
        // that never runs, and the symptom ("the tier never drained")
        // surfaces months later with nothing pointing back at the config
        // line.
        // `OXICLOUD_STARTUP_JOBS` is the pre-1.0 spelling, still read so an
        // existing deployment keeps working across the rename into the
        // `OXICLOUD_JOBS_*` family. Both set is a FATAL error rather than
        // a precedence rule: this list can delete files, and an operator
        // who left the old name in a compose file while adding the new one
        // must not have to guess which list ran.
        let new_name = env::var("OXICLOUD_JOBS_STARTUP").ok();
        let old_name = env::var("OXICLOUD_STARTUP_JOBS").ok();
        if new_name.is_some() && old_name.is_some() {
            panic!(
                "both OXICLOUD_JOBS_STARTUP and OXICLOUD_STARTUP_JOBS are set. \
                 The second is the deprecated spelling of the first — remove it."
            );
        }
        if old_name.is_some() {
            tracing::warn!(
                "OXICLOUD_STARTUP_JOBS is deprecated and will be removed in the next \
                 major release — rename it to OXICLOUD_JOBS_STARTUP."
            );
        }
        let startup_jobs_raw = new_name.or(old_name);
        let startup_jobs_explicit = startup_jobs_raw.is_some();
        if let Some(raw) = startup_jobs_raw.as_deref() {
            // Overrides the defaults per job — see
            // `parse_startup_jobs_with_overrides`.
            config.startup_jobs = parse_startup_jobs_with_overrides(raw);
        }

        // `OXICLOUD_LEGACY_RECHUNK=false` still defers the re-chunk sweep while
        // the variable is deprecated: it drops `backend_rechunk` from the DEFAULT
        // startup set. That variable's real purpose was avoiding a full re-read of
        // every legacy blob on a metered backend, which is a legitimate thing to
        // want and would be silently taken away by the move to a job.
        //
        // Only the default is filtered. An explicit `OXICLOUD_JOBS_STARTUP` is a
        // direct statement about what should run at boot, and second-guessing it
        // from another variable is how configuration becomes unpredictable — the
        // two settings are then contradictory and the more specific one wins.
        if !config.storage.legacy_rechunk_enabled && !startup_jobs_explicit {
            config.startup_jobs.retain(|j| j.name != "backend_rechunk");
        }

        // Same fail-fast treatment as the startup list, and for a sharper
        // reason: a schedule entry that silently fails to parse leaves the
        // job on whatever the code hardcoded, so the panel shows a cadence
        // and the operator believes their override took effect.
        if let Ok(raw) = env::var("OXICLOUD_JOBS_SCHEDULED") {
            // Overrides the defaults per job — see
            // `parse_scheduled_jobs_with_overrides`
            // for why, and for what the empty string still means.
            config.scheduled_jobs = parse_scheduled_jobs_with_overrides(&raw);
        }

        // Alerting. Every one of these panics on a bad value rather than
        // falling back, because both directions of a silent fallback are
        // bad: resolving to "everything" pages someone for an anomaly, and
        // resolving to "nothing" is indistinguishable from a healthy
        // instance. An operator who typed it wants it.
        if let Ok(raw) = env::var("OXICLOUD_JOBS_NOTIFY_MIN_SEVERITY") {
            config.jobs_notify.min_severity =
                crate::application::ports::notification_sink_ports::NotifyThreshold::parse(&raw)
                    .unwrap_or_else(|e| panic!("OXICLOUD_JOBS_NOTIFY_MIN_SEVERITY: {e}"));
        }
        if let Ok(raw) = env::var("OXICLOUD_JOBS_NOTIFY_EMAIL_TO") {
            config.jobs_notify.email_to = parse_notify_emails(&raw)
                .unwrap_or_else(|e| panic!("OXICLOUD_JOBS_NOTIFY_EMAIL_TO: {e}"));
        }
        // The webhook transport is not jobs-scoped — see `WebhookConfig`.
        config.webhook.url = non_empty_url(env::var("OXICLOUD_WEBHOOK_URL"));
        if let Ok(raw) = env::var("OXICLOUD_WEBHOOK_FORMAT") {
            config.webhook.format =
                crate::infrastructure::services::webhook_notification_sink::WebhookFormat::parse(
                    &raw,
                )
                .unwrap_or_else(|e| panic!("OXICLOUD_WEBHOOK_FORMAT: {e}"));
        }
        config.webhook.target = env::var("OXICLOUD_WEBHOOK_TARGET")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        if let Ok(v) = env::var("OXICLOUD_REUSE_PORT") {
            config.reuse_port = v.eq_ignore_ascii_case("true") || v == "1";
        }

        config.runtime = RuntimeConfig::from_env();

        if let Ok(v) = env::var("OXICLOUD_FFMPEG_PATH") {
            config.video_thumbnails.ffmpeg_path = v;
        }
        if let Ok(v) = env::var("OXICLOUD_VIDEO_THUMBNAIL_CONCURRENCY")
            && let Ok(n) = v.parse::<usize>()
        {
            config.video_thumbnails.concurrency = Some(n);
        }
        if let Ok(v) = env::var("OXICLOUD_VIDEO_THUMBNAIL_TIMEOUT_SECS")
            && let Ok(n) = v.parse::<u64>()
        {
            config.video_thumbnails.timeout_secs = n;
        }
        if let Ok(v) = env::var("OXICLOUD_VIDEO_THUMBNAIL_MAX_MB")
            && let Ok(n) = v.parse::<u64>()
        {
            config.video_thumbnails.max_mb = n;
        }

        if let Ok(v) = env::var("OXICLOUD_AUTHZ_ENGINE") {
            config.auth.authz_engine = Some(v);
        }

        // Database configuration.
        //
        // The runtime config name is `OXICLOUD_DB_CONNECTION_STRING` —
        // consistent with the rest of the config surface (every knob
        // mirrors a TOML `[section] key = …` under the OXICLOUD_* prefix).
        //
        // `DATABASE_URL` is DEPRECATED at runtime but still accepted as a
        // fallback for backwards compatibility. It remains required at
        // BUILD time for sqlx's `query!` compile-time macros, so a source
        // checkout still needs it set — that's a build-only usage, not a
        // runtime config.
        //
        // Precedence:
        //   1. `OXICLOUD_DB_CONNECTION_STRING` set → use it. If
        //      `DATABASE_URL` is also set we emit a deprecation warning
        //      regardless of whether the values match — the goal is to
        //      retire the fallback entirely in a future major.
        //   2. Only `DATABASE_URL` set → use it, emit a deprecation
        //      warning naming the replacement.
        //   3. Neither set → `config.database.connection_string` keeps
        //      its Default; the pool connect error later is the cue.
        // Supports OXICLOUD_DB_CONNECTION_STRING / OXICLOUD_DB_CONNECTION_STRING_FILE (Docker Secrets style)
        let primary = env_or_file("OXICLOUD_DB_CONNECTION_STRING");
        let fallback = env::var("DATABASE_URL");

        match (primary, fallback) {
            (Err(e), _) => panic!("{}", e),
            (Ok(Some(primary)), Ok(_)) => {
                tracing::warn!(
                    target: "audit",
                    event = "config.deprecated_env_var",
                    reason = "database_url_deprecated",
                    "👮🏻‍♂️ DATABASE_URL is deprecated at runtime and will be removed in a future major release — OXICLOUD_DB_CONNECTION_STRING is the replacement and takes precedence here. DATABASE_URL is still required for sqlx build-time macros when building from source.",
                );
                config.database.connection_string = primary;
            }
            (Ok(Some(primary)), Err(_)) => {
                config.database.connection_string = primary;
            }
            (Ok(None), Ok(fallback)) => {
                tracing::warn!(
                    target: "audit",
                    event = "config.deprecated_env_var",
                    reason = "database_url_deprecated",
                    "👮🏻‍♂️ DATABASE_URL is deprecated at runtime and will be removed in a future major release — set OXICLOUD_DB_CONNECTION_STRING instead. Using DATABASE_URL as a fallback for this boot.",
                );
                config.database.connection_string = fallback;
            }
            (Ok(None), Err(_)) => {
                // Neither set — leave the default. If the deployment never
                // reaches a real Postgres, the pool connect will fail with
                // the default string in the error message, naming the
                // misconfiguration clearly.
            }
        }

        if let Ok(max_connections) =
            env::var("OXICLOUD_DB_MAX_CONNECTIONS").map(|v| v.parse::<u32>())
            && let Ok(val) = max_connections
        {
            config.database.max_connections = val;
        }

        if let Ok(min_connections) =
            env::var("OXICLOUD_DB_MIN_CONNECTIONS").map(|v| v.parse::<u32>())
            && let Ok(val) = min_connections
        {
            config.database.min_connections = val;
        }

        if let Ok(max_conn) =
            env::var("OXICLOUD_DB_MAINTENANCE_MAX_CONNECTIONS").map(|v| v.parse::<u32>())
            && let Ok(val) = max_conn
        {
            config.database.maintenance_max_connections = val;
        }

        if let Ok(min_conn) =
            env::var("OXICLOUD_DB_MAINTENANCE_MIN_CONNECTIONS").map(|v| v.parse::<u32>())
            && let Ok(val) = min_conn
        {
            config.database.maintenance_min_connections = val;
        }

        if let Ok(stmt_timeout) =
            env::var("OXICLOUD_DB_STATEMENT_TIMEOUT_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = stmt_timeout
        {
            config.database.statement_timeout_secs = val;
        }

        if let Ok(interval) =
            env::var("OXICLOUD_DB_POOL_MONITOR_INTERVAL_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = interval
        {
            config.database.pool_monitor_interval_secs = val;
        }

        // Auth configuration
        // Supports OXICLOUD_JWT_SECRET or OXICLOUD_JWT_SECRET_FILE (Docker Secrets style)
        match env_or_file("OXICLOUD_JWT_SECRET") {
            Err(e) => panic!("{}", e),
            Ok(Some(jwt_secret)) if !jwt_secret.is_empty() => {
                // SECURITY: Validate JWT secret minimum entropy (RFC 7518 §3.2
                // recommends ≥256 bits for HS256). Panic on dangerously short
                // secrets, warn on sub-optimal ones.
                let len = jwt_secret.len();
                if len < 16 {
                    panic!(
                        "FATAL: OXICLOUD_JWT_SECRET is dangerously short ({} bytes). \
                         Minimum: 32 bytes (256 bits) for HS256. \
                         Generate a secure secret with: openssl rand -hex 32",
                        len
                    );
                } else if len < 32 {
                    tracing::warn!("==========================================================");
                    tracing::warn!(
                        "OXICLOUD_JWT_SECRET is only {} bytes — recommended minimum is 32 (256 bits).",
                        len
                    );
                    tracing::warn!("Generate a stronger secret with: openssl rand -hex 32");
                    tracing::warn!("==========================================================");
                }
                config.auth.jwt_secret = jwt_secret;
            }
            _ => {} // None or empty — use default
        }

        // SECURITY: Auto-persist JWT secret to storage so it survives restarts.
        // Priority: env var > persisted file > generate new.
        if config.auth.jwt_secret.is_empty() {
            let secret_file = config.storage_path.join(".jwt_secret");

            if secret_file.exists() {
                // Read persisted secret from previous run
                match std::fs::read_to_string(&secret_file) {
                    Ok(persisted) => {
                        let persisted = persisted.trim().to_string();
                        if persisted.len() >= 32 {
                            config.auth.jwt_secret = persisted;
                            tracing::info!("JWT secret loaded from {}", secret_file.display());
                        } else {
                            tracing::warn!(
                                "Persisted JWT secret too short ({}B), regenerating",
                                persisted.len()
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to read {}: {}", secret_file.display(), e);
                    }
                }
            }

            // Still empty → generate and persist
            if config.auth.jwt_secret.is_empty() {
                use rand_core::{OsRng, RngCore};
                let mut key = [0u8; 32];
                OsRng.fill_bytes(&mut key);
                let generated_secret: String = key.iter().map(|b| format!("{:02x}", b)).collect();

                // Persist to storage volume so it survives container restarts
                if let Err(e) = std::fs::write(&secret_file, &generated_secret) {
                    tracing::error!(
                        "Failed to persist JWT secret to {}: {}. \
                         Tokens will be invalidated on restart!",
                        secret_file.display(),
                        e
                    );
                } else {
                    // Restrict file permissions (owner-only read/write)
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &secret_file,
                            std::fs::Permissions::from_mode(0o600),
                        );
                    }
                    tracing::info!(
                        "JWT secret auto-generated and persisted to {}",
                        secret_file.display()
                    );
                }

                config.auth.jwt_secret = generated_secret;
            }
        }

        if let Ok(access_token_expiry) =
            env::var("OXICLOUD_ACCESS_TOKEN_EXPIRY_SECS").map(|v| v.parse::<i64>())
            && let Ok(val) = access_token_expiry
        {
            config.auth.access_token_expiry_secs = val;
        }

        if let Ok(share_session_expiry) =
            env::var("OXICLOUD_SHARE_SESSION_EXPIRY_SECS").map(|v| v.parse::<i64>())
            && let Ok(val) = share_session_expiry
        {
            config.auth.share_session_expiry_secs = val;
        }

        if let Ok(refresh_token_expiry) =
            env::var("OXICLOUD_REFRESH_TOKEN_EXPIRY_SECS").map(|v| v.parse::<i64>())
            && let Ok(val) = refresh_token_expiry
        {
            config.auth.refresh_token_expiry_secs = val;
        }

        // Clamped at 0 rather than rejected: a negative grace is the same
        // intent as none, and a boot panic over a stray minus sign would be
        // a worse outcome than the strict behaviour it asks for.
        if let Ok(grace) = env::var("OXICLOUD_REFRESH_TOKEN_GRACE_SECS").map(|v| v.parse::<i64>())
            && let Ok(val) = grace
        {
            config.auth.refresh_token_grace_secs = val.max(0);
        }

        // Argon2 hashing parameters
        if let Ok(v) = env::var("OXICLOUD_HASH_MEMORY_COST").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.hash_memory_cost = val;
        }
        if let Ok(v) = env::var("OXICLOUD_HASH_TIME_COST").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.hash_time_cost = val;
        }
        if let Ok(v) = env::var("OXICLOUD_HASH_PARALLELISM").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.hash_parallelism = val;
        }

        // Rate limiting / account lockout
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_LOGIN_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.login_max_requests = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_LOGIN_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.login_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_REGISTER_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.register_max_requests = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_RATE_LIMIT_REGISTER_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.register_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_REFRESH_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.refresh_max_requests = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_REFRESH_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.refresh_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_AUTH_FAILURE_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.auth_failure_max_requests = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_RATE_LIMIT_AUTH_FAILURE_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.auth_failure_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_USER_PROFILE_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.user_profile_max_requests = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_RATE_LIMIT_USER_PROFILE_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.user_profile_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_RATE_LIMIT_DELTA_UPLOAD_MAX").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.delta_upload_max_requests = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_RATE_LIMIT_DELTA_UPLOAD_WINDOW_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.delta_upload_window_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_LOCKOUT_MAX_FAILURES").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.lockout_max_failures = val;
        }
        if let Ok(v) = env::var("OXICLOUD_LOCKOUT_DURATION_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.auth.rate_limit.lockout_duration_secs = val;
        }

        // Registration email-domain allowlist. Distinct from
        // `OXICLOUD_EXTERNAL_EMAIL_DOMAINS` (which gates who can be
        // INVITED via grants + magic link) — this one gates who can
        // SELF-register via `POST /api/auth/register`. Empty = no
        // restriction. Same parse shape as the external-domains list:
        // comma-separated, lowercased, trimmed, empties dropped.
        if let Ok(v) = env::var("OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS") {
            config.auth.registration_allowed_email_domains = v
                .split(',')
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect();
        }

        // Self-service auth-method allowlist. Empty (unset) = both methods
        // allowed. Unknown tokens are logged-and-skipped; a completely
        // unparseable value falls back to the default rather than locking
        // the operator out. If the resulting list is empty (e.g. the
        // operator wrote `OXICLOUD_AUTH_METHODS=nope`), we restore the
        // default — a zero-method allowlist would refuse every login.
        if let Ok(v) = env::var("OXICLOUD_AUTH_METHODS") {
            // Fail-fast on operator error: an unknown token, an empty
            // allowlist, or a listed method whose infrastructure isn't
            // wired all indicate a misconfiguration that would silently
            // change auth surface behaviour (per memory
            // `feedback_fail_fast_config`: boot panic > silent skip
            // for anything a mistyped env var could break).
            let mut methods: Vec<AuthMethod> = Vec::new();
            for raw in v.split(',') {
                let token = raw.trim();
                if token.is_empty() {
                    continue;
                }
                match AuthMethod::parse(token) {
                    Some(m) => methods.push(m),
                    None => panic!(
                        "OXICLOUD_AUTH_METHODS: unknown token '{}' — expected any of: \
                         password, magic_link, oidc",
                        token
                    ),
                }
            }
            if methods.is_empty() {
                panic!(
                    "OXICLOUD_AUTH_METHODS is set to '{}' but produced an empty allowlist. \
                     Either unset the variable (default = password, magic_link) or list at \
                     least one method (password, magic_link, oidc).",
                    v
                );
            }
            // Cross-validation A: `oidc` in the allowlist requires OIDC
            // to be enabled. Otherwise the login page would advertise a
            // method the server can't actually serve.
            let oidc_env_enabled = env::var("OXICLOUD_OIDC_ENABLED")
                .ok()
                .and_then(|s| s.parse::<bool>().ok())
                .unwrap_or(false);
            if methods.contains(&AuthMethod::Oidc) && !oidc_env_enabled {
                panic!(
                    "OXICLOUD_AUTH_METHODS includes 'oidc' but OXICLOUD_OIDC_ENABLED \
                     is not 'true'. Either set OXICLOUD_OIDC_ENABLED=true (plus \
                     OXICLOUD_OIDC_ISSUER_URL / OXICLOUD_OIDC_CLIENT_ID / \
                     OXICLOUD_OIDC_CLIENT_SECRET), or configure OIDC via the admin \
                     panel and drop 'oidc' from OXICLOUD_AUTH_METHODS until it's ready."
                );
            }

            // Cross-validation B: the reverse — OIDC enabled but the
            // admin's explicit AUTH_METHODS list doesn't include `oidc`.
            // Today: warn loudly (soft mismatch). PLANNED for the next
            // major release: escalate to a fail-fast panic to match the
            // symmetric cross-validation A above. The current loose
            // behaviour silently serves OIDC in addition to what
            // AUTH_METHODS lists — the enabled flag wins — which
            // contradicts the "AUTH_METHODS is the authoritative
            // allowlist" mental model.
            if !methods.contains(&AuthMethod::Oidc) && oidc_env_enabled {
                eprintln!(
                    "⚠️  OXICLOUD_AUTH_METHODS excludes 'oidc' but \
                     OXICLOUD_OIDC_ENABLED=true — OIDC will be served \
                     regardless. Add 'oidc' to OXICLOUD_AUTH_METHODS to \
                     make the allowlist authoritative, or set \
                     OXICLOUD_OIDC_ENABLED=false to exclude OIDC. \
                     A future release will escalate this to a fatal boot error."
                );
            }
            config.auth.allowed_auth_methods = methods;
        }

        // Cross-validation C (retired on feat/registration): the
        // former OIDC-master-mutes-magic-link startup warning was
        // dropped alongside the deployment-wide rule that produced
        // it. OIDC + magic-link is now a first-class combination;
        // the MFA-bypass concern it defended against is handled
        // per-user by `magic_link_eligibility()` (OIDC-federated
        // accounts refuse magic-link + receive a coaching email
        // unless the operator opts in via
        // `OXICLOUD_AUTH_POLICIES=permit_magic_link_for_oidc_users`).
        // See docs/config/authentication.md § 'Per-user eligibility'
        // for the full matrix.

        // Legacy alias: OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN=true still
        // removes Password from the allowlist. Its main handling in the
        // OIDC config block below is preserved for the `login_options`
        // response; this line makes the effect apply uniformly through
        // `is_method_allowed(Password)` so services don't need to check
        // both flags.
        //
        // Deprecated in favour of the composable `OXICLOUD_AUTH_METHODS=oidc`
        // allowlist which handles the same SSO-only intent alongside the
        // AUTH_POLICIES vector. Warn every time the env var is observed so
        // operators migrating a config from a pre-AUTH_METHODS release see
        // the recommendation on the first boot after upgrade. Removal is
        // slated for the next major release; the setting continues to work
        // until then to avoid breaking existing deployments.
        if let Ok(v) = env::var("OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN") {
            let parsed = v.parse::<bool>().unwrap_or(false);
            tracing::warn!(
                "OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN is DEPRECATED and will \
                 be removed in a future major release. Use \
                 `OXICLOUD_AUTH_METHODS=oidc` instead (add \
                 `OXICLOUD_AUTH_POLICIES=auto_redirect_if_standalone_oidc` \
                 to also enable server-side /login redirect). \
                 Current value: {} — {}",
                v,
                if parsed {
                    "password login is disabled"
                } else {
                    "no effect (value must be `true` to take effect)"
                },
            );
            if parsed {
                config
                    .auth
                    .allowed_auth_methods
                    .retain(|m| *m != AuthMethod::Password);
            }
        }

        if let Ok(v) = env::var("OXICLOUD_DPOP_MODE") {
            match DpopMode::from_env_str(&v) {
                Some(mode) => config.auth.dpop_mode = mode,
                None => panic!(
                    "OXICLOUD_DPOP_MODE={v:?} — expected one of off / opportunistic / required"
                ),
            }
        }

        if let Ok(v) = env::var("OXICLOUD_REQUIRE_VERIFIED_EMAIL") {
            config.auth.require_verified_email = v.parse::<bool>().unwrap_or(false);
        }

        // Minimum password length — advertised via `GET /api/config` so
        // the SPA and server enforce the same rule. Default 8 matches
        // the historical hardcoded threshold. See
        // `AuthConfig::min_password_length` for the full rationale.
        if let Ok(v) = env::var("OXICLOUD_AUTH_MIN_PASSWORD_LENGTH") {
            match v.parse::<u8>() {
                Ok(n) => {
                    if n < 8 {
                        tracing::warn!(
                            "OXICLOUD_AUTH_MIN_PASSWORD_LENGTH={} is below the recommended \
                             floor of 8; accepting anyway. Consider raising to at least 8 — \
                             OWASP interactive-auth guidance is 8+ bytes.",
                            n
                        );
                    }
                    config.auth.min_password_length = n;
                }
                Err(_) => tracing::warn!(
                    "OXICLOUD_AUTH_MIN_PASSWORD_LENGTH={} — not a valid u8; keeping default {}",
                    v,
                    config.auth.min_password_length
                ),
            }
        }

        // Auth-policy vector. Additive — each recognised token adds a
        // variant; unknown tokens are logged-and-skipped so a typo
        // doesn't silently zero the whole vector (an operator wanting
        // "no policies" simply doesn't set the env var).
        //
        // The legacy alias
        // `OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS=true` is applied
        // AFTER this block (see the MagicLinkConfig section below) so a
        // deployment setting BOTH env vars ends up with a single copy
        // of `PermitMagicLinkForPasswordUsers` regardless of order.
        if let Ok(v) = env::var("OXICLOUD_AUTH_POLICIES") {
            for token in v.split(',') {
                match AuthPolicy::parse(token) {
                    Some(policy) if !config.auth.auth_policies.contains(&policy) => {
                        config.auth.auth_policies.push(policy);
                    }
                    Some(_) => {}
                    None if !token.trim().is_empty() => {
                        eprintln!(
                            "⚠️  OXICLOUD_AUTH_POLICIES: ignoring unknown token '{}' \
                             (known: permit_magic_link_for_password_users, \
                             permit_magic_link_for_oidc_users, \
                             auto_redirect_if_standalone_oidc)",
                            token.trim()
                        );
                    }
                    None => {}
                }
            }
            // Reflect the vector into the magic_link config booleans
            // so `magic_link_eligibility()` reads two scalars instead of
            // consulting the vector.
            if config
                .auth
                .auth_policies
                .contains(&AuthPolicy::PermitMagicLinkForPasswordUsers)
            {
                config.magic_link.open_to_password_users = true;
            }
            if config
                .auth
                .auth_policies
                .contains(&AuthPolicy::PermitMagicLinkForOidcUsers)
            {
                config.magic_link.open_to_oidc_users = true;
            }
        }

        // Feature flags
        if let Ok(enable_file_sharing) =
            env::var("OXICLOUD_ENABLE_FILE_SHARING").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_file_sharing
        {
            config.features.enable_file_sharing = val;
        }

        if let Ok(enable_trash) = env::var("OXICLOUD_ENABLE_TRASH").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_trash
        {
            config.features.enable_trash = val;
        }

        // Message bus (WS + ticket endpoints). Follows the
        // `OXICLOUD_MESSAGEBUS_*` naming rather than
        // `OXICLOUD_ENABLE_MESSAGEBUS` — the `MESSAGEBUS` prefix groups
        // this with `OXICLOUD_MESSAGEBUS_KEEPALIVE_SECONDS` at the env
        // level. Internal struct field keeps the codebase-wide
        // `enable_*` convention.
        if let Ok(enable_message_bus) =
            env::var("OXICLOUD_MESSAGEBUS_ENABLE").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_message_bus
        {
            config.features.enable_message_bus = val;
        }

        // Collaborative markdown (Yjs binary frames over the bus).
        // Off by default; requires the message bus to be on because
        // the CRDT data plane rides `/api/rt/ws` — without the bus,
        // that route isn't registered and Yjs frames have nowhere to
        // land. Refuse to boot on the contradictory combination so an
        // operator who set the flag without the bus sees the mistake
        // named at startup, not as "the feature is on but does
        // nothing" once users complain.
        if let Ok(enable_markdown_collab) =
            env::var("OXICLOUD_ENABLE_MARKDOWN_COLLAB").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_markdown_collab
        {
            config.features.enable_markdown_collab = val;
        }
        if config.features.enable_markdown_collab && !config.features.enable_message_bus {
            panic!(
                "FATAL: OXICLOUD_ENABLE_MARKDOWN_COLLAB=true requires \
                 OXICLOUD_MESSAGEBUS_ENABLE=true. The collab data plane rides the \
                 message-bus WebSocket (/api/rt/ws); without it there is no \
                 socket to route Yjs frames on. Either enable the message bus \
                 or disable markdown collab."
            );
        }

        // Shared-worker bus — see the field docstring for the
        // opt-out rationale. The flag only gates FE behaviour (one
        // WS per browser vs. one per tab); the server-side WS
        // endpoint is always available when `enable_message_bus`
        // is on. No cross-flag panic — if the message bus itself
        // is off, this flag is naturally a no-op (the FE sees
        // `message_bus: false` first and skips WS setup entirely).
        if let Ok(enable_shared_worker_bus) =
            env::var("OXICLOUD_ENABLE_SHARED_WORKER_BUS").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_shared_worker_bus
        {
            config.features.enable_shared_worker_bus = val;
        }

        // Slice E — notification retention. Read as u32 so a
        // non-numeric or negative value falls back to the declared
        // default (30 days) rather than crashing at boot.
        if let Ok(raw) = env::var("OXICLOUD_NOTIFICATIONS_RETENTION_DAYS")
            && let Ok(val) = raw.parse::<u32>()
        {
            config.features.notifications_retention_days = val.max(1);
        }

        // Content-touch retention. Same u32 discipline as the notification
        // window above: a non-numeric or negative value falls back to the
        // declared default rather than crashing at boot.
        if let Ok(raw) = env::var("OXICLOUD_FILE_TOUCHES_RETENTION_DAYS")
            && let Ok(val) = raw.parse::<u32>()
        {
            config.features.file_touches_retention_days = val.max(1);
        }

        if let Ok(enable_search) = env::var("OXICLOUD_ENABLE_SEARCH").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_search
        {
            config.features.enable_search = val;
        }

        if let Ok(enable_music) = env::var("OXICLOUD_ENABLE_MUSIC").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_music
        {
            config.features.enable_music = val;
        }

        if let Ok(enable_photos) = env::var("OXICLOUD_ENABLE_PHOTOS").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_photos
        {
            config.features.enable_photos = val;
        }

        if let Ok(enable_recent_changes) =
            env::var("OXICLOUD_ENABLE_RECENT_CHANGES").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_recent_changes
        {
            config.features.enable_recent_changes = val;
        }

        if let Ok(enable_places) = env::var("OXICLOUD_ENABLE_PLACES").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_places
        {
            config.features.enable_places = val;
        }

        if let Ok(enable_video_thumbnails) =
            env::var("OXICLOUD_ENABLE_VIDEO_THUMBNAILS").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_video_thumbnails
        {
            config.features.enable_video_thumbnails = val;
        }

        // Grant-cleanup daemon. Purges rows from `storage.role_grants`
        // whose `expires_at` is more than `grace_days` in the past.
        // See `GrantCleanupConfig` for defaults + rationale.
        if let Ok(v) = env::var("OXICLOUD_GRANT_CLEANUP_ENABLED").map(|v| v.parse::<bool>())
            && let Ok(val) = v
        {
            config.features.grant_cleanup.enabled = val;
        }
        if let Ok(v) = env::var("OXICLOUD_GRANT_CLEANUP_GRACE_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.features.grant_cleanup.grace_days = val;
        }
        if let Ok(v) = env::var("OXICLOUD_GRANT_CLEANUP_INTERVAL_HOURS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.features.grant_cleanup.interval_hours = val.max(1);
        }

        // App-password lifecycle. Unlike the grant purge above, the idle
        // window is ENFORCED at authentication, so these settings decide
        // which credentials still work — not just which rows survive.
        // See `AppPasswordLifecycleConfig`.
        if let Ok(v) = env::var("OXICLOUD_APP_PASSWORD_IDLE_EXPIRY_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.features.app_password_lifecycle.idle_expiry_days = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_APP_PASSWORD_UNUSED_EXPIRY_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.features.app_password_lifecycle.unused_expiry_days = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_APP_PASSWORD_CLEANUP_GRACE_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.features.app_password_lifecycle.cleanup_grace_days = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_APP_PASSWORD_CLEANUP_INTERVAL_HOURS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config
                .features
                .app_password_lifecycle
                .cleanup_interval_hours = val.max(1);
        }

        // Fail fast rather than clamp. `last_used_at` is written on a
        // Basic-auth cache MISS, so it cannot resolve finer than the cache
        // TTL — a zero-day window would refuse credentials that are in
        // active use, locking every DAV client out of the instance. Silently
        // raising it to 1 would be worse: the operator asked for something
        // unsatisfiable and would never learn the setting does nothing.
        {
            let lifecycle = &config.features.app_password_lifecycle;
            for (name, days) in [
                (
                    "OXICLOUD_APP_PASSWORD_IDLE_EXPIRY_DAYS",
                    lifecycle.idle_expiry_days,
                ),
                (
                    "OXICLOUD_APP_PASSWORD_UNUSED_EXPIRY_DAYS",
                    lifecycle.unused_expiry_days,
                ),
            ] {
                if days == 0 {
                    panic!(
                        "{name} is 0, which refuses every app password. The window must \
                         exceed the Basic-auth cache TTL ({}s), since last_used_at is \
                         only written on a cache miss.",
                        crate::application::services::app_password_service::BASIC_AUTH_CACHE_TTL_SECS
                    );
                }
            }
            if lifecycle.unused_expiry_days > lifecycle.idle_expiry_days {
                tracing::warn!(
                    unused_days = lifecycle.unused_expiry_days,
                    idle_days = lifecycle.idle_expiry_days,
                    "OXICLOUD_APP_PASSWORD_UNUSED_EXPIRY_DAYS exceeds the idle window, so a \
                     credential that was never used outlives one that was. Probably not intended."
                );
            }
        }

        // Native WebDAV drive-picker path segment. Sanitised by
        // stripping leading/trailing slashes so operators can pass
        // `/drives/` or `drives` interchangeably; empty string means
        // "no default-drive shortcut, `/webdav/` IS the drive listing".
        // See `FeaturesConfig::webdav_drive_listing_prefix`.
        if let Ok(raw) = env::var("OXICLOUD_WEBDAV_DRIVE_LISTING_PREFIX") {
            config.features.webdav_drive_listing_prefix = raw.trim_matches('/').to_string();
        }

        if let Ok(enable_faces) = env::var("OXICLOUD_ENABLE_FACES").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_faces
        {
            config.features.enable_faces = val;
        }

        if let Ok(enable_external_mounts) =
            env::var("OXICLOUD_ENABLE_EXTERNAL_MOUNTS").map(|v| v.parse::<bool>())
            && let Ok(val) = enable_external_mounts
        {
            config.features.enable_external_mounts = val;
        }

        // Faces (People) ONNX runtime + models — operator-provided at runtime.
        if let Ok(v) = env::var("OXICLOUD_FACES_ORT_DYLIB").or_else(|_| env::var("ORT_DYLIB_PATH"))
            && !v.is_empty()
        {
            config.faces.ort_dylib = Some(PathBuf::from(v));
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_DETECTOR_MODEL")
            && !v.is_empty()
        {
            config.faces.detector_model = Some(PathBuf::from(v));
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_EMBEDDER_MODEL")
            && !v.is_empty()
        {
            config.faces.embedder_model = Some(PathBuf::from(v));
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_DET_SIZE").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.faces.det_size = val;
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_DET_THRESHOLD").map(|v| v.parse::<f32>())
            && let Ok(val) = v
        {
            config.faces.det_threshold = val;
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_NMS_THRESHOLD").map(|v| v.parse::<f32>())
            && let Ok(val) = v
        {
            config.faces.nms_threshold = val;
        }
        if let Ok(v) = env::var("OXICLOUD_FACES_INTRA_THREADS").map(|v| v.parse::<usize>())
            && let Ok(val) = v
        {
            config.faces.intra_threads = val;
        }

        // Content search (embedded Tantivy index)
        if let Ok(v) = env::var("OXICLOUD_ENABLE_CONTENT_SEARCH").map(|v| v.parse::<bool>())
            && let Ok(val) = v
        {
            config.content_search.enabled = val;
        }
        if let Ok(dir) = env::var("OXICLOUD_CONTENT_INDEX_DIR")
            && !dir.trim().is_empty()
        {
            config.content_search.index_dir = Some(PathBuf::from(dir.trim()));
        }
        if let Ok(v) = env::var("OXICLOUD_CONTENT_INDEX_FLUSH_MS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.content_search.flush_interval_ms = val;
        }
        if let Ok(v) = env::var("OXICLOUD_CONTENT_INDEX_MAX_FILE_BYTES").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.content_search.max_extract_file_bytes = val;
        }
        if let Ok(v) = env::var("OXICLOUD_CONTENT_INDEX_MAX_TEXT_BYTES").map(|v| v.parse::<usize>())
            && let Ok(val) = v
        {
            config.content_search.max_text_bytes = val;
        }

        // Search-results cache (byte-bounded)
        if let Ok(v) = env::var("OXICLOUD_SEARCH_CACHE_MAX_BYTES").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.search_cache.max_bytes = val;
        }

        // WASM plugin runtime
        if let Ok(v) = env::var("OXICLOUD_ENABLE_PLUGINS").map(|v| v.parse::<bool>())
            && let Ok(val) = v
        {
            config.plugins.enabled = val;
        }
        if let Ok(dir) = env::var("OXICLOUD_PLUGINS_DIR")
            && !dir.trim().is_empty()
        {
            config.plugins.plugins_dir = Some(PathBuf::from(dir.trim()));
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_TIMEOUT_MS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.plugins.invocation_timeout_ms = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_MAX_MEMORY_PAGES").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.plugins.max_memory_pages = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_MAX_INPUT_BYTES").map(|v| v.parse::<usize>())
            && let Ok(val) = v
        {
            config.plugins.max_input_bytes = val;
        }
        if let Ok(dir) = env::var("OXICLOUD_PLUGIN_LOG_DIR")
            && !dir.trim().is_empty()
        {
            config.plugins.log_dir = Some(PathBuf::from(dir.trim()));
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_LOG_MAX_FILE_BYTES").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.plugins.log_max_file_bytes = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_LOG_MAX_SEGMENTS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.plugins.log_max_segments = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_LOG_RETENTION_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = v
        {
            config.plugins.log_retention_days = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_LOG_TOTAL_MAX_BYTES").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.plugins.log_total_max_bytes = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_PLUGIN_MAX_CONCURRENT_INVOCATIONS").map(|v| v.parse::<usize>())
            && let Ok(val) = v
        {
            config.plugins.max_concurrent_invocations = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_LOG_QUEUE_CAPACITY").map(|v| v.parse::<usize>())
            && let Ok(val) = v
        {
            config.plugins.log_queue_capacity = val;
        }
        if let Ok(v) = env::var("OXICLOUD_PLUGIN_CACHE_IDLE_TTL_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.plugins.cache_idle_ttl_secs = val;
        }
        if let Ok(v) =
            env::var("OXICLOUD_PLUGIN_MAX_BUNDLE_DECOMPRESSED_BYTES").map(|v| v.parse::<u64>())
            && let Ok(val) = v
        {
            config.plugins.max_bundle_decompressed_bytes = val;
        }

        if let Ok(v) = env::var("OXICLOUD_EXPOSE_SYSTEM_USERS").map(|v| v.parse::<bool>())
            && let Ok(val) = v
        {
            config.features.expose_system_users = val;
        }

        // Storage limits
        if let Ok(max_upload) = env::var("OXICLOUD_MAX_UPLOAD_SIZE").map(|v| v.parse::<usize>())
            && let Ok(val) = max_upload
        {
            config.storage.max_upload_size = val;
        }
        if let Ok(chunk_max) = env::var("OXICLOUD_CHUNK_MAX_BYTES").map(|v| v.parse::<usize>())
            && let Ok(val) = chunk_max
        {
            config.storage.chunk_max_bytes = val;
        }
        if let Ok(direct_max) =
            env::var("OXICLOUD_DIRECT_PUT_MAX_BYTES").map(|v| v.parse::<usize>())
            && let Ok(val) = direct_max
        {
            config.storage.direct_put_max_bytes = val;
        }

        // Chunked-upload session root — chunked sessions accumulate disk on
        // long uploads (multi-chunk resumable transfers); sysadmins commonly
        // want them on fast/local storage (NVMe). This knob lets that be
        // expressed.
        if let Ok(dir) = env::var("OXICLOUD_CHUNK_DIR")
            && !dir.trim().is_empty()
        {
            config.storage.chunk_dir = Some(PathBuf::from(dir.trim()));
        }

        // Background storage-usage reconciliation interval
        if let Ok(secs) =
            env::var("OXICLOUD_STORAGE_USAGE_RECONCILE_SECS").map(|v| v.parse::<u64>())
            && let Ok(val) = secs
        {
            config.storage.usage_reconcile_secs = val;
        }

        // Tree-ETag dirty-queue flush cadence
        if let Ok(ms) = env::var("OXICLOUD_TREE_ETAG_FLUSH_MS").map(|v| v.parse::<u64>())
            && let Ok(val) = ms
        {
            config.storage.tree_etag_flush_ms = val;
        }

        // RFC 6578 sync-collection change-log retention
        if let Ok(days) = env::var("OXICLOUD_SYNC_LOG_RETENTION_DAYS").map(|v| v.parse::<u32>())
            && let Ok(val) = days
        {
            config.storage.sync_log_retention_days = val;
        }
        if let Ok(hours) =
            env::var("OXICLOUD_SYNC_LOG_RETENTION_SWEEP_INTERVAL_HOURS").map(|v| v.parse::<u64>())
            && let Ok(val) = hours
        {
            config.storage.sync_log_retention_sweep_interval_hours = val;
        }
        if let Ok(rows) =
            env::var("OXICLOUD_SYNC_LOG_MAX_ROWS_PER_COLLECTION").map(|v| v.parse::<u32>())
            && let Ok(val) = rows
        {
            config.storage.sync_log_max_rows_per_collection = val;
        }

        // Legacy whole-file blob re-chunk migration (startup background task)
        if let Ok(enabled) = env::var("OXICLOUD_LEGACY_RECHUNK") {
            config.storage.legacy_rechunk_enabled =
                enabled.eq_ignore_ascii_case("true") || enabled == "1";
        }

        // Default quotas for new accounts and shared drives
        let quotas = &mut config.storage.default_quotas;
        for (var, field) in [
            ("OXICLOUD_DEFAULT_USER_QUOTA_BYTES", &mut quotas.user_bytes),
            (
                "OXICLOUD_DEFAULT_ADMIN_QUOTA_BYTES",
                &mut quotas.admin_bytes,
            ),
            (
                "OXICLOUD_DEFAULT_SHARED_DRIVE_QUOTA_BYTES",
                &mut quotas.shared_drive_bytes,
            ),
        ] {
            if let Ok(raw) = env::var(var)
                && let Some(bytes) =
                    parse_quota_bytes(&raw).unwrap_or_else(|e| panic!("{var}: {e}"))
            {
                *field = bytes;
            }
        }

        // Multi-entry storage config (docs/plan/storage-multi-entry.md).
        // Parsed here so a bad config aborts boot with a clear error
        // message before any downstream service tries to use it.
        // Legacy synthesis is folded into the same call — when
        // `_ENTRIES` is unset AND legacy flat vars are present, we get
        // back a one-element vec named `default`. The flat-var block
        // below still populates the legacy `config.storage.*` fields
        // for any code path that hasn't migrated to reading from
        // `storage_entries` yet — the two live side by side until
        // slice 2 flips the boot backend to read from entries.
        config.storage_entries = parse_storage_entries().unwrap_or_else(|e| {
            panic!("Invalid storage configuration in environment: {e}");
        });
        log_storage_encryption_summary(&config.storage_entries);

        // Storage backend selection
        if let Ok(backend) = env::var("OXICLOUD_STORAGE_BACKEND") {
            match backend.to_lowercase().as_str() {
                "s3" => config.storage.backend = StorageBackendType::S3,
                "azure" => config.storage.backend = StorageBackendType::Azure,
                _ => config.storage.backend = StorageBackendType::Local,
            }
        }

        // S3-compatible storage configuration
        if config.storage.backend == StorageBackendType::S3 {
            let bucket = env::var("OXICLOUD_S3_BUCKET").unwrap_or_default();
            if bucket.is_empty() {
                tracing::warn!("OXICLOUD_STORAGE_BACKEND=s3 but OXICLOUD_S3_BUCKET is not set");
            }
            config.storage.s3 = Some(S3StorageConfig {
                endpoint_url: env::var("OXICLOUD_S3_ENDPOINT_URL").ok(),
                bucket,
                region: env::var("OXICLOUD_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
                access_key: env_or_file("OXICLOUD_S3_ACCESS_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                secret_key: env_or_file("OXICLOUD_S3_SECRET_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                force_path_style: env::var("OXICLOUD_S3_FORCE_PATH_STYLE")
                    .map(|v| v.parse::<bool>().unwrap_or(false))
                    .unwrap_or(false),
            });
        }

        // Azure Blob Storage configuration
        if config.storage.backend == StorageBackendType::Azure {
            let container = env::var("OXICLOUD_AZURE_CONTAINER").unwrap_or_default();
            if container.is_empty() {
                tracing::warn!(
                    "OXICLOUD_STORAGE_BACKEND=azure but OXICLOUD_AZURE_CONTAINER is not set"
                );
            }
            config.storage.azure = Some(AzureStorageConfig {
                account_name: env::var("OXICLOUD_AZURE_ACCOUNT_NAME").unwrap_or_default(),
                account_key: env_or_file("OXICLOUD_AZURE_ACCOUNT_KEY")
                    .unwrap_or_else(|e| panic!("{}", e))
                    .unwrap_or_default(),
                container,
                sas_token: env_or_file("OXICLOUD_AZURE_SAS_TOKEN")
                    .unwrap_or_else(|e| panic!("{}", e)),
                endpoint_url: env::var("OXICLOUD_AZURE_ENDPOINT_URL").ok(),
            });
        }

        // Blob cache configuration
        // `unwrap_or(false)` used to live here, which was harmless while the
        // default was `false` and is not now: a typo
        // (`OXICLOUD_STORAGE_CACHE_ENABLED=yes`) would silently DISABLE a
        // feature that is on by default, and the operator would see a
        // remote round-trip per blob read with nothing in the log saying
        // why. Match the let-chain the other boolean knobs use: an
        // unparseable value leaves the default alone instead of inverting
        // it.
        if let Ok(parsed) = env::var("OXICLOUD_STORAGE_CACHE_ENABLED").map(|v| v.parse::<bool>())
            && let Ok(val) = parsed
        {
            config.storage.cache.enabled = val;
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_CACHE_MAX_SIZE")
            && let Ok(bytes) = v.parse::<u64>()
        {
            config.storage.cache.max_size_bytes = bytes;
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_CACHE_PATH") {
            config.storage.cache.cache_path = Some(v);
        }

        // Encryption configuration
        if let Ok(v) = env::var("OXICLOUD_STORAGE_ENCRYPTION_ENABLED") {
            config.storage.encryption.enabled = v.parse::<bool>().unwrap_or(false);
        }
        if let Some(v) =
            env_or_file("OXICLOUD_STORAGE_ENCRYPTION_KEY").unwrap_or_else(|e| panic!("{}", e))
        {
            config.storage.encryption.key_base64 = Some(v);
        }

        // Retry configuration
        if let Ok(v) = env::var("OXICLOUD_STORAGE_RETRY_ENABLED") {
            config.storage.retry.enabled = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_RETRY_MAX_RETRIES")
            && let Ok(n) = v.parse::<u32>()
        {
            config.storage.retry.max_retries = n;
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_RETRY_INITIAL_BACKOFF_MS")
            && let Ok(n) = v.parse::<u64>()
        {
            config.storage.retry.initial_backoff_ms = n;
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_RETRY_MAX_BACKOFF_MS")
            && let Ok(n) = v.parse::<u64>()
        {
            config.storage.retry.max_backoff_ms = n;
        }
        if let Ok(v) = env::var("OXICLOUD_STORAGE_RETRY_BACKOFF_MULTIPLIER")
            && let Ok(n) = v.parse::<f64>()
        {
            config.storage.retry.backoff_multiplier = n;
        }

        // Backend call timeouts. `0` means "unbounded" for that class,
        // which is the default for writes — see `TimeoutPolicy`.
        for (var, slot) in [
            (
                "OXICLOUD_STORAGE_TIMEOUT_METADATA_MS",
                &mut config.storage.timeout.metadata,
            ),
            (
                "OXICLOUD_STORAGE_TIMEOUT_OPEN_MS",
                &mut config.storage.timeout.open,
            ),
            (
                "OXICLOUD_STORAGE_TIMEOUT_WRITE_MS",
                &mut config.storage.timeout.write,
            ),
        ] {
            if let Ok(v) = env::var(var)
                && let Ok(n) = v.parse::<u64>()
            {
                *slot = (n > 0).then(|| std::time::Duration::from_millis(n));
            }
        }

        // OIDC configuration
        if let Ok(v) = env::var("OXICLOUD_OIDC_ENABLED") {
            config.oidc.enabled = v.parse::<bool>().unwrap_or(false);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_ISSUER_URL") {
            config.oidc.issuer_url = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_CLIENT_ID") {
            config.oidc.client_id = v;
        }
        // Supports OXICLOUD_OIDC_CLIENT_SECRET or OXICLOUD_OIDC_CLIENT_SECRET_FILE (Docker Secrets style)
        match env_or_file("OXICLOUD_OIDC_CLIENT_SECRET") {
            Err(e) => panic!("{}", e),
            Ok(Some(v)) => config.oidc.client_secret = v,
            _ => {}
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_REDIRECT_URI") {
            config.oidc.redirect_uri = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_SCOPES") {
            config.oidc.scopes = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_FRONTEND_URL") {
            config.oidc.frontend_url = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_AUTO_PROVISION") {
            config.oidc.auto_provision = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_AUTO_LINK_EMAIL_MATCH") {
            config.oidc.auto_link_email_match = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_ADMIN_GROUPS") {
            config.oidc.admin_groups = v;
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN") {
            config.oidc.disable_password_login = v.parse::<bool>().unwrap_or(false);
        }
        if let Ok(v) = env::var("OXICLOUD_OIDC_PROVIDER_NAME") {
            config.oidc.provider_name = v;
        }

        // Validate OIDC config when enabled
        if config.oidc.enabled
            && (config.oidc.issuer_url.is_empty()
                || config.oidc.client_id.is_empty()
                || config.oidc.client_secret.is_empty())
        {
            tracing::error!(
                "OIDC is enabled but OXICLOUD_OIDC_ISSUER_URL, OXICLOUD_OIDC_CLIENT_ID, or OXICLOUD_OIDC_CLIENT_SECRET are not set"
            );
            config.oidc.enabled = false;
        }

        // WOPI configuration
        if let Ok(v) = env::var("OXICLOUD_WOPI_ENABLED") {
            config.wopi.enabled = v.parse::<bool>().unwrap_or(false);
        }
        if let Ok(v) = env::var("OXICLOUD_WOPI_DISCOVERY_URL") {
            config.wopi.discovery_url = v;
        }
        // Supports OXICLOUD_WOPI_SECRET or OXICLOUD_WOPI_SECRET_FILE (Docker Secrets style)
        match env_or_file("OXICLOUD_WOPI_SECRET") {
            Err(e) => panic!("{}", e),
            Ok(Some(v)) => config.wopi.secret = v,
            _ => {}
        }
        if let Ok(v) = env::var("OXICLOUD_WOPI_TOKEN_TTL_SECS")
            && let Ok(val) = v.parse::<i64>()
        {
            config.wopi.token_ttl_secs = val;
        }
        if let Ok(v) = env::var("OXICLOUD_WOPI_LOCK_TTL_SECS")
            && let Ok(val) = v.parse::<u64>()
        {
            config.wopi.lock_ttl_secs = val;
        }
        config.wopi.base_url = non_empty_url(env::var("OXICLOUD_WOPI_BASE_URL"));
        config.wopi.public_base_url = non_empty_url(env::var("OXICLOUD_WOPI_PUBLIC_BASE_URL"));

        // WOPI secret fallback: use JWT secret if WOPI secret not set
        if config.wopi.enabled && config.wopi.secret.is_empty() {
            config.wopi.secret = config.auth.jwt_secret.clone();
            tracing::info!("WOPI secret not set, falling back to JWT secret");
        }

        // Nextcloud compatibility — canonical name `OXICLOUD_ENABLE_NEXTCLOUD`
        // (feat/feature-flags) mirrors the server-wide `OXICLOUD_ENABLE_*`
        // convention. `OXICLOUD_NEXTCLOUD_ENABLED` is kept as a deprecated
        // alias so pre-feat/feature-flags configs keep working; a boot WARN
        // nudges operators to the new name. Canonical wins over alias when
        // both are set.
        let nc_enabled_legacy = env::var("OXICLOUD_NEXTCLOUD_ENABLED")
            .ok()
            .and_then(|v| v.parse::<bool>().ok());
        let nc_enabled_canonical = env::var("OXICLOUD_ENABLE_NEXTCLOUD")
            .ok()
            .and_then(|v| v.parse::<bool>().ok());
        if nc_enabled_legacy.is_some() && nc_enabled_canonical.is_none() {
            tracing::warn!(
                "OXICLOUD_NEXTCLOUD_ENABLED is deprecated — rename to OXICLOUD_ENABLE_NEXTCLOUD. \
                 The legacy name is still honoured but will be removed in a future release."
            );
        }
        if let Some(enabled) = nc_enabled_canonical.or(nc_enabled_legacy) {
            config.features.enable_nextcloud = enabled;
            // Keep NextcloudConfig.enabled mirrored so call-sites that still
            // read the nextcloud config block (there are several) see the
            // same value. Option (a) adapter — see FeaturesConfig doc.
            config.nextcloud.enabled = enabled;
        }

        // DAV protocol flags — canonical shape, no legacy alias to carry.
        if let Ok(v) = env::var("OXICLOUD_ENABLE_WEBDAV")
            && let Ok(parsed) = v.parse::<bool>()
        {
            config.features.enable_webdav = parsed;
        }
        if let Ok(v) = env::var("OXICLOUD_ENABLE_CALDAV")
            && let Ok(parsed) = v.parse::<bool>()
        {
            config.features.enable_caldav = parsed;
        }
        if let Ok(v) = env::var("OXICLOUD_ENABLE_CARDDAV")
            && let Ok(parsed) = v.parse::<bool>()
        {
            config.features.enable_carddav = parsed;
        }
        if let Ok(v) = env::var("OXICLOUD_ENABLE_CONTACTS")
            && let Ok(parsed) = v.parse::<bool>()
        {
            config.features.enable_contacts = parsed;
        }
        if let Ok(v) = env::var("OXICLOUD_ENABLE_CALENDARS")
            && let Ok(parsed) = v.parse::<bool>()
        {
            config.features.enable_calendars = parsed;
        }
        if let Ok(v) = env::var("OXICLOUD_NEXTCLOUD_INSTANCE_ID") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                config.nextcloud.instance_id = trimmed.to_string();
            }
        }
        if let Ok(v) = env::var("OXICLOUD_NEXTCLOUD_VERSION") {
            // Expected format: "28.0.4"
            let parts: Vec<&str> = v.trim().splitn(3, '.').collect();
            if parts.len() == 3
                && let (Ok(maj), Ok(min), Ok(pat)) = (
                    parts[0].parse::<u32>(),
                    parts[1].parse::<u32>(),
                    parts[2].parse::<u32>(),
                )
            {
                config.nextcloud.emulated_version = (maj, min, pat);
            }
        }

        // SMTP configuration. `HOST` empty = feature disabled — every
        // endpoint that needs email returns 503 in that state.
        if let Ok(v) = env::var("OXICLOUD_SMTP_HOST") {
            config.smtp.host = v.trim().to_string();
        }
        if let Ok(v) = env::var("OXICLOUD_SMTP_PORT")
            && let Ok(p) = v.parse::<u16>()
        {
            config.smtp.port = p;
        }
        if let Ok(v) = env::var("OXICLOUD_SMTP_USER") {
            config.smtp.user = v;
        }
        // Supports OXICLOUD_SMTP_PASS or OXICLOUD_SMTP_PASS_FILE (Docker Secrets style)
        match env_or_file("OXICLOUD_SMTP_PASS") {
            Err(e) => panic!("{}", e),
            Ok(Some(v)) => config.smtp.pass = v,
            _ => {}
        }
        if let Ok(v) = env::var("OXICLOUD_SMTP_FROM") {
            config.smtp.from = v;
        }
        if let Ok(v) = env::var("OXICLOUD_SMTP_TLS")
            && let Some(mode) = SmtpTlsMode::parse(&v)
        {
            config.smtp.tls = mode;
        }
        if let Ok(v) = env::var("OXICLOUD_SMTP_MOCK") {
            config.smtp.mock = v == "true" || v == "1";
        }

        if config.smtp.is_enabled() && config.smtp.tls == SmtpTlsMode::None {
            tracing::warn!(
                "OXICLOUD_SMTP_TLS=none — outbound mail will travel in plaintext. \
                 Use 'starttls' or 'tls' for production deployments."
            );
        }

        // Magic-link configuration
        // Legacy `OXICLOUD_MAGIC_LINK_TTL_HOURS` is preserved as a
        // deprecated alias for `OXICLOUD_MAGIC_LINK_INVITE_TTL_HOURS`.
        // Existing deployments keep working with their old env var;
        // the new explicit var wins if both are set.
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_TTL_HOURS")
            && let Ok(h) = v.parse::<u64>()
            && h > 0
        {
            tracing::warn!(
                "OXICLOUD_MAGIC_LINK_TTL_HOURS is deprecated — \
                 use OXICLOUD_MAGIC_LINK_INVITE_TTL_HOURS (invitations) \
                 and OXICLOUD_MAGIC_LINK_LOGIN_TTL_MINUTES (login-via-email)."
            );
            config.magic_link.invite_ttl_hours = h;
        }
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_INVITE_TTL_HOURS")
            && let Ok(h) = v.parse::<u64>()
            && h > 0
        {
            config.magic_link.invite_ttl_hours = h;
        }
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_LOGIN_TTL_MINUTES")
            && let Ok(m) = v.parse::<u64>()
            && m > 0
        {
            config.magic_link.login_ttl_minutes = m;
        }
        if let Ok(v) = env::var("OXICLOUD_ALLOW_EXTERNAL_USERS") {
            config.magic_link.allow_external_users = v.parse::<bool>().unwrap_or(true);
        }
        if let Ok(v) = env::var("OXICLOUD_EXTERNAL_EMAIL_DOMAINS") {
            config.magic_link.allowed_email_domains = v
                .split(',')
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect();
        }
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_INVITE_PER_CALLER_PER_HOUR")
            && let Ok(n) = v.parse::<u32>()
            && n > 0
        {
            config.magic_link.invite_per_caller_per_hour = n;
        }
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_SEND_PER_EMAIL_PER_HOUR")
            && let Ok(n) = v.parse::<u32>()
            && n > 0
        {
            config.magic_link.send_per_email_per_hour = n;
        }
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_SEND_PER_IP_PER_HOUR")
            && let Ok(n) = v.parse::<u32>()
            && n > 0
        {
            config.magic_link.send_per_ip_per_hour = n;
        }
        // Legacy alias — writes the same effect as
        // `OXICLOUD_AUTH_POLICIES=permit_magic_link_for_password_users`.
        // Warn once at boot so operators know to migrate before we drop
        // the old var. Kept indefinitely for compat, but the encouraged
        // form is the vector.
        if let Ok(v) = env::var("OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS") {
            let enabled = v == "true" || v == "1";
            config.magic_link.open_to_password_users = enabled;
            if enabled
                && !config
                    .auth
                    .auth_policies
                    .contains(&AuthPolicy::PermitMagicLinkForPasswordUsers)
            {
                config
                    .auth
                    .auth_policies
                    .push(AuthPolicy::PermitMagicLinkForPasswordUsers);
            }
            eprintln!(
                "⚠️  OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS is deprecated. \
                 Use `OXICLOUD_AUTH_POLICIES=permit_magic_link_for_password_users` instead."
            );
        }
        if let Ok(v) = env::var("OXICLOUD_NOTIFY_INTERNAL_USERS_ON_SHARE") {
            config.magic_link.notify_internal_users_on_share = v == "true" || v == "1";
        }

        if let Ok(v) = env::var("OXICLOUD_DEFAULT_LOCALE") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                config.i18n.default_locale = trimmed.to_string();
            }
        }

        // OPAQUE aPAKE — env-driven substrate wired via its own loader so the
        // AppConfig::from_env body doesn't have to know the internals of the
        // new mode enum / KSF param triple. See `OpaqueConfig::from_env`.
        config.opaque = OpaqueConfig::from_env();

        // Auto-populate the auth-method allowlist when the operator
        // didn't set `OXICLOUD_AUTH_METHODS` at all (the default
        // state is `vec![]`; a user-set empty string is a boot
        // panic above, so this branch only fires on "env unset").
        // The inferred set reflects what the deployment can
        // actually serve, so `is_*_login_allowed()` + the
        // `/api/config.auth.*.enabled` surface agree with the
        // real wiring without an "empty = permissive" escape
        // hatch anywhere downstream.
        //
        //   * password      — always; the baseline self-service method.
        //   * magic_link    — when SMTP is wired (same invariant the
        //                     boot panic in main.rs enforces for the
        //                     explicit case).
        //   * oidc          — when `OXICLOUD_OIDC_ENABLED=true`
        //                     (post-DI `oidc_enabled()` on the service
        //                     may still disagree if admin-settings DB
        //                     disables it; the main.rs post-DI panic
        //                     catches `AUTH_METHODS=oidc` + no
        //                     effective provider either way).
        if config.auth.allowed_auth_methods.is_empty() {
            config.auth.allowed_auth_methods.push(AuthMethod::Password);
            if config.smtp.is_enabled() {
                config.auth.allowed_auth_methods.push(AuthMethod::MagicLink);
            }
            if config.oidc.enabled {
                config.auth.allowed_auth_methods.push(AuthMethod::Oidc);
            }
        }

        // NextCloud enable-flag adapter — keep the two sources of truth in
        // sync. The flag now canonically lives on
        // `features.enable_nextcloud` (feat/feature-flags, matching the
        // other `OXICLOUD_ENABLE_*` env names), but several readers still
        // consult `nextcloud.enabled`. Also, config files that set
        // `[nextcloud] enabled = true` need to flip `features.enable_nextcloud`
        // so `/api/config.features.nextcloud` reflects it. Logical OR of
        // both sources is the safest join — any `true` wins — because the
        // feature is opt-in: an operator who flipped it on somewhere means
        // it on. Removed after the next-major cleanup when the adapter is
        // dropped alongside the legacy env var.
        let nc_on = config.features.enable_nextcloud || config.nextcloud.enabled;
        config.features.enable_nextcloud = nc_on;
        config.nextcloud.enabled = nc_on;

        config
    }

    pub fn with_features(mut self, features: FeaturesConfig) -> Self {
        self.features = features;
        self
    }

    /// Build the public base URL for generating share links and other external URLs.
    ///
    /// Priority:
    /// 1. `OXICLOUD_BASE_URL` env var (used as-is)
    /// 2. If `server_host` already contains a scheme (`http://` or `https://`),
    ///    treat it as a full origin and do **not** prepend a scheme or append a port.
    /// 3. Otherwise, fall back to `http://{server_host}:{server_port}`.
    pub fn base_url(&self) -> String {
        if let Ok(explicit) = std::env::var("OXICLOUD_BASE_URL") {
            return explicit.trim_end_matches('/').to_string();
        }

        let host = self.server_host.trim_end_matches('/');

        if host.starts_with("http://") || host.starts_with("https://") {
            // The user already provided a full origin — use it directly.
            format!("{}{}", host, self.base_path)
        } else {
            format!("http://{}:{}{}", host, self.server_port, self.base_path)
        }
    }

    /// Prefix a root-relative path with the configured [`Self::base_path`].
    ///
    /// `path` must start with `/`. With no base path configured this is
    /// the identity, so call sites never special-case the root deployment.
    pub fn prefixed_path(&self, path: &str) -> String {
        debug_assert!(
            path.starts_with('/'),
            "prefixed_path expects a root-relative path, got {path:?}"
        );
        if self.base_path.is_empty() {
            path.to_string()
        } else {
            format!("{}{}", self.base_path, path)
        }
    }
}

/// Memoised `OXICLOUD_BASE_PATH` for call sites without an `AppConfig`
/// handle (pure DAV href builders, cookie helpers). Same one-time env
/// read shape as the cookie `Secure` flag. `""` at the root.
pub fn server_base_path() -> &'static str {
    static BASE_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE_PATH.get_or_init(|| {
        std::env::var("OXICLOUD_BASE_PATH")
            .map(|raw| parse_base_path(&raw))
            .unwrap_or_default()
    })
}

/// Normalize and validate an `OXICLOUD_BASE_PATH` value.
///
/// An empty value or `/` (common .env shapes for "no prefix") maps to the
/// empty string — served at the origin root. Anything else must be an
/// absolute, already-normalized path such as `/oxicloud` or `/cloud/oxi`.
/// Trailing slashes are stripped so the result can be glued directly in
/// front of root-relative paths (`{base}/api/...`).
///
/// Panics on malformed input (missing leading `/`, whitespace, empty /
/// `.` / `..` segments) — see the call site in [`AppConfig::from_env`]
/// for why this is fail-fast instead of warn-and-continue.
pub fn parse_base_path(raw: &str) -> String {
    let stripped = raw.trim().trim_end_matches('/');
    if stripped.is_empty() {
        return String::new();
    }
    assert!(
        stripped.starts_with('/'),
        "OXICLOUD_BASE_PATH must start with '/': got {raw:?}"
    );
    assert!(
        !stripped.contains(char::is_whitespace),
        "OXICLOUD_BASE_PATH must not contain whitespace: got {raw:?}"
    );
    for segment in stripped[1..].split('/') {
        assert!(
            !segment.is_empty() && segment != "." && segment != "..",
            "OXICLOUD_BASE_PATH must be a normalized absolute path \
             (no empty, '.' or '..' segments): got {raw:?}"
        );
    }
    stripped.to_string()
}

/// Gets a default global configuration
pub fn default_config() -> AppConfig {
    AppConfig::default()
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_SCHEDULED_JOBS, parse_scheduled_jobs_with_overrides,
        parse_startup_jobs_with_overrides,
    };

    /// **The pin this change exists for.**
    ///
    /// Naming ONE job must not silently unschedule the others.
    /// `consistency_batch` registers with `interval: None`, so its 168h
    /// cadence comes only from `DEFAULT_SCHEDULED_JOBS` — under the previous
    /// replace semantics, an operator adding `geoip_update=72h` stopped
    /// consistency detection, which is how corruption is found. Enabling a
    /// cosmetic geolocation refresh must never disable that.
    #[test]
    fn overriding_one_job_keeps_the_other_defaults() {
        let jobs = parse_scheduled_jobs_with_overrides("geoip_update=72h");

        let consistency = jobs
            .iter()
            .find(|j| j.name == "consistency_batch")
            .expect("the default must survive an unrelated entry");
        assert_eq!(
            consistency.interval,
            Some(std::time::Duration::from_secs(168 * 3600)),
            "and keep its cadence, not merely appear"
        );

        let geoip = jobs
            .iter()
            .find(|j| j.name == "geoip_update")
            .expect("the operator's entry must be applied");
        assert_eq!(
            geoip.interval,
            Some(std::time::Duration::from_secs(72 * 3600))
        );
    }

    /// An operator's entry WINS over a default of the same name, rather than
    /// colliding with it. Overriding is the point; only two entries in the
    /// same value are a duplicate, and that still panics.
    #[test]
    fn an_operator_entry_overrides_the_default_for_that_job() {
        let jobs = parse_scheduled_jobs_with_overrides("consistency_batch=24h");
        let matches: Vec<_> = jobs
            .iter()
            .filter(|j| j.name == "consistency_batch")
            .collect();

        assert_eq!(matches.len(), 1, "override, not two cadences for one job");
        assert_eq!(
            matches[0].interval,
            Some(std::time::Duration::from_secs(24 * 3600))
        );
    }

    /// `off` disables a default WITHOUT having to name every other job —
    /// which is the whole reason override semantics need an explicit
    /// disable rather than relying on omission.
    #[test]
    fn off_disables_a_default_without_naming_the_rest() {
        let jobs = parse_scheduled_jobs_with_overrides("consistency_batch=off");
        let consistency = jobs
            .iter()
            .find(|j| j.name == "consistency_batch")
            .expect("still declared, so the registry is told to unschedule it");
        assert_eq!(
            consistency.interval, None,
            "`off` means no cadence, not a cadence of zero"
        );
    }

    /// The EMPTY string stays the full reset.
    ///
    /// Kept from the previous semantics on purpose: override needs a way to
    /// say "ignore the release's opinion entirely", and an operator who
    /// already wrote `OXICLOUD_JOBS_SCHEDULED=` to silence every job must
    /// keep getting silence — otherwise this change would turn their
    /// deliberate off into an on.
    #[test]
    fn the_empty_value_is_still_a_full_reset() {
        assert!(parse_scheduled_jobs_with_overrides("").is_empty());
        assert!(parse_scheduled_jobs_with_overrides("   ").is_empty());
    }

    /// **The same pin, for the other half of job configuration.**
    ///
    /// `DEFAULT_STARTUP_JOBS` names four jobs — three `?repair=true`
    /// imports and `backend_rechunk`. Under replace semantics, an operator
    /// adding one entry stopped all four at boot, and the compose snippet
    /// documented for the geolocation job did exactly that.
    #[test]
    fn a_startup_entry_keeps_the_other_defaults() {
        let jobs = parse_startup_jobs_with_overrides("geoip_update");
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();

        for expected in [
            "thumb_derived_import",
            "thumb_attached_import",
            "transcode_import",
            "backend_rechunk",
        ] {
            assert!(
                names.contains(&expected),
                "`{expected}` must survive an unrelated entry, found {names:?}"
            );
        }
        assert!(names.contains(&"geoip_update"));
    }

    /// An entry for a default's own name replaces its PARAMS, which is how
    /// `?repair=true` is turned off without losing the job itself.
    #[test]
    fn a_startup_entry_overrides_the_params_of_a_default() {
        let jobs = parse_startup_jobs_with_overrides("thumb_derived_import");
        let matches: Vec<_> = jobs
            .iter()
            .filter(|j| j.name == "thumb_derived_import")
            .collect();

        assert_eq!(matches.len(), 1, "override, not two runs of one job");
        assert!(
            matches[0].raw_params.is_empty(),
            "the default's `?repair=true` must be replaced, not merged: {:?}",
            matches[0].raw_params
        );
    }

    /// `name=off` removes ONE default from the boot list.
    ///
    /// The gap this closes: override replaces a default's params but still
    /// runs it, so before this an operator could not disable a single
    /// startup job — only all four, via the empty value. Asked for by Ed
    /// once the override change made it reachable.
    #[test]
    fn a_startup_off_entry_removes_just_that_default() {
        let jobs = parse_startup_jobs_with_overrides("transcode_import=off");
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();

        assert!(
            !names.contains(&"transcode_import"),
            "`=off` must drop it from the boot list, found {names:?}"
        );
        for kept in [
            "thumb_derived_import",
            "thumb_attached_import",
            "backend_rechunk",
        ] {
            assert!(
                names.contains(&kept),
                "`{kept}` must survive disabling a sibling, found {names:?}"
            );
        }
    }

    /// `=off` and a normal entry compose in one value, which is the shape
    /// an operator actually writes: add the job I want, drop the one I do
    /// not, keep everything else.
    #[test]
    fn a_startup_off_entry_composes_with_an_added_one() {
        let jobs = parse_startup_jobs_with_overrides("geoip_update,transcode_import=off");
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();

        assert!(names.contains(&"geoip_update"), "{names:?}");
        assert!(!names.contains(&"transcode_import"), "{names:?}");
        assert!(names.contains(&"thumb_derived_import"), "{names:?}");
        assert_eq!(
            names.len(),
            4,
            "three defaults plus the added one: {names:?}"
        );
    }

    /// Empty stays the explicit opt-out, as it was before.
    #[test]
    fn the_empty_startup_value_is_still_a_full_opt_out() {
        assert!(parse_startup_jobs_with_overrides("").is_empty());
        assert!(parse_startup_jobs_with_overrides("  ").is_empty());
    }

    /// Unset is handled by the caller, not here — this pins that the
    /// default string itself still parses to a scheduled job, since every
    /// assertion above rests on it.
    #[test]
    fn the_default_string_schedules_consistency_batch() {
        let jobs = super::parse_scheduled_jobs(DEFAULT_SCHEDULED_JOBS);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "consistency_batch");
        assert!(jobs[0].interval.is_some());
    }

    use super::*;

    /// Optional URL knobs: unset and empty both mean "derive", a trailing
    /// slash is trimmed so callers can glue paths on directly.
    #[test]
    fn non_empty_url_normalizes_optional_urls() {
        assert_eq!(non_empty_url(Err(env::VarError::NotPresent)), None);
        assert_eq!(non_empty_url(Ok(String::new())), None);
        assert_eq!(non_empty_url(Ok("/".to_string())), None);
        assert_eq!(
            non_empty_url(Ok("http://oxicloud:8086/".to_string())),
            Some("http://oxicloud:8086".to_string())
        );
    }

    #[test]
    fn quota_knobs_accept_byte_counts_and_reject_the_rest() {
        assert_eq!(parse_quota_bytes("5368709120"), Ok(Some(5_368_709_120)));
        assert_eq!(parse_quota_bytes(" 42 "), Ok(Some(42)));
        assert_eq!(parse_quota_bytes("0"), Ok(Some(0)));
        assert_eq!(parse_quota_bytes(""), Ok(None));
        assert_eq!(parse_quota_bytes("  "), Ok(None));
        assert!(parse_quota_bytes("-1").is_err());
        assert!(parse_quota_bytes("5GB").is_err());
    }

    #[test]
    fn disk_quota_cap_applies_only_to_local_only_storage() {
        let entry = |backend| NamedStorageEntry {
            name: "e".to_string(),
            backend,
            root_dir: None,
            s3: None,
            azure: None,
            encryption: None,
        };
        let mut config = AppConfig::default();
        assert!(config.blob_storage_is_local_only());

        config.storage_entries = vec![entry(StorageBackendType::Local)];
        assert!(config.blob_storage_is_local_only());

        config.storage_entries.push(entry(StorageBackendType::S3));
        assert!(!config.blob_storage_is_local_only());

        config.storage_entries.clear();
        config.storage.backend = StorageBackendType::Azure;
        assert!(!config.blob_storage_is_local_only());
    }

    #[test]
    fn notify_emails_split_on_commas_and_tolerate_spacing() {
        assert_eq!(
            parse_notify_emails(" ops@example.com , backup@example.org ,"),
            Ok(vec![
                "ops@example.com".to_string(),
                "backup@example.org".to_string()
            ])
        );
    }

    #[test]
    fn an_unset_or_empty_recipient_list_disables_the_channel() {
        assert_eq!(parse_notify_emails(""), Ok(vec![]));
        assert_eq!(parse_notify_emails("  , "), Ok(vec![]));
    }

    /// A typo'd entry must not silently reduce the list to the addresses
    /// that happened to parse — a channel delivering to one of two people
    /// is one an operator believes in more than it deserves.
    #[test]
    fn a_malformed_address_is_rejected_and_named() {
        for bad in ["ops", "ops@.com", "@example.com", "a b@c.d", "a@b@c"] {
            let Err(err) = parse_notify_emails(bad) else {
                panic!("accepted `{bad}` as an email address");
            };
            assert!(err.contains(bad), "unhelpful message: {err}");
        }
        // And one bad entry rejects the whole list, rather than the good
        // ones going through.
        assert!(parse_notify_emails("ops@example.com,nope").is_err());
    }

    /// A self-hosted box relaying locally has no dot in its domain, and
    /// `root@localhost` is the operator's real address there.
    #[test]
    fn a_dotless_domain_is_a_valid_local_recipient() {
        assert_eq!(
            parse_notify_emails("root@localhost"),
            Ok(vec!["root@localhost".to_string()])
        );
    }

    /// The default must be silent: mail alerting is opt-in through an
    /// explicit recipient, never implied by SMTP being configured.
    #[test]
    fn mail_alerting_is_off_by_default() {
        assert!(JobsNotifyConfig::default().email_to.is_empty());
    }

    /// A thread count is an operator override: it must parse and be
    /// positive, or the CPU-derived default applies.
    #[test]
    fn thread_counts_reject_unparseable_and_zero() {
        assert_eq!(parse_thread_count(None), None);
        assert_eq!(parse_thread_count(Some(String::new())), None);
        assert_eq!(parse_thread_count(Some("auto".to_string())), None);
        assert_eq!(parse_thread_count(Some("0".to_string())), None);
        assert_eq!(parse_thread_count(Some("4".to_string())), Some(4));
        assert_eq!(AppConfig::default().runtime, RuntimeConfig::default());
    }

    /// The knobs moved from ad-hoc `env::var` reads in di.rs keep the
    /// exact defaults those reads had.
    #[test]
    fn video_thumbnail_defaults_match_previous_inline_literals() {
        let v = VideoThumbnailConfig::default();
        assert_eq!(v.ffmpeg_path, "ffmpeg");
        assert_eq!(v.concurrency, None);
        assert_eq!(v.timeout_secs, 30);
        assert_eq!(v.max_mb, 2048);
        let c = AppConfig::default();
        assert!(!c.reuse_port);
        assert!(!c.smtp.mock);
        assert_eq!(c.auth.authz_engine, None);
        assert_eq!(c.wopi.base_url, None);
        assert_eq!(c.wopi.public_base_url, None);
    }

    /// Empty and `/` are the two common .env shapes for "no prefix"
    /// (bare `OXICLOUD_BASE_PATH=` and an explicit root). Both must map
    /// to the empty string so `{base}{path}` gluing yields unprefixed
    /// paths byte-identical to the pre-knob behaviour.
    #[test]
    fn base_path_empty_and_root_mean_no_prefix() {
        assert_eq!(parse_base_path(""), "");
        assert_eq!(parse_base_path("  "), "");
        assert_eq!(parse_base_path("/"), "");
        assert_eq!(parse_base_path("///"), "");
    }

    #[test]
    fn base_path_strips_trailing_slash_and_keeps_nested_prefixes() {
        assert_eq!(parse_base_path("/oxicloud"), "/oxicloud");
        assert_eq!(parse_base_path("/oxicloud/"), "/oxicloud");
        assert_eq!(parse_base_path(" /oxicloud "), "/oxicloud");
        assert_eq!(parse_base_path("/cloud/oxi"), "/cloud/oxi");
    }

    #[test]
    #[should_panic(expected = "must start with '/'")]
    fn base_path_rejects_missing_leading_slash() {
        parse_base_path("oxicloud");
    }

    #[test]
    #[should_panic(expected = "no empty, '.' or '..' segments")]
    fn base_path_rejects_dot_segments() {
        parse_base_path("/cloud/../oxicloud");
    }

    #[test]
    #[should_panic(expected = "no empty, '.' or '..' segments")]
    fn base_path_rejects_empty_segments() {
        parse_base_path("/cloud//oxicloud");
    }

    #[test]
    fn prefixed_path_is_identity_without_a_base_path() {
        let config = AppConfig::default();
        assert_eq!(config.prefixed_path("/login"), "/login");
    }

    #[test]
    fn prefixed_path_glues_the_base_path_in_front() {
        let config = AppConfig {
            base_path: "/oxicloud".to_string(),
            ..AppConfig::default()
        };
        assert_eq!(config.prefixed_path("/login"), "/oxicloud/login");
        assert_eq!(config.prefixed_path("/api/auth"), "/oxicloud/api/auth");
    }

    /// The derived (no `OXICLOUD_BASE_URL`) public URL must carry the
    /// base path, or share links and OIDC callbacks generated from it
    /// would point at the origin root behind a prefixed proxy.
    #[test]
    fn derived_base_url_includes_the_base_path() {
        let config = AppConfig {
            base_path: "/oxicloud".to_string(),
            ..AppConfig::default()
        };
        // Only meaningful when OXICLOUD_BASE_URL is unset; the explicit
        // var (checked first in base_url) is documented to already
        // include the prefix. Avoid env mutation in tests — skip if set.
        if std::env::var("OXICLOUD_BASE_URL").is_err() {
            assert_eq!(config.base_url(), "http://127.0.0.1:8086/oxicloud");
        }
    }

    /// The per-caller limits moved from hardcoded literals in `di.rs` into
    /// config. The whole point was to add a knob, NOT to change behaviour
    /// for anyone who does not turn it — so the defaults must still be the
    /// values that were compiled in before.
    ///
    /// Worth pinning because the failure is silent and asymmetric: too low
    /// and real users get 429s on file listings, too high and the
    /// `access_grants` visibility query loses the guard that stops an
    /// attacker exhausting it with random UUIDs.
    #[test]
    fn per_caller_rate_limit_defaults_match_the_previous_literals() {
        let rl = RateLimitConfig::default();
        assert_eq!(rl.user_profile_max_requests, 60);
        assert_eq!(rl.user_profile_window_secs, 60);
        assert_eq!(rl.delta_upload_max_requests, 240);
        assert_eq!(rl.delta_upload_window_secs, 60);
    }

    /// Helper: the raw value for `key`, or `None`.
    fn raw<'a>(job: &'a StartupJob, key: &str) -> Option<&'a str> {
        job.raw_params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn startup_job_parses_name_and_params() {
        let jobs = parse_startup_jobs(
            "thumb_derived_import?repair=true, thumb_attached_import ,blobs_consistency?deep=true&force=false",
        );
        assert_eq!(jobs.len(), 3);

        assert_eq!(jobs[0].name, "thumb_derived_import");
        assert_eq!(raw(&jobs[0], "repair"), Some("true"));

        // Bare name → no params at all, so every declared default
        // applies. Naming a migration job without `repair` imports and
        // stops, which is the discovery-only run.
        assert_eq!(jobs[1].name, "thumb_attached_import");
        assert!(jobs[1].raw_params.is_empty());

        assert_eq!(raw(&jobs[2], "deep"), Some("true"));
        assert_eq!(raw(&jobs[2], "force"), Some("false"));
    }

    #[test]
    fn startup_job_accepts_storage_scope() {
        let jobs = parse_startup_jobs("backend_consistency?storage=s3_prod&deep=true");
        assert_eq!(raw(&jobs[0], "storage"), Some("s3_prod"));
        assert_eq!(raw(&jobs[0], "deep"), Some("true"));
    }

    #[test]
    fn startup_jobs_empty_value_is_the_opt_out() {
        assert!(parse_startup_jobs("").is_empty());
        assert!(parse_startup_jobs("  , ,").is_empty());
    }

    #[test]
    fn scheduled_jobs_parses_units_and_params() {
        let jobs = parse_scheduled_jobs(
            "blobs_consistency=24h,backend_consistency=7d?deep=true,backend_reclaim=30s",
        );
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].interval, Some(Duration::from_secs(86_400)));
        assert_eq!(jobs[1].interval, Some(Duration::from_secs(604_800)));
        assert_eq!(jobs[1].raw_params, vec![("deep".into(), "true".into())]);
        assert_eq!(jobs[2].interval, Some(Duration::from_secs(30)));
    }

    /// `off` un-schedules without un-registering: the job keeps its row
    /// in the panel and its Run button. "Not on a timer" and "not
    /// available" are different things.
    #[test]
    fn scheduled_jobs_off_means_on_demand_not_disabled() {
        let jobs = parse_scheduled_jobs("consistency_batch=off,blobs_consistency=0");
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|j| j.interval.is_none()));
    }

    /// The refusal this parser exists for. A scheduled repair deletes on
    /// a cadence with nobody consenting after the first time, and the
    /// error has to point at the spelling that IS allowed — otherwise an
    /// operator just removes the flag and believes repairs are running.
    #[test]
    #[should_panic(expected = "OXICLOUD_JOBS_STARTUP")]
    fn scheduled_jobs_refuses_a_scheduled_repair() {
        parse_scheduled_jobs("blobs_consistency=24h?repair=true");
    }

    /// One job, one run row (`one_active_run_per_job`), one cursor — so
    /// two cadences for one name would share them, and a paused deep run
    /// would be continued by the next shallow tick.
    #[test]
    #[should_panic(expected = "twice")]
    fn scheduled_jobs_refuses_a_duplicate_job() {
        parse_scheduled_jobs("backend_consistency=24h,backend_consistency=720h?deep=true");
    }

    /// Zero would never stop firing. Someone typing it means "disabled",
    /// which has its own spelling.
    #[test]
    #[should_panic(expected = "use `off`")]
    fn scheduled_jobs_refuses_a_zero_interval() {
        parse_scheduled_jobs("blobs_consistency=0h");
    }

    #[test]
    #[should_panic(expected = "must end in s, m, h or d")]
    fn scheduled_jobs_refuses_a_unitless_interval() {
        parse_scheduled_jobs("blobs_consistency=24");
    }

    #[test]
    #[should_panic(expected = "not name=interval")]
    fn scheduled_jobs_refuses_an_entry_without_an_interval() {
        parse_scheduled_jobs("blobs_consistency");
    }

    /// The shipped default: one weekly entry that fans out to every
    /// detector. Pinned because it is the line that decides whether an
    /// upgraded instance starts walking an S3 bucket, and whoever changes
    /// the cadence should have to change a test that says so.
    #[test]
    fn default_scheduled_jobs_sweeps_everything_weekly() {
        let jobs = AppConfig::default().scheduled_jobs;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "consistency_batch");
        assert_eq!(jobs[0].interval, Some(Duration::from_secs(7 * 86_400)));
        assert!(
            jobs[0].raw_params.is_empty(),
            "a scheduled sweep runs on declared defaults — discovery-only, not deep"
        );
    }

    /// The recipe an operator who does not want the bucket walk types.
    /// It is the configuration issue #774 asks for, so it must stay
    /// expressible in one line.
    #[test]
    fn the_db_only_recipe_is_one_line() {
        let jobs = parse_scheduled_jobs(
            "consistency_batch=off,blobs_consistency=24h,satellites_consistency=24h",
        );
        assert!(jobs[0].interval.is_none());
        assert_eq!(jobs[1].interval, Some(Duration::from_secs(86_400)));
        assert_eq!(jobs[2].interval, Some(Duration::from_secs(86_400)));
    }

    /// Both migration jobs drain themselves out of the box, deletion
    /// included. Pinned rather than left implicit because this is a
    /// destructive default: it deletes on first boot after an upgrade,
    /// everywhere, with no operator action. Whoever changes this line
    /// should have to change a test that says so.
    ///
    /// What keeps it safe is the readback in `verify_and_unlink` — import,
    /// read the blob back through the normal stack, and only then unlink.
    /// That matters most for `thumb_attached_import`, whose bytes are
    /// user-uploaded and have no render path to rebuild them.
    #[test]
    fn default_startup_jobs_drain_both_thumbnail_tiers() {
        let jobs = AppConfig::default().startup_jobs;
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "thumb_derived_import",
                "thumb_attached_import",
                "transcode_import",
                // Replaces the background task once spawned at boot behind
                // OXICLOUD_LEGACY_RECHUNK. Omitting it here would silently stop
                // a migration that previously ran on every start.
                "backend_rechunk"
            ]
        );
        // `repair` on the three imports, and deliberately NOT on the re-chunk:
        // converting is the whole job, so it has no discovery-only half to opt
        // out of, and passing an unknown flag is fatal at boot.
        assert!(
            jobs.iter()
                .filter(|j| j.name != "backend_rechunk")
                .all(|j| raw(j, "repair") == Some("true"))
        );
        assert!(
            jobs.iter()
                .find(|j| j.name == "backend_rechunk")
                .is_some_and(|j| raw(j, "repair").is_none())
        );
        assert!(
            jobs.iter()
                .all(|j| raw(j, "deep").is_none() && raw(j, "force").is_none())
        );
    }

    /// A misspelled or non-boolean parameter must still be fatal at boot
    /// — silently ignoring `repare=true` leaves the job in discovery-only
    /// mode while the operator believes the tier is draining, a failure
    /// that surfaces months later as "the migration never finished" with
    /// nothing pointing at the config line.
    ///
    /// **That check moved rather than went away.** It now runs in
    /// `di.rs`, against the job's declared parameters, because only there
    /// is the registry built — which also means the error names the
    /// job's REAL parameters instead of a hardcoded list. Parsing here
    /// deliberately accepts any `key=value`; see
    /// `JobRunArgs::from_declared` and its tests for the rejection.
    #[test]
    fn startup_job_defers_parameter_validation_to_dispatch() {
        let jobs = parse_startup_jobs("thumb_derived_import?repare=true");
        assert_eq!(raw(&jobs[0], "repare"), Some("true"));
    }

    #[test]
    #[should_panic(expected = "not key=value")]
    fn startup_job_rejects_a_valueless_flag() {
        parse_startup_jobs("thumb_derived_import?repair");
    }

    #[test]
    #[should_panic(expected = "empty job name")]
    fn startup_job_rejects_flags_with_no_job() {
        parse_startup_jobs("?repair=true");
    }

    #[test]
    fn empty_allowlist_accepts_any_email() {
        let cfg = MagicLinkConfig::default();
        assert!(cfg.allowed_email_domains.is_empty());
        assert!(cfg.is_email_allowed("alice@example.com"));
        assert!(cfg.is_email_allowed("bob@whatever.io"));
    }

    #[test]
    fn allowlist_matches_case_insensitively() {
        let cfg = MagicLinkConfig {
            allowed_email_domains: vec!["partner-a.com".to_string(), "partner-b.io".to_string()],
            ..MagicLinkConfig::default()
        };
        assert!(cfg.is_email_allowed("alice@partner-a.com"));
        // Uppercase domain in the email — must still match.
        assert!(cfg.is_email_allowed("alice@PARTNER-A.COM"));
        assert!(cfg.is_email_allowed("eve@partner-b.io"));
        // Unlisted domain — rejected.
        assert!(!cfg.is_email_allowed("mallory@other.com"));
    }

    #[test]
    fn allowlist_does_not_match_subdomains_implicitly() {
        let cfg = MagicLinkConfig {
            allowed_email_domains: vec!["partner.com".to_string()],
            ..MagicLinkConfig::default()
        };
        assert!(cfg.is_email_allowed("alice@partner.com"));
        // Subdomain must be listed explicitly — exact match only.
        assert!(!cfg.is_email_allowed("alice@eng.partner.com"));
        // Suffix match is not enough — different domain.
        assert!(!cfg.is_email_allowed("alice@evilpartner.com"));
    }

    #[test]
    fn malformed_email_fails_closed() {
        let cfg = MagicLinkConfig {
            allowed_email_domains: vec!["partner.com".to_string()],
            ..MagicLinkConfig::default()
        };
        // No `@` — rejected even though allowlist is set.
        assert!(!cfg.is_email_allowed("not-an-email"));
        assert!(!cfg.is_email_allowed(""));
    }

    // ── Multi-entry storage config parser tests
    //
    // These tests mutate process env. Cargo runs tests in parallel by
    // default, so a shared Mutex serialises the env-touching sections.
    // Every test acquires the guard, wipes the entire storage-related
    // env surface, applies its own fixture, calls parse_storage_entries,
    // and drops out. State is scrubbed by the pre-test wipe rather than
    // any post-test cleanup — safer against a panic mid-test.
    mod storage_entry_parser {
        use super::*;
        // Shared: other modules' tests set storage `_FILE` vars this parser reads.
        use crate::common::config::ENV_TEST_LOCK as ENV_GUARD;

        /// Every env var the parser reads. Wiped before each test so
        /// leftover state from another test (or from the developer's
        /// shell) can't influence the result.
        const ALL_PARSER_VARS: &[&str] = &[
            "OXICLOUD_STORAGE_ENTRIES",
            "OXICLOUD_STORAGE_PATH",
            // Legacy flat vars
            "OXICLOUD_STORAGE_BACKEND",
            "OXICLOUD_S3_ENDPOINT_URL",
            "OXICLOUD_S3_BUCKET",
            "OXICLOUD_S3_REGION",
            "OXICLOUD_S3_ACCESS_KEY",
            "OXICLOUD_S3_SECRET_KEY",
            "OXICLOUD_S3_FORCE_PATH_STYLE",
            "OXICLOUD_AZURE_ACCOUNT_NAME",
            "OXICLOUD_AZURE_ACCOUNT_KEY",
            "OXICLOUD_AZURE_CONTAINER",
            "OXICLOUD_AZURE_SAS_TOKEN",
            "OXICLOUD_AZURE_ENDPOINT_URL",
            "OXICLOUD_STORAGE_ENCRYPTION_ENABLED",
            "OXICLOUD_STORAGE_ENCRYPTION_KEY",
            // Common per-entry vars used in these tests
            "OXICLOUD_STORAGE_local_main_BACKEND",
            "OXICLOUD_STORAGE_local_main_ROOT_DIR",
            "OXICLOUD_STORAGE_local_main_ENCRYPTION_KEY",
            "OXICLOUD_STORAGE_s3_prod_BACKEND",
            "OXICLOUD_STORAGE_s3_prod_S3_BUCKET",
            "OXICLOUD_STORAGE_s3_prod_S3_ENDPOINT_URL",
            "OXICLOUD_STORAGE_s3_prod_S3_REGION",
            "OXICLOUD_STORAGE_s3_prod_S3_ACCESS_KEY",
            "OXICLOUD_STORAGE_s3_prod_S3_SECRET_KEY",
            "OXICLOUD_STORAGE_s3_prod_S3_SECRET_KEY_FILE",
            "OXICLOUD_STORAGE_s3_prod_S3_FORCE_PATH_STYLE",
            "OXICLOUD_STORAGE_s3_prod_ENCRYPTION_KEY",
            "OXICLOUD_STORAGE_foo_BACKEND",
            "OXICLOUD_STORAGE_bar_BACKEND",
            "OXICLOUD_STORAGE_bar_S3_BUCKET",
        ];

        fn wipe_env() {
            for k in ALL_PARSER_VARS.iter().chain(LEGACY_STORAGE_BACKEND_VARS) {
                // SAFETY: the ENV_GUARD mutex serialises all env
                // mutation inside this module; the outer test harness
                // makes no other calls to `set_var`/`remove_var` from
                // concurrent threads for these keys.
                unsafe { env::remove_var(k) };
            }
        }

        fn set(k: &str, v: &str) {
            unsafe { env::set_var(k, v) };
        }

        /// Base64 of 32 zero bytes — a syntactically-valid AES-256 key.
        const VALID_KEY_B64: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

        // ── Cell (No, No) — no entries, no legacy vars

        #[test]
        fn empty_no_legacy_returns_empty_vec() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            assert_eq!(parse_storage_entries().unwrap(), vec![]);
        }

        // ── Cell (No, Yes) — legacy synthesis

        #[test]
        fn legacy_local_synthesizes_default_entry() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_BACKEND", "local");
            set("OXICLOUD_STORAGE_PATH", "/data");
            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "default");
            assert_eq!(entries[0].backend, StorageBackendType::Local);
            assert_eq!(entries[0].root_dir.as_deref(), Some("/data"));
            assert!(entries[0].s3.is_none());
            assert!(entries[0].encryption.is_none());
        }

        #[test]
        fn legacy_s3_synthesizes_default_entry() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_BACKEND", "s3");
            set("OXICLOUD_S3_BUCKET", "my-bucket");
            set("OXICLOUD_S3_REGION", "eu-west-1");
            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "default");
            assert_eq!(entries[0].backend, StorageBackendType::S3);
            let s3 = entries[0].s3.as_ref().unwrap();
            assert_eq!(s3.bucket, "my-bucket");
            assert_eq!(s3.region, "eu-west-1");
        }

        #[test]
        fn legacy_encryption_key_carries_into_synthesized_default() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            // Only encryption var set — counts as legacy present, so
            // synthesis fires. Backend defaults to Local.
            set("OXICLOUD_STORAGE_ENCRYPTION_KEY", VALID_KEY_B64);
            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries.len(), 1);
            // Legacy flat-var path routes through `parse_encryption_pair_list`
            // and produces a 1-pair `aes-256-gcm:<K>` list.
            let pairs = entries[0].encryption.as_ref().expect("expected pair list");
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            assert_eq!(pairs[0].key_material, Some([0u8; 32]));
        }

        // With only the `_FILE` form set no entry was built, and blobs were
        // stored unencrypted although the operator had configured a key.
        #[test]
        fn legacy_key_file_alone_turns_encryption_on() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            let dir = tempfile::tempdir().unwrap();
            let key_file = dir.path().join("key");
            std::fs::write(&key_file, format!("{VALID_KEY_B64}\n")).unwrap();
            let var = "OXICLOUD_STORAGE_ENCRYPTION_KEY_FILE";
            set(var, key_file.to_str().unwrap());
            let entries = parse_storage_entries();
            unsafe { env::remove_var(var) };
            let entries = entries.unwrap();
            assert_eq!(entries.len(), 1, "key file was ignored");
            assert!(entries[0].encryption.is_some());
        }

        // The `_FILE` form of a legacy secret slipped past this conflict check.
        #[test]
        fn entries_plus_legacy_file_var_fails_and_names_it() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            for var in [
                "OXICLOUD_S3_ACCESS_KEY_FILE",
                "OXICLOUD_S3_SECRET_KEY_FILE",
                "OXICLOUD_AZURE_ACCOUNT_KEY_FILE",
                "OXICLOUD_AZURE_SAS_TOKEN_FILE",
                "OXICLOUD_STORAGE_ENCRYPTION_KEY_FILE",
            ] {
                wipe_env();
                set("OXICLOUD_STORAGE_ENTRIES", "local_main");
                set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
                set(var, "/run/secrets/x");
                let result = parse_storage_entries();
                unsafe { env::remove_var(var) };
                let err = result.expect_err(var);
                assert!(err.contains(var), "err was: {err}");
            }
        }

        #[test]
        fn legacy_s3_without_bucket_fails() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_BACKEND", "s3");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("OXICLOUD_S3_BUCKET"), "err was: {err}");
        }

        // ── Cell (Yes, No) — declared entries

        #[test]
        fn two_entries_local_and_s3() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "local_main,s3_prod");
            set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
            set("OXICLOUD_STORAGE_local_main_ROOT_DIR", "/srv/oxicloud");
            set("OXICLOUD_STORAGE_s3_prod_BACKEND", "s3");
            set("OXICLOUD_STORAGE_s3_prod_S3_BUCKET", "prod-bucket");

            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].name, "local_main");
            assert_eq!(entries[0].backend, StorageBackendType::Local);
            assert_eq!(entries[0].root_dir.as_deref(), Some("/srv/oxicloud"));
            assert_eq!(entries[1].name, "s3_prod");
            assert_eq!(entries[1].backend, StorageBackendType::S3);
            assert_eq!(entries[1].s3.as_ref().unwrap().bucket, "prod-bucket");
        }

        #[test]
        fn entries_order_preserved_from_env() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "bar,foo");
            set("OXICLOUD_STORAGE_bar_BACKEND", "s3");
            set("OXICLOUD_STORAGE_bar_S3_BUCKET", "b");
            set("OXICLOUD_STORAGE_foo_BACKEND", "local");
            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries[0].name, "bar");
            assert_eq!(entries[1].name, "foo");
        }

        #[test]
        fn per_entry_encryption_key_parsed_and_kept() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "local_main");
            set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
            set("OXICLOUD_STORAGE_local_main_ENCRYPTION_KEY", VALID_KEY_B64);
            let entries = parse_storage_entries().unwrap();
            assert_eq!(entries.len(), 1);
            let pairs = entries[0].encryption.as_ref().expect("expected pair list");
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            assert_eq!(pairs[0].key_material, Some([0u8; 32]));
        }

        // #556: the per-entry S3 secret must be readable from a Docker
        // secret file. Pins that parse_named_entry routes through
        // env_or_file instead of a bare env::var.
        #[test]
        fn per_entry_s3_secret_read_from_file() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            let f = std::env::temp_dir().join(format!("oxicloud_556_s3_{}", std::process::id()));
            std::fs::write(&f, "from-file-secret\n").unwrap();
            set("OXICLOUD_STORAGE_ENTRIES", "s3_prod");
            set("OXICLOUD_STORAGE_s3_prod_BACKEND", "s3");
            set("OXICLOUD_STORAGE_s3_prod_S3_BUCKET", "b");
            set(
                "OXICLOUD_STORAGE_s3_prod_S3_SECRET_KEY_FILE",
                f.to_str().unwrap(),
            );
            let entries = parse_storage_entries().unwrap();
            wipe_env();
            let s3 = entries[0].s3.as_ref().expect("s3 config");
            assert_eq!(s3.secret_key, "from-file-secret");
        }

        // ── Cell (Yes, Yes) — fail fast on conflict

        #[test]
        fn entries_plus_legacy_vars_fails_and_lists_conflicts() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "local_main");
            set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
            set("OXICLOUD_STORAGE_BACKEND", "s3");
            set("OXICLOUD_S3_BUCKET", "stale-bucket");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("OXICLOUD_STORAGE_ENTRIES"), "err was: {err}");
            assert!(err.contains("OXICLOUD_STORAGE_BACKEND"), "err was: {err}");
            assert!(err.contains("OXICLOUD_S3_BUCKET"), "err was: {err}");
        }

        // ── Name validation

        #[test]
        fn uppercase_name_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "S3prod");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("S3prod"), "err was: {err}");
        }

        #[test]
        fn empty_name_between_commas_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "foo,,bar");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("empty name"), "err was: {err}");
        }

        #[test]
        fn over_length_name_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            let too_long = "a".repeat(33);
            set("OXICLOUD_STORAGE_ENTRIES", &too_long);
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains(&too_long), "err was: {err}");
        }

        #[test]
        fn duplicate_names_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "foo,foo");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("duplicate name"), "err was: {err}");
            assert!(err.contains("foo"), "err was: {err}");
        }

        // ── Per-entry field validation

        #[test]
        fn missing_backend_for_declared_entry_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "foo");
            let err = parse_storage_entries().unwrap_err();
            assert!(
                err.contains("OXICLOUD_STORAGE_foo_BACKEND"),
                "err was: {err}"
            );
        }

        #[test]
        fn s3_entry_missing_bucket_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "s3_prod");
            set("OXICLOUD_STORAGE_s3_prod_BACKEND", "s3");
            let err = parse_storage_entries().unwrap_err();
            assert!(
                err.contains("OXICLOUD_STORAGE_s3_prod_S3_BUCKET"),
                "err was: {err}"
            );
        }

        #[test]
        fn unknown_backend_type_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "foo");
            set("OXICLOUD_STORAGE_foo_BACKEND", "gcs");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("gcs"), "err was: {err}");
            assert!(err.contains("local, s3, azure"), "err was: {err}");
        }

        // ── Encryption key validation

        #[test]
        fn invalid_base64_encryption_key_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "local_main");
            set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
            set(
                "OXICLOUD_STORAGE_local_main_ENCRYPTION_KEY",
                "!!!not-base64!!!",
            );
            let err = parse_storage_entries().unwrap_err();
            assert!(
                err.contains("OXICLOUD_STORAGE_local_main_ENCRYPTION_KEY"),
                "err was: {err}"
            );
            assert!(err.contains("base64"), "err was: {err}");
        }

        #[test]
        fn wrong_length_encryption_key_rejected() {
            let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
            wipe_env();
            set("OXICLOUD_STORAGE_ENTRIES", "local_main");
            set("OXICLOUD_STORAGE_local_main_BACKEND", "local");
            // "AAAA" decodes to 3 bytes — valid base64, wrong length.
            set("OXICLOUD_STORAGE_local_main_ENCRYPTION_KEY", "AAAA");
            let err = parse_storage_entries().unwrap_err();
            assert!(err.contains("32 bytes"), "err was: {err}");
        }
    }

    impl PartialEq for NamedStorageEntry {
        fn eq(&self, other: &Self) -> bool {
            self.name == other.name && self.backend == other.backend
        }
    }

    // ─────────────────────────────────────────────────────────────
    // K1: pair-list encryption parser tests.
    //
    // Pure function; no env-var seeding needed. Table-driven where
    // the shape allows, individual tests where the error message is
    // load-bearing.
    // ─────────────────────────────────────────────────────────────
    mod pair_list_parser {
        use super::*;

        /// 32-byte base64 string, deterministic across tests. Two
        /// distinct valid keys for multi-pair tests.
        const K1_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="; // 0x00..0x1F
        const K2_B64: &str = "IHwgP2AVE1E6VwlbT8BjSggJc9OjNXJDKf8bF19HYPU="; // random

        #[test]
        fn single_key_no_cipher_prefix_defaults_to_aes_gcm() {
            let pairs = parse_encryption_pair_list("t", K1_B64).unwrap();
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            assert!(pairs[0].key_material.is_some());
        }

        #[test]
        fn single_key_with_explicit_cipher_prefix() {
            let pairs = parse_encryption_pair_list("t", &format!("aes-256-gcm:{K1_B64}")).unwrap();
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
        }

        #[test]
        fn cipher_prefix_is_case_insensitive() {
            for tok in [
                "aes-256-gcm",
                "AES-256-GCM",
                "Aes-256-Gcm",
                "aes256gcm",
                "AES256GCM",
            ] {
                let pairs = parse_encryption_pair_list("t", &format!("{tok}:{K1_B64}")).unwrap();
                assert_eq!(pairs.len(), 1, "failed on token `{tok}`");
                assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            }
        }

        #[test]
        fn two_pair_rotation_last_wins_on_writes() {
            let raw = format!("aes-256-gcm:{K1_B64},aes-256-gcm:{K2_B64}");
            let pairs = parse_encryption_pair_list("t", &raw).unwrap();
            assert_eq!(pairs.len(), 2);
            // Head pair (the write pair) is the LAST one — this test
            // pins that invariant. When K2 wires the head-pair
            // helpers, `pairs.last()` MUST resolve to K2's material.
            let head = pairs.last().unwrap();
            assert_eq!(head.cipher, CipherKind::AesGcm256);
            // Materials differ.
            assert_ne!(pairs[0].key_material, pairs[1].key_material);
        }

        #[test]
        fn none_alone_is_legal_and_equivalent_to_unencrypted() {
            let pairs = parse_encryption_pair_list("t", "none:").unwrap();
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].cipher, CipherKind::None);
            assert!(pairs[0].key_material.is_none());
        }

        #[test]
        fn none_first_then_aes_is_encrypt_migration_shape() {
            // `none:,aes:K` — head is aes, writes now encrypt. Legacy
            // plaintext blobs still read via the `none` pair while the
            // rotation job walks them.
            let raw = format!("none:,aes-256-gcm:{K1_B64}");
            let pairs = parse_encryption_pair_list("t", &raw).unwrap();
            assert_eq!(pairs.len(), 2);
            assert_eq!(pairs[0].cipher, CipherKind::None);
            assert_eq!(pairs[1].cipher, CipherKind::AesGcm256);
            assert!(pairs[1].key_material.is_some());
        }

        #[test]
        fn aes_first_then_none_is_decrypt_migration_shape() {
            // `aes:K,none:` — head is none, writes now produce plaintext.
            let raw = format!("aes-256-gcm:{K1_B64},none:");
            let pairs = parse_encryption_pair_list("t", &raw).unwrap();
            assert_eq!(pairs.len(), 2);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            assert_eq!(pairs[1].cipher, CipherKind::None);
        }

        #[test]
        fn whitespace_around_separators_is_tolerated() {
            let raw = format!(" aes-256-gcm : {K1_B64} , none: ");
            let pairs = parse_encryption_pair_list("t", &raw).unwrap();
            assert_eq!(pairs.len(), 2);
            assert_eq!(pairs[0].cipher, CipherKind::AesGcm256);
            assert_eq!(pairs[1].cipher, CipherKind::None);
        }

        #[test]
        fn empty_input_rejected() {
            for raw in ["", "   ", "\t\n "] {
                let err = parse_encryption_pair_list("t", raw).unwrap_err();
                assert!(err.contains("empty"), "raw={raw:?} err={err}");
            }
        }

        #[test]
        fn leading_or_trailing_comma_rejected() {
            for raw in [
                format!(",aes-256-gcm:{K1_B64}"),
                format!("aes-256-gcm:{K1_B64},"),
                format!("aes-256-gcm:{K1_B64},,aes-256-gcm:{K2_B64}"),
            ] {
                let err = parse_encryption_pair_list("t", &raw).unwrap_err();
                assert!(err.contains("empty pair"), "raw={raw:?} err={err}");
            }
        }

        #[test]
        fn unknown_cipher_rejected() {
            let err = parse_encryption_pair_list("t", &format!("chacha20:{K1_B64}")).unwrap_err();
            assert!(err.contains("unknown cipher"), "err was: {err}");
            assert!(err.contains("chacha20"), "err was: {err}");
        }

        #[test]
        fn none_with_material_rejected() {
            // `none:<something>` — nonsense. Must be `none:` (empty
            // material after the colon).
            let err = parse_encryption_pair_list("t", &format!("none:{K1_B64}")).unwrap_err();
            assert!(
                err.contains("cipher `none` but has key material"),
                "err was: {err}"
            );
        }

        #[test]
        fn multiple_none_pairs_rejected() {
            let err = parse_encryption_pair_list("t", "none:,none:").unwrap_err();
            assert!(err.contains("more than one `none` pair"), "err was: {err}");
        }

        #[test]
        fn empty_material_for_real_cipher_rejected() {
            let err = parse_encryption_pair_list("t", "aes-256-gcm:").unwrap_err();
            assert!(err.contains("empty key material"), "err was: {err}");
        }

        #[test]
        fn non_base64_key_rejected() {
            let err = parse_encryption_pair_list("t", "aes-256-gcm:not_base64!!").unwrap_err();
            assert!(err.contains("not valid base64"), "err was: {err}");
        }

        #[test]
        fn wrong_length_key_rejected() {
            // "AAAA" decodes to 3 bytes — valid base64, wrong length.
            let err = parse_encryption_pair_list("t", "aes-256-gcm:AAAA").unwrap_err();
            assert!(err.contains("32 bytes"), "err was: {err}");
        }

        #[test]
        fn duplicate_key_material_rejected() {
            let raw = format!("aes-256-gcm:{K1_B64},aes-256-gcm:{K1_B64}");
            let err = parse_encryption_pair_list("t", &raw).unwrap_err();
            assert!(err.contains("same key material twice"), "err was: {err}");
        }

        #[test]
        fn entry_name_appears_in_error_message() {
            let err = parse_encryption_pair_list("s3_prod", "").unwrap_err();
            assert!(err.contains("s3_prod"), "err was: {err}");
        }

        #[test]
        fn fingerprint_is_ssh_style_colon_hex_for_real_cipher_and_none_for_none() {
            // K3.7: display fp switched from 12-char raw hex to
            // SSH-style 8-byte colon-hex (16 hex + 7 colons = 23 chars)
            // so operators can cross-reference against the v1 header's
            // `<key_fp>` field + `backend_rotate`'s `head_key_fp`
            // output + the `oxicloud storage fingerprint` CLI.
            let pairs =
                parse_encryption_pair_list("t", &format!("aes-256-gcm:{K1_B64},none:")).unwrap();
            let fp0 = pairs[0].fingerprint_short().unwrap();
            assert_eq!(
                fp0.len(),
                23,
                "expected xx:yy:… shape (23 chars), got {fp0:?}"
            );
            assert_eq!(fp0.matches(':').count(), 7);
            assert!(fp0.chars().all(|c| c == ':' || c.is_ascii_hexdigit()));
            assert!(pairs[1].fingerprint_short().is_none());
        }

        #[test]
        fn fingerprint_stable_across_calls() {
            let pairs_a = parse_encryption_pair_list("t", K1_B64).unwrap();
            let pairs_b = parse_encryption_pair_list("t", K1_B64).unwrap();
            assert_eq!(
                pairs_a[0].fingerprint_short(),
                pairs_b[0].fingerprint_short()
            );
        }

        #[test]
        fn fingerprint_differs_between_different_keys() {
            let pairs = parse_encryption_pair_list(
                "t",
                &format!("aes-256-gcm:{K1_B64},aes-256-gcm:{K2_B64}"),
            )
            .unwrap();
            assert_ne!(pairs[0].fingerprint_short(), pairs[1].fingerprint_short());
        }

        // ── key_fp (8-byte header field) tests ────────────────────

        #[test]
        fn key_fp_is_eight_bytes() {
            let pairs = parse_encryption_pair_list("t", K1_B64).unwrap();
            let fp = pairs[0].key_fp();
            assert_eq!(fp.len(), 8);
            // At least one byte non-zero (K1 = 0x00..0x1F sha256 has
            // ample entropy; if this ever asserts we've got a truly
            // improbable collision).
            assert!(fp.iter().any(|b| *b != 0), "fp = {fp:?}");
        }

        #[test]
        fn key_fp_zero_for_none_cipher() {
            let pairs = parse_encryption_pair_list("t", "none:").unwrap();
            assert_eq!(pairs[0].key_fp(), [0u8; 8]);
        }

        #[test]
        fn key_fp_stable_across_calls() {
            let pairs_a = parse_encryption_pair_list("t", K1_B64).unwrap();
            let pairs_b = parse_encryption_pair_list("t", K1_B64).unwrap();
            assert_eq!(pairs_a[0].key_fp(), pairs_b[0].key_fp());
        }

        #[test]
        fn key_fp_differs_between_different_keys() {
            let pairs = parse_encryption_pair_list(
                "t",
                &format!("aes-256-gcm:{K1_B64},aes-256-gcm:{K2_B64}"),
            )
            .unwrap();
            assert_ne!(pairs[0].key_fp(), pairs[1].key_fp());
        }

        #[test]
        fn key_fp_and_fingerprint_short_are_the_same_underlying_bytes() {
            // K3.7 unified: both render the FIRST 8 bytes of
            // sha256(key). `key_fp` returns them raw for the header;
            // `fingerprint_short` renders them as colon-hex for
            // display. Stripping the colons from the display form
            // should match `hex::encode(key_fp)` exactly. Pinning
            // this alignment protects against a future refactor that
            // silently switches one to a different truncation.
            let pairs = parse_encryption_pair_list("t", K1_B64).unwrap();
            let display_fp = pairs[0].fingerprint_short().unwrap();
            let raw_fp = pairs[0].key_fp();
            let display_stripped: String = display_fp.chars().filter(|c| *c != ':').collect();
            assert_eq!(display_stripped, hex::encode(raw_fp));
        }

        // ── `fingerprint_from_base64_key` (CLI helper) ───────────────

        #[test]
        fn fingerprint_from_base64_key_all_zero_key() {
            // 32 zero bytes → deterministic sha256; the first 8 bytes
            // truncation is the SSH-style prefix that ships everywhere
            // (v1 header, rotate output, boot log, CLI).
            let fp = fingerprint_from_base64_key("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
                .unwrap();
            assert_eq!(fp, "66:68:7a:ad:f8:62:bd:77");
        }

        #[test]
        fn fingerprint_from_base64_key_wrong_length_rejected() {
            // "AAAA" base64-decodes to 3 bytes, not 32.
            let err = fingerprint_from_base64_key("AAAA").unwrap_err();
            assert!(err.contains("32"), "err was: {err}");
        }

        #[test]
        fn fingerprint_from_base64_key_non_base64_rejected() {
            let err = fingerprint_from_base64_key("not@base64!").unwrap_err();
            assert!(err.contains("base64"), "err was: {err}");
        }

        #[test]
        fn fingerprint_from_base64_key_matches_pair_list_fp() {
            // Passing the same key material through both paths — the
            // CLI helper and the pair-list parser — MUST yield the
            // same fingerprint. Guards against a future refactor that
            // silently switches truncation or hash between the two
            // consumers.
            let cli_fp = fingerprint_from_base64_key(K1_B64).unwrap();
            let pairs = parse_encryption_pair_list("t", K1_B64).unwrap();
            let parser_fp = pairs[0].fingerprint_short().unwrap();
            assert_eq!(cli_fp, parser_fp);
        }
    }

    // ── OPAQUE effective-mode cross-check ────────────────────────────────
    //
    // OPAQUE is fundamentally a password mechanism; enabling its mode when
    // password auth is disabled would be a no-op that still nagged
    // operators for `OXICLOUD_AUTH_OPAQUE_SERVER_SETUP` at boot. The
    // `effective_mode` helper resolves that quietly by downgrading to
    // Off + emitting an audit log, and these tests pin the truth table.

    fn auth_with_methods(methods: Vec<AuthMethod>) -> AuthConfig {
        AuthConfig {
            allowed_auth_methods: methods,
            ..AuthConfig::default()
        }
    }

    #[test]
    fn effective_mode_stays_off_when_configured_off() {
        use crate::infrastructure::services::opaque_service::OpaqueMode;
        let opaque = OpaqueConfig::default(); // mode = Off
        let auth = auth_with_methods(vec![AuthMethod::Password]);
        assert_eq!(opaque.effective_mode(&auth), OpaqueMode::Off);
    }

    #[test]
    fn effective_mode_passes_through_when_password_allowed() {
        use crate::infrastructure::services::opaque_service::OpaqueMode;
        for mode in [OpaqueMode::Migrate, OpaqueMode::OpaqueOnly] {
            let opaque = OpaqueConfig {
                mode,
                ..OpaqueConfig::default()
            };
            // Explicit allowlist including Password — the only
            // configuration under which OPAQUE passes through. The
            // former "empty allowlist means all methods allowed"
            // convention retired on feat/registration;
            // `AuthConfig::from_env` auto-populates the list when the
            // operator didn't set AUTH_METHODS, so no code path
            // observes an empty vec at runtime.
            let with_password = auth_with_methods(vec![AuthMethod::Password]);
            assert_eq!(opaque.effective_mode(&with_password), mode);
            // Multi-method allowlist including Password.
            let mixed = auth_with_methods(vec![AuthMethod::Password, AuthMethod::MagicLink]);
            assert_eq!(opaque.effective_mode(&mixed), mode);
        }
    }

    #[test]
    fn effective_mode_downgrades_to_off_when_password_disabled() {
        use crate::infrastructure::services::opaque_service::OpaqueMode;
        for mode in [OpaqueMode::Migrate, OpaqueMode::OpaqueOnly] {
            let opaque = OpaqueConfig {
                mode,
                ..OpaqueConfig::default()
            };
            // Magic-link-only deployment — no password path for OPAQUE
            // to shadow, so effective mode must be Off regardless of the
            // configured value. The audit log line is a side effect we
            // don't try to assert on (tracing capture would be overkill
            // for this straightforward truth table).
            let magic_only = auth_with_methods(vec![AuthMethod::MagicLink]);
            assert_eq!(opaque.effective_mode(&magic_only), OpaqueMode::Off);
        }
    }
}
#[cfg(test)]
#[cfg(not(feature = "integration_tests"))]
mod db_connection_string_env_fallback_tests {
    //! Precedence tests for the `OXICLOUD_DB_CONNECTION_STRING` /
    //! deprecated `DATABASE_URL` pair.
    //!
    //! Behaviours pinned:
    //!   * Primary wins when both are set (even when values differ).
    //!   * Fallback is used when only `DATABASE_URL` is set
    //!     (deprecated-but-honoured path).
    //!   * Neither set → config keeps its default (loader is a no-op).
    //!
    //! Pins the deprecation path so a future refactor that silently
    //! stops reading `DATABASE_URL` doesn't ship without a visible
    //! test failure — and so a future refactor that promotes
    //! `DATABASE_URL` back to primary trips the opposite assertion.
    //!
    //! Audit-warning emission is NOT asserted here (would need a
    //! tracing capturer); the precedence of the resulting
    //! `connection_string` is the user-visible behaviour.
    //!
    //! `#[cfg(not(feature = "integration_tests"))]`: these tests mutate the
    //! process-global `DATABASE_URL` env (set / unset) and the
    //! module-local `ENV_GUARD` only serialises mutation within this
    //! module — not against other readers. Under
    //! `--features integration_tests` every integration test calls
    //! `integration_test_support::test_db_url()` which reads
    //! `DATABASE_URL` concurrently; a `wipe()` here races those
    //! readers to the `DEFAULT_TEST_DB` fallback (port 5433) and on
    //! CI, where nothing listens on 5433, every integration test's
    //! `.connect()` times out with `PoolTimedOut`. Running these tests
    //! only in the regular (non-integration) build removes the race
    //! source — step 1 of CI's `rust-test` job (every feature except
    //! `integration_tests`) and `just test` still cover them, and no
    //! other test in that build reads `DATABASE_URL`.
    use super::AppConfig;
    use std::env;
    use std::sync::Mutex;

    static ENV_GUARD: Mutex<()> = Mutex::new(());

    const PRIMARY_KEY: &str = "OXICLOUD_DB_CONNECTION_STRING";
    const FALLBACK_KEY: &str = "DATABASE_URL";

    fn wipe() {
        // SAFETY: ENV_GUARD serialises env mutation within this test
        // module; the harness is single-threaded against these keys.
        unsafe {
            env::remove_var(PRIMARY_KEY);
            env::remove_var(FALLBACK_KEY);
        }
    }

    fn set(k: &str, v: &str) {
        unsafe { env::set_var(k, v) };
    }

    #[test]
    fn primary_only_wins() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        wipe();
        set(PRIMARY_KEY, "postgres://primary/db");
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.database.connection_string, "postgres://primary/db");
        wipe();
    }

    #[test]
    fn fallback_only_is_honoured() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        wipe();
        set(FALLBACK_KEY, "postgres://fallback/db");
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.database.connection_string, "postgres://fallback/db");
        wipe();
    }

    #[test]
    fn primary_wins_over_fallback_even_when_values_differ() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        wipe();
        set(PRIMARY_KEY, "postgres://primary/db");
        set(FALLBACK_KEY, "postgres://fallback/db");
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.database.connection_string, "postgres://primary/db");
        wipe();
    }

    #[test]
    fn primary_wins_over_fallback_when_values_match() {
        // Common mirror-for-sqlx-build case: operators set both to the
        // same string. Primary still wins (deterministic branch).
        let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        wipe();
        set(PRIMARY_KEY, "postgres://same/db");
        set(FALLBACK_KEY, "postgres://same/db");
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.database.connection_string, "postgres://same/db");
        wipe();
    }

    #[test]
    fn neither_set_keeps_default() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        wipe();
        // AppConfig::default() seeds a localhost connection string; the
        // loader must not clobber it when both envs are absent. The
        // exact default is held by the test fixture to avoid pinning a
        // specific host — just asserting the loader's no-op branch.
        let default_cs = AppConfig::default().database.connection_string;
        let cfg = AppConfig::from_env();
        assert_eq!(cfg.database.connection_string, default_cs);
        wipe();
    }
}

/// Operator-managed theme files. Presence is retained after TOML-to-env loading.
#[derive(Debug, Clone)]
pub struct ThemesConfig {
    pub force_default: bool,
    pub path: PathBuf,
    pub path_explicit: bool,
}
impl Default for ThemesConfig {
    fn default() -> Self {
        Self {
            force_default: false,
            path: PathBuf::from("./resources/themes"),
            path_explicit: false,
        }
    }
}
impl ThemesConfig {
    pub fn with_force_default(mut self, value: Option<String>) -> Result<Self, String> {
        self.force_default = match value.as_deref() {
            None | Some("false" | "0") => false,
            Some("true" | "1") => true,
            _ => return Err("OXICLOUD_FORCE_DEFAULT_THEME must be true or false".into()),
        };
        Ok(self)
    }

    pub fn parse(path: Option<String>) -> Result<Self, String> {
        let mut config = Self::default();
        if let Some(path) = path {
            if path.trim().is_empty() {
                return Err("OXICLOUD_THEMES_PATH must not be empty".into());
            }
            config.path = PathBuf::from(path);
            config.path_explicit = true;
        }
        Ok(config)
    }
}
#[cfg(test)]
mod themes_config_tests {
    use super::*;
    #[test]
    fn explicit_path_survives_parsing() {
        let default = ThemesConfig::parse(None).unwrap();
        assert!(!default.path_explicit);
        // Regression pin: themes live directly under resources/themes.
        assert_eq!(default.path, PathBuf::from("./resources/themes"));
        assert!(
            default
                .clone()
                .with_force_default(Some("true".into()))
                .unwrap()
                .force_default
        );
        assert!(
            default
                .clone()
                .with_force_default(Some("maybe".into()))
                .is_err()
        );
        for path in ["./resources/themes", "/srv/themes"] {
            assert!(
                ThemesConfig::parse(Some(path.into()))
                    .unwrap()
                    .path_explicit
            );
        }
        assert!(ThemesConfig::parse(Some("".into())).is_err());
    }
}

#[cfg(test)]
mod env_file_tests {
    //! #556: Docker-secrets `*_FILE` support. Lookup is injected, so no
    //! process-env mutation (edition 2024 `set_var` is unsafe and racy).
    use super::env_or_file_with;
    use std::collections::HashMap;

    fn run(vars: &[(&str, &str)], name: &str) -> Result<Option<String>, String> {
        let m: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        env_or_file_with(name, |k| m.get(k).cloned())
    }

    fn secret_file(tag: &str, content: &str) -> String {
        let p = std::env::temp_dir().join(format!("oxicloud_556_{tag}_{}", std::process::id()));
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn plain_var_only() {
        assert_eq!(run(&[("S", "v")], "S").unwrap(), Some("v".into()));
    }

    #[test]
    fn neither_set_is_none() {
        assert_eq!(run(&[], "S").unwrap(), None);
    }

    #[test]
    fn file_only_strips_one_line_ending() {
        for (tag, content) in [("lf", "v\n"), ("crlf", "v\r\n"), ("none", "v")] {
            let p = secret_file(tag, content);
            assert_eq!(
                run(&[("S_FILE", &p)], "S").unwrap(),
                Some("v".into()),
                "{tag}"
            );
        }
    }

    #[test]
    fn file_keeps_spaces_and_inner_newlines() {
        let p = secret_file("ws", "  a b \nc\n\n");
        assert_eq!(
            run(&[("S_FILE", &p)], "S").unwrap(),
            Some("  a b \nc\n".into())
        );
    }

    #[test]
    fn both_set_is_error() {
        let p = secret_file("both", "f");
        let e = run(&[("S", "v"), ("S_FILE", &p)], "S").unwrap_err();
        assert!(e.contains("S_FILE"), "{e}");
    }

    #[test]
    fn missing_file_errors_without_leaking() {
        let e = run(&[("S_FILE", "/nonexistent/oxicloud/secret")], "S").unwrap_err();
        assert!(
            e.contains("S_FILE") && e.contains("/nonexistent/oxicloud/secret"),
            "{e}"
        );
    }

    #[test]
    fn templated_storage_var() {
        let p = secret_file("tpl", "k\n");
        let n = "OXICLOUD_STORAGE_prod_S3_SECRET_KEY";
        let f = format!("{n}_FILE");
        assert_eq!(
            run(&[(f.as_str(), p.as_str())], n).unwrap(),
            Some("k".into())
        );
    }
}

#[cfg(test)]
mod env_file_wiring_tests {
    //! #556: the secret readers actually route through `env_or_file`.
    use super::*;

    #[test]
    fn oidc_client_secret_from_file_and_is_set() {
        let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let f = std::env::temp_dir().join(format!("oxicloud_556_oidc_{}", std::process::id()));
        std::fs::write(&f, "oidc-from-file\n").unwrap();
        // SAFETY: ENV_TEST_LOCK serialises every test touching these keys.
        unsafe {
            env::remove_var("OXICLOUD_OIDC_CLIENT_SECRET");
            env::set_var("OXICLOUD_OIDC_CLIENT_SECRET_FILE", &f);
        }
        let cfg = OidcConfig::from_env();
        let pinned = env_or_file_is_set("OXICLOUD_OIDC_CLIENT_SECRET");
        unsafe { env::remove_var("OXICLOUD_OIDC_CLIENT_SECRET_FILE") };
        assert_eq!(cfg.client_secret, "oidc-from-file");
        assert!(pinned, "_FILE alone must count as env-pinned");
        assert!(!env_or_file_is_set("OXICLOUD_OIDC_CLIENT_SECRET"));
    }

    // The storage encryption key was read with a bare env::var, so a
    // Docker secret for the most sensitive value was silently ignored.
    #[test]
    fn storage_encryption_key_from_file() {
        let _g = ENV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let f = std::env::temp_dir().join(format!("oxicloud_556_enc_{}", std::process::id()));
        std::fs::write(&f, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n").unwrap();
        // SAFETY: ENV_TEST_LOCK serialises every test touching these keys.
        unsafe {
            env::remove_var("OXICLOUD_STORAGE_BACKEND");
            env::remove_var("OXICLOUD_STORAGE_ENCRYPTION_KEY");
            env::set_var("OXICLOUD_STORAGE_ENCRYPTION_KEY_FILE", &f);
        }
        let entry = synthesize_default_from_legacy_vars();
        unsafe { env::remove_var("OXICLOUD_STORAGE_ENCRYPTION_KEY_FILE") };
        assert!(entry.unwrap().encryption.is_some());
    }
}
