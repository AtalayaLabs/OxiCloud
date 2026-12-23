//! PostgreSQL-backed dead property store for WebDAV PROPPATCH / PROPFIND compliance.
//!
//! RFC 4918 §4.2 defines "dead properties" as those stored verbatim by the
//! server without interpreting their value. Properties are persisted to
//! `storage.webdav_dead_properties` and survive server restarts.
//!
//! Keying contract (after migration 20260830000001): the row is keyed by
//! the underlying resource id — exactly one of `folder_id` / `file_id` is
//! set — not by the resource's current path. Three consequences:
//!
//!   * Every delete code path (REST, WebDAV, NextCloud DAV, trash empty,
//!     folder cascade) reaps dead-property rows for free via FK
//!     `ON DELETE CASCADE`. The store has no `remove_resource()` method
//!     because it isn't needed: deleting the file/folder row reaps the
//!     attached dead properties as a database invariant.
//!   * MOVE / RENAME never changes the resource id, so dead properties
//!     follow the resource without any store-side bookkeeping. The store
//!     has no `rename_resource()` method for the same reason.
//!   * Dead properties are RESOURCE state (RFC 4918 §4.2), not user
//!     state. Two users on a shared drive PROPFIND'ing the same resource
//!     see the same dead properties. The `user_id` scope key from the
//!     pre-rekey schema is gone; user-delete cleanup happens
//!     transitively through `auth.users` → `storage.{folders,files}` →
//!     this table.
//!
//! Queries use `sqlx::query()` (runtime-bound) rather than `sqlx::query!()`
//! to keep fresh checkouts compilable without a DB connection — the
//! codebase's standing convention.
//!
//! COPY semantics (RFC 4918 §8.8 — dead properties MUST be duplicated)
//! are NOT handled here. The COPY handler is responsible for explicitly
//! reading the source's dead properties via `get_all()` and writing them
//! against the new resource id via `set()`. Not done in this migration —
//! it was not handled by the path-based store either, so this is a
//! parity decision, not a regression.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::adapters::webdav_adapter::QualifiedName;
use crate::domain::errors::DomainError;

/// Polymorphic reference to the resource a dead property hangs off.
///
/// Exactly one variant — folder or file — is ever stored in a single
/// row. The CHECK constraint
/// `(folder_id IS NULL) <> (file_id IS NULL)` enforces this at the
/// database level so the application layer cannot accidentally write a
/// row that's both or neither.
#[derive(Clone, Copy, Debug)]
pub enum ResourceRef {
    Folder(Uuid),
    File(Uuid),
}

/// Dead properties one file or folder may hold, and the size of each value.
/// Both as planned for the REST side (`docs/plan/extra-metadata.md` § 2).
const MAX_PROPS_PER_RESOURCE: i64 = 100;
const MAX_VALUE_BYTES: usize = 64 * 1024;
/// Namespace plus local name. Both are in a unique index, where PostgreSQL
/// refuses an entry over ~2.7 kB with an error.
const MAX_NAME_BYTES: usize = 2048;

fn within_size_limits(name: &QualifiedName, value: Option<&str>) -> bool {
    name.namespace.len() + name.name.len() <= MAX_NAME_BYTES
        && value.map_or(0, str::len) <= MAX_VALUE_BYTES
}

pub struct DeadPropertyStore {
    pool: Arc<PgPool>,
}

impl DeadPropertyStore {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    /// Upsert a dead property. `value = None` means an empty XML element.
    ///
    /// `Ok(false)` when it is over a limit and was not stored; the caller
    /// reports that for the one property. A resource already at the count
    /// limit can still update what it has.
    ///
    /// The two SQL branches are deliberately kept separate so each
    /// ON CONFLICT clause can target the matching partial unique
    /// index (`idx_webdav_dead_props_folder_unique` /
    /// `idx_webdav_dead_props_file_unique`). A combined upsert would
    /// require a non-partial unique index that treats NULL as
    /// distinct, which doesn't match the (folder XOR file) shape.
    pub async fn set(
        &self,
        r: ResourceRef,
        name: QualifiedName,
        value: Option<String>,
    ) -> Result<bool, DomainError> {
        if !within_size_limits(&name, value.as_deref()) {
            return Ok(false);
        }
        let done = match r {
            ResourceRef::Folder(folder_id) => sqlx::query(
                r#"
                    INSERT INTO storage.webdav_dead_properties
                        (folder_id, namespace, local_name, value)
                    SELECT $1, $2, $3, $4
                     WHERE (SELECT COUNT(*) FROM storage.webdav_dead_properties
                             WHERE folder_id = $1) < $5
                        OR EXISTS (SELECT 1 FROM storage.webdav_dead_properties
                                    WHERE folder_id = $1 AND namespace = $2 AND local_name = $3)
                    ON CONFLICT (folder_id, namespace, local_name)
                        WHERE folder_id IS NOT NULL
                    DO UPDATE SET value = EXCLUDED.value, updated_at = CURRENT_TIMESTAMP
                    "#,
            )
            .bind(folder_id)
            .bind(&*name.namespace)
            .bind(&name.name)
            .bind(&value)
            .bind(MAX_PROPS_PER_RESOURCE)
            .execute(&*self.pool)
            .await
            .map_err(|e| {
                DomainError::internal_error("DeadPropertyStore", format!("set folder: {e}"))
            })?,
            ResourceRef::File(file_id) => sqlx::query(
                r#"
                    INSERT INTO storage.webdav_dead_properties
                        (file_id, namespace, local_name, value)
                    SELECT $1, $2, $3, $4
                     WHERE (SELECT COUNT(*) FROM storage.webdav_dead_properties
                             WHERE file_id = $1) < $5
                        OR EXISTS (SELECT 1 FROM storage.webdav_dead_properties
                                    WHERE file_id = $1 AND namespace = $2 AND local_name = $3)
                    ON CONFLICT (file_id, namespace, local_name)
                        WHERE file_id IS NOT NULL
                    DO UPDATE SET value = EXCLUDED.value, updated_at = CURRENT_TIMESTAMP
                    "#,
            )
            .bind(file_id)
            .bind(&*name.namespace)
            .bind(&name.name)
            .bind(&value)
            .bind(MAX_PROPS_PER_RESOURCE)
            .execute(&*self.pool)
            .await
            .map_err(|e| {
                DomainError::internal_error("DeadPropertyStore", format!("set file: {e}"))
            })?,
        };
        Ok(done.rows_affected() > 0)
    }

    /// Delete a specific dead property. No-op if not present.
    ///
    /// Filters on the concrete id column (`folder_id = $1` / `file_id = $1`)
    /// rather than the old `IS NOT DISTINCT FROM` pair — PostgreSQL cannot
    /// serve `IS NOT DISTINCT FROM` from a B-tree index, so every lookup
    /// degraded to a sequential scan as the table grew. The `=` shape is
    /// served by the partial unique indexes from migration 20260830000001.
    /// (Same rationale for `get_all` / `get` / the batched readers below —
    /// measured in `benches/DEAD-PROPS.md`.)
    pub async fn remove(&self, r: ResourceRef, name: &QualifiedName) -> Result<(), DomainError> {
        let (column, id) = split_ref(r);
        sqlx::query(&format!(
            "DELETE FROM storage.webdav_dead_properties
              WHERE {column} = $1
                AND namespace = $2
                AND local_name = $3",
        ))
        .bind(id)
        .bind(&*name.namespace)
        .bind(&name.name)
        .execute(&*self.pool)
        .await
        .map_err(|e| DomainError::internal_error("DeadPropertyStore", format!("remove: {e}")))?;
        Ok(())
    }

    /// Return all dead properties for the given resource.
    pub async fn get_all(
        &self,
        r: ResourceRef,
    ) -> Result<Vec<(QualifiedName, Option<String>)>, DomainError> {
        let (column, id) = split_ref(r);
        let rows = sqlx::query(&format!(
            "SELECT namespace, local_name, value
               FROM storage.webdav_dead_properties
              WHERE {column} = $1",
        ))
        .bind(id)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| DomainError::internal_error("DeadPropertyStore", format!("get_all: {e}")))?;

        Ok(rows.into_iter().map(row_to_prop).collect())
    }

    /// Batched variant of [`get_all`] for every file in a PROPFIND page:
    /// ONE `file_id = ANY($1)` round-trip instead of N sequential queries.
    /// Files with no dead properties are simply absent from the map.
    pub async fn get_all_for_files(
        &self,
        file_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(QualifiedName, Option<String>)>>, DomainError> {
        self.get_all_batched("file_id", file_ids).await
    }

    /// Batched variant of [`get_all`] for every subfolder in a PROPFIND page.
    pub async fn get_all_for_folders(
        &self,
        folder_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(QualifiedName, Option<String>)>>, DomainError> {
        self.get_all_batched("folder_id", folder_ids).await
    }

    async fn get_all_batched(
        &self,
        column: &str,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<(QualifiedName, Option<String>)>>, DomainError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(&format!(
            "SELECT {column} AS resource_id, namespace, local_name, value
               FROM storage.webdav_dead_properties
              WHERE {column} = ANY($1)",
        ))
        .bind(ids)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::internal_error("DeadPropertyStore", format!("get_all_batched: {e}"))
        })?;

        let mut map: HashMap<Uuid, Vec<(QualifiedName, Option<String>)>> = HashMap::new();
        for row in rows {
            let resource_id: Uuid = row.get("resource_id");
            map.entry(resource_id).or_default().push(row_to_prop(row));
        }
        Ok(map)
    }

    /// Return a specific dead property, or `None` if not stored.
    /// Returns `Some(None)` when the property exists with an empty value.
    pub async fn get(
        &self,
        r: ResourceRef,
        name: &QualifiedName,
    ) -> Result<Option<Option<String>>, DomainError> {
        let (column, id) = split_ref(r);
        let row = sqlx::query(&format!(
            "SELECT value FROM storage.webdav_dead_properties
              WHERE {column} = $1
                AND namespace = $2
                AND local_name = $3",
        ))
        .bind(id)
        .bind(&*name.namespace)
        .bind(&name.name)
        .fetch_optional(&*self.pool)
        .await
        .map_err(|e| DomainError::internal_error("DeadPropertyStore", format!("get: {e}")))?;

        Ok(row.map(|r| r.get::<Option<String>, _>("value")))
    }
}

/// Maps a `ResourceRef` onto the column that stores it plus the id to bind.
/// The column name is one of two compile-time literals — never user input —
/// so interpolating it into the SQL text is safe.
fn split_ref(r: ResourceRef) -> (&'static str, Uuid) {
    match r {
        ResourceRef::Folder(id) => ("folder_id", id),
        ResourceRef::File(id) => ("file_id", id),
    }
}

fn row_to_prop(r: sqlx::postgres::PgRow) -> (QualifiedName, Option<String>) {
    let namespace: String = r.get("namespace");
    let local_name: String = r.get("local_name");
    let value: Option<String> = r.get("value");
    (QualifiedName::new(namespace, local_name), value)
}

pub fn create_dead_property_store(pool: Arc<PgPool>) -> Arc<DeadPropertyStore> {
    Arc::new(DeadPropertyStore::new(pool))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PROPPATCH stored whatever fitted the request body, once per name.
    /// The stub pool cannot connect, so `Ok(false)` also proves the refusal
    /// comes before the database.
    #[tokio::test]
    async fn oversized_names_and_values_are_refused_not_stored() {
        let pool = sqlx::pool::PoolOptions::<sqlx::Postgres>::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://invalid:5432/none")
            .unwrap();
        let store = DeadPropertyStore::new(Arc::new(pool));
        let set = |name: usize, value: usize| {
            let name = QualifiedName::new("urn:x", "n".repeat(name));
            store.set(
                ResourceRef::File(Uuid::nil()),
                name,
                Some("v".repeat(value)),
            )
        };
        assert!(matches!(set(4, MAX_VALUE_BYTES + 1).await, Ok(false)));
        assert!(matches!(set(MAX_NAME_BYTES, 1).await, Ok(false)));
        // At the limit it goes on to the (here unreachable) database.
        assert!(set(4, MAX_VALUE_BYTES).await.is_err());
    }
}

#[cfg(all(test, feature = "integration_tests"))]
#[allow(dead_code)]
mod integration_tests {
    use super::*;
    use crate::integration_test_support::test_db_url;

    /// Nothing limited how many properties one resource could collect, and
    /// every PROPFIND over its parent reads them all. At the limit a new name
    /// is refused while an existing one can still be updated.
    #[tokio::test]
    async fn a_full_resource_takes_updates_but_no_new_names() {
        let pool = Arc::new(PgPool::connect(&test_db_url()).await.unwrap());
        // One transaction: the no-orphan-root trigger is deferred to COMMIT.
        let mut tx = pool.begin().await.unwrap();
        let drive: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.drives (kind, default_for_user, quota_bytes, used_bytes)
             VALUES ('personal', NULL, NULL, 0) RETURNING id",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let root: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by, updated_by)
             SELECT 'dead-props-root', NULL, $1, id, id FROM auth.users LIMIT 1 RETURNING id",
        )
        .bind(drive)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET root_folder_id = $1 WHERE id = $2")
            .bind(root)
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let store = DeadPropertyStore::new(pool.clone());
        let set = |i: i64, value: &str| {
            let name = QualifiedName::new("urn:x", format!("p{i}"));
            store.set(ResourceRef::Folder(root), name, Some(value.to_owned()))
        };
        let mut filled = true;
        for i in 0..MAX_PROPS_PER_RESOURCE {
            filled &= set(i, "a").await.unwrap();
        }
        let extra = set(MAX_PROPS_PER_RESOURCE, "a").await.unwrap();
        let update = set(0, "b").await.unwrap();
        let first = store
            .get(
                ResourceRef::Folder(root),
                &QualifiedName::new("urn:x", "p0"),
            )
            .await
            .unwrap();

        for sql in [
            "UPDATE storage.drives SET root_folder_id = NULL WHERE id = $1",
            "DELETE FROM storage.folders WHERE drive_id = $1",
            "DELETE FROM storage.drives WHERE id = $1",
        ] {
            let _ = sqlx::query(sql).bind(drive).execute(&*pool).await;
        }
        assert!(filled);
        assert!(!extra, "a name over the limit was stored");
        assert!(update);
        assert_eq!(first, Some(Some("b".to_owned())));
    }
}
