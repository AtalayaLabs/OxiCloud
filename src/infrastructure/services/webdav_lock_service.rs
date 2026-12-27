//! WebDAV lock store backed by Moka (in-memory cache with per-entry TTL).
//!
//! Each lock expires automatically at its own RFC 4918 `Timeout`, enforced
//! by Moka's [`Expiry`](moka::Expiry) policy. There are **no background
//! tasks and no per-lock timers** — Office clients refresh locks
//! constantly, and spawning a `sleep` future per acquire/refresh used to
//! leave thousands of orphaned timers pinned in the runtime. Two caches are
//! maintained:
//!
//! - `by_path`  : `(drive_id, path)` → `LockEntry`  (source of truth; precise per-lock TTL)
//! - `by_token` : token → `(drive_id, path)`        (reverse index for UNLOCK / refresh)
//!
//! `by_path` carries the exact per-lock TTL via `Expiry`; `by_token` keeps a
//! 24 h backstop TTL. A reverse-index entry that outlives its lock is
//! harmless: every lookup resolves through `by_path`, which is
//! authoritative, so an expired lock reads as absent even before its token
//! mapping is evicted.

use std::sync::Arc;
use std::time::{Duration, Instant};

use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::application::adapters::webdav_adapter::{LockInfo, LockScope};

/// Constant-time equality for lock tokens. Same rationale as
/// `webdav_handler::ct_str_eq` — see that helper's doc-comment.
///
/// The two callsites in this file (`refresh` at :169, `release`
/// at :191) are already gated by `self.by_token.get(token)?`, so
/// the attacker CANNOT reach these checks without already having
/// presented a valid token — the practical timing-attack surface is
/// nil. Kept constant-time for defense-in-depth consistency across
/// every token comparison in the WebDAV surface, so a future
/// auditor doesn't have to re-derive "this one is safe because…"
/// for each individual callsite.
#[inline]
fn ct_str_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Default lock timeout when the client does not specify one (RFC 4918 §10.7).
const DEFAULT_LOCK_TIMEOUT_SECS: u64 = 1800; // 30 minutes

/// Absolute maximum TTL a client may request.
const MAX_LOCK_TIMEOUT_SECS: u64 = 86_400; // 24 hours

/// Composite key scoping a WebDAV lock to one drive and its drive-relative
/// DB path.
///
/// Every user's personal drive shares the same relative path prefix (e.g.
/// `"Personal/notes.md"`), so keying by path alone lets one user's lock
/// block writes to the same path in every other user's drive (#915).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LockKey {
    pub drive_id: Uuid,
    pub path: String,
}

impl LockKey {
    pub fn new(drive_id: Uuid, path: impl Into<String>) -> Self {
        Self {
            drive_id,
            path: path.into(),
        }
    }
}

/// A stored lock entry.
#[derive(Clone, Debug)]
pub struct LockEntry {
    pub info: LockInfo,
    pub drive_id: Uuid,
    pub path: String,
    /// The user who acquired the lock. `None` for entries seeded by
    /// unit tests or refresh paths that don't carry a caller (the
    /// refresh flow rebuilds from the existing entry without a new
    /// caller context, so we preserve whatever was there). RFC 4918
    /// §9.11's "MUST be requested by the owner" rule for UNLOCK is
    /// enforced by comparing this against the caller in
    /// `handle_unlock`.
    pub caller_user_id: Option<Uuid>,
}

impl LockEntry {
    /// Returns `true` if this lock covers `(drive_id, path)` — either
    /// directly or via a `Depth: infinity` collection lock on an ancestor
    /// within the same drive (RFC 4918 §6.1 / §9.10.2).
    pub fn covers(&self, drive_id: Uuid, path: &str) -> bool {
        if self.drive_id != drive_id {
            return false;
        }
        if self.path == path {
            return true;
        }
        self.info.depth.eq_ignore_ascii_case("infinity")
            && path
                .strip_prefix(&self.path)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Per-entry expiration policy for the `by_path` cache.
///
/// Moka calls this on insert (create) and re-insert (update, i.e. refresh)
/// to derive each lock's TTL from its own `Timeout` header — replacing the
/// old "global TTL + one spawned timer per lock" scheme. Reads do not
/// extend the lock (the default `expire_after_read` leaves the remaining
/// duration untouched).
struct LockExpiry;

impl moka::Expiry<LockKey, LockEntry> for LockExpiry {
    fn expire_after_create(
        &self,
        _key: &LockKey,
        entry: &LockEntry,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(WebDavLockStore::parse_timeout(
            entry.info.timeout.as_deref(),
        ))
    }

    fn expire_after_update(
        &self,
        _key: &LockKey,
        entry: &LockEntry,
        _updated_at: Instant,
        _remaining: Option<Duration>,
    ) -> Option<Duration> {
        Some(WebDavLockStore::parse_timeout(
            entry.info.timeout.as_deref(),
        ))
    }
}

/// In-memory WebDAV lock store with automatic TTL-based expiration.
///
/// Uses Moka's `sync::Cache` — lock-free (sharded) reads, bounded size,
/// and per-entry TTL via `policy::Expiry`.
pub struct WebDavLockStore {
    /// `(drive_id, path)` → `LockEntry`
    by_path: moka::sync::Cache<LockKey, LockEntry>,
    /// token → `(drive_id, path)` (reverse index)
    by_token: moka::sync::Cache<String, LockKey>,
}

impl WebDavLockStore {
    /// Create a new lock store.
    ///
    /// * `max_capacity` — upper bound on simultaneous locks (evicts LRU on overflow).
    pub fn new(max_capacity: u64) -> Self {
        // `by_path` is the source of truth: each lock expires at its own
        // `Timeout` via the `LockExpiry` policy (no spawned timers).
        let by_path = moka::sync::Cache::builder()
            .max_capacity(max_capacity)
            .expire_after(LockExpiry)
            .build();

        // `by_token` is a reverse index; a 24 h backstop TTL bounds any
        // mapping that outlives its lock. Lookups resolve through `by_path`,
        // so a lingering entry here never resurrects an expired lock.
        let by_token = moka::sync::Cache::builder()
            .max_capacity(max_capacity)
            .time_to_live(Duration::from_secs(MAX_LOCK_TIMEOUT_SECS))
            .build();

        Self { by_path, by_token }
    }

    // ── Public API ──────────────────────────────────────────────

    /// Attempt to acquire a lock on `(drive_id, path)`.
    ///
    /// Returns `Ok(LockEntry)` on success, or `Err(existing)` when:
    /// - The existing lock on `(drive_id, path)` or a `Depth: infinity`
    ///   ancestor in the same drive is exclusive (blocks any new lock), or
    /// - The new lock is exclusive and any conflicting lock already exists
    ///   (RFC 4918 §6.1 / §7.8).
    #[allow(clippy::result_large_err)]
    pub fn acquire(
        &self,
        drive_id: Uuid,
        path: &str,
        info: LockInfo,
        caller_user_id: Option<Uuid>,
    ) -> Result<LockEntry, LockEntry> {
        let key = LockKey::new(drive_id, path);
        if let Some(existing) = self.by_path.get(&key) {
            // Exclusive existing lock → blocks everything.
            // New exclusive lock → blocked by any existing lock (shared or exclusive).
            if existing.info.scope == LockScope::Exclusive || info.scope == LockScope::Exclusive {
                return Err(existing);
            }
            // Both shared: keep the first holder as the enforcement sentinel in
            // `by_path` so releasing a secondary holder cannot clear the lock.
            // Register the new token only in the reverse index so UNLOCK works.
            let entry = LockEntry {
                info,
                drive_id,
                path: path.to_owned(),
                caller_user_id,
            };
            self.by_token.insert(entry.info.token.clone(), key);
            return Ok(entry);
        }

        // RFC 4918 §6.1: a Depth: infinity lock on an ancestor collection
        // within the same drive covers descendant members too.
        if let Some(ancestor) = self.find_ancestor_infinity_lock(drive_id, path)
            && (ancestor.info.scope == LockScope::Exclusive || info.scope == LockScope::Exclusive)
        {
            return Err(ancestor);
        }

        let entry = LockEntry {
            info,
            drive_id,
            path: path.to_owned(),
            caller_user_id,
        };

        // `LockExpiry` derives the TTL from `entry.info.timeout` on insert —
        // no spawned timer needed.
        self.by_path.insert(key.clone(), entry.clone());
        self.by_token.insert(entry.info.token.clone(), key);

        Ok(entry)
    }

    /// Refresh an existing lock (extend its timeout).
    ///
    /// Returns `Some(LockEntry)` with updated timeout, or `None` if the token
    /// is unknown (expired or never existed).
    pub fn refresh(&self, token: &str, new_timeout: Option<&str>) -> Option<LockEntry> {
        let key = self.by_token.get(token)?;
        let mut entry = self.by_path.get(&key)?;

        if !ct_str_eq(&entry.info.token, token) {
            return None; // token mismatch — lock was replaced
        }

        let ttl = Self::parse_timeout(new_timeout.or(entry.info.timeout.as_deref()));
        // Normalize the stored timeout so `LockExpiry` recomputes the new TTL
        // from it on re-insert (Moka fires `expire_after_update`).
        entry.info.timeout = Some(format!("Second-{}", ttl.as_secs()));

        self.by_path.insert(key.clone(), entry.clone());
        self.by_token.insert(token.to_owned(), key);

        Some(entry)
    }

    /// Release a lock by its token.
    ///
    /// Returns `true` if the lock existed and was removed.
    pub fn release(&self, token: &str) -> bool {
        if let Some(key) = self.by_token.get(token) {
            // Only remove from by_path if the token still matches
            if let Some(entry) = self.by_path.get(&key)
                && ct_str_eq(&entry.info.token, token)
            {
                self.by_path.invalidate(&key);
            }
            self.by_token.invalidate(token);
            true
        } else {
            false
        }
    }

    /// Look up a lock by exact `(drive_id, path)`.
    pub fn get_by_path(&self, drive_id: Uuid, path: &str) -> Option<LockEntry> {
        self.by_path.get(&LockKey::new(drive_id, path))
    }

    /// Walk up parent collections within `drive_id` looking for a
    /// `Depth: infinity` lock (RFC 4918 §6.1).
    pub fn find_ancestor_infinity_lock(&self, drive_id: Uuid, path: &str) -> Option<LockEntry> {
        let mut p = path;
        loop {
            let idx = p.rfind('/')?;
            p = &p[..idx];
            if p.is_empty() {
                return None;
            }
            if let Some(e) = self.get_by_path(drive_id, p)
                && e.info.depth.eq_ignore_ascii_case("infinity")
            {
                return Some(e);
            }
        }
    }

    /// Look up the effective lock covering `(drive_id, path)`: either an
    /// exact lock on the resource itself or a `Depth: infinity` lock on an
    /// ancestor collection within the same drive.
    pub fn get_effective_lock(&self, drive_id: Uuid, path: &str) -> Option<LockEntry> {
        self.get_by_path(drive_id, path)
            .or_else(|| self.find_ancestor_infinity_lock(drive_id, path))
    }

    /// Look up a lock by token.
    pub fn get_by_token(&self, token: &str) -> Option<LockEntry> {
        let key = self.by_token.get(token)?;
        self.by_path.get(&key)
    }

    // ── Helpers ─────────────────────────────────────────────────

    /// Parse a WebDAV `Timeout` header value into a [`Duration`].
    ///
    /// Accepted formats (RFC 4918 §10.7):
    /// - `Second-NNN`
    /// - `Infinite`  (clamped to `MAX_LOCK_TIMEOUT_SECS`)
    /// - Comma-separated list (first value wins)
    fn parse_timeout(header: Option<&str>) -> Duration {
        let raw = match header {
            Some(v) if !v.is_empty() => v,
            _ => return Duration::from_secs(DEFAULT_LOCK_TIMEOUT_SECS),
        };

        // Take the first value in a comma-separated list
        let first = raw.split(',').next().unwrap_or(raw).trim();

        if first.eq_ignore_ascii_case("Infinite") {
            return Duration::from_secs(MAX_LOCK_TIMEOUT_SECS);
        }

        if let Some(secs_str) = first.strip_prefix("Second-")
            && let Ok(secs) = secs_str.trim().parse::<u64>()
        {
            return Duration::from_secs(secs.min(MAX_LOCK_TIMEOUT_SECS));
        }

        Duration::from_secs(DEFAULT_LOCK_TIMEOUT_SECS)
    }
}

/// Create a shared lock store wrapped in `Arc` for embedding in `AppState`.
pub fn create_webdav_lock_store() -> Arc<WebDavLockStore> {
    // 10 000 simultaneous locks should be more than enough; Moka evicts LRU
    // if the cap is reached, so stale entries are cleaned automatically.
    Arc::new(WebDavLockStore::new(10_000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::adapters::webdav_adapter::LockType;
    use moka::Expiry;

    fn lock_info_with_depth(
        token: &str,
        timeout: Option<&str>,
        scope: LockScope,
        depth: &str,
    ) -> LockInfo {
        LockInfo {
            token: token.to_owned(),
            owner: Some("tester".to_owned()),
            depth: depth.to_owned(),
            timeout: timeout.map(str::to_owned),
            scope,
            type_: LockType::Write,
        }
    }

    fn lock_info(token: &str, timeout: Option<&str>, scope: LockScope) -> LockInfo {
        lock_info_with_depth(token, timeout, scope, "0")
    }

    fn entry(drive_id: Uuid, token: &str, timeout: Option<&str>) -> LockEntry {
        LockEntry {
            info: lock_info(token, timeout, LockScope::Exclusive),
            drive_id,
            path: "Personal/file.txt".to_owned(),
            caller_user_id: None,
        }
    }

    #[test]
    fn expiry_uses_per_entry_timeout() {
        let now = Instant::now();
        let drive_id = Uuid::new_v4();
        let key = LockKey::new(drive_id, "Personal/file.txt");

        // Explicit Second-NNN → that exact duration.
        let e = entry(drive_id, "t", Some("Second-300"));
        assert_eq!(
            LockExpiry.expire_after_create(&key, &e, now),
            Some(Duration::from_secs(300))
        );
        // Refresh path (update) recomputes from the (normalized) timeout.
        assert_eq!(
            LockExpiry.expire_after_update(&key, &e, now, None),
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn expiry_clamps_infinite_and_defaults_none() {
        let now = Instant::now();
        let drive_id = Uuid::new_v4();
        let key = LockKey::new(drive_id, "Personal/file.txt");

        let infinite = entry(drive_id, "t", Some("Infinite"));
        assert_eq!(
            LockExpiry.expire_after_create(&key, &infinite, now),
            Some(Duration::from_secs(MAX_LOCK_TIMEOUT_SECS))
        );

        let none = entry(drive_id, "t", None);
        assert_eq!(
            LockExpiry.expire_after_create(&key, &none, now),
            Some(Duration::from_secs(DEFAULT_LOCK_TIMEOUT_SECS))
        );

        // Over-large requests are clamped to the maximum.
        let huge = entry(drive_id, "t", Some("Second-999999999"));
        assert_eq!(
            LockExpiry.expire_after_create(&key, &huge, now),
            Some(Duration::from_secs(MAX_LOCK_TIMEOUT_SECS))
        );
    }

    #[test]
    fn acquire_get_release_roundtrip() {
        let store = WebDavLockStore::new(16);
        let drive_id = Uuid::new_v4();
        let info = lock_info("urn:token-1", Some("Second-600"), LockScope::Exclusive);

        let acquired = store
            .acquire(drive_id, "Personal/a.txt", info, None)
            .expect("acquire");
        assert_eq!(acquired.info.token, "urn:token-1");
        assert_eq!(acquired.drive_id, drive_id);

        // Resolvable by both indexes.
        assert_eq!(
            store
                .get_by_path(drive_id, "Personal/a.txt")
                .map(|e| e.info.token.clone()),
            Some("urn:token-1".to_owned())
        );
        assert_eq!(
            store.get_by_token("urn:token-1").map(|e| e.path.clone()),
            Some("Personal/a.txt".to_owned())
        );

        assert!(store.release("urn:token-1"));
        assert!(store.get_by_path(drive_id, "Personal/a.txt").is_none());
        assert!(store.get_by_token("urn:token-1").is_none());
        // Releasing an unknown token reports nothing removed.
        assert!(!store.release("urn:token-1"));
    }

    #[test]
    fn exclusive_lock_conflicts() {
        let store = WebDavLockStore::new(16);
        let drive_id = Uuid::new_v4();
        store
            .acquire(
                drive_id,
                "Personal/a.txt",
                lock_info("urn:token-1", Some("Second-600"), LockScope::Exclusive),
                None,
            )
            .expect("first acquire");

        let conflict = store.acquire(
            drive_id,
            "Personal/a.txt",
            lock_info("urn:token-2", Some("Second-600"), LockScope::Exclusive),
            None,
        );
        assert!(conflict.is_err());
        // The original holder is returned so the caller can report it.
        assert_eq!(conflict.unwrap_err().info.token, "urn:token-1");
    }

    #[test]
    fn refresh_normalizes_timeout_and_keeps_lock() {
        let store = WebDavLockStore::new(16);
        let drive_id = Uuid::new_v4();
        store
            .acquire(
                drive_id,
                "Personal/a.txt",
                lock_info("urn:token-1", Some("Infinite"), LockScope::Exclusive),
                None,
            )
            .expect("acquire");

        let refreshed = store
            .refresh("urn:token-1", Some("Second-120"))
            .expect("refresh");
        assert_eq!(refreshed.info.timeout.as_deref(), Some("Second-120"));
        // Still present and still addressable by token.
        assert!(store.get_by_token("urn:token-1").is_some());

        // Refreshing an unknown token yields None.
        assert!(store.refresh("urn:unknown", Some("Second-120")).is_none());
    }

    // #915: Locks used to be keyed by bare DB path (`"Personal/lk.txt"`),
    // which repeats across every user's personal drive so one user locking a
    // file blocked writes to the same relative path in every other user's
    // drive. Pin that identical paths in different drives stay independent.
    #[test]
    fn same_path_in_different_drives_is_isolated() {
        let store = WebDavLockStore::new(16);
        let drive_a = Uuid::new_v4();
        let drive_b = Uuid::new_v4();

        store
            .acquire(
                drive_a,
                "Personal/lk.txt",
                lock_info("urn:token-a", Some("Second-600"), LockScope::Exclusive),
                None,
            )
            .expect("drive A acquires");

        // Drive B sees no lock on its own "Personal/lk.txt" and can lock it too.
        assert!(
            store
                .get_effective_lock(drive_b, "Personal/lk.txt")
                .is_none()
        );
        store
            .acquire(
                drive_b,
                "Personal/lk.txt",
                lock_info("urn:token-b", Some("Second-600"), LockScope::Exclusive),
                None,
            )
            .expect("drive B acquires independently");

        assert_eq!(
            store
                .get_by_path(drive_a, "Personal/lk.txt")
                .map(|e| e.info.token),
            Some("urn:token-a".to_owned())
        );
        assert_eq!(
            store
                .get_by_path(drive_b, "Personal/lk.txt")
                .map(|e| e.info.token),
            Some("urn:token-b".to_owned())
        );

        // Releasing drive A's lock must not touch drive B's lock.
        assert!(store.release("urn:token-a"));
        assert!(store.get_by_path(drive_a, "Personal/lk.txt").is_none());
        assert_eq!(
            store
                .get_by_path(drive_b, "Personal/lk.txt")
                .map(|e| e.info.token),
            Some("urn:token-b".to_owned())
        );
    }

    // #915: Depth: infinity collection locks (including drive-root locks on
    // `"Personal"`) must cover descendants in the same drive and never bleed
    // into another drive with the same folder prefix.
    #[test]
    fn ancestor_infinity_lock_is_scoped_to_its_drive() {
        let store = WebDavLockStore::new(16);
        let drive_a = Uuid::new_v4();
        let drive_b = Uuid::new_v4();

        store
            .acquire(
                drive_a,
                "Personal",
                lock_info_with_depth(
                    "urn:root-a",
                    Some("Second-600"),
                    LockScope::Exclusive,
                    "infinity",
                ),
                None,
            )
            .expect("drive A root lock");

        // Descendant in drive A is covered and conflicts with a new exclusive lock.
        assert_eq!(
            store
                .get_effective_lock(drive_a, "Personal/docs/notes.md")
                .map(|e| e.info.token),
            Some("urn:root-a".to_owned())
        );
        assert!(
            store
                .acquire(
                    drive_a,
                    "Personal/docs/notes.md",
                    lock_info("urn:child-a", Some("Second-600"), LockScope::Exclusive),
                    None,
                )
                .is_err()
        );

        // Descendant in drive B is completely unaffected.
        assert!(
            store
                .get_effective_lock(drive_b, "Personal/docs/notes.md")
                .is_none()
        );
        store
            .acquire(
                drive_b,
                "Personal/docs/notes.md",
                lock_info("urn:child-b", Some("Second-600"), LockScope::Exclusive),
                None,
            )
            .expect("drive B descendant acquires");
    }

    #[test]
    fn lock_entry_covers_checks_drive_and_segment_boundary() {
        let drive_a = Uuid::new_v4();
        let drive_b = Uuid::new_v4();

        let inf_entry = LockEntry {
            info: lock_info_with_depth("urn:inf", None, LockScope::Exclusive, "infinity"),
            drive_id: drive_a,
            path: "Personal/dir".to_owned(),
            caller_user_id: None,
        };
        assert!(inf_entry.covers(drive_a, "Personal/dir"));
        assert!(inf_entry.covers(drive_a, "Personal/dir/sub.txt"));
        assert!(!inf_entry.covers(drive_a, "Personal/dir2/sub.txt"));
        assert!(!inf_entry.covers(drive_b, "Personal/dir"));
        assert!(!inf_entry.covers(drive_b, "Personal/dir/sub.txt"));

        let depth0_entry = LockEntry {
            info: lock_info_with_depth("urn:d0", None, LockScope::Exclusive, "0"),
            drive_id: drive_a,
            path: "Personal/dir".to_owned(),
            caller_user_id: None,
        };
        assert!(depth0_entry.covers(drive_a, "Personal/dir"));
        assert!(!depth0_entry.covers(drive_a, "Personal/dir/sub.txt"));
    }
}
