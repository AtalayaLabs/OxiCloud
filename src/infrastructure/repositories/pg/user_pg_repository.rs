use futures::future::BoxFuture;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use uuid::Uuid;

use crate::application::ports::auth_ports::UserStoragePort;
use crate::common::errors::DomainError;
use crate::domain::entities::user::{User, UserFlags, UserRole};
use crate::domain::repositories::user_repository::{
    StorageStats, UserRepository, UserRepositoryError, UserRepositoryResult,
};
use crate::infrastructure::repositories::pg::pg_error;
use crate::infrastructure::repositories::pg::transaction_utils::with_transaction;

/// How far back `get_user_flags` carries revoked session ids.
///
/// A session revoked longer ago than this cannot have a live access
/// token, so remembering its id would only grow a cache entry that sits
/// on every authenticated request. The window must therefore be at
/// least the access-token lifetime — were it shorter, a revoked
/// session's token would start being ACCEPTED again the moment its id
/// aged out of the set, which is worse than never having had the check.
///
/// 24 h against a 1 h default leaves a wide margin, and the set stays
/// tiny in practice: it holds only the sessions ONE user revoked in the
/// last day, which is normally none. `AuthConfig::validate` warns if the
/// configured access-token lifetime ever approaches this.
///
/// A constant rather than a parameter because `UserPgRepository` is
/// constructed in eleven places, most of which have nothing to do with
/// authentication and no business knowing a token lifetime.
const REVOKED_SID_WINDOW_SECS: i64 = 86_400;

// Implement From<sqlx::Error> for UserRepositoryError to allow automatic conversions
impl From<sqlx::Error> for UserRepositoryError {
    fn from(err: sqlx::Error) -> Self {
        UserPgRepository::map_sqlx_error(err)
    }
}

/// WHERE clause shared by `search_users` and `search_usernames` — the two
/// halves of the sharee autocomplete, one returning rows and one just the
/// usernames.
///
/// It matches on everything a person is known by: username, e-mail, given
/// name, family name, and the two names joined, so "ada lovelace" finds a row
/// that stores them in separate columns. `$1` is the caller's `%pattern%` and
/// `$3` is the include-externals flag.
///
/// Extracted because the predicate used to be written out twice, with the
/// second copy carrying a comment promising it was "the same predicate" —
/// the arrangement that let the username-only path drift. It was also the
/// reason a lookup by first name found nobody: the old predicate read
/// username and e-mail alone, and the share dialog's own client-side filter
/// matched names but never the username, so neither surface covered all four.
///
/// `coalesce` because `username`, `given_name` and `family_name` are all
/// nullable; a NULL would make the comparison NULL rather than false, which
/// is harmless inside this OR but obscures what the clause is asserting.
const USER_SEARCH_PREDICATE: &str = "(
                      coalesce(username, '')    ILIKE $1
                   OR email                     ILIKE $1
                   OR coalesce(given_name, '')  ILIKE $1
                   OR coalesce(family_name, '') ILIKE $1
                   OR trim(coalesce(given_name, '') || ' ' || coalesce(family_name, '')) ILIKE $1
                  )
              AND ($3 OR is_external = FALSE)";

pub struct UserPgRepository {
    pool: Arc<PgPool>,
}

impl UserPgRepository {
    pub async fn create_sso_pending_user(&self, user: User) -> UserRepositoryResult<User> {
        self.insert_user(user, true).await
    }
    pub async fn is_sso_pending(&self, id: Uuid) -> UserRepositoryResult<bool> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM auth.users WHERE id = $1 AND sso_pending)")
            .bind(id)
            .fetch_one(&*self.pool)
            .await
            .map_err(Self::map_sqlx_error)
    }
    pub async fn claim_sso_pending_identity(
        &self,
        id: Uuid,
        issuer: &str,
        subject: &str,
        email: &str,
    ) -> Result<(), DomainError> {
        // Claim only the explicit admin approval. Credentials are deliberately
        // neither predicates nor updated columns: password/OPAQUE remain usable.
        let result = sqlx::query(
            "UPDATE auth.users SET federation_kind = 'oidc', federation_issuer = $2,
             federation_subject = $3, sso_pending = FALSE, updated_at = NOW()
             WHERE id = $1 AND sso_pending AND federation_kind IS NULL
             AND role = 'user' AND active AND NOT is_external
             AND identity_lookup_email = $4
             AND (SELECT count(*) FROM auth.users WHERE identity_lookup_email = $4) = 1",
        )
        .bind(id)
        .bind(issuer)
        .bind(subject)
        .bind(email)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        if result.rows_affected() != 1 {
            return Err(DomainError::already_exists(
                "User",
                "SSO invitation changed or was already claimed",
            ));
        }
        Ok(())
    }
    async fn insert_user(&self, user: User, sso_pending: bool) -> UserRepositoryResult<User> {
        // Create a copy of the user for the closure
        let user_clone = user.clone();

        with_transaction(&self.pool, "create_user", |tx| {
            // We need to move the closure into a BoxFuture to return inside
            // the with_transaction call
            Box::pin(async move {
                // Use getters to extract the values
                // Convert user.role() to string to pass it as plain text
                let role_str = user_clone.role().to_string();

                // Modify the SQL to do an explicit cast to the auth.userrole type
                // `image` is included here (was missing pre-fix); without
                // it a JIT-provisioned OIDC user landed in the row with
                // a NULL profile picture even when the IdP's `picture`
                // claim was non-empty. `update_user` already wrote the
                // column so existing-user re-logins worked, but the
                // first-time INSERT silently dropped it — surfaced by
                // tests/oidc/oidc.hurl Step 6 asserting on `$.image`.
                let _result = sqlx::query(
                    r#"
                        INSERT INTO auth.users (
                            id, username, email, password_hash, role,
                            storage_quota_bytes, storage_used_bytes,
                            created_at, updated_at, last_login_at, active,
                            federation_kind, federation_issuer, federation_subject,
                            image, image_source, is_external,
                            given_name, family_name, email_verified_at,
                            preferred_locale, notify_on_share, ui_preferences, sso_pending
                        ) VALUES (
                            $1, $2, $3, $4, $5::auth.userrole, $6, $7, $8, $9, $10, $11,
                            $12, $13, $14, $15,
                            CASE WHEN $15::text IS NOT NULL AND $13::text IS NOT NULL THEN 'idp' ELSE 'user' END,
                            $16, $17, $18, $19, $20, $21, $22, $23
                        )
                        RETURNING *
                        "#,
                )
                .bind(user_clone.id())
                .bind(user_clone.username())
                .bind(user_clone.email())
                .bind(user_clone.password_hash())
                .bind(&role_str) // Convert to string but with explicit cast in SQL
                .bind(user_clone.storage_quota_bytes())
                .bind(user_clone.storage_used_bytes())
                .bind(user_clone.created_at())
                .bind(user_clone.updated_at())
                .bind(user_clone.last_login_at())
                .bind(user_clone.is_active())
                .bind(user_clone.federation_kind().map(|k| k.as_str()))
                .bind(user_clone.federation_issuer())
                .bind(user_clone.federation_subject())
                .bind(user_clone.image())
                .bind(user_clone.is_external())
                .bind(user_clone.given_name())
                .bind(user_clone.family_name())
                .bind(user_clone.email_verified_at())
                .bind(user_clone.preferred_locale())
                .bind(user_clone.notify_on_share())
                // ui_preferences bind: always a JSON object. `User::new`
                // initialises the bag to `{}`; ownership stays with the
                // repo for shallow-merge writes via `update_ui_preferences`.
                .bind(user_clone.ui_preferences())
                .bind(sso_pending)
                .execute(&mut **tx)
                .await
                .map_err(Self::map_sqlx_error)?;

                // We could perform additional operations here,
                // such as configuring permissions, roles, etc.

                Ok(user_clone)
            }) as BoxFuture<'_, UserRepositoryResult<User>>
        })
        .await?;

        Ok(user) // Return the original user for simplicity
    }

    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    /// Borrowed access to the connection pool. Exposed so callers can
    /// open transactions that span this repo and other repos / hooks
    /// (e.g. `AuthApplicationService::delete_user_admin` opening a tx
    /// that wraps the lifecycle dispatcher + the DELETE).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Parse the `role::text` projection that every user SELECT in this
    /// file carries as `role_text`.
    ///
    /// **Fail-closed.** An absent or unrecognised value is a corrupt row,
    /// not a regular user. Twelve callsites previously spelled this as
    /// `match … { Some("admin") => Admin, _ => User }`, which
    /// [`UserRole::from_stored`] exists to retire — its own docs call that
    /// shape fail-OPEN, because an unrecognised value silently became a
    /// real account.
    ///
    /// The column is `auth.userrole NOT NULL`, so reaching the error means
    /// the database holds a role this binary does not know — in practice a
    /// rollback to a binary older than the schema. Erroring loudly is the
    /// point: the alternative is silently downgrading whoever holds the
    /// unknown role, which for a privileged role is a privilege change no
    /// operator asked for and nobody would see.
    fn role_from_row(row: &sqlx::postgres::PgRow) -> UserRepositoryResult<UserRole> {
        let raw: Option<String> = row.try_get("role_text").unwrap_or(None);
        match raw.as_deref().and_then(UserRole::from_stored) {
            Some(role) => Ok(role),
            None => Err(UserRepositoryError::DatabaseError(format!(
                "unrecognised auth.users.role {:?} — schema and binary disagree",
                raw.as_deref().unwrap_or("<null>")
            ))),
        }
    }

    // Helper method to map SQL errors to domain errors
    pub fn map_sqlx_error(err: sqlx::Error) -> UserRepositoryError {
        // Transience is asked FIRST, because the arms below are about
        // what the database said and this one is about whether it said
        // anything. A pool timeout or a dropped connection used to land
        // in the catch-all and become an opaque 500, which left callers
        // that have to act on the answer — the auth gates reading
        // `get_user_flags` — unable to tell "no such user" from "no
        // reply". See `pg_error::is_transient`.
        if pg_error::is_transient(&err) {
            return UserRepositoryError::Transient(format!("Database unavailable: {}", err));
        }
        match err {
            sqlx::Error::RowNotFound => UserRepositoryError::NotFound("User not found".to_string()),
            sqlx::Error::Database(db_err) => {
                if db_err.code().is_some_and(|code| code == "23505") {
                    // PostgreSQL uniqueness violation code
                    UserRepositoryError::AlreadyExists("User or email already exists".to_string())
                } else {
                    UserRepositoryError::DatabaseError(format!("Database error: {}", db_err))
                }
            }
            _ => UserRepositoryError::DatabaseError(format!("Database error: {}", err)),
        }
    }

    /// Fetch only the authorization-relevant flags of a user. Not part of
    /// the `UserRepository` trait — called directly from
    /// `AuthApplicationService::get_user_flags`.
    ///
    /// Deliberately selects three tiny columns instead of the full row:
    /// the full-row SELECT includes `image` (a data URI of up to 512 KiB),
    /// which per-request middleware guards were paying on every WebDAV /
    /// CalDAV / CardDAV request just to read `is_external` or `role`.
    pub async fn get_user_flags(&self, id: Uuid) -> UserRepositoryResult<UserFlags> {
        let row = sqlx::query(
            r#"
            SELECT u.role::text as role_text,
                   u.is_external,
                   u.active,
                   u.force_password_change_at_next_login,
                   u.sessions_valid_from,
                   COALESCE(
                       ARRAY(
                           SELECT s.id
                             FROM auth.sessions s
                            WHERE s.user_id = u.id
                              AND s.revoked
                              AND s.revoked_at > NOW() - make_interval(secs => $2::double precision)
                       ),
                       '{}'
                   ) AS revoked_session_ids
              FROM auth.users u
             WHERE u.id = $1
            "#,
        )
        .bind(id)
        .bind(REVOKED_SID_WINDOW_SECS as f64)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let role = Self::role_from_row(&row)?;

        Ok(UserFlags {
            role,
            is_external: row.get("is_external"),
            active: row.get("active"),
            force_password_change: row.get("force_password_change_at_next_login"),
            sessions_valid_from: row.get("sessions_valid_from"),
            revoked_session_ids: row.get::<Vec<Uuid>, _>("revoked_session_ids").into(),
        })
    }

    /// Fetch only `(storage_used_bytes, storage_quota_bytes)`. Not part of
    /// the `UserRepository` trait — called from `StorageUsageService`.
    ///
    /// Same rationale as [`Self::get_user_flags`]: the full-row SELECT drags
    /// `image` (a data URI of up to 512 KiB), `password_hash`,
    /// `ui_preferences`, … across the wire, and the quota path runs on every
    /// folder PROPFIND and every upload quota check just to read two i64s.
    /// Measured in `benches/QUOTA-PATH.md`.
    pub async fn get_storage_usage(&self, id: Uuid) -> UserRepositoryResult<(i64, i64)> {
        let row = sqlx::query(
            r#"
            SELECT storage_used_bytes, storage_quota_bytes
            FROM auth.users
            WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok((
            row.get("storage_used_bytes"),
            row.get("storage_quota_bytes"),
        ))
    }

    /// Read `force_password_change_at_next_login`. Written TRUE by the
    /// admin password-reset flow (via `OpaquePgRepository::clear_registration`,
    /// which sets it alongside the envelope invalidation in one UPDATE)
    /// and by admin-side `set_user_password`. Cleared on a successful
    /// user-initiated `change_password`.
    ///
    /// Reads via a single-column SELECT to avoid dragging the full row
    /// (with its up-to-512 KiB `image`) on every login-response mint.
    /// Returns `false` for missing users so the login path — which has
    /// already resolved the user by id — treats a lost race the same
    /// as "flag not set" rather than surfacing a 5xx.
    pub async fn is_force_password_change(&self, id: Uuid) -> UserRepositoryResult<bool> {
        let row: Option<(bool,)> = sqlx::query_as(
            r#"
            SELECT force_password_change_at_next_login
              FROM auth.users
             WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    /// Clear `force_password_change_at_next_login`. Called by the
    /// change-password flow on success so a legitimate self-service
    /// password rotation lifts the admin-set "temporary" marker in
    /// one round-trip.
    ///
    /// Deliberately does NOT gate on the current value — flipping FALSE
    /// to FALSE is a no-op at the row level. That keeps the caller from
    /// needing a read-modify-write.
    /// Stamp the revocation cutoff: every token already issued to this
    /// user stops being accepted, now, rather than at its next refresh.
    ///
    /// `NOW()` comes from the DATABASE clock, not the app's. The value is
    /// compared against a JWT `iat` minted from the app clock, so the two
    /// must not drift apart — and the DB clock is the one every node
    /// agrees on. Taking it from the app would let a node whose clock
    /// runs fast revoke tokens a peer is still minting.
    ///
    /// Callers must invalidate the user's `UserFlags` cache entry
    /// afterwards, or the cutoff is not observed until the TTL rolls.
    pub async fn set_sessions_valid_from_now(&self, id: Uuid) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
               SET sessions_valid_from = NOW()
             WHERE id = $1
            "#,
        )
        .bind(id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(())
    }

    pub async fn clear_force_password_change(&self, id: Uuid) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
               SET force_password_change_at_next_login = FALSE
             WHERE id = $1
            "#,
        )
        .bind(id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(())
    }

    /// Set `force_password_change_at_next_login = TRUE`. Used by
    /// admin-initiated password reset when the OPAQUE substrate is NOT
    /// wired. When it IS wired, callers should prefer
    /// `OpaquePgRepository::clear_registration` which does the same
    /// flag flip AND invalidates the OPAQUE envelope in one UPDATE
    /// (see the port doc on `clear_registration` for the atomicity
    /// contract). This method exists so OPAQUE-off deployments still
    /// get the "admin's temp password prompts change on next login"
    /// behaviour without having to depend on the OPAQUE code path.
    pub async fn set_force_password_change(&self, id: Uuid) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
               SET force_password_change_at_next_login = TRUE
             WHERE id = $1
            "#,
        )
        .bind(id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(())
    }

    /// Updates a user's profile image (URL or data URI). Not part of the
    /// `UserRepository` trait — called directly from `AuthApplicationService`.
    pub async fn update_image(
        &self,
        user_id: Uuid,
        image: Option<String>,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET image = $2, image_source = 'user', updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(&image)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(())
    }

    /// Shallow-merge a partial UI-preferences patch into
    /// `ui_preferences`. The Postgres `||` operator merges top-level
    /// keys — `{"a":1,"b":2} || {"b":3,"c":4}` → `{"a":1,"b":3,"c":4}`,
    /// which is exactly the semantic PATCH callers want: a partial
    /// write only touches the keys it mentions, so a preference set on
    /// one device isn't wiped by a partial write from another.
    ///
    /// `jsonb_strip_nulls` removes any key whose incoming value is
    /// null, giving callers a documented delete-a-key path (`PATCH
    /// {"foo": null}` clears `foo`). Nested nulls inside a value
    /// object survive — we only strip at the top level via the merge
    /// result.
    ///
    /// Not part of the `UserRepository` trait — called directly from
    /// `AuthApplicationService::update_profile`. Bumps `updated_at`
    /// so the standard "when did this row change" audits stay useful.
    ///
    /// The CHECK constraints
    /// (`users_ui_preferences_is_object` + `_size_cap`) enforce shape
    /// and cap at the schema layer; a violating patch surfaces as an
    /// sqlx error and returns to the handler as 400.
    pub async fn update_ui_preferences(
        &self,
        user_id: Uuid,
        patch: &serde_json::Value,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET ui_preferences = jsonb_strip_nulls(ui_preferences || $2::jsonb),
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(patch)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;
        Ok(())
    }
}

impl UserRepository for UserPgRepository {
    /// Creates a new user using a transaction
    async fn create_user(&self, user: User) -> UserRepositoryResult<User> {
        self.insert_user(user, false).await
    }

    /// Gets a user by ID
    async fn get_user_by_id(&self, id: Uuid) -> UserRepositoryResult<User> {
        let row = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        // Convert role string to UserRole enum
        let role = Self::role_from_row(&row)?;

        Ok(User::from_data_full(
            row.get("id"),
            row.get("username"),
            row.get("email"),
            row.get("password_hash"),
            role,
            row.get("storage_quota_bytes"),
            row.get("storage_used_bytes"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("last_login_at"),
            row.get("active"),
            row.get::<Option<String>, _>("federation_kind")
                .as_deref()
                .and_then(crate::domain::entities::user::FederationKind::parse),
            row.get("federation_issuer"),
            row.get("federation_subject"),
            row.get("image"),
            row.get("is_external"),
            row.get("given_name"),
            row.get("family_name"),
            row.get("email_verified_at"),
            row.get("preferred_locale"),
            row.get("notify_on_share"),
            row.get::<serde_json::Value, _>("ui_preferences"),
        ))
    }

    async fn get_user_with_derived_flags(
        &self,
        id: Uuid,
    ) -> UserRepositoryResult<(
        User,
        crate::domain::repositories::user_repository::UserDerivedFlags,
    )> {
        // Same column set as `get_user_by_id` plus the three IS-NOT-NULL
        // derivations for auth-capability flags AND the EXISTS scalar
        // for `is_online`. The `interval` argument is bound as `$2`
        // (seconds, `ONLINE_WINDOW.as_secs_f64()`) via
        // `make_interval(secs => $2)` — same pattern as
        // `session_liveness_gauges.rs`. Partial index
        // `idx_sessions_last_seen_at WHERE revoked = FALSE` covers the
        // EXISTS scan, so per-row cost is ~μs.
        let row = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences,
                sso_pending,
                (password_hash IS NOT NULL)       AS has_password,
                (opaque_envelope IS NOT NULL)     AS opaque_registered,
                (opaque_migrated_at IS NOT NULL)  AS opaque_migrated,
                EXISTS (
                    SELECT 1 FROM auth.sessions s
                     WHERE s.user_id = auth.users.id
                       AND s.revoked = FALSE
                       AND s.last_seen_at > NOW() - make_interval(secs => $2)
                )                                 AS is_online,
                (image_source = 'idp')            AS image_from_idp,
                last_seen_at, last_seen_ip
            FROM auth.users
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(crate::application::dtos::session_dto::ONLINE_WINDOW.as_secs_f64())
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let role = Self::role_from_row(&row)?;

        let user = User::from_data_full(
            row.get("id"),
            row.get("username"),
            row.get("email"),
            row.get("password_hash"),
            role,
            row.get("storage_quota_bytes"),
            row.get("storage_used_bytes"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("last_login_at"),
            row.get("active"),
            row.get::<Option<String>, _>("federation_kind")
                .as_deref()
                .and_then(crate::domain::entities::user::FederationKind::parse),
            row.get("federation_issuer"),
            row.get("federation_subject"),
            row.get("image"),
            row.get("is_external"),
            row.get("given_name"),
            row.get("family_name"),
            row.get("email_verified_at"),
            row.get("preferred_locale"),
            row.get("notify_on_share"),
            row.get::<serde_json::Value, _>("ui_preferences"),
        );
        let flags = crate::domain::repositories::user_repository::UserDerivedFlags {
            has_password: row.get("has_password"),
            sso_pending: row.get("sso_pending"),
            opaque_registered: row.get("opaque_registered"),
            opaque_migrated: row.get("opaque_migrated"),
            is_online: row.get("is_online"),
            image_from_idp: row.get("image_from_idp"),
            last_seen_at: row.get("last_seen_at"),
            last_seen_ip: row.get("last_seen_ip"),
        };
        Ok((user, flags))
    }

    /// Gets a user by username.
    ///
    /// Lowercases the input before binding: usernames are stored in
    /// canonical (lowercase, trimmed) form by `validate_username`
    /// (see `docs/plan/username-lowercase.md`), and callers may pass
    /// whatever case the user typed at the login form. Normalising
    /// here means every caller doesn't have to remember.
    async fn get_user_by_username(&self, username: &str) -> UserRepositoryResult<User> {
        let username = username.trim().to_ascii_lowercase();
        let row = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE username = $1
            "#,
        )
        .bind(&username)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        // Convert role string to UserRole enum
        let role = Self::role_from_row(&row)?;

        Ok(User::from_data_full(
            row.get("id"),
            row.get("username"),
            row.get("email"),
            row.get("password_hash"),
            role,
            row.get("storage_quota_bytes"),
            row.get("storage_used_bytes"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("last_login_at"),
            row.get("active"),
            row.get::<Option<String>, _>("federation_kind")
                .as_deref()
                .and_then(crate::domain::entities::user::FederationKind::parse),
            row.get("federation_issuer"),
            row.get("federation_subject"),
            row.get("image"),
            row.get("is_external"),
            row.get("given_name"),
            row.get("family_name"),
            row.get("email_verified_at"),
            row.get("preferred_locale"),
            row.get("notify_on_share"),
            row.get::<serde_json::Value, _>("ui_preferences"),
        ))
    }

    /// Gets a user by email
    async fn get_user_by_email(&self, email: &str) -> UserRepositoryResult<User> {
        let row = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE email = $1
            "#,
        )
        .bind(email)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        // Convert role string to UserRole enum
        let role = Self::role_from_row(&row)?;

        Ok(User::from_data_full(
            row.get("id"),
            row.get("username"),
            row.get("email"),
            row.get("password_hash"),
            role,
            row.get("storage_quota_bytes"),
            row.get("storage_used_bytes"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("last_login_at"),
            row.get("active"),
            row.get::<Option<String>, _>("federation_kind")
                .as_deref()
                .and_then(crate::domain::entities::user::FederationKind::parse),
            row.get("federation_issuer"),
            row.get("federation_subject"),
            row.get("image"),
            row.get("is_external"),
            row.get("given_name"),
            row.get("family_name"),
            row.get("email_verified_at"),
            row.get("preferred_locale"),
            row.get("notify_on_share"),
            row.get::<serde_json::Value, _>("ui_preferences"),
        ))
    }

    /// Returns every user whose email normalizes to `normalized_email`.
    ///
    /// Looks up against `auth.users.identity_lookup_email`, a stored
    /// GENERATED column populated by PostgreSQL from the same
    /// normalization `common::text::normalize_email_for_link` applies
    /// on the caller side. See migration
    /// 20261011000000_users_normalized_email_index.sql — the b-tree
    /// index on that column makes this an O(log n) probe.
    async fn list_users_by_normalized_email(
        &self,
        normalized_email: &str,
    ) -> UserRepositoryResult<Vec<User>> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE identity_lookup_email = $1
            "#,
        )
        .bind(normalized_email)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let users = rows
            .into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;
                Ok(User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    row.get("image"),
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    row.get::<serde_json::Value, _>("ui_preferences"),
                ))
            })
            .collect::<UserRepositoryResult<Vec<_>>>()?;

        Ok(users)
    }

    /// Batch loads users by id in one query (avoids N+1 for group-
    /// recipient expansion). Missing ids are silently skipped — the
    /// caller treats absent rows as "no such recipient", same as
    /// `get_user_by_id` returning `NotFound` for a single lookup.
    ///
    /// Notification-recipient projection: the up-to-512 KiB avatar `image`
    /// and the `ui_preferences` JSONB are NOT hydrated (both come back as
    /// `None`/`Null`) — the sole caller
    /// (`RecipientNotificationService`) reads only the email/eligibility
    /// fields, and a group fan-out of M members otherwise detoasted +
    /// shipped + parsed M avatars purely to discard them (the ROUND12 §Q1
    /// avatar-narrowing pattern; benches/ROUND13.md §Q1). If a future
    /// caller needs the avatar, add a wide sibling rather than widening
    /// this one back.
    async fn get_users_by_ids(&self, ids: Vec<Uuid>) -> UserRepositoryResult<Vec<User>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let rows = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share
            FROM auth.users
            WHERE id = ANY($1)
            "#,
        )
        .bind(&ids)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        rows.into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;

                Ok(User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    None, // image — not projected (notification-recipient path)
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    serde_json::Value::Null, // ui_preferences — not projected
                ))
            })
            .collect()
    }

    /// Updates an existing user using a transaction
    async fn update_user(&self, user: User) -> UserRepositoryResult<User> {
        // Create a copy of the user for the closure
        let user_clone = user.clone();

        with_transaction(&self.pool, "update_user", |tx| {
            Box::pin(async move {
                // Update the user
                sqlx::query(
                    r#"
                        UPDATE auth.users
                        SET
                            username = $2,
                            email = $3,
                            password_hash = $4,
                            role = $5::auth.userrole,
                            storage_quota_bytes = $6,
                            storage_used_bytes = $7,
                            updated_at = $8,
                            last_login_at = $9,
                            active = $10,
                            image = $11,
                            given_name = $12,
                            family_name = $13,
                            email_verified_at = $14,
                            preferred_locale = $15,
                            notify_on_share = $16,
                            -- Include `is_external` so the external →
                            -- internal upgrade path
                            -- (`AuthApplicationService::upgrade_to_internal`)
                            -- can flip this flag. Previously omitted
                            -- because no code path mutated it after
                            -- creation. The DB CHECK
                            -- `users_external_no_storage`
                            -- (`is_external=false OR quota=0`) is
                            -- satisfied by the upgrade because it
                            -- writes both fields in the same UPDATE:
                            -- `is_external=false, quota>0`.
                            is_external = $17
                        WHERE id = $1
                        "#,
                )
                .bind(user_clone.id())
                .bind(user_clone.username())
                .bind(user_clone.email())
                .bind(user_clone.password_hash())
                .bind(user_clone.role().to_string())
                .bind(user_clone.storage_quota_bytes())
                .bind(user_clone.storage_used_bytes())
                .bind(user_clone.updated_at())
                .bind(user_clone.last_login_at())
                .bind(user_clone.is_active())
                .bind(user_clone.image())
                .bind(user_clone.given_name())
                .bind(user_clone.family_name())
                .bind(user_clone.email_verified_at())
                .bind(user_clone.preferred_locale())
                .bind(user_clone.notify_on_share())
                .bind(user_clone.is_external())
                .execute(&mut **tx)
                .await
                .map_err(Self::map_sqlx_error)?;

                // We could perform additional operations here inside
                // the same transaction, such as updating permissions, etc.

                Ok(user_clone)
            }) as BoxFuture<'_, UserRepositoryResult<User>>
        })
        .await?;

        Ok(user)
    }

    /// Updates only the storage usage of a user.
    ///
    /// The `IS DISTINCT FROM` guard makes this a no-op when the value is
    /// unchanged — which is the common case for the periodic reconciliation
    /// sweep — so it produces no dead tuple and no WAL when nothing changed.
    async fn update_storage_usage(
        &self,
        user_id: Uuid,
        usage_bytes: i64,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET
                storage_used_bytes = $2,
                updated_at = NOW()
            WHERE id = $1 AND storage_used_bytes IS DISTINCT FROM $2
            "#,
        )
        .bind(user_id)
        .bind(usage_bytes)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Updates the last login date
    async fn update_last_login(&self, user_id: Uuid) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET 
                last_login_at = NOW(),
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Lists users with pagination
    async fn list_users(
        &self,
        limit: i64,
        offset: i64,
        include_external: bool,
    ) -> UserRepositoryResult<Vec<User>> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE ($3 OR is_external = FALSE)
            ORDER BY created_at DESC, id DESC
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .bind(include_external)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let users = rows
            .into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;

                Ok(User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    row.get("image"),
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    row.get::<serde_json::Value, _>("ui_preferences"),
                ))
            })
            .collect::<UserRepositoryResult<Vec<_>>>()?;

        Ok(users)
    }

    async fn list_users_with_derived_flags(
        &self,
        limit: i64,
        offset: i64,
        include_external: bool,
    ) -> UserRepositoryResult<
        Vec<(
            User,
            crate::domain::repositories::user_repository::UserDerivedFlags,
        )>,
    > {
        // Full `User` column set (matches `get_user_by_id`) + the four
        // derived booleans (IS-NOT-NULL for auth capability, EXISTS for
        // `is_online`) in one SELECT. Same rationale as the single-user
        // `get_user_with_derived_flags` variant. Widened over the older
        // `list_user_summaries` projection because the FE now consumes
        // the full user profile from these rows (killing the per-row
        // `/api/users/{id}` fetch the admin table used to fire for
        // avatars — see docs/plan/userdto-refactor.md § N+1).
        //
        // `interval` bound as `$4` seconds
        // (`ONLINE_WINDOW.as_secs_f64()`), same pattern as
        // `session_liveness_gauges.rs` and `get_user_with_derived_flags`.
        let rows = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences,
                sso_pending,
                (password_hash IS NOT NULL)       AS has_password_flag,
                (opaque_envelope IS NOT NULL)     AS opaque_registered,
                (opaque_migrated_at IS NOT NULL)  AS opaque_migrated,
                EXISTS (
                    SELECT 1 FROM auth.sessions s
                     WHERE s.user_id = auth.users.id
                       AND s.revoked = FALSE
                       AND s.last_seen_at > NOW() - make_interval(secs => $4)
                )                                 AS is_online,
                (image_source = 'idp')            AS image_from_idp,
                last_seen_at, last_seen_ip
            FROM auth.users
            WHERE ($3 OR is_external = FALSE)
            ORDER BY created_at DESC, id DESC
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .bind(include_external)
        .bind(crate::application::dtos::session_dto::ONLINE_WINDOW.as_secs_f64())
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        // Note: the `has_password_flag` alias avoids colliding with the
        // `password_hash` column selected above (the tuple destructure
        // in `list_user_summaries` uses a shorter projection so it
        // could reuse the raw `has_password` alias; here we keep both).
        rows.into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;
                let user = User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    row.get("image"),
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    row.get::<serde_json::Value, _>("ui_preferences"),
                );
                let flags = crate::domain::repositories::user_repository::UserDerivedFlags {
                    has_password: row.get("has_password_flag"),
                    sso_pending: row.get("sso_pending"),
                    opaque_registered: row.get("opaque_registered"),
                    opaque_migrated: row.get("opaque_migrated"),
                    is_online: row.get("is_online"),
                    image_from_idp: row.get("image_from_idp"),
                    last_seen_at: row.get("last_seen_at"),
                    last_seen_ip: row.get("last_seen_ip"),
                };
                Ok((user, flags))
            })
            .collect()
    }

    async fn search_users(
        &self,
        query: &str,
        limit: i64,
        include_external: bool,
    ) -> UserRepositoryResult<Vec<User>> {
        let pattern = format!("%{}%", query);
        let rows = sqlx::query(&format!(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE {USER_SEARCH_PREDICATE}
            ORDER BY username
            LIMIT $2
            "#
        ))
        .bind(&pattern)
        .bind(limit)
        .bind(include_external)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let users = rows
            .into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;

                Ok(User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    row.get("image"),
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    row.get::<serde_json::Value, _>("ui_preferences"),
                ))
            })
            .collect::<UserRepositoryResult<Vec<_>>>()?;

        Ok(users)
    }

    /// Activates or deactivates a user
    async fn set_user_active_status(
        &self,
        user_id: Uuid,
        active: bool,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET 
                active = $2,
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(active)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Changes a user's password
    async fn change_password(
        &self,
        user_id: Uuid,
        password_hash: &str,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET 
                password_hash = $2,
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(password_hash)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Changes a user's role
    /// Move ownership from one user to another atomically.
    ///
    /// **Demote first, then promote.** `idx_users_single_owner` permits one
    /// owner row, and a constraint is checked per statement — promoting
    /// first would momentarily hold two owners and fail. The reverse order
    /// passes through a legal intermediate state (zero owners) instead.
    ///
    /// Both statements share one transaction so that intermediate state is
    /// never observable and a failure cannot strand the instance ownerless.
    async fn transfer_ownership(
        &self,
        from_user_id: Uuid,
        to_user_id: Uuid,
    ) -> UserRepositoryResult<()> {
        with_transaction(&self.pool, "transfer_ownership", |tx| {
            Box::pin(async move {
                let demoted = sqlx::query(
                    r#"
                    UPDATE auth.users
                    SET role = 'admin'::auth.userrole, updated_at = NOW()
                    WHERE id = $1 AND role = 'owner'::auth.userrole
                    "#,
                )
                .bind(from_user_id)
                .execute(&mut **tx)
                .await
                .map_err(Self::map_sqlx_error)?;

                // Zero rows means the caller was not the owner by the time
                // the write ran — a concurrent transfer beat us. Abort
                // rather than promote, which would otherwise create a
                // second owner or hand ownership away on a stale premise.
                if demoted.rows_affected() != 1 {
                    return Err(UserRepositoryError::OperationNotAllowed(
                        "Ownership changed concurrently; transfer aborted".to_string(),
                    ));
                }

                let promoted = sqlx::query(
                    r#"
                    UPDATE auth.users
                    SET role = 'owner'::auth.userrole, updated_at = NOW()
                    WHERE id = $1
                    "#,
                )
                .bind(to_user_id)
                .execute(&mut **tx)
                .await
                .map_err(Self::map_sqlx_error)?;

                if promoted.rows_affected() != 1 {
                    return Err(UserRepositoryError::NotFound(
                        "Target user no longer exists".to_string(),
                    ));
                }

                Ok(())
            })
        })
        .await
    }

    async fn change_role(&self, user_id: Uuid, role: UserRole) -> UserRepositoryResult<()> {
        // Convert the role to string for the binding
        let role_str = role.to_string();

        sqlx::query(
            r#"
            UPDATE auth.users
            SET 
                role = $2::auth.userrole,
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(&role_str)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Counts administrators with a scalar `COUNT(*)` — no row hydration.
    ///
    /// `<> 'user'` rather than a list of privileged roles, matching
    /// `UserRole::is_privileged()` and the `users_external_not_privileged`
    /// CHECK: `role` is `NOT NULL` and enum-typed, so "not a plain user" is
    /// total and stays correct as the roster grows.
    async fn count_privileged_users(&self) -> UserRepositoryResult<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM auth.users WHERE role <> 'user'")
            .fetch_one(&*self.pool)
            .await
            .map_err(Self::map_sqlx_error)
    }

    /// Lists users by role
    async fn list_users_by_role(&self, role: &str) -> UserRepositoryResult<Vec<User>> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE role::text = $1
            ORDER BY created_at DESC
            "#,
        )
        .bind(role)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let users = rows
            .into_iter()
            .map(|row| {
                let role = Self::role_from_row(&row)?;

                Ok(User::from_data_full(
                    row.get("id"),
                    row.get("username"),
                    row.get("email"),
                    row.get("password_hash"),
                    role,
                    row.get("storage_quota_bytes"),
                    row.get("storage_used_bytes"),
                    row.get("created_at"),
                    row.get("updated_at"),
                    row.get("last_login_at"),
                    row.get("active"),
                    row.get::<Option<String>, _>("federation_kind")
                        .as_deref()
                        .and_then(crate::domain::entities::user::FederationKind::parse),
                    row.get("federation_issuer"),
                    row.get("federation_subject"),
                    row.get("image"),
                    row.get("is_external"),
                    row.get("given_name"),
                    row.get("family_name"),
                    row.get("email_verified_at"),
                    row.get("preferred_locale"),
                    row.get("notify_on_share"),
                    row.get::<serde_json::Value, _>("ui_preferences"),
                ))
            })
            .collect::<UserRepositoryResult<Vec<_>>>()?;

        Ok(users)
    }

    /// Deletes a user
    async fn delete_user(&self, user_id: Uuid) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            DELETE FROM auth.users
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Finds a user by OIDC provider + subject pair
    async fn get_user_by_federation_subject(
        &self,
        provider: &str,
        subject: &str,
    ) -> UserRepositoryResult<User> {
        let row = sqlx::query(
            r#"
            SELECT
                id, username, email, password_hash, role::text as role_text,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_kind, federation_issuer, federation_subject, image, is_external,
                given_name, family_name, email_verified_at, preferred_locale, notify_on_share,
                ui_preferences
            FROM auth.users
            WHERE federation_issuer = $1 AND federation_subject = $2
            "#,
        )
        .bind(provider)
        .bind(subject)
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        let role = Self::role_from_row(&row)?;

        Ok(User::from_data_full(
            row.get("id"),
            row.get("username"),
            row.get("email"),
            row.get("password_hash"),
            role,
            row.get("storage_quota_bytes"),
            row.get("storage_used_bytes"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("last_login_at"),
            row.get("active"),
            row.get::<Option<String>, _>("federation_kind")
                .as_deref()
                .and_then(crate::domain::entities::user::FederationKind::parse),
            row.get("federation_issuer"),
            row.get("federation_subject"),
            row.get("image"),
            row.get("is_external"),
            row.get("given_name"),
            row.get("family_name"),
            row.get("email_verified_at"),
            row.get("preferred_locale"),
            row.get("notify_on_share"),
            row.get::<serde_json::Value, _>("ui_preferences"),
        ))
    }

    /// Updates a user's storage quota
    async fn update_storage_quota(
        &self,
        user_id: Uuid,
        quota_bytes: i64,
    ) -> UserRepositoryResult<()> {
        sqlx::query(
            r#"
            UPDATE auth.users
            SET 
                storage_quota_bytes = $2,
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(user_id)
        .bind(quota_bytes)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(())
    }

    /// Counts the total number of users
    async fn count_users(&self) -> UserRepositoryResult<i64> {
        let row = sqlx::query("SELECT COUNT(*) as count FROM auth.users")
            .fetch_one(&*self.pool)
            .await
            .map_err(Self::map_sqlx_error)?;

        let count: i64 = row.get("count");
        Ok(count)
    }

    /// Gets aggregated storage statistics
    async fn get_storage_stats(&self) -> UserRepositoryResult<StorageStats> {
        let row = sqlx::query(
            r#"
            SELECT
                COUNT(*) as total_users,
                COUNT(*) FILTER (WHERE active = true) as active_users,
                COALESCE(SUM(storage_quota_bytes), 0) as total_quota_bytes,
                COALESCE(SUM(storage_used_bytes), 0) as total_used_bytes,
                COUNT(*) FILTER (WHERE storage_quota_bytes > 0 AND storage_used_bytes > storage_quota_bytes * 0.8) as users_over_80_percent,
                COUNT(*) FILTER (WHERE storage_quota_bytes > 0 AND storage_used_bytes > storage_quota_bytes) as users_over_quota
            FROM auth.users
            "#
        )
        .fetch_one(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)?;

        Ok(StorageStats {
            total_users: row.get("total_users"),
            active_users: row.get("active_users"),
            total_quota_bytes: row.get("total_quota_bytes"),
            total_used_bytes: row.get("total_used_bytes"),
            users_over_80_percent: row.get("users_over_80_percent"),
            users_over_quota: row.get("users_over_quota"),
        })
    }
}

// Storage port implementation for the application layer
impl UserStoragePort for UserPgRepository {
    async fn create_user(&self, user: User) -> Result<User, DomainError> {
        UserRepository::create_user(self, user)
            .await
            .map_err(DomainError::from)
    }

    async fn get_user_by_id(&self, id: Uuid) -> Result<User, DomainError> {
        UserRepository::get_user_by_id(self, id)
            .await
            .map_err(DomainError::from)
    }

    async fn get_user_with_derived_flags(
        &self,
        id: Uuid,
    ) -> Result<
        (
            User,
            crate::domain::repositories::user_repository::UserDerivedFlags,
        ),
        DomainError,
    > {
        UserRepository::get_user_with_derived_flags(self, id)
            .await
            .map_err(DomainError::from)
    }

    async fn get_users_by_ids(&self, ids: Vec<Uuid>) -> Result<Vec<User>, DomainError> {
        UserRepository::get_users_by_ids(self, ids)
            .await
            .map_err(DomainError::from)
    }

    async fn get_user_by_username(&self, username: &str) -> Result<User, DomainError> {
        UserRepository::get_user_by_username(self, username)
            .await
            .map_err(DomainError::from)
    }

    async fn get_user_by_email(&self, email: &str) -> Result<User, DomainError> {
        UserRepository::get_user_by_email(self, email)
            .await
            .map_err(DomainError::from)
    }

    async fn list_users_by_normalized_email(
        &self,
        normalized_email: &str,
    ) -> Result<Vec<User>, DomainError> {
        UserRepository::list_users_by_normalized_email(self, normalized_email)
            .await
            .map_err(DomainError::from)
    }

    async fn update_user(&self, user: User) -> Result<User, DomainError> {
        UserRepository::update_user(self, user)
            .await
            .map_err(DomainError::from)
    }

    async fn update_storage_usage(
        &self,
        user_id: Uuid,
        usage_bytes: i64,
    ) -> Result<(), DomainError> {
        UserRepository::update_storage_usage(self, user_id, usage_bytes)
            .await
            .map_err(DomainError::from)
    }

    async fn list_users(
        &self,
        limit: i64,
        offset: i64,
        include_external: bool,
    ) -> Result<Vec<User>, DomainError> {
        UserRepository::list_users(self, limit, offset, include_external)
            .await
            .map_err(DomainError::from)
    }

    async fn list_users_with_derived_flags(
        &self,
        limit: i64,
        offset: i64,
        include_external: bool,
    ) -> Result<
        Vec<(
            User,
            crate::domain::repositories::user_repository::UserDerivedFlags,
        )>,
        DomainError,
    > {
        UserRepository::list_users_with_derived_flags(self, limit, offset, include_external)
            .await
            .map_err(DomainError::from)
    }

    async fn search_users(
        &self,
        query: &str,
        limit: i64,
        include_external: bool,
    ) -> Result<Vec<User>, DomainError> {
        UserRepository::search_users(self, query, limit, include_external)
            .await
            .map_err(DomainError::from)
    }

    async fn search_usernames(
        &self,
        query: &str,
        limit: i64,
        include_external: bool,
    ) -> Result<Vec<Option<String>>, DomainError> {
        // Same predicate / order / limit as `search_users` — literally, via
        // `USER_SEARCH_PREDICATE` — with a username-only projection: the
        // sharee autocomplete path reads nothing else, and the wide row drags
        // the avatar `image` per matched user.
        let pattern = format!("%{}%", query);
        let rows = sqlx::query(&format!(
            r#"
            SELECT username
            FROM auth.users
            WHERE {USER_SEARCH_PREDICATE}
            ORDER BY username
            LIMIT $2
            "#
        ))
        .bind(&pattern)
        .bind(limit)
        .bind(include_external)
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(|row| row.get("username")).collect())
    }

    async fn mark_email_verified(&self, user_id: Uuid) -> Result<(), DomainError> {
        // SQL twin of `User::mark_email_verified` — stamps once, keeps the
        // first timestamp, and touches only the two columns involved.
        sqlx::query(
            r#"
            UPDATE auth.users
            SET email_verified_at = NOW(), updated_at = NOW()
            WHERE id = $1 AND email_verified_at IS NULL
            "#,
        )
        .bind(user_id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        Ok(())
    }

    async fn sync_oidc_login_profile(
        &self,
        user_id: Uuid,
        image: Option<&str>,
    ) -> Result<(), DomainError> {
        // Three rules, one statement each. They were one statement with two
        // nested `CASE`s, which hid a real bug: `email_verified_at IS NULL`
        // alone satisfied the WHERE, so a first-time-verified user with a
        // USER-owned avatar took the clearing branch and was only saved by
        // the CASE's ordering. Split, each statement states one rule and
        // cannot be satisfied by the other's condition.
        //
        // Each keeps its own guard, so the common repeat-login case — same
        // picture, already verified — still writes nothing at all: no dead
        // tuple, no WAL (the `update_storage_usage` pattern).

        match image {
            // The IdP sent a picture, so the IdP owns the avatar: store it
            // and mark it theirs, overwriting whatever was there. The IdP is
            // the source of truth whenever it speaks.
            Some(picture) => {
                sqlx::query(
                    r#"
                    UPDATE auth.users
                    SET image = $2, image_source = 'idp', updated_at = NOW()
                    WHERE id = $1
                      AND (image IS DISTINCT FROM $2 OR image_source <> 'idp')
                    "#,
                )
                .bind(user_id)
                .bind(picture)
                .execute(&*self.pool)
                .await
                .map_err(Self::map_sqlx_error)
                .map_err(DomainError::from)?;
            }
            // The IdP sent no picture. Hand the avatar over rather than
            // clearing it: whatever is there is what the user has been
            // looking at, and blanking it would be a silent loss where
            // "you can change this now" is the actual change. Only the
            // OWNERSHIP moves, so `image` is deliberately not in the SET.
            //
            // The guard is what protects a user-set avatar: a row already
            // at 'user' does not match, so repeated sign-ins with no claim
            // write nothing and never touch it.
            None => {
                sqlx::query(
                    r#"
                    UPDATE auth.users
                    SET image_source = 'user', updated_at = NOW()
                    WHERE id = $1 AND image_source = 'idp'
                    "#,
                )
                .bind(user_id)
                .execute(&*self.pool)
                .await
                .map_err(Self::map_sqlx_error)
                .map_err(DomainError::from)?;
            }
        }

        // Retroactive email verification, its own concern and idempotent.
        // The OIDC callback already enforced `email_verified == true`
        // upstream, so any user reaching here is verified by the IdP's
        // word; this only stamps the column for accounts that predate it.
        //
        // `mark_email_verified` already IS this statement, guard included —
        // splitting the combined UPDATE revealed that the avatar sync had
        // been carrying a second copy of it as a `COALESCE`. One method,
        // called from here.
        self.mark_email_verified(user_id).await?;

        Ok(())
    }

    async fn rebind_federation_issuer(
        &self,
        user_id: Uuid,
        new_issuer: &str,
    ) -> Result<(), DomainError> {
        // Same `IS DISTINCT FROM` guard as sync_oidc_login_profile: this
        // fires on every OIDC login, so the common already-migrated case
        // must be a zero-write no-op. Only actually flips the column
        // when the stored value is stale (legacy display label vs the
        // real issuer URL from the id_token's `iss` claim).
        sqlx::query(
            r#"
            UPDATE auth.users
            SET federation_issuer = $2,
                updated_at = NOW()
            WHERE id = $1
              AND federation_issuer IS DISTINCT FROM $2
            "#,
        )
        .bind(user_id)
        .bind(new_issuer)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        Ok(())
    }

    async fn link_federation_identity(
        &self,
        user_id: Uuid,
        kind: &str,
        issuer: &str,
        subject: &str,
    ) -> Result<(), DomainError> {
        // Guarded UPDATE: only proceed when the row currently has NO
        // federation identity. Prevents accidental identity overwrite —
        // callers wanting to replace an existing link must go through
        // unlink first. Silent no-op on already-linked rows is WRONG
        // because it would swallow the intent; instead we return an
        // error the app service translates to `already_linked`.
        //
        // Uniqueness enforcement lives on `idx_users_federation`
        // (UNIQUE(kind, issuer, subject) WHERE federation_kind IS NOT
        // NULL). If this triple is already bound to a DIFFERENT user,
        // the UPDATE succeeds row-count = 0 (the WHERE constrains us to
        // rows for THIS user_id) — but the following INSERT-shaped
        // UPDATE approach doesn't trigger the unique index; we rely on
        // the app service having pre-checked via
        // `get_user_by_federation_subject`. If that pre-check races
        // with a concurrent link (rare), the second call surfaces
        // `AlreadyExists` from sqlx via `map_sqlx_error`.
        let result = sqlx::query(
            r#"
            UPDATE auth.users
               SET sso_pending        = FALSE,
                   federation_kind    = $2,
                   federation_issuer  = $3,
                   federation_subject = $4,
                   updated_at         = NOW()
             WHERE id = $1
               AND federation_kind IS NULL
            "#,
        )
        .bind(user_id)
        .bind(kind)
        .bind(issuer)
        .bind(subject)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;

        if result.rows_affected() == 0 {
            // Either the user doesn't exist OR they already have a
            // federation identity attached. The app service should have
            // already validated user existence + link state; being here
            // usually means a concurrent link race.
            return Err(DomainError::already_exists(
                "User",
                "user is already linked to a federation identity",
            ));
        }
        Ok(())
    }

    async fn is_opaque_registered(&self, user_id: Uuid) -> Result<bool, DomainError> {
        // Scalar `IS NOT NULL` check — the envelope is a few hundred
        // bytes of ciphertext; we don't want to fetch it just to
        // examine presence. `fetch_optional` returns None if the user
        // doesn't exist (caller treats missing as "not registered").
        let row: Option<(bool,)> = sqlx::query_as(
            r#"
            SELECT (opaque_envelope IS NOT NULL)
              FROM auth.users
             WHERE id = $1
            "#,
        )
        .bind(user_id)
        .fetch_optional(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    async fn unlink_federation_identity(&self, user_id: Uuid) -> Result<(), DomainError> {
        // Idempotent: unlinking an already-unlinked user is a zero-row
        // UPDATE. App service's `no_alternative_auth` refusal guard
        // runs BEFORE this — the DB layer just moves the columns.
        sqlx::query(
            r#"
            UPDATE auth.users
               SET federation_kind    = NULL,
                   federation_issuer  = NULL,
                   federation_subject = NULL,
                   updated_at         = NOW()
             WHERE id = $1
            "#,
        )
        .bind(user_id)
        .execute(&*self.pool)
        .await
        .map_err(Self::map_sqlx_error)
        .map_err(DomainError::from)?;
        Ok(())
    }

    async fn list_users_by_role(&self, role: &str) -> Result<Vec<User>, DomainError> {
        UserRepository::list_users_by_role(self, role)
            .await
            .map_err(DomainError::from)
    }

    async fn transfer_ownership(
        &self,
        from_user_id: Uuid,
        to_user_id: Uuid,
    ) -> Result<(), DomainError> {
        UserRepository::transfer_ownership(self, from_user_id, to_user_id)
            .await
            .map_err(DomainError::from)
    }

    async fn count_privileged_users(&self) -> Result<i64, DomainError> {
        UserRepository::count_privileged_users(self)
            .await
            .map_err(DomainError::from)
    }

    async fn delete_user(&self, user_id: Uuid) -> Result<(), DomainError> {
        UserRepository::delete_user(self, user_id)
            .await
            .map_err(DomainError::from)
    }

    async fn change_password(&self, user_id: Uuid, password_hash: &str) -> Result<(), DomainError> {
        UserRepository::change_password(self, user_id, password_hash)
            .await
            .map_err(DomainError::from)
    }

    async fn get_user_by_federation_subject(
        &self,
        provider: &str,
        subject: &str,
    ) -> Result<User, DomainError> {
        UserRepository::get_user_by_federation_subject(self, provider, subject)
            .await
            .map_err(DomainError::from)
    }

    async fn set_user_active_status(&self, user_id: Uuid, active: bool) -> Result<(), DomainError> {
        UserRepository::set_user_active_status(self, user_id, active)
            .await
            .map_err(DomainError::from)
    }

    /// Port adapter over the typed [`UserRepository::change_role`].
    ///
    /// Rejects an unknown role instead of coercing it. The previous
    /// `_ => UserRole::User` made this a silent rewrite: asking for any
    /// role this binary does not know wrote `'user'` and reported
    /// success, so a promotion could no-op while looking like it worked.
    async fn change_role(&self, user_id: Uuid, role: &str) -> Result<(), DomainError> {
        let user_role = UserRole::from_stored(role)
            .ok_or_else(|| DomainError::validation_error(format!("Unknown role: {role:?}")))?;
        UserRepository::change_role(self, user_id, user_role)
            .await
            .map_err(DomainError::from)
    }

    async fn update_storage_quota(
        &self,
        user_id: Uuid,
        quota_bytes: i64,
    ) -> Result<(), DomainError> {
        UserRepository::update_storage_quota(self, user_id, quota_bytes)
            .await
            .map_err(DomainError::from)
    }

    async fn count_users(&self) -> Result<i64, DomainError> {
        UserRepository::count_users(self)
            .await
            .map_err(DomainError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::errors::ErrorKind;

    /// Pins the whole chain in one place — `sqlx::Error` →
    /// `UserRepositoryError` → `DomainError` → retryable — because a
    /// break anywhere along it has the same symptom: an auth gate that
    /// cannot tell "no such user" from "no reply", and so has to guess.
    ///
    /// `PoolTimedOut` stands in for the family. The SQLSTATE members
    /// (`08006`, `57014`, …) are pinned in `pg_error`'s own tests, which
    /// can exercise the codes without fabricating a driver error.
    #[test]
    fn a_pool_timeout_classifies_as_transient_end_to_end() {
        let mapped = UserPgRepository::map_sqlx_error(sqlx::Error::PoolTimedOut);
        assert!(
            matches!(mapped, UserRepositoryError::Transient(_)),
            "a pool timeout must not land in the catch-all DatabaseError arm, got {mapped:?}",
        );

        let domain = DomainError::from(mapped);
        assert_eq!(domain.kind, ErrorKind::TransientBackend);
        assert!(
            domain.is_transient(),
            "the gate and the retry decorator both read is_transient()",
        );
    }

    /// Transience is asked BEFORE the arms that read what the database
    /// said, and that order is the load-bearing part: `RowNotFound` is
    /// the one error an auth gate may act on, so it must keep reaching
    /// its own arm rather than being swept up as "unavailable".
    #[test]
    fn row_not_found_still_reaches_its_own_arm() {
        let mapped = UserPgRepository::map_sqlx_error(sqlx::Error::RowNotFound);
        assert!(
            matches!(mapped, UserRepositoryError::NotFound(_)),
            "RowNotFound must stay a definitive answer, got {mapped:?}",
        );
        assert_eq!(DomainError::from(mapped).kind, ErrorKind::NotFound);
    }

    /// The conservative direction, at this layer too: a closed pool is
    /// shutdown, not a blip. Classifying it transient would make a
    /// graceful shutdown look like an outage worth retrying through.
    #[test]
    fn pool_closed_is_a_permanent_database_error() {
        let mapped = UserPgRepository::map_sqlx_error(sqlx::Error::PoolClosed);
        assert!(
            matches!(mapped, UserRepositoryError::DatabaseError(_)),
            "shutdown is not a blip, got {mapped:?}",
        );
        assert!(!DomainError::from(mapped).is_transient());
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod integration_tests {
    use super::*;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::postgres::PgPoolOptions;

    async fn test_repo() -> UserPgRepository {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        ensure_clean_test_db(&pool).await;
        UserPgRepository::new(Arc::new(pool))
    }

    #[tokio::test]
    async fn pending_sso_claim_is_atomic_and_preserves_local_credentials() {
        let repo = test_repo().await;
        let id = Uuid::new_v4();
        let email = format!("pending-{id}@example.invalid");
        insert_summary_fixture(
            &repo,
            id,
            Some(&format!("pending-{id}")),
            &email,
            "user",
            false,
        )
        .await;
        // A later fallback password does not withdraw an explicit administrator approval.
        sqlx::query("UPDATE auth.users SET sso_pending=true, password_hash='retained-local-hash' WHERE id=$1")
            .bind(id).execute(repo.pool.as_ref()).await.unwrap();
        let (one, two) = tokio::join!(
            repo.claim_sso_pending_identity(id, "https://idp.example.invalid", "subject-a", &email),
            repo.claim_sso_pending_identity(id, "https://idp.example.invalid", "subject-b", &email)
        );
        assert_ne!(one.is_ok(), two.is_ok(), "exactly one claim must succeed");
        let user = UserRepository::get_user_by_id(&repo, id).await.unwrap();
        assert_eq!(user.id(), id);
        assert_eq!(user.password_hash(), Some("retained-local-hash"));
        assert_eq!(
            user.federation_issuer(),
            Some("https://idp.example.invalid")
        );
        assert!(!repo.is_sso_pending(id).await.unwrap());
        UserRepository::delete_user(&repo, id).await.unwrap();
    }

    #[tokio::test]
    async fn pending_sso_claim_rejects_changed_account_approval_or_email() {
        let repo = test_repo().await;
        let id = Uuid::new_v4();
        let email = format!("pending-policy-{id}@example.invalid");
        insert_summary_fixture(
            &repo,
            id,
            Some(&format!("pending-{id}")),
            &email,
            "user",
            false,
        )
        .await;
        assert!(
            repo.claim_sso_pending_identity(id, "issuer", "subject", &email)
                .await
                .is_err()
        );
        sqlx::query("UPDATE auth.users SET sso_pending=true WHERE id=$1")
            .bind(id)
            .execute(repo.pool.as_ref())
            .await
            .unwrap();
        assert!(
            repo.claim_sso_pending_identity(id, "issuer", "subject", "wrong@example.invalid")
                .await
                .is_err()
        );
        sqlx::query("UPDATE auth.users SET active=false WHERE id=$1")
            .bind(id)
            .execute(repo.pool.as_ref())
            .await
            .unwrap();
        assert!(
            repo.claim_sso_pending_identity(id, "issuer", "subject", &email)
                .await
                .is_err()
        );
        sqlx::query("UPDATE auth.users SET active=true, role='admin' WHERE id=$1")
            .bind(id)
            .execute(repo.pool.as_ref())
            .await
            .unwrap();
        assert!(
            repo.claim_sso_pending_identity(id, "issuer", "subject", &email)
                .await
                .is_err()
        );
        UserRepository::delete_user(&repo, id).await.unwrap();
    }

    async fn insert_summary_fixture(
        repo: &UserPgRepository,
        id: Uuid,
        username: Option<&str>,
        email: &str,
        role: &str,
        is_external: bool,
    ) {
        sqlx::query(
            r#"
            INSERT INTO auth.users (
                id, username, email, password_hash, role,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_issuer, is_external
            ) VALUES (
                $1, $2, $3, NULL, $4::auth.userrole,
                $5, 0,
                '9999-12-31 23:59:59+00', '9999-12-31 23:59:59+00', NULL, TRUE,
                $6, $7
            )
            "#,
        )
        .bind(id)
        .bind(username)
        .bind(email)
        .bind(role)
        .bind(if is_external {
            0_i64
        } else {
            10_737_418_240_i64
        })
        .bind(is_external.then_some("integration-idp"))
        .bind(is_external)
        .execute(repo.pool.as_ref())
        .await
        .expect("insert compact-list fixture");
    }

    #[tokio::test]
    async fn user_deletion_clears_membership_provenance() {
        type Membership = (
            Uuid,
            Option<Uuid>,
            Option<Uuid>,
            chrono::DateTime<chrono::Utc>,
            Option<Uuid>,
        );

        let repo = test_repo().await;
        sqlx::query("DELETE FROM auth.subject_groups WHERE name LIKE 'rust-test-provenance-%'")
            .execute(repo.pool.as_ref())
            .await
            .expect("clean stale provenance groups before their adders");
        sqlx::query(
            "DELETE FROM auth.users WHERE email LIKE 'rust-test-provenance-%@example.invalid'",
        )
        .execute(repo.pool.as_ref())
        .await
        .expect("clean stale provenance users");

        let adder = Uuid::new_v4();
        let member = Uuid::new_v4();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        let group_ids = [parent, child];
        for id in [adder, member] {
            let username = format!("rust-test-provenance-{id}");
            sqlx::query(
                "INSERT INTO auth.users (id, username, email, password_hash, role)
                 VALUES ($1, $2, $3, 'placeholder-not-validated', 'user')",
            )
            .bind(id)
            .bind(&username)
            .bind(format!("{username}@example.invalid"))
            .execute(repo.pool.as_ref())
            .await
            .expect("insert provenance user");
        }
        for id in group_ids {
            sqlx::query("INSERT INTO auth.subject_groups (id, name) VALUES ($1, $2)")
                .bind(id)
                .bind(format!("rust-test-provenance-{id}"))
                .execute(repo.pool.as_ref())
                .await
                .expect("insert provenance group");
        }
        sqlx::query(
            "INSERT INTO auth.subject_group_members
                (group_id, member_user_id, member_group_id, added_by)
             VALUES ($1, $3, NULL, $4), ($1, NULL, $2, $4),
                    ($2, $4, NULL, $3), ($2, $3, NULL, $3)",
        )
        .bind(parent)
        .bind(child)
        .bind(member)
        .bind(adder)
        .execute(repo.pool.as_ref())
        .await
        .expect("insert memberships attributed to live users");

        let invalid_adder = sqlx::query(
            "INSERT INTO auth.subject_group_members (group_id, member_group_id, added_by)
             VALUES ($1, $2, $3)",
        )
        .bind(child)
        .bind(parent)
        .bind(Uuid::new_v4())
        .execute(repo.pool.as_ref())
        .await
        .expect_err("a nonexistent adder must still violate the foreign key");
        assert_eq!(
            invalid_adder
                .as_database_error()
                .and_then(|e| e.code())
                .as_deref(),
            Some("23503")
        );

        let memberships = "SELECT group_id, member_user_id, member_group_id, added_at, added_by
                           FROM auth.subject_group_members WHERE group_id = ANY($1)
                           ORDER BY group_id, member_user_id NULLS LAST, member_group_id";
        let before = sqlx::query_as::<_, Membership>(memberships)
            .bind(group_ids.as_slice())
            .fetch_all(repo.pool.as_ref())
            .await
            .expect("read original memberships");
        assert_eq!(before.len(), 4);

        // #816: deleting a former owner failed on added_by's FK. Repository deletion
        // must preserve others' user/group memberships and timestamps, clearing only provenance.
        UserRepository::delete_user(&repo, adder)
            .await
            .expect("delete a user who added memberships");
        let user_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM auth.users WHERE id = $1)")
                .bind(adder)
                .fetch_one(repo.pool.as_ref())
                .await
                .expect("check deleted user");
        assert!(!user_exists);
        let after = sqlx::query_as::<_, Membership>(memberships)
            .bind(group_ids.as_slice())
            .fetch_all(repo.pool.as_ref())
            .await
            .expect("read surviving memberships");
        let expected: Vec<_> = before
            .into_iter()
            .filter(|row| row.1 != Some(adder))
            .map(|mut row| {
                if row.4 == Some(adder) {
                    row.4 = None;
                }
                row
            })
            .collect();
        assert_eq!(after, expected);
        assert_eq!(after.len(), 3);

        sqlx::query("DELETE FROM auth.subject_groups WHERE id = ANY($1)")
            .bind(group_ids.as_slice())
            .execute(repo.pool.as_ref())
            .await
            .expect("clean provenance groups");
        UserRepository::delete_user(&repo, member)
            .await
            .expect("clean surviving provenance user");
    }

    #[tokio::test]
    async fn compact_listing_maps_narrow_columns_and_stably_breaks_timestamp_ties() {
        let repo = test_repo().await;
        sqlx::query("DELETE FROM auth.users WHERE email LIKE 'perf-summary-%@example.invalid'")
            .execute(repo.pool.as_ref())
            .await
            .expect("clean stale compact-list fixtures");
        let mut ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        ids.sort_unstable_by(|left, right| right.cmp(left));
        let username_a = format!("perf-summary-a-{}", ids[0]);
        let username_b = format!("perf-summary-b-{}", ids[2]);

        insert_summary_fixture(
            &repo,
            ids[0],
            Some(&username_a),
            &format!("perf-summary-{}@example.invalid", ids[0]),
            "admin",
            false,
        )
        .await;
        insert_summary_fixture(
            &repo,
            ids[1],
            None,
            &format!("perf-summary-{}@example.invalid", ids[1]),
            "user",
            true,
        )
        .await;
        insert_summary_fixture(
            &repo,
            ids[2],
            Some(&username_b),
            &format!("perf-summary-{}@example.invalid", ids[2]),
            "user",
            false,
        )
        .await;

        // Migrated from the (now-deleted) `list_user_summaries` +
        // `UserListEntry` to `list_users_with_derived_flags`, which
        // returns `Vec<(User, UserDerivedFlags)>`. Field checks read
        // through the `User` accessors instead of struct-field access.
        // FILTERED TO OUR OWN IDS, and the window is deliberately generous.
        //
        // This asked for `LIMIT 3` and asserted the result EQUALLED these three
        // ids — that is, that our fixtures are the three newest rows in
        // `auth.users`. They are not. `ORDER BY created_at DESC, id DESC` ranks
        // by insertion time, every other test binary running against the shared
        // database on 5433 inserts users with `now()`, and those sort AHEAD of
        // ours and take the window. It failed exactly that way on a docs-only
        // PR (run 50999538696): a foreign `92b49ba8…` held slot two and pushed
        // our third id out.
        //
        // So the page is read wide and filtered by id, which is what AGENTS.md
        // § "DB integration tests share one database" asks for: never assert on
        // a value derived from the whole database. The ORDER of our three rows
        // within the result still proves what this test is named for — ties on
        // `created_at` broken stably by `id DESC`.
        let page = UserRepository::list_users_with_derived_flags(&repo, 500, 0, true)
            .await
            .expect("compact projection query must decode");
        let mine: Vec<_> = page
            .into_iter()
            .filter(|(u, _)| ids.contains(&u.id()))
            .collect();
        // Without this the ordering assertion below passes VACUOUSLY on an
        // empty vector if the fixtures ever fall outside the window.
        assert_eq!(
            mine.len(),
            3,
            "fixtures fell outside the page window — raise the limit"
        );
        assert_eq!(mine.iter().map(|(u, _)| u.id()).collect::<Vec<_>>(), ids);
        assert_eq!(mine[0].0.username(), Some(username_a.as_str()));
        assert_eq!(mine[0].0.role(), UserRole::Admin);
        assert_eq!(mine[0].0.storage_quota_bytes(), 10_737_418_240);
        assert_eq!(mine[1].0.username(), None);
        assert!(mine[1].0.is_external());
        assert_eq!(mine[1].0.federation_issuer(), Some("integration-idp"));

        // Same hazard, smaller: `LIMIT 10` only reached our fixtures while
        // fewer than ten newer internal users existed. The `any` checks were
        // already id-filtered; only the window needed widening.
        let internal = UserRepository::list_users_with_derived_flags(&repo, 500, 0, false)
            .await
            .expect("internal compact projection query must decode");
        assert!(internal.iter().any(|(u, _)| u.id() == ids[0]));
        assert!(internal.iter().any(|(u, _)| u.id() == ids[2]));
        assert!(!internal.iter().any(|(u, _)| u.id() == ids[1]));

        sqlx::query("DELETE FROM auth.users WHERE id = ANY($1)")
            .bind(ids.as_slice())
            .execute(repo.pool.as_ref())
            .await
            .expect("clean compact-list fixtures");
    }
}
