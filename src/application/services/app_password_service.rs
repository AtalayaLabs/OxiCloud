//! App Password application service.
//!
//! Orchestrates creation, verification, listing, and revocation of
//! application-specific passwords for DAV clients.

use crate::application::dtos::app_password_dto::*;
use crate::application::ports::auth_ports::IdlePolicy;
use crate::application::ports::auth_ports::{
    AppPasswordStoragePort, PasswordHasherPort, UserStoragePort,
};
use crate::application::ports::scope_ports::{CredentialKind, ScopeSet};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::entities::app_password::{AppPassword, AppPasswordOrigin};
use crate::infrastructure::repositories::pg::AppPasswordPgRepository;
use crate::infrastructure::repositories::pg::UserPgRepository;
use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
use chrono::{DateTime, Duration, Utc};
use moka::future::Cache;
use rand_core::RngCore;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use uuid::Uuid;

/// App password token length (32 random alphanumeric chars after prefix).
const TOKEN_LENGTH: usize = 32;
/// Prefix for all app password tokens (makes them easily identifiable).
const TOKEN_PREFIX: &str = "oxicloud-";

// ── Nextcloud-format app password constants ──
const NC_APP_PASSWORD_GROUPS: usize = 5;
const NC_APP_PASSWORD_GROUP_LEN: usize = 5;
const NC_PREFIX_LEN: usize = 8;

/// TTL for cached Basic Auth verification results.
///
/// DAV sync clients (Nautilus, Windows Explorer, Apple Calendar, …) poll
/// continuously, and every cache miss costs a full Argon2id verification
/// (~50–100 ms of CPU) plus two DB round-trips. A 30 s TTL re-paid that
/// cost every 30 s per client; 5 min cuts it ~10× under steady sync load.
///
/// Security envelope of this window:
/// - **Revocation is immediate**: every path that stops a credential being
///   valid calls [`AppPasswordService::invalidate_auth_cache`], so a
///   revoked password never survives in cache regardless of TTL.
///
///   This claim was FALSE for a long time. The call was
///   `invalidate_entries_if(...).ok()` while the builder lacked
///   `support_invalidation_closures()`, so moka returned
///   `Err(InvalidationClosuresDisabled)` every time and `.ok()` threw it
///   away: the doc promised immediate revocation while the TTL was the
///   only thing bounding it. The builder now opts in, the error is
///   handled rather than discarded, and a failure falls back to a full
///   flush after shouting — so the guarantee can degrade loudly but not
///   silently.
/// - **Expiry / deactivation are bounded by the TTL**: `expires_at` and
///   `user.is_active()` are only re-checked on a cache *miss* (the DB
///   query filters them), so an app password that expires — or a user
///   deactivated via `set_user_active` — may keep authenticating from
///   cache for at most this long. 5 min is comparable to a typical JWT
///   access-token lifetime, so the grace window is consistent across
///   auth surfaces. Lengthen with care; shorten if a tighter bound on
///   post-deactivation access is required.
pub const BASIC_AUTH_CACHE_TTL_SECS: u64 = 300;

/// Maximum number of cached Basic Auth verifications.
/// Each entry is ~160 bytes (32-byte key + 4 small strings), so 10 000
/// entries ≈ 1.6 MB — negligible compared to other in-memory caches.
const BASIC_AUTH_CACHE_MAX_ENTRIES: u64 = 10_000;

/// Cached identity returned after a successful Basic Auth verification.
///
/// `Arc<str>` fields: moka's `get` clones the value, so with owned
/// `String`s every warm Basic-auth request (all DAV traffic) paid string
/// copies just to read the cached identity. Now a hit is refcount bumps.
///
/// **No role.** It was cached here and DROPPED by both callers, each with
/// a comment saying why: this cache has a 300 s TTL, so a role read from
/// it can name one the user no longer holds, and the live value is
/// re-resolved per request from the 30 s flags cache. Carrying it was 24
/// bytes of staleness that only invited a third caller to trust it.
/// **Scopes ARE cached, and they are no longer immutable.** The previous
/// justification was that nothing could edit an app password's `scopes`
/// column, so a cached copy could not name access the credential had lost.
/// `PATCH /api/auth/app-passwords/{id}` makes that false.
///
/// What keeps this field honest now is INVALIDATION, not immutability:
/// every write that changes what a credential may do — a scope edit, a
/// disable, a rotate, a delete — calls
/// [`AppPasswordService::invalidate_auth_cache_for_user`] before
/// returning, so a narrowing takes effect on the next request rather than
/// within the TTL. That is the same staleness bound the role note above
/// refuses to accept, reached by a different route.
///
/// So the rule for a new mutation is explicit: **if it changes the scope
/// string, the enabled flag or the secret, it must invalidate.** One that
/// does not will serve the old answer for up to
/// `BASIC_AUTH_CACHE_TTL_SECS`, and nothing in the type system will say so.
///
/// Idle expiry is deliberately NOT subject to that rule, because it cannot
/// be: a credential crossing its idle window has no write to hang
/// invalidation on. It is bounded by the TTL instead — at most one cache
/// lifetime of grace on a window measured in months.
#[derive(Clone)]
struct CachedBasicAuthResult {
    user_id: Uuid,
    username: Arc<str>,
    email: Arc<str>,
    scopes: ScopeSet,
}

pub struct AppPasswordService {
    repo: Arc<AppPasswordPgRepository>,
    hasher: Arc<Argon2PasswordHasher>,
    user_repo: Arc<UserPgRepository>,
    base_url: String,
    /// `OXICLOUD_REQUIRE_VERIFIED_EMAIL`, snapshotted as the other
    /// auth services do. An app password mints no session but every
    /// request with one IS a login, so this door owes the same checks.
    require_verified_email: bool,

    /// In-memory cache of successful Basic Auth verifications.
    ///
    /// **Key**: `blake3(username + ":" + password)` — the plain-text password
    /// is never stored; only a cryptographic hash is kept as lookup key.
    ///
    /// **Value**: the authenticated identity plus the credential's SCOPE
    /// set — `user_id`, `username`, `email`, `scopes`. No `role`: see
    /// [`CachedBasicAuthResult`] for why that one is re-read live and the
    /// scopes are not.
    ///
    /// **Eviction**: TTL-based (see `BASIC_AUTH_CACHE_TTL_SECS`) +
    /// capacity-based (10 000 entries). Failed verifications are *never*
    /// cached, so brute-force attackers always pay the full Argon2id cost.
    ///
    /// **NOT evicted on revoke**, which is a gap rather than a decision:
    /// a revoked app password keeps authenticating for up to the TTL. The
    /// key is `blake3(username:password)` and `revoke` holds only the row
    /// id — the plaintext is never stored, so the key cannot be computed
    /// to target it. Closing it means either `invalidate_all()` on any
    /// revoke (one extra Argon2 for every live Basic client, on a rare
    /// human action) or a side index from app-password id to cache key.
    auth_cache: Cache<[u8; 32], CachedBasicAuthResult>,
    /// When a credential has gone quiet long enough to be refused.
    ///
    /// Applied in the repository's two Basic-auth queries, so a dormant
    /// credential is REFUSED rather than merely collected later by the
    /// janitor. If it were only a collection rule, using a dormant
    /// credential would move `last_used_at` and resurrect it, and the
    /// janitor would never catch it.
    idle_policy: IdlePolicy,
}

impl AppPasswordService {
    pub fn new(
        repo: Arc<AppPasswordPgRepository>,
        hasher: Arc<Argon2PasswordHasher>,
        user_repo: Arc<UserPgRepository>,
        base_url: String,
        require_verified_email: bool,
        idle_policy: IdlePolicy,
    ) -> Self {
        let auth_cache = Cache::builder()
            // REQUIRED for `invalidate_entries_if`. Without it moka
            // returns `Err(InvalidationClosuresDisabled)` on every call —
            // which is exactly how per-user revocation was a silent
            // no-op before: the builder lacked this line and the call
            // site ended in `.ok()`.
            .support_invalidation_closures()
            .max_capacity(BASIC_AUTH_CACHE_MAX_ENTRIES)
            .time_to_live(StdDuration::from_secs(BASIC_AUTH_CACHE_TTL_SECS))
            .build();

        tracing::info!(
            "AppPasswordService Basic Auth cache initialized: TTL={}s, max={} entries",
            BASIC_AUTH_CACHE_TTL_SECS,
            BASIC_AUTH_CACHE_MAX_ENTRIES,
        );

        Self {
            repo,
            hasher,
            user_repo,
            base_url,
            auth_cache,
            require_verified_email,
            idle_policy,
        }
    }

    /// Generate a random app password token using cryptographic RNG.
    fn generate_token() -> String {
        use rand_core::{OsRng, RngCore};

        let charset: &[u8] = b"abcdefghijklmnopqrstuvwxyz\
                                ABCDEFGHIJKLMNOPQRSTUVWXYZ\
                                0123456789";
        let mut rng_bytes = [0u8; TOKEN_LENGTH];
        OsRng.fill_bytes(&mut rng_bytes);

        let random_part: String = rng_bytes
            .iter()
            .map(|&b| {
                let idx = (b as usize) % charset.len();
                charset[idx] as char
            })
            .collect();
        format!("{}{}", TOKEN_PREFIX, random_part)
    }

    /// Create a new app password for the given user.
    ///
    /// Returns the response DTO that includes the plain-text password (shown only once).
    pub async fn create(
        &self,
        user_id: Uuid,
        request: CreateAppPasswordRequestDto,
    ) -> Result<AppPasswordCreatedResponseDto, DomainError> {
        // Validate label
        let label = request.label.trim().to_string();
        if label.is_empty() || label.len() > 255 {
            return Err(DomainError::validation_error(
                "Label must be 1-255 characters",
            ));
        }

        // Fetch user for the username (needed for Basic Auth instructions)
        let user = self.user_repo.get_user_by_id(user_id).await?;
        let username = user.username().unwrap_or("").to_string();

        // Generate the plain-text token
        let plain_token = Self::generate_token();
        let prefix = plain_token[..TOKEN_PREFIX.len() + 8].to_string();

        // Hash the token for storage
        let password_hash = self.hasher.hash_password(&plain_token).await?;

        // Calculate expiration
        let expires_at = request
            .expires_in_days
            .map(|days| Utc::now() + Duration::days(days as i64));

        // Narrow at the STORE — see the note in `device_auth_service`.
        // The credential list reads this row back, so capping here makes
        // that output correct for free; the creation response below is
        // the one site that echoes rather than reads.
        let granted = CredentialKind::AppPassword
            .effective(Some(&request.scopes))
            .map_err(|e| {
                DomainError::new(
                    ErrorKind::InvalidInput,
                    "AppPassword",
                    format!("invalid scope: {e}"),
                )
            })?;

        // Create entity
        let app_password = AppPassword::new(
            user_id,
            label.clone(),
            password_hash,
            prefix.clone(),
            granted.to_wire(),
            expires_at,
            AppPasswordOrigin::User,
        );

        let saved = self.repo.create(app_password).await?;

        let expires_str = saved.expires_at.map(|dt| dt.to_rfc3339());

        // Kept because `password` below moves the token into the response.
        let plain_token_for_curl = plain_token.clone();

        Ok(AppPasswordCreatedResponseDto {
            id: saved.id.to_string(),
            label,
            password: plain_token,
            username: username.clone(),
            // The EFFECTIVE set, not the request. RFC 6749 §5.1 makes
            // `scope` required in the response whenever it differs from
            // what was asked for — and echoing the request would tell a
            // client it holds `security` when it holds three areas,
            // which it would discover only as a 403 much later. Silent
            // narrowing is defensible; unreported narrowing is not.
            scopes: granted.to_wire(),
            expires_at: expires_str,
            instructions: Self::instructions(&username, &plain_token_for_curl, &self.base_url),
        })
    }

    /// Client setup text shown with a newly issued secret.
    ///
    /// Shared by `create` and `rotate`: both hand the user a secret they
    /// must now paste into a client, and the instructions for doing so do
    /// not depend on which produced it.
    fn instructions(username: &str, password: &str, base_url: &str) -> AppPasswordInstructions {
        AppPasswordInstructions {
            davx5: format!(
                "In DAVx⁵, add account with base URL: {base_url}/webdav/\n\
                 Username: {username}\n\
                 Password: (the token shown above)"
            ),
            thunderbird: format!(
                "In Thunderbird CalDAV/CardDAV:\n\
                 URL: {base_url}/caldav/ or {base_url}/carddav/\n\
                 Username: {username}\n\
                 Password: (the token shown above)"
            ),
            rclone: format!(
                "rclone config:\n\
                 type = webdav\n\
                 url = {base_url}/webdav/\n\
                 vendor = other\n\
                 user = {username}\n\
                 pass = (the token shown above, use 'rclone obscure' to encode)"
            ),
            curl_example: format!("curl -u '{username}:{password}' -X PROPFIND {base_url}/webdav/"),
        }
    }

    /// Which of the three states a credential is in, for display.
    ///
    /// **Must agree with what the repository's Basic-auth queries do**, or
    /// the list tells a user a credential works when it does not. The two
    /// are kept in step by using the same [`IdlePolicy`]; they are not the
    /// same expression, because enforcement belongs in SQL where it can
    /// filter, and this one has to name a reason.
    ///
    /// `Disabled` wins over `Expired` when both apply: the user chose that
    /// one, and it is the state they can act on by re-enabling.
    ///
    /// The idle comparison mixes clocks in the strict sense —
    /// `last_used_at` is written by the database while this reads the app's
    /// clock — but against a window measured in months, skew between two
    /// clocks on the same deployment cannot move the answer. A
    /// shorter-window comparison would have to take its cutoff from the DB
    /// instead.
    fn status_of(&self, ap: &AppPassword) -> AppPasswordStatus {
        if !ap.active {
            return AppPasswordStatus::Disabled;
        }
        if ap.is_expired() {
            return AppPasswordStatus::Expired;
        }

        let (since, window_days) = match ap.last_used_at {
            Some(last_used) => (last_used, self.idle_policy.idle_days),
            // Never used: the clock runs from creation, on the shorter
            // window. This is also the row the janitor removes outright.
            None => (ap.created_at, self.idle_policy.unused_days),
        };
        let quiet_for = Utc::now().signed_duration_since(since);
        if quiet_for > Duration::days(i64::from(window_days)) {
            return AppPasswordStatus::Expired;
        }

        AppPasswordStatus::Active
    }

    /// Project a credential onto its list representation.
    ///
    /// One function rather than an inline mapping, because `list` and the
    /// `PATCH` response both return this shape — and a field added to one
    /// but not the other is exactly the drift that makes a client's
    /// optimistic update disagree with the next refresh.
    fn to_summary(&self, ap: AppPassword) -> AppPasswordSummaryDto {
        // Both read `ap` by reference, so they run before the struct
        // literal moves its fields out.
        let status = self.status_of(&ap);
        let origin = ap.origin.into();

        AppPasswordSummaryDto {
            id: ap.id.to_string(),
            label: ap.label,
            prefix: format!("{}...", ap.prefix),
            scopes: ap.scopes,
            created_at: ap.created_at.to_rfc3339(),
            last_used_at: ap.last_used_at.map(|dt| dt.to_rfc3339()),
            last_used_ip: ap.last_used_ip,
            last_used_ua: ap.last_used_ua,
            expires_at: ap.expires_at.map(|dt| dt.to_rfc3339()),
            status,
            origin,
        }
    }

    /// Apply a `PATCH`: whichever of enabled / scopes / deadline is present.
    ///
    /// Each field goes through its own method, so each gets its own audit
    /// line and its own cache invalidation. The re-read at the end returns
    /// the credential as it now stands rather than as the caller guessed it
    /// would — a scope request that the ceiling narrowed must come back
    /// narrowed, or the client believes it holds access it does not.
    pub async fn update(
        &self,
        user_id: Uuid,
        id: Uuid,
        request: UpdateAppPasswordRequestDto,
    ) -> Result<AppPasswordSummaryDto, DomainError> {
        // Ownership first, so an empty body against someone else's
        // credential is still a 404 rather than a silent success.
        self.owned_by(user_id, id).await?;

        if let Some(enabled) = request.enabled {
            self.set_enabled(user_id, id, enabled).await?;
        }
        if let Some(scopes) = request.scopes.as_deref() {
            self.update_scopes(user_id, id, scopes).await?;
        }
        if let Some(expires_at) = request.expires_at {
            // Present-and-null clears the deadline; absent left it alone
            // and never reaches here.
            let parsed = match expires_at {
                Some(raw) => Some(
                    DateTime::parse_from_rfc3339(&raw)
                        .map_err(|e| {
                            DomainError::new(
                                ErrorKind::InvalidInput,
                                "AppPassword",
                                format!("expires_at must be RFC 3339: {e}"),
                            )
                        })?
                        .with_timezone(&Utc),
                ),
                None => None,
            };
            self.set_expires_at(user_id, id, parsed).await?;
        }

        let updated = self.repo.get_by_id(id).await?;
        Ok(self.to_summary(updated))
    }

    /// Rotate a credential's secret and build the one-time response.
    pub async fn rotate(
        &self,
        user_id: Uuid,
        id: Uuid,
    ) -> Result<AppPasswordCreatedResponseDto, DomainError> {
        let password = self.rotate_secret(user_id, id).await?;
        let ap = self.repo.get_by_id(id).await?;

        let user = self.user_repo.get_user_by_id(user_id).await?;
        let username = user.username().unwrap_or("").to_string();

        Ok(AppPasswordCreatedResponseDto {
            id: ap.id.to_string(),
            label: ap.label,
            password: password.clone(),
            instructions: Self::instructions(&username, &password, &self.base_url),
            username,
            scopes: ap.scopes,
            expires_at: ap.expires_at.map(|dt| dt.to_rfc3339()),
        })
    }

    /// List all app passwords for a user (excludes plain-text passwords).
    pub async fn list(&self, user_id: Uuid) -> Result<AppPasswordListResponseDto, DomainError> {
        let passwords = self.repo.list_by_user(user_id).await?;
        let total = passwords.len();

        let app_passwords = passwords
            .into_iter()
            .map(|ap| self.to_summary(ap))
            .collect();

        Ok(AppPasswordListResponseDto {
            app_passwords,
            total,
        })
    }

    /// Revoke (soft-delete) an app password. Verifies ownership.
    ///
    /// Also invalidates **all** cached Basic Auth entries for the owning user
    /// so that the revocation takes effect immediately (instead of waiting
    /// Drop every cached Basic-auth verification.
    ///
    /// Called whenever a credential stops being valid: an app password
    /// revoked or deleted, or the account's password changed. Without it
    /// a revoked app password keeps authenticating for up to
    /// `BASIC_AUTH_CACHE_TTL_SECS` (300 s), because a cache hit never
    /// reaches the row that says `active = FALSE`. Revocation is the
    /// action a user takes when a credential LEAKS, so a five-minute
    /// grace is the wrong five minutes.
    ///
    /// **All of it, not one entry**, and that is forced rather than lazy:
    /// the key is `blake3(username:password)` over the PLAINTEXT, which
    /// the server never stores. Holding only a row id, there is no way to
    /// compute the key to target. The alternative is a side index from
    /// app-password id to cache key, which buys precision at the cost of
    /// a second structure to keep consistent — for an operation a human
    /// performs by hand, once.
    ///
    /// The cost is one extra Argon2id verification for each live Basic
    /// client, on their next request. Revocations are rare; wrongly
    /// authenticating a revoked credential is not a trade worth making
    /// for that.
    /// Revoke EVERY active app password for a user, and drop their cached
    /// verifications.
    ///
    /// Called when the account password changes — by the user or by an
    /// admin reset. A password change is what someone does when a
    /// credential has LEAKED, so credentials derived from the old password
    /// must stop working at the same moment, not at their own expiry.
    ///
    /// Returns the count so the caller can say how many in one audit line.
    /// Zero is normal: most users hold no app passwords.
    ///
    /// **Not called from the OPAQUE `register_finish` path**, deliberately.
    /// That endpoint writes the envelope both for a password CHANGE and
    /// for a routine silent MIGRATION on first login — revoking there
    /// would tear down every sync client the first time a legacy user
    /// logged in. The two doors that genuinely change a password are
    /// `change_password` and `admin_reset_password`, and under OPAQUE the
    /// re-registration follows `change_password` rather than replacing it.
    pub async fn revoke_all_for_user(&self, user_id: Uuid) -> Result<u64, DomainError> {
        let revoked = self.repo.revoke_all_by_user(user_id).await?;

        // Unconditionally, even when `revoked == 0`: a cached entry can
        // outlive the row it came from, so "no rows changed" is not "no
        // cache to drop".
        self.invalidate_auth_cache_for_user(user_id);

        if revoked > 0 {
            tracing::info!(
                target: "audit",
                event = "app_password.revoked_on_password_change",
                reason = "account_password_changed",
                user_id = %user_id,
                revoked = revoked,
                "👮🏻‍♂️ app passwords revoked because the account password \
                 changed — a credential derived from a leaked password must \
                 not outlive it",
            );
        }

        Ok(revoked)
    }

    pub fn invalidate_auth_cache_for_user(&self, user_id: Uuid) {
        // Targeted: only THIS user's entries. Dropping the whole cache
        // would make one user's revocation cost every other user's Basic
        // clients an Argon2id, and DAV clients poll constantly.
        if let Err(e) = self
            .auth_cache
            .invalidate_entries_if(move |_key, val| val.user_id == user_id)
        {
            // NOT `.ok()`. That is what hid this for so long: the only
            // way this errors is `InvalidationClosuresDisabled`, meaning
            // someone dropped `support_invalidation_closures()` from the
            // builder — at which point revocation silently goes back to
            // being TTL-bounded, which is the bug this whole path exists
            // to prevent.
            //
            // So: shout, then fail SAFE by dropping everything. Blunt
            // beats a revoked credential that still authenticates.
            tracing::error!(
                target: "audit",
                event = "app_password.auth_cache_invalidation_degraded",
                reason = "invalidation_closures_disabled",
                user_id = %user_id,
                error = %e,
                "👮🏻‍♂️ per-user Basic-auth invalidation failed — falling \
                 back to a full flush; restore \
                 `support_invalidation_closures()` on the cache builder",
            );
            self.auth_cache.invalidate_all();
            return;
        }

        tracing::debug!(
            target: "oxicloud::authz",
            event = "app_password.auth_cache_invalidated",
            user_id = %user_id,
            "Basic-auth cache entries dropped for the user",
        );
    }

    /// Confirm a credential exists AND belongs to the caller.
    ///
    /// **Answers `NotFound` for someone else's credential, never
    /// `AccessDenied`.** A 403 for "exists but is not yours" versus a 404
    /// for "does not exist" tells a caller which UUIDs are real, which is
    /// the enumeration leak `AGENTS.md` forbids — the real reason goes to
    /// the audit log instead. UUID entropy makes walking the space
    /// impractical, but the pattern is the rule and the fix is free.
    ///
    /// One function because delete, update and rotate all need it, and
    /// three copies of a security check drift.
    async fn owned_by(&self, user_id: Uuid, id: Uuid) -> Result<AppPassword, DomainError> {
        let ap = self
            .repo
            .get_by_id(id)
            .await
            .map_err(|_| DomainError::not_found("AppPassword", id.to_string()))?;

        if ap.user_id != user_id {
            tracing::info!(
                target: "audit",
                event = "app_password.access_rejected",
                reason = "not_owner",
                caller_id = %user_id,
                target_id = %id,
                owner_id = %ap.user_id,
                "👮🏻‍♂️ Caller tried to act on another user's app password; answered 404",
            );
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        Ok(ap)
    }

    /// Permanently delete a credential. Verifies ownership.
    ///
    /// A **hard** delete: the row is gone, not flagged. `active = FALSE` is
    /// now the user-facing *pause* ([`Self::set_enabled`]), so continuing
    /// to use it for removal would have left those two intentions sharing
    /// one column — and the janitor unable to tell a credential someone
    /// meant to keep from one nobody wanted.
    ///
    /// Consequence worth stating: this is no longer idempotent. Deleting
    /// twice answers 404 the second time, where the soft revoke answered
    /// 200 forever.
    pub async fn delete(
        &self,
        user_id: Uuid,
        id: Uuid,
    ) -> Result<AppPasswordRevokeResponseDto, DomainError> {
        // The read also names the credential in the audit line below,
        // which is the only record left once the row is gone.
        let ap = self.owned_by(user_id, id).await?;

        if !self.repo.delete_by_user_and_id(id, user_id).await? {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        // The row is gone, but a cache hit never reads the row.
        self.invalidate_auth_cache_for_user(user_id);

        tracing::info!(
            target: "audit",
            event = "app_password.deleted",
            caller_id = %user_id,
            target_id = %id,
            prefix = %ap.prefix,
            origin = %ap.origin.as_str(),
            "👮🏻‍♂️ App password permanently deleted",
        );

        Ok(AppPasswordRevokeResponseDto {
            status: "deleted".to_string(),
            id: id.to_string(),
        })
    }

    /// Turn a credential on or off, keeping its secret.
    ///
    /// A deliberate pause, distinct from deletion: re-enabling restores the
    /// **same** secret, so the client keeps working without re-pairing. That
    /// also means this is not a leak response — a credential that leaked
    /// needs [`Self::rotate_secret`] or [`Self::delete`], because anyone
    /// holding the old secret regains access the moment it is re-enabled.
    pub async fn set_enabled(
        &self,
        user_id: Uuid,
        id: Uuid,
        enabled: bool,
    ) -> Result<(), DomainError> {
        if !self.repo.set_active(id, user_id, enabled).await? {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        // Both directions, not just disabling. Enabling has nothing stale
        // to drop today, but a cache that is only invalidated on one edge
        // is the kind of asymmetry that becomes wrong when something else
        // starts caching a negative result.
        self.invalidate_auth_cache_for_user(user_id);

        tracing::info!(
            target: "audit",
            event = "app_password.status_changed",
            caller_id = %user_id,
            target_id = %id,
            enabled = enabled,
            "👮🏻‍♂️ App password enabled state changed",
        );

        Ok(())
    }

    /// Replace a credential's scopes, keeping its secret.
    ///
    /// Narrowed by the app-password ceiling exactly as at mint, so a user
    /// cannot widen their own credential into `admin` or `security`, and a
    /// request asking for more is reported narrowed rather than refused —
    /// the same contract `create` offers (RFC 6749 §5.1).
    ///
    /// Returns the scopes actually granted, which the caller must echo: a
    /// client told nothing would believe it holds what it asked for.
    pub async fn update_scopes(
        &self,
        user_id: Uuid,
        id: Uuid,
        requested: &str,
    ) -> Result<ScopeSet, DomainError> {
        let before = self.owned_by(user_id, id).await?;

        let granted = CredentialKind::AppPassword
            .effective(Some(requested))
            .map_err(|e| {
                DomainError::new(
                    ErrorKind::InvalidInput,
                    "AppPassword",
                    format!("invalid scope: {e}"),
                )
            })?;

        if !self
            .repo
            .update_scopes(id, user_id, &granted.to_wire())
            .await?
        {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        // **Load-bearing.** The Basic-auth cache carries the scope set, and
        // its previous justification was that nothing could edit this
        // column. This method is what made that false, so without this call
        // a narrowing would not take effect for up to
        // `BASIC_AUTH_CACHE_TTL_SECS` — the exact staleness the cache's own
        // doc refuses to accept for `role`.
        self.invalidate_auth_cache_for_user(user_id);

        tracing::info!(
            target: "audit",
            event = "app_password.scopes_changed",
            caller_id = %user_id,
            target_id = %id,
            from = %before.scopes,
            to = %granted.to_wire(),
            narrowed = granted.to_wire() != requested,
            "👮🏻‍♂️ App password scopes changed",
        );

        Ok(granted)
    }

    /// Issue a new secret for an existing credential.
    ///
    /// The credential keeps its identity — id, label, scopes, `created_at`,
    /// `origin` and its place in the user's list — and only the secret
    /// changes. That is the point of having this rather than
    /// delete-plus-create: someone rotating a leaked phone credential does
    /// not want their list to gain a row, lose the history, and need its
    /// scopes set up again.
    ///
    /// Returns the plain-text secret, which is shown **once**.
    pub async fn rotate_secret(&self, user_id: Uuid, id: Uuid) -> Result<String, DomainError> {
        let before = self.owned_by(user_id, id).await?;

        // Match the format the credential already had, so a NextCloud
        // client that expects `XXXXX-XXXXX-…` keeps getting it. Rotating a
        // paired credential into the other format would hand the user a
        // secret their client cannot accept.
        let is_nc_format = !before.prefix.starts_with(TOKEN_PREFIX);
        let (plain, stored, prefix) = if is_nc_format {
            // NextCloud format: the stored value is the NORMALISED one
            // (dashes stripped, upper-cased), because that is what
            // verification hashes — the client may send it either way.
            let plain = generate_nc_app_password();
            let normalized = nc_normalize_password(&plain);
            let prefix = nc_token_prefix(&normalized)?;
            (plain, normalized, prefix)
        } else {
            // `oxicloud-` format: stored as issued, and the prefix is the
            // same slice `create` takes.
            let plain = Self::generate_token();
            let prefix = plain[..TOKEN_PREFIX.len() + 8].to_string();
            (plain.clone(), plain, prefix)
        };

        let hash = self.hasher.hash_password(&stored).await?;

        if !self.repo.rotate_secret(id, user_id, &hash, &prefix).await? {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        // The old secret must stop working NOW, not within the TTL — a
        // rotate is the response to a leak, and a window in which the
        // compromised secret still authenticates is the one thing it
        // cannot have.
        self.invalidate_auth_cache_for_user(user_id);

        tracing::info!(
            target: "audit",
            event = "app_password.secret_rotated",
            caller_id = %user_id,
            target_id = %id,
            old_prefix = %before.prefix,
            new_prefix = %prefix,
            "👮🏻‍♂️ App password secret rotated",
        );

        Ok(plain)
    }

    /// Set or clear the explicit deadline on a credential.
    ///
    /// Rarely used: a credential normally dies by going quiet. This is for
    /// the case that genuinely wants a date — a script's credential, or a
    /// contractor's.
    pub async fn set_expires_at(
        &self,
        user_id: Uuid,
        id: Uuid,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(), DomainError> {
        if !self.repo.set_expires_at(id, user_id, expires_at).await? {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }

        // A deadline brought forward must bite immediately; one pushed back
        // must not leave a refusal cached.
        self.invalidate_auth_cache_for_user(user_id);

        tracing::info!(
            target: "audit",
            event = "app_password.expiry_changed",
            caller_id = %user_id,
            target_id = %id,
            expires_at = ?expires_at,
            "👮🏻‍♂️ App password deadline changed",
        );

        Ok(())
    }

    /// Verify username + app password for HTTP Basic Auth.
    ///
    /// Returns `(user_id, username, email, role)` on success.
    ///
    /// Handles both `oxicloud-` format and Nextcloud format (`XXXXX-XXXXX-...`)
    /// passwords. Uses prefix-based DB lookup to minimize Argon2id attempts.
    ///
    /// Successful verifications are cached for `BASIC_AUTH_CACHE_TTL_SECS`
    /// keyed by `blake3(username:password)`.  Failed verifications are
    /// **never** cached, preserving the full Argon2id cost as a brute-force
    /// deterrent.
    pub async fn verify_basic_auth(
        &self,
        username: &str,
        password: &str,
        ip: Option<&str>,
        ua: Option<&str>,
    ) -> Result<(Uuid, Arc<str>, Arc<str>, ScopeSet), DomainError> {
        // ── 1. Compute cache key = blake3("username:password") ────────
        // Stream the parts into an incremental hasher instead of
        // `blake3::hash(format!("{username}:{password}").as_bytes())` — the
        // `format!` heap-allocated one throw-away `String` per request (this
        // runs before the cache lookup, so even cache hits paid it), and DAV
        // sync clients hammer Basic auth on every request. Byte-identical key:
        // blake3 is a stream hash, so `hash(a || ":" || b)` == feeding the same
        // bytes in order (benches/ROUND19.md §M1).
        //
        // `ip` and `ua` are deliberately NOT part of the key. Keying on
        // them would fragment the cache per source address — destroying
        // the single-flight coalescing above, restoring the Argon2id
        // thundering herd, and handing anyone who can vary a header cheap
        // cache evictions. They are passed to the uncached future instead,
        // so they are recorded by whichever request happens to miss.
        let cache_key: [u8; 32] = {
            let mut h = blake3::Hasher::new();
            h.update(username.as_bytes());
            h.update(b":");
            h.update(password.as_bytes());
            h.finalize().into()
        };

        // ── 2. Single-flight cache lookup ─────────────────────────────
        // Concurrent misses on the same credential coalesce into ONE
        // full verification: DAV sync clients hold 4-8 parallel
        // connections, so an expiring cache entry used to fan out into
        // K simultaneous Argon2id runs (~100-300 ms CPU + 64 MiB RAM
        // apiece) every TTL — a recurring p99 spike on every DAV
        // surface (8 -> 1 verifications, benches/AUTH-HERD.md).
        // `try_get_with` caches only `Ok` results, so failed
        // verifications are still never cached, preserving the full
        // Argon2id cost as a brute-force deterrent.
        let result = self
            .auth_cache
            .try_get_with(
                cache_key,
                self.verify_basic_auth_uncached(username, password, ip, ua),
            )
            .await
            .map_err(
                |e: std::sync::Arc<DomainError>| match std::sync::Arc::try_unwrap(e) {
                    Ok(err) => err,
                    // Another coalesced waiter still holds the Arc — rebuild
                    // an equivalent error (the source chain isn't clonable).
                    Err(shared) => {
                        DomainError::new(shared.kind, shared.entity_type, shared.message.clone())
                    }
                },
            )?;
        Ok((result.user_id, result.username, result.email, result.scopes))
    }

    /// The uncached Basic Auth slow path: user lookup, prefix-scoped
    /// candidate fetch, Argon2id verification. Runs at most once per
    /// credential per TTL — `verify_basic_auth` coalesces concurrent
    /// callers onto a single in-flight instance of this future.
    async fn verify_basic_auth_uncached(
        &self,
        username: &str,
        password: &str,
        ip: Option<&str>,
        ua: Option<&str>,
    ) -> Result<CachedBasicAuthResult, DomainError> {
        let user = self
            .user_repo
            .get_user_by_username(username)
            .await
            .map_err(|_| DomainError::unauthorized("Invalid username or app password"))?;

        if !user.is_active() {
            return Err(DomainError::unauthorized(
                "Invalid username or app password",
            ));
        }

        let Some((verify_password, prefix)) = resolve_secret_form(password) else {
            return Err(DomainError::unauthorized(
                "Invalid username or app password",
            ));
        };

        // Use prefix-based lookup for efficiency (fewer Argon2id attempts)
        let candidates = self
            .repo
            .get_active_by_user_prefix(user.id(), &prefix, self.idle_policy)
            .await?;

        if candidates.is_empty() {
            return Err(DomainError::unauthorized(
                "Invalid username or app password",
            ));
        }

        for ap in &candidates {
            if let Ok(true) = self
                .hasher
                .verify_password(&verify_password, &ap.password_hash)
                .await
            {
                // The credential is proven, so run the full account
                // admission — the same rule every login door uses, so a
                // rule added to it reaches this door too. An app password
                // has no login phase of its own (every request is one),
                // which is exactly why this was the door that got
                // forgotten: the `is_active` pre-filter above looks like
                // the account check, and the email half was missing.
                //
                // The real reason goes to the audit log while the caller
                // still gets the generic "invalid username or app
                // password" below — the anti-enumeration pattern in
                // AGENTS.md. A DAV client could not act on "email not
                // verified" anyway.
                //
                // NOTE: the caller caches this result for
                // `BASIC_AUTH_CACHE_TTL`, so a deactivation or a policy
                // change takes effect within that window rather than
                // instantly — the same bound as the user-flags cache.
                if crate::application::services::auth_application_service::check_account_admission(
                    &user,
                    self.require_verified_email,
                    "app_password",
                )
                .is_err()
                {
                    return Err(DomainError::unauthorized(
                        "Invalid username or app password",
                    ));
                }

                let _ = self.repo.touch_last_used(ap.id, ip, ua).await;

                // Caching happens in `verify_basic_auth`: `try_get_with`
                // stores this value under the blake3 key on return.
                return Ok(CachedBasicAuthResult {
                    scopes: ScopeSet::from_credential(Some(&ap.scopes)),
                    user_id: user.id(),
                    username: Arc::from(user.username().unwrap_or("")),
                    email: Arc::from(user.email()),
                });
            }
        }

        Err(DomainError::unauthorized(
            "Invalid username or app password",
        ))
    }

    // ========================================================================
    // Nextcloud-format app password methods
    // ========================================================================

    /// Create a Nextcloud-format app password (`XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`).
    ///
    /// Returns `(id, plain_password)`.
    ///
    /// Scopes come from [`CredentialKind::AppPassword`], the same way
    /// [`Self::create`] gets them. This wrote the literal `"all"` until the
    /// credential-scope work made the column load-bearing, and `"all"` does
    /// not parse — no `oxicloud:` prefix, not one of the three legacy
    /// aliases — so `ScopeSet::from_credential` failed CLOSED to
    /// `ScopeSet::empty()` and the credential reached NOTHING.
    ///
    /// This is the Login Flow v2 mint, so every NextCloud client paired
    /// through a browser came through here: one dead credential per
    /// pairing, and re-pairing to fix the sync failure minted another.
    pub async fn create_nc(
        &self,
        user_id: Uuid,
        label: &str,
    ) -> Result<(Uuid, String), DomainError> {
        let password = generate_nc_app_password();
        let normalized = nc_normalize_password(&password);
        let prefix = nc_token_prefix(&normalized)?;
        let hash = self.hasher.hash_password(&normalized).await?;

        // `effective(None)` rather than a literal: it is the only path that
        // applies the kind's ceiling, so this mint cannot drift from
        // `create`'s. It is also what makes `default_scopes()` reachable —
        // the REST DTOs supply a serde default string, so `effective` is
        // never called with `None` on that path.
        let granted = CredentialKind::AppPassword.effective(None).map_err(|e| {
            DomainError::new(
                ErrorKind::InvalidInput,
                "AppPassword",
                format!("invalid scope: {e}"),
            )
        })?;

        let ap = AppPassword::new(
            user_id,
            label.to_string(),
            hash,
            prefix,
            granted.to_wire(),
            None,
            AppPasswordOrigin::Nextcloud,
        );

        let saved = self.repo.create(ap).await?;
        Ok((saved.id, password))
    }

    /// Revoke an app password by matching the raw password value.
    /// Scoped to the authenticated user (fixes I3 — no global prefix search).
    pub async fn delete_by_password(
        &self,
        user_id: Uuid,
        password: &str,
    ) -> Result<bool, DomainError> {
        // Both formats. This path handled ONLY the NextCloud one, so an
        // `oxicloud-`-prefixed secret normalised to prefix `OXICLOUD`,
        // matched no row, and the caller reported success having deleted
        // nothing — a user-created credential could not be logged out at
        // all. (#900 side finding.)
        let Some((verify_password, prefix)) = resolve_secret_form(password) else {
            return Ok(false);
        };

        // `_any`, not the authentication lookup: a user logging a client
        // out must be able to remove a credential that has gone quiet,
        // been disabled or passed its deadline. Filtering those out would
        // mean the stalest credentials — the ones most worth removing —
        // were the only ones that could not be.
        let candidates = self.repo.get_by_user_prefix_any(user_id, &prefix).await?;

        for ap in candidates {
            if let Ok(true) = self
                .hasher
                .verify_password(&verify_password, &ap.password_hash)
                .await
            {
                // A DELETE, not a revoke: a client discarding its own
                // credential on logout has nothing to reuse it for, since
                // `create_nc` mints afresh on every login flow. Keeping the
                // row would also accumulate forever — a
                // disabled-and-previously-used credential matches neither
                // janitor rule.
                if !self.repo.delete_by_user_and_id(ap.id, user_id).await? {
                    // Lost a race with another logout or a delete; the
                    // credential is gone either way, which is what the
                    // caller asked for.
                    return Ok(true);
                }
                self.invalidate_auth_cache_for_user(user_id);

                tracing::info!(
                    target: "audit",
                    event = "app_password.deleted",
                    reason = "client_logout",
                    caller_id = %user_id,
                    target_id = %ap.id,
                    prefix = %ap.prefix,
                    origin = %ap.origin.as_str(),
                    "👮🏻‍♂️ App password deleted by its own client on logout",
                );
                return Ok(true);
            }
        }

        // **Returns false rather than Ok(()).** This path used to answer
        // success unconditionally, so a logout that matched nothing told
        // the client its token was dead while it kept working — the
        // dangerous direction for a logout, and a violation of the rule
        // that skipped work must never report success. The caller decides
        // what to do with `false`; it must not claim success.
        tracing::info!(
            target: "audit",
            event = "app_password.delete_missed",
            reason = "no_matching_credential",
            caller_id = %user_id,
            prefix = %prefix,
            "👮🏻‍♂️ Client logout matched no app password; nothing was deleted",
        );
        Ok(false)
    }

    /// List app passwords for a user (simple summary for NC UI).
    pub async fn list_nc(&self, user_id: Uuid) -> Result<Vec<AppPassword>, DomainError> {
        self.repo.list_by_user(user_id).await
    }

    /// Delete an app password by ID, scoped to the owning user.
    pub async fn delete_by_user(&self, id: Uuid, user_id: Uuid) -> Result<(), DomainError> {
        let deleted = self.repo.delete_by_user_and_id(id, user_id).await?;
        if deleted {
            // A DELETED row cannot be re-read at all, so a surviving
            // cache entry is strictly worse here than for a revoke.
            self.invalidate_auth_cache_for_user(user_id);
        }
        if !deleted {
            return Err(DomainError::new(
                ErrorKind::NotFound,
                "AppPassword",
                "App password not found",
            ));
        }
        Ok(())
    }
}

// ============================================================================
// Nextcloud app password helpers (module-private)
// ============================================================================

/// Resolve a presented secret into `(value_to_verify, prefix_to_look_up)`.
///
/// Two credential formats exist and they are keyed differently:
///
/// - `oxicloud-…` is verified as issued, with a 17-char prefix;
/// - NextCloud `XXXXX-XXXXX-…` is NORMALISED first — dashes stripped,
///   upper-cased, because a client may send it either way — and keyed on
///   the first 8 characters of that.
///
/// Shared rather than inlined per caller, and that is not tidiness: the OCS
/// logout path had only the NextCloud branch, so it normalised an
/// `oxicloud-` secret to prefix `OXICLOUD`, matched no row, and reported
/// success having revoked nothing. A user-created credential could not be
/// logged out at all.
fn resolve_secret_form(password: &str) -> Option<(String, String)> {
    if password.starts_with(TOKEN_PREFIX) {
        let prefix = password
            .get(..TOKEN_PREFIX.len() + 8)
            .unwrap_or(password)
            .to_string();
        return Some((password.to_string(), prefix));
    }

    let normalized = nc_normalize_password(password);
    nc_token_prefix(&normalized)
        .ok()
        .map(|prefix| (normalized, prefix))
}

/// Generate a Nextcloud-format app password: `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`
/// using rejection sampling to avoid modulo bias.
fn generate_nc_app_password() -> String {
    let mut rng = rand_core::OsRng;
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let len = chars.len() as u32; // 36
    let mut groups = Vec::with_capacity(NC_APP_PASSWORD_GROUPS);

    for _ in 0..NC_APP_PASSWORD_GROUPS {
        let mut group = String::with_capacity(NC_APP_PASSWORD_GROUP_LEN);
        for _ in 0..NC_APP_PASSWORD_GROUP_LEN {
            let threshold = u32::MAX - (u32::MAX % len);
            let idx = loop {
                let val = rng.next_u32();
                if val < threshold {
                    break (val % len) as usize;
                }
            };
            group.push(chars[idx] as char);
        }
        groups.push(group);
    }

    groups.join("-")
}

/// Normalize a Nextcloud-format password: strip dashes/whitespace, uppercase.
fn nc_normalize_password(password: &str) -> String {
    password
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Extract the first 8 characters as the token prefix for DB lookup.
fn nc_token_prefix(normalized: &str) -> Result<String, DomainError> {
    if normalized.len() < NC_PREFIX_LEN {
        return Err(DomainError::new(
            ErrorKind::InvalidInput,
            "AppPassword",
            "App password too short",
        ));
    }
    Ok(normalized[..NC_PREFIX_LEN].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: `create_nc` stored the literal `"all"`, which
    /// `ScopeSet::parse` rejects — no `oxicloud:` prefix, not one of the
    /// three legacy aliases. `from_credential` fails CLOSED, so every
    /// NextCloud Login Flow v2 pairing got a credential resolving to
    /// `ScopeSet::empty()`: Basic auth succeeded, then every scoped
    /// request 403'd.
    ///
    /// **This test would NOT have caught that bug, and says so on purpose.**
    /// It never calls `create_nc`; the round-trip below was green the whole
    /// time the literal was shipping. The regression pins are
    /// `nc_login_flow_v2_drive_picker.hurl` Step J and `oidc.hurl` Step
    /// 12K, which USE the minted credential over PROPFIND — the only layer
    /// that can see a mint writing the wrong string, since the service holds
    /// a concrete repository and hasher rather than ports, so there is no
    /// seam to mock `create_nc` against.
    ///
    /// What it does pin is the invariant underneath that bug: `to_wire` and
    /// `parse` must agree, so a set that is minted reads back as the same
    /// set. If they ever diverge, EVERY credential resolves to `empty()` and
    /// fails closed — the same symptom, server-wide rather than one mint.
    /// Cheap, server-free, and worth keeping for that; just not the pin.
    #[test]
    fn minted_scopes_survive_the_read_path() {
        let granted = CredentialKind::AppPassword
            .effective(None)
            .expect("the kind's own default must parse");
        assert_ne!(granted, ScopeSet::empty(), "a mint that grants nothing");

        let stored = granted.to_wire();
        assert_eq!(
            ScopeSet::from_credential(Some(&stored)),
            granted,
            "stored `{stored}` did not read back as the set that was minted"
        );
    }

    #[test]
    fn test_generate_nc_app_password_format() {
        let password = generate_nc_app_password();
        let groups: Vec<&str> = password.split('-').collect();
        assert_eq!(groups.len(), NC_APP_PASSWORD_GROUPS);
        for group in &groups {
            assert_eq!(group.len(), NC_APP_PASSWORD_GROUP_LEN);
            assert!(group.chars().all(|c| c.is_ascii_alphanumeric()));
        }
    }

    #[test]
    fn test_nc_normalize_password_strips_dashes_and_whitespace() {
        assert_eq!(
            nc_normalize_password("AB12C-DE34F-GH56I"),
            "AB12CDE34FGH56I"
        );
    }

    #[test]
    fn test_nc_normalize_password_uppercases() {
        assert_eq!(nc_normalize_password("abc-def"), "ABCDEF");
    }

    #[test]
    fn test_nc_token_prefix_extracts_first_8_chars() {
        assert_eq!(nc_token_prefix("ABCDEFGHIJKLMNOP").unwrap(), "ABCDEFGH");
    }

    #[test]
    fn test_nc_token_prefix_too_short() {
        assert!(nc_token_prefix("SHORT").is_err());
    }

    #[test]
    fn test_generated_nc_password_produces_valid_prefix() {
        let password = generate_nc_app_password();
        let normalized = nc_normalize_password(&password);
        let prefix = nc_token_prefix(&normalized);
        assert!(prefix.is_ok());
        assert_eq!(prefix.unwrap().len(), NC_PREFIX_LEN);
    }
}
