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

        sqlx::query(
            r#"
            UPDATE auth.app_passwords
               SET last_used_at = NOW(),
                   last_used_ip = COALESCE($2, last_used_ip),
                   last_used_ua = COALESCE($3, last_used_ua)
             WHERE id = $1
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
