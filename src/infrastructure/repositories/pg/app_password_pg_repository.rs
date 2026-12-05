//! PostgreSQL repository for App Passwords.

use crate::application::ports::auth_ports::{AppPasswordStoragePort, DeadSweep, IdlePolicy};
use crate::common::errors::DomainError;
use crate::domain::entities::app_password::{AppPassword, AppPasswordOrigin};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

pub struct AppPasswordPgRepository {
    pool: Arc<PgPool>,
}

impl AppPasswordPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn pool(&self) -> &PgPool {
        &self.pool
    }
}

impl AppPasswordStoragePort for AppPasswordPgRepository {
    async fn create(&self, ap: AppPassword) -> Result<AppPassword, DomainError> {
        sqlx::query(
            r#"
            INSERT INTO auth.app_passwords
                (id, user_id, label, password_hash, prefix, scopes,
                 created_at, last_used_at, expires_at, active, origin)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            "#,
        )
        .bind(ap.id)
        .bind(ap.user_id)
        .bind(&ap.label)
        .bind(&ap.password_hash)
        .bind(&ap.prefix)
        .bind(&ap.scopes)
        .bind(ap.created_at)
        .bind(ap.last_used_at)
        .bind(ap.expires_at)
        .bind(ap.active)
        .bind(ap.origin.as_str())
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("create: {e}")))?;

        Ok(ap)
    }

    async fn list_by_user(&self, user_id: Uuid) -> Result<Vec<AppPassword>, DomainError> {
        let rows = sqlx::query_as::<_, AppPasswordRow>(
            r#"
            SELECT id, user_id, label, password_hash, prefix, scopes,
                   created_at, last_used_at, expires_at, active,
                   origin, last_used_ip, last_used_ua
              FROM auth.app_passwords
             WHERE user_id = $1
             ORDER BY created_at DESC
            "#,
        )
        .bind(user_id)
        .fetch_all(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("list: {e}")))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    async fn get_by_id(&self, id: Uuid) -> Result<AppPassword, DomainError> {
        let row = sqlx::query_as::<_, AppPasswordRow>(
            r#"
            SELECT id, user_id, label, password_hash, prefix, scopes,
                   created_at, last_used_at, expires_at, active,
                   origin, last_used_ip, last_used_ua
              FROM auth.app_passwords
             WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("get_by_id: {e}")))?
        .ok_or_else(|| DomainError::not_found("AppPassword", id.to_string()))?;

        Ok(row.into())
    }

    async fn get_active_by_user_id(
        &self,
        user_id: Uuid,
        policy: IdlePolicy,
    ) -> Result<Vec<AppPassword>, DomainError> {
        let rows = sqlx::query_as::<_, AppPasswordRow>(
            r#"
            SELECT id, user_id, label, password_hash, prefix, scopes,
                   created_at, last_used_at, expires_at, active,
                   origin, last_used_ip, last_used_ua
              FROM auth.app_passwords
             WHERE user_id = $1
               AND active = TRUE
               AND (expires_at IS NULL OR expires_at > NOW())
               AND CASE WHEN last_used_at IS NULL
                        THEN created_at   > NOW() - make_interval(days => $3)
                        ELSE last_used_at > NOW() - make_interval(days => $2)
                   END
            "#,
        )
        .bind(user_id)
        .bind(policy.idle_days)
        .bind(policy.unused_days)
        .fetch_all(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("get_active: {e}")))?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    async fn get_active_by_user_prefix(
        &self,
        user_id: Uuid,
        prefix: &str,
        policy: IdlePolicy,
    ) -> Result<Vec<AppPassword>, DomainError> {
        let rows = sqlx::query_as::<_, AppPasswordRow>(
            r#"
            SELECT id, user_id, label, password_hash, prefix, scopes,
                   created_at, last_used_at, expires_at, active,
                   origin, last_used_ip, last_used_ua
              FROM auth.app_passwords
             WHERE user_id = $1
               AND prefix = $2
               AND active = TRUE
               AND (expires_at IS NULL OR expires_at > NOW())
               AND CASE WHEN last_used_at IS NULL
                        THEN created_at   > NOW() - make_interval(days => $4)
                        ELSE last_used_at > NOW() - make_interval(days => $3)
                   END
             ORDER BY created_at DESC
            "#,
        )
        .bind(user_id)
        .bind(prefix)
        .bind(policy.idle_days)
        .bind(policy.unused_days)
        .fetch_all(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("AppPasswordPg", format!("get_active_by_prefix: {e}"))
        })?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    async fn touch_last_used(
        &self,
        id: Uuid,
        ip: Option<&str>,
        ua: Option<&str>,
    ) -> Result<(), DomainError> {
        let ua = ua.map(AppPassword::truncate_user_agent);

        // The same observation, rolled onto the USER in one statement.
        //
        // Without this, "last connection" on the admin users list never moves
        // for an app-password-only account: `LastSeenTracker` keys on a JWT
        // session id (`claims.sid`), and the NextCloud Basic-auth path has no
        // session to stamp. So a desktop client syncing nightly over WebDAV
        // updated this row and nothing else — and NextCloud clients are the
        // stated customer target, making it the case most likely to be wrong
        // in practice. Found by checking which auth paths stamp, not by a
        // test.
        //
        // Free, as writes go: this runs on an auth-cache MISS only, so at
        // most once per ~5 minutes per credential — the same bound the
        // rollup's own guard imposes, which is why that guard is repeated
        // here rather than feared.
        //
        // **Two clocks in one column, deliberately.** `NOW()` is the
        // database's, where `LastSeenTracker` writes the app's. The guard
        // threshold is five minutes and `greatest` refuses to go backwards,
        // so sub-second skew cannot matter — but anyone comparing
        // `last_seen_at` with something else must know, and the column
        // comment in the migration says so.
        sqlx::query(
            r#"
            WITH touched AS (
                UPDATE auth.app_passwords
                   SET last_used_at = NOW(),
                       last_used_ip = COALESCE($2, last_used_ip),
                       last_used_ua = COALESCE($3, last_used_ua)
                 WHERE id = $1
                RETURNING user_id, last_used_at, last_used_ip
            )
            UPDATE auth.users AS u
               SET last_seen_at = greatest(u.last_seen_at, t.last_used_at),
                   last_seen_ip = COALESCE(t.last_used_ip, u.last_seen_ip)
              FROM touched t
             WHERE u.id = t.user_id
               AND (
                     u.last_seen_at IS NULL
                     OR t.last_used_at > u.last_seen_at + interval '5 minutes'
                   )
            "#,
        )
        .bind(id)
        .bind(ip)
        .bind(ua)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("touch: {e}")))?;
        Ok(())
    }

    async fn get_by_user_prefix_any(
        &self,
        user_id: Uuid,
        prefix: &str,
    ) -> Result<Vec<AppPassword>, DomainError> {
        // No `active`, no expiry, no idleness: a lifecycle operation must
        // be able to act on a credential that authentication would refuse.
        let rows = sqlx::query_as::<_, AppPasswordRow>(
            r#"
            SELECT id, user_id, label, password_hash, prefix, scopes,
                   created_at, last_used_at, expires_at, active,
                   origin, last_used_ip, last_used_ua
              FROM auth.app_passwords
             WHERE user_id = $1
               AND prefix = $2
             ORDER BY created_at DESC
            "#,
        )
        .bind(user_id)
        .bind(prefix)
        .fetch_all(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("AppPasswordPg", format!("get_by_prefix_any: {e}"))
        })?;

        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    async fn set_active(&self, id: Uuid, user_id: Uuid, active: bool) -> Result<bool, DomainError> {
        let result =
            sqlx::query("UPDATE auth.app_passwords SET active = $3 WHERE id = $1 AND user_id = $2")
                .bind(id)
                .bind(user_id)
                .bind(active)
                .execute(self.pool())
                .await
                .map_err(|e| {
                    DomainError::internal_error("AppPasswordPg", format!("set_active: {e}"))
                })?;

        Ok(result.rows_affected() > 0)
    }

    async fn update_scopes(
        &self,
        id: Uuid,
        user_id: Uuid,
        scopes: &str,
    ) -> Result<bool, DomainError> {
        let result =
            sqlx::query("UPDATE auth.app_passwords SET scopes = $3 WHERE id = $1 AND user_id = $2")
                .bind(id)
                .bind(user_id)
                .bind(scopes)
                .execute(self.pool())
                .await
                .map_err(|e| {
                    DomainError::internal_error("AppPasswordPg", format!("update_scopes: {e}"))
                })?;

        Ok(result.rows_affected() > 0)
    }

    async fn rotate_secret(
        &self,
        id: Uuid,
        user_id: Uuid,
        password_hash: &str,
        prefix: &str,
    ) -> Result<bool, DomainError> {
        let result = sqlx::query(
            r#"
            UPDATE auth.app_passwords
               SET password_hash = $3,
                   prefix        = $4,
                   last_used_at  = NULL,
                   last_used_ip  = NULL,
                   last_used_ua  = NULL
             WHERE id = $1 AND user_id = $2
            "#,
        )
        .bind(id)
        .bind(user_id)
        .bind(password_hash)
        .bind(prefix)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("rotate: {e}")))?;

        Ok(result.rows_affected() > 0)
    }

    async fn set_expires_at(
        &self,
        id: Uuid,
        user_id: Uuid,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<bool, DomainError> {
        let result = sqlx::query(
            "UPDATE auth.app_passwords SET expires_at = $3 WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .bind(expires_at)
        .execute(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("AppPasswordPg", format!("set_expires_at: {e}"))
        })?;

        Ok(result.rows_affected() > 0)
    }

    async fn revoke(&self, id: Uuid, user_id: Uuid) -> Result<(), DomainError> {
        let result = sqlx::query(
            "UPDATE auth.app_passwords SET active = FALSE WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("revoke: {e}")))?;

        if result.rows_affected() == 0 {
            return Err(DomainError::not_found("AppPassword", id.to_string()));
        }
        Ok(())
    }

    async fn revoke_all_by_user(&self, user_id: Uuid) -> Result<u64, DomainError> {
        // `AND active` so the count is credentials actually REVOKED by this
        // call, not every row the user ever had. The caller logs it, and a
        // count that included already-revoked rows would overstate what
        // just happened.
        let result = sqlx::query(
            "UPDATE auth.app_passwords SET active = FALSE WHERE user_id = $1 AND active",
        )
        .bind(user_id)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("revoke_all: {e}")))?;

        // Zero is not an error here, unlike the single-id `revoke`: a user
        // with no app passwords changing their password is the normal case.
        Ok(result.rows_affected())
    }

    async fn delete_by_user_and_id(&self, id: Uuid, user_id: Uuid) -> Result<bool, DomainError> {
        let result = sqlx::query("DELETE FROM auth.app_passwords WHERE id = $1 AND user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(self.pool())
            .await
            .map_err(|e| {
                DomainError::internal_error("AppPasswordPg", format!("delete_by_user_and_id: {e}"))
            })?;

        Ok(result.rows_affected() > 0)
    }

    async fn delete_dead(
        &self,
        policy: IdlePolicy,
        grace_days: i32,
    ) -> Result<DeadSweep, DomainError> {
        // Two statements rather than one with an OR, so the counters are
        // attributable: an operator needs to know whether credentials are
        // being abandoned at pairing time or dying of old age, and a single
        // `rows_affected` cannot say.
        //
        // Never-used first, because the two rules are disjoint only by
        // `last_used_at IS NULL` and ordering keeps the counters honest.
        //
        // No grace on this one, deliberately: refusal and deletion coincide
        // at `unused_days`. A credential that was never once used has
        // nothing a grace period could protect — there is no client to
        // inconvenience, which is the whole reason the window is short.
        let never_used = sqlx::query(
            r#"
            DELETE FROM auth.app_passwords
             WHERE last_used_at IS NULL
               AND created_at < NOW() - make_interval(days => $1)
            "#,
        )
        .bind(policy.unused_days)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("delete_dead: {e}")))?
        .rows_affected();

        // Quiet past its window, or past an explicit deadline — each PLUS
        // the grace period, so a credential is refused for `grace_days`
        // before it is removed. That gap is what lets a user see why a
        // client stopped working, and re-enable or rotate, instead of
        // finding the row simply gone.
        //
        // `active` is deliberately absent: a disabled credential is a
        // user's deliberate pause and must not be collected for it. This is
        // the whole reason the previous `delete_expired` — `WHERE (active =
        // FALSE) OR expired` — was removed rather than wired up.
        let expired = sqlx::query(
            r#"
            DELETE FROM auth.app_passwords
             WHERE (last_used_at IS NOT NULL
                    AND last_used_at < NOW() - make_interval(days => $1 + $2))
                OR (expires_at IS NOT NULL
                    AND expires_at < NOW() - make_interval(days => $2))
            "#,
        )
        .bind(policy.idle_days)
        .bind(grace_days)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("AppPasswordPg", format!("delete_dead: {e}")))?
        .rows_affected();

        Ok(DeadSweep {
            expired,
            never_used,
        })
    }
}

/// Internal row struct for sqlx mapping.
#[derive(sqlx::FromRow)]
struct AppPasswordRow {
    id: Uuid,
    user_id: Uuid,
    label: String,
    password_hash: String,
    prefix: String,
    scopes: String,
    created_at: DateTime<Utc>,
    last_used_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    active: bool,
    origin: String,
    last_used_ip: Option<String>,
    last_used_ua: Option<String>,
}

impl From<AppPasswordRow> for AppPassword {
    fn from(r: AppPasswordRow) -> Self {
        AppPassword {
            id: r.id,
            user_id: r.user_id,
            label: r.label,
            password_hash: r.password_hash,
            prefix: r.prefix,
            scopes: r.scopes,
            created_at: r.created_at,
            last_used_at: r.last_used_at,
            last_used_ip: r.last_used_ip,
            last_used_ua: r.last_used_ua,
            expires_at: r.expires_at,
            active: r.active,
            origin: AppPasswordOrigin::from_stored(&r.origin),
        }
    }
}

#[cfg(feature = "integration_tests")]
// Same as every other `integration_tests` module in this repo. With the feature
// on, CI's `cargo test --tests` builds the lib as a plain DEPENDENCY of the
// `tests/` binaries — no test harness, so the `#[tokio::test]` functions are
// not collected and the fixture helpers below look unused. `-D warnings` then
// turns that into a build failure.
#[allow(dead_code)]
mod integration_tests {
    //! Coverage for [`AppPasswordPgRepository::delete_dead`] — the janitor's
    //! two rules — and for the idleness conjunct in the Basic-auth lookups.
    //!
    //! Fixtures are scoped PER TEST: own user id, own credentials, own
    //! cleanup. These modules all run concurrently against one Postgres
    //! (AGENTS.md § DB integration tests share one database), so **nothing
    //! here asserts on a count over the whole table** — `delete_dead` sweeps
    //! every row, so its return value is a claim about every other test's
    //! fixtures too. Every assertion is on rows this test owns, read back by
    //! id.
    use super::*;
    use crate::integration_test_support::test_db_url;
    use sqlx::postgres::PgPoolOptions;

    /// Wide enough that nothing ages out by accident; tests that need a
    /// credential to look stale set its timestamps directly instead.
    const POLICY: IdlePolicy = IdlePolicy {
        idle_days: 180,
        unused_days: 15,
    };

    /// Serialises the tests that touch the janitor's GLOBAL sweeps.
    ///
    /// `delete_idle` is a whole-table `DELETE … WHERE last_used_at < NOW() -
    /// (idle_days + grace_days)` — unscoped by user, as a sweep must be. So
    /// any test seeding a long-quiet credential has its own fixture deleted
    /// out from under it by a sibling's sweep, since `#[tokio::test]`
    /// functions in one binary run concurrently. That is not hypothetical:
    /// `the_lifecycle_lookup_sees_what_auth_hides` seeds a credential last
    /// used 200 days ago against `idle_days: 180`, and it failed exactly
    /// this way.
    ///
    /// Per-test user scoping — which every fixture here already does — cannot
    /// help, because the sweep does not look at `user_id`. Holding this
    /// while either sweeping or seeding something sweepable is the remedy.
    static SWEEP: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    async fn repo() -> AppPasswordPgRepository {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        AppPasswordPgRepository::new(Arc::new(pool))
    }

    async fn seed_user(repo: &AppPasswordPgRepository, id: Uuid) {
        sqlx::query(
            r#"
            INSERT INTO auth.users (
                id, username, email, password_hash, role,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, last_login_at, active,
                federation_issuer, is_external
            ) VALUES (
                $1, $2, $3, NULL, 'user'::auth.userrole,
                10737418240, 0,
                now(), now(), NULL, TRUE,
                NULL, FALSE
            )
            "#,
        )
        .bind(id)
        .bind(format!("apjanitor-{id}"))
        .bind(format!("apjanitor-{id}@example.test"))
        .execute(repo.pool.as_ref())
        .await
        .expect("seed user");
    }

    /// Insert a credential with timestamps set directly, because no test can
    /// wait out a window measured in days.
    ///
    /// `last_used_at = None` is the never-used case; `active = false` is a
    /// user's deliberate pause.
    async fn seed_credential(
        repo: &AppPasswordPgRepository,
        user_id: Uuid,
        created_days_ago: i64,
        last_used_days_ago: Option<i64>,
        active: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            r#"
            INSERT INTO auth.app_passwords
                (id, user_id, label, password_hash, prefix, scopes,
                 created_at, last_used_at, expires_at, active, origin)
            VALUES ($1, $2, 'janitor fixture', 'x', $3,
                    'oxicloud:files:rw',
                    now() - make_interval(days => $4), $5, NULL, $6, 'user')
            "#,
        )
        .bind(id)
        .bind(user_id)
        .bind(format!("pfx{}", &id.to_string()[..8]))
        .bind(i32::try_from(created_days_ago).unwrap())
        .bind(last_used_days_ago.map(|d| chrono::Utc::now() - chrono::Duration::days(d)))
        .bind(active)
        .execute(repo.pool.as_ref())
        .await
        .expect("seed credential");
        id
    }

    async fn exists(repo: &AppPasswordPgRepository, id: Uuid) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM auth.app_passwords WHERE id = $1")
            .bind(id)
            .fetch_one(repo.pool.as_ref())
            .await
            .expect("count by id")
            > 0
    }

    async fn cleanup(repo: &AppPasswordPgRepository, user_id: Uuid) {
        // Scoped to this test's user. A prefix-wide delete would wipe a
        // sibling test's rows, since these run concurrently.
        sqlx::query("DELETE FROM auth.app_passwords WHERE user_id = $1")
            .bind(user_id)
            .execute(repo.pool.as_ref())
            .await
            .ok();
        sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(user_id)
            .execute(repo.pool.as_ref())
            .await
            .ok();
    }

    /// `touch_last_used` rolls the observation onto the USER row.
    ///
    /// The gap this closes: `LastSeenTracker` keys on a JWT session id, and
    /// the NextCloud Basic-auth path has no session, so an app-password-only
    /// account — a desktop client syncing over WebDAV, which is the stated
    /// customer target — left `auth.users.last_seen_at` NULL forever while
    /// the admin users list claimed "last connection: never".
    ///
    /// Pinned HERE rather than in Hurl on purpose. An HTTP test would have to
    /// mint the credential, which needs an interactive login first, whose
    /// session stamp then flushes onto the user row and trips the
    /// five-minute guard below — so the outcome would depend on whether the
    /// flush landed before the app-password call. That is a race, and a race
    /// is not a test.
    #[tokio::test]
    async fn touching_a_credential_updates_the_user_last_seen() {
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;
        let cred = seed_credential(&repo, user_id, 1, None, true).await;

        repo.touch_last_used(cred, Some("198.51.100.7"), Some("nc-desktop/3.0"))
            .await
            .expect("touch");

        let (seen_at, seen_ip): (Option<DateTime<Utc>>, Option<String>) =
            sqlx::query_as("SELECT last_seen_at, last_seen_ip FROM auth.users WHERE id = $1")
                .bind(user_id)
                .fetch_one(repo.pool.as_ref())
                .await
                .expect("read the user row");

        assert!(
            seen_at.is_some(),
            "an app-password authentication is activity: the user row must move"
        );
        assert_eq!(seen_ip.as_deref(), Some("198.51.100.7"));

        cleanup(&repo, user_id).await;
    }

    /// The five-minute guard applies to this path too.
    ///
    /// It is what keeps the write rate bounded — at the 10k target an
    /// unguarded rollup rewrites every active user's row on every
    /// observation. The cost is up to five minutes of staleness on one
    /// column, and this pins that the guard is actually in the statement
    /// rather than assumed: a fresh observation from a NEW address must not
    /// move a row written moments ago.
    #[tokio::test]
    async fn the_guard_holds_a_row_written_moments_ago() {
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;
        let cred = seed_credential(&repo, user_id, 1, None, true).await;

        sqlx::query(
            "UPDATE auth.users SET last_seen_at = now(), last_seen_ip = '203.0.113.9' WHERE id = $1",
        )
        .bind(user_id)
        .execute(repo.pool.as_ref())
        .await
        .expect("seed a recent observation");

        repo.touch_last_used(cred, Some("198.51.100.7"), None)
            .await
            .expect("touch");

        let seen_ip: Option<String> =
            sqlx::query_scalar("SELECT last_seen_ip FROM auth.users WHERE id = $1")
                .bind(user_id)
                .fetch_one(repo.pool.as_ref())
                .await
                .expect("read the user row");

        assert_eq!(
            seen_ip.as_deref(),
            Some("203.0.113.9"),
            "inside the five-minute window the row must not move"
        );

        // The credential's own columns are NOT guarded — they are the precise
        // record, and the user row is the coarse projection of it.
        let cred_ip: Option<String> =
            sqlx::query_scalar("SELECT last_used_ip FROM auth.app_passwords WHERE id = $1")
                .bind(cred)
                .fetch_one(repo.pool.as_ref())
                .await
                .expect("read the credential");
        assert_eq!(cred_ip.as_deref(), Some("198.51.100.7"));

        cleanup(&repo, user_id).await;
    }

    /// **The most important pin in this module.**
    ///
    /// A disabled credential that is old and HAS been used must survive.
    /// The removed `delete_expired` had predicate `(active = FALSE) OR
    /// expired`, so wiring it up would have deleted exactly this row — a
    /// credential whose owner deliberately paused it. Disabled is a user's
    /// choice, never evidence of garbage.
    #[tokio::test]
    async fn disabled_but_recently_used_is_kept() {
        // See `SWEEP`: the janitor deletes across the whole table.
        let _sweep = SWEEP.lock().await;
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;

        let paused = seed_credential(&repo, user_id, 60, Some(1), false).await;

        repo.delete_dead(POLICY, 15).await.expect("sweep");

        assert!(
            exists(&repo, paused).await,
            "a disabled credential used yesterday was collected — \
             `delete_dead` must never key on `active`"
        );

        cleanup(&repo, user_id).await;
    }

    /// Quiet past the idle window PLUS the grace is collected; quiet past
    /// the window but still inside the grace is not.
    ///
    /// The grace is what lets a user see why a client stopped and re-enable
    /// or rotate, rather than finding the row gone.
    #[tokio::test]
    async fn quiet_is_collected_only_after_the_grace() {
        // See `SWEEP`: the janitor deletes across the whole table.
        let _sweep = SWEEP.lock().await;
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;

        // 200 days quiet: past 180, and past 180 + 15.
        let long_gone = seed_credential(&repo, user_id, 400, Some(200), true).await;
        // 185 days quiet: past 180, but inside the 15-day grace.
        let in_grace = seed_credential(&repo, user_id, 400, Some(185), true).await;

        repo.delete_dead(POLICY, 15).await.expect("sweep");

        assert!(
            !exists(&repo, long_gone).await,
            "a credential quiet for 200 days was not collected"
        );
        assert!(
            exists(&repo, in_grace).await,
            "a credential quiet for 185 days was collected inside its 15-day grace"
        );

        cleanup(&repo, user_id).await;
    }

    /// Never used and past the short window is collected; never used but
    /// still inside it is not.
    ///
    /// No grace applies here, deliberately: a credential that never once
    /// authenticated has no client to inconvenience.
    #[tokio::test]
    async fn never_used_is_collected_without_grace() {
        // See `SWEEP`: the janitor deletes across the whole table.
        let _sweep = SWEEP.lock().await;
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;

        let abandoned = seed_credential(&repo, user_id, 16, None, true).await;
        let fresh = seed_credential(&repo, user_id, 14, None, true).await;

        repo.delete_dead(POLICY, 15).await.expect("sweep");

        assert!(
            !exists(&repo, abandoned).await,
            "a credential never used in 16 days was not collected"
        );
        assert!(
            exists(&repo, fresh).await,
            "a credential created 14 days ago was collected before its window"
        );

        cleanup(&repo, user_id).await;
    }

    /// Enforcement and collection must AGREE.
    ///
    /// Idleness is applied in the Basic-auth lookup, not only in the
    /// janitor. If it were only a collection rule, authenticating with a
    /// dormant credential would move `last_used_at` and resurrect it — so
    /// the row the janitor exists to remove would never be caught. This
    /// pins the lookup side: a quiet credential is not returned as a
    /// candidate at all.
    #[tokio::test]
    async fn the_auth_lookup_hides_a_quiet_credential() {
        // See `SWEEP`: the janitor deletes across the whole table.
        let _sweep = SWEEP.lock().await;
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;

        let quiet = seed_credential(&repo, user_id, 400, Some(200), true).await;
        let live = seed_credential(&repo, user_id, 400, Some(1), true).await;

        let candidates = repo
            .get_active_by_user_id(user_id, POLICY)
            .await
            .expect("lookup");
        let ids: Vec<Uuid> = candidates.iter().map(|ap| ap.id).collect();

        assert!(
            !ids.contains(&quiet),
            "a credential quiet for 200 days was offered as an auth candidate"
        );
        assert!(
            ids.contains(&live),
            "a credential used yesterday was hidden from the auth lookup"
        );

        cleanup(&repo, user_id).await;
    }

    /// A lifecycle lookup must see what authentication refuses.
    ///
    /// Otherwise the stalest credentials — disabled, or long quiet, exactly
    /// the ones most worth removing — would be the only ones a user could
    /// not revoke, delete or rotate.
    #[tokio::test]
    async fn the_lifecycle_lookup_sees_what_auth_hides() {
        // See `SWEEP`: the janitor deletes across the whole table.
        let _sweep = SWEEP.lock().await;
        let repo = repo().await;
        let user_id = Uuid::new_v4();
        seed_user(&repo, user_id).await;

        let quiet = seed_credential(&repo, user_id, 400, Some(200), false).await;
        let prefix =
            sqlx::query_scalar::<_, String>("SELECT prefix FROM auth.app_passwords WHERE id = $1")
                .bind(quiet)
                .fetch_one(repo.pool.as_ref())
                .await
                .expect("read prefix");

        let any = repo
            .get_by_user_prefix_any(user_id, &prefix)
            .await
            .expect("lifecycle lookup");

        assert!(
            any.iter().any(|ap| ap.id == quiet),
            "a disabled, long-quiet credential was invisible to the lifecycle \
             lookup, so its owner could never remove it"
        );

        cleanup(&repo, user_id).await;
    }
}
