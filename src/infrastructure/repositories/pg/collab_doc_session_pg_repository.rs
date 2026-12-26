//! PostgreSQL repository for `collab.doc_sessions`.
//!
//! Concrete impl of [`DocSessionRepository`](crate::application::ports::collab_ports::DocSessionRepository).
//! The service (`CollabSessionService`) exercises this through the trait
//! for testability; unit tests can use `MockDocSessionRepository`
//! (generated under `cfg(test)`).
//!
//! Migration: `migrations/20261027000000_collab_doc_sessions.sql`.

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use uuid::Uuid;

use crate::application::ports::collab_ports::{DocSessionRepository, StoredDocSession};
use crate::common::errors::DomainError;

pub struct CollabDocSessionPgRepository {
    pool: Arc<PgPool>,
}

impl CollabDocSessionPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[async_trait]
impl DocSessionRepository for CollabDocSessionPgRepository {
    async fn load(&self, file_id: Uuid) -> Result<Option<StoredDocSession>, DomainError> {
        let row = sqlx::query(
            r#"
            SELECT file_id,
                   state,
                   state_vector,
                   updates_since_snapshot,
                   last_flushed_content_hash,
                   blob_hash,
                   last_flushed_at,
                   last_activity_at,
                   created_at
              FROM collab.doc_sessions
             WHERE file_id = $1
            "#,
        )
        .bind(file_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("CollabDocSessionPg", format!("load: {e}")))?;

        Ok(row.map(|r| StoredDocSession {
            file_id: r.get("file_id"),
            state: r.get("state"),
            state_vector: r.get("state_vector"),
            updates_since_snapshot: r.get("updates_since_snapshot"),
            last_flushed_content_hash: r.try_get("last_flushed_content_hash").ok(),
            blob_hash: r.get("blob_hash"),
            last_flushed_at: r.try_get("last_flushed_at").ok(),
            last_activity_at: r.get("last_activity_at"),
            created_at: r.get("created_at"),
        }))
    }

    async fn save_snapshot<'a>(
        &self,
        file_id: Uuid,
        state: &[u8],
        state_vector: &[u8],
        blob_hash: Option<&'a str>,
    ) -> Result<(), DomainError> {
        // Upsert: first-attach path inserts the row; every subsequent
        // compaction updates state+state_vector and resets the counter.
        // `last_activity_at` bumps to NOW() so the idle-GC scan starts
        // its clock from this moment. `created_at` uses DEFAULT NOW()
        // on insert; kept unchanged on update via the WHERE-key clause.
        sqlx::query(
            r#"
            INSERT INTO collab.doc_sessions (file_id, state, state_vector, blob_hash, updates_since_snapshot, last_activity_at)
                 VALUES ($1, $2, $3, $4, 0, NOW())
            ON CONFLICT (file_id) DO UPDATE
                    SET state = EXCLUDED.state,
                        state_vector = EXCLUDED.state_vector,
                        blob_hash = EXCLUDED.blob_hash,
                        updates_since_snapshot = 0,
                        last_activity_at = NOW()
            "#,
        )
        .bind(file_id)
        .bind(state)
        .bind(state_vector)
        .bind(blob_hash)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::internal_error("CollabDocSessionPg", format!("save_snapshot: {e}")))?;

        Ok(())
    }

    async fn touch_after_update(&self, file_id: Uuid) -> Result<(), DomainError> {
        // Hot-path write — fires per applied update between snapshots.
        // Kept minimal (just two counter/timestamp bumps) so it doesn't
        // dominate the actor's write budget under a busy doc.
        sqlx::query(
            r#"
            UPDATE collab.doc_sessions
               SET updates_since_snapshot = updates_since_snapshot + 1,
                   last_activity_at = NOW()
             WHERE file_id = $1
            "#,
        )
        .bind(file_id)
        .execute(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("CollabDocSessionPg", format!("touch_after_update: {e}"))
        })?;

        Ok(())
    }

    async fn keep_unsaved_text(
        &self,
        file_id: Uuid,
        text_hash: &str,
        text: &str,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "INSERT INTO collab.unsaved_texts (file_id, text_hash, content)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(file_id)
        .bind(text_hash)
        .bind(text.as_bytes())
        .execute(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("CollabDocSessionPg", format!("keep_unsaved_text: {e}"))
        })?;
        Ok(())
    }

    async fn oldest_unsaved_text(
        &self,
        file_id: Uuid,
    ) -> Result<Option<(String, String)>, DomainError> {
        let err = |e: String| {
            DomainError::internal_error("CollabDocSessionPg", format!("oldest_unsaved_text: {e}"))
        };
        let row: Option<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT text_hash, content FROM collab.unsaved_texts
              WHERE file_id = $1 ORDER BY created_at, text_hash LIMIT 1",
        )
        .bind(file_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| err(e.to_string()))?;
        row.map(|(hash, content)| {
            String::from_utf8(content)
                .map(|text| (hash, text))
                .map_err(|e| err(e.to_string()))
        })
        .transpose()
    }

    async fn drop_unsaved_text(&self, file_id: Uuid, text_hash: &str) -> Result<bool, DomainError> {
        let done =
            sqlx::query("DELETE FROM collab.unsaved_texts WHERE file_id = $1 AND text_hash = $2")
                .bind(file_id)
                .bind(text_hash)
                .execute(self.pool())
                .await
                .map_err(|e| {
                    DomainError::internal_error(
                        "CollabDocSessionPg",
                        format!("drop_unsaved_text: {e}"),
                    )
                })?;
        Ok(done.rows_affected() > 0)
    }

    async fn record_flush<'a>(
        &self,
        file_id: Uuid,
        content_hash: &str,
        blob_hash: Option<&'a str>,
    ) -> Result<(), DomainError> {
        sqlx::query(
            r#"
            UPDATE collab.doc_sessions
               SET last_flushed_content_hash = $2,
                   blob_hash = $3,
                   last_flushed_at = NOW()
             WHERE file_id = $1
            "#,
        )
        .bind(file_id)
        .bind(content_hash)
        .bind(blob_hash)
        .execute(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("CollabDocSessionPg", format!("record_flush: {e}"))
        })?;

        Ok(())
    }

    async fn delete(&self, file_id: Uuid) -> Result<(), DomainError> {
        sqlx::query("DELETE FROM collab.doc_sessions WHERE file_id = $1")
            .bind(file_id)
            .execute(self.pool())
            .await
            .map_err(|e| {
                DomainError::internal_error("CollabDocSessionPg", format!("delete: {e}"))
            })?;

        Ok(())
    }

    async fn list_stale(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<Vec<Uuid>, DomainError> {
        // The migration's `idx_collab_doc_sessions_stale` on
        // last_activity_at makes this cheap even with a large table
        // — the query walks the index in ASC order, stops at the
        // cutoff, and returns up to `limit` file_ids.
        let rows = sqlx::query(
            r#"
            SELECT file_id
              FROM collab.doc_sessions
             WHERE last_activity_at < $1
             ORDER BY last_activity_at ASC
             LIMIT $2
            "#,
        )
        .bind(older_than)
        .bind(limit)
        .fetch_all(self.pool())
        .await
        .map_err(|e| {
            DomainError::internal_error("CollabDocSessionPg", format!("list_stale: {e}"))
        })?;

        Ok(rows.iter().map(|r| r.get::<Uuid, _>("file_id")).collect())
    }
}
