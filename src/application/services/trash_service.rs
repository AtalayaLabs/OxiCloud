use std::sync::Arc;
use tracing::{debug, error, info, instrument, warn};
use uuid::Uuid;

use crate::application::dtos::cursor::PageCursor;
use crate::application::dtos::display_helpers::{ResourceCategory, category_for, intern_mime};
use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::folder_dto::FolderDto;
use crate::application::dtos::grant_dto::{ResourceContentDto, ResourceTypeDto};
use crate::application::dtos::trash_dto::{
    TrashCursor, TrashOrderBy, TrashResourceItemDto, TrashResourceRow, TrashedItemDto,
};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_lifecycle::FileLifecycleHook;
use crate::application::ports::message_bus_ports::{MessageBus, MessageBusEvent, Topic};
use crate::application::ports::storage_ports::FileWritePort;
use crate::application::ports::storage_ports::StorageUsagePort;
use crate::application::ports::trash_ports::TrashUseCase;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::{DomainError, ErrorKind, Result};
use crate::domain::entities::file::File;
use crate::domain::entities::trashed_item::{TrashedItem, TrashedItemType};
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::repositories::folder_repository::FolderRepository;
use crate::domain::repositories::trash_repository::TrashRepository;
use crate::domain::services::authorization::ResourceKind;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::infrastructure::repositories::pg::file_blob_write_repository::FileBlobWriteRepository;
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::repositories::pg::trash_db_repository::TrashDbRepository;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::file_content_cache::FileContentCache;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/**
 * Application service for trash operations.
 *
 * The TrashService implements the trash management functionality in the application layer,
 * handling movement of files and folders to trash, restoration from trash, and permanent
 * deletion. It orchestrates interactions between the domain entities and infrastructure
 * repositories while enforcing business rules like retention policies.
 *
 * This service follows the Clean Architecture pattern by:
 * - Depending on application ports rather than domain/infrastructure traits
 * - Orchestrating domain operations without containing domain logic
 * - Exposing its functionality through the TrashUseCase port
 */
pub struct TrashService {
    /// Repository for trash-specific operations like listing and retrieving trashed items
    trash_repository: Arc<TrashDbRepository>,

    /// Port for file write operations (trash, restore, delete)
    file_write_port: Arc<FileBlobWriteRepository>,

    /// Port for folder operations (get folder, trash, restore, delete)
    folder_storage_port: Arc<FolderDbRepository>,

    /// Dedup service — garbage-collected after bulk trash empty to clean up
    /// orphaned blob files and thumbnails that the PG trigger cannot reach.
    blob_handler: Arc<BlobHandler>,

    /// Lifecycle hook dispatcher — fired on file permanently deleted.
    file_deleted_hook: Option<Arc<dyn FileLifecycleHook>>,

    /// Content cache — invalidated when files are permanently deleted from trash.
    content_cache: Option<Arc<FileContentCache>>,

    /// Authz engine
    authz: Arc<PgAclEngine>,

    /// Drive repository — D2b uses it to resolve "drives the caller can read"
    /// so trash listings filter by drive membership instead of the legacy
    /// per-user scope.
    drive_repo: Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,

    /// Message bus — publishes `FolderDeleted` on `Topic::Folder(parent)`
    /// after a folder is trashed, so subscribers of the parent folder's
    /// live-view refresh. `None` when the bus isn't wired (tests / stubs).
    /// File trash is intentionally NOT published here: the FE hits
    /// `DELETE /api/files/{id}` directly (bypasses the trash service)
    /// and `FileManagementService::delete_and_cleanup_with_perms`
    /// publishes on that path. If a future endpoint routes file delete
    /// through this service, add the file-arm publish here too.
    bus: Option<Arc<dyn MessageBus>>,

    /// Storage-usage service — queried by `restore_item` to run the
    /// quota precheck (envelope + per-drive) before the repo UPDATE
    /// flips `is_trashed = FALSE`. Trash doesn't decrement
    /// `drive.used_bytes` immediately (deletes drift, sweep
    /// reconciles) but the quota-reconcile sweep itself filters
    /// `WHERE NOT is_trashed`, so a user who trashed something while
    /// over quota, waited for the sweep to drop `used_bytes`, then
    /// restored would compound the overage without this check.
    /// `None` when the service isn't wired (tests / stubs) — in that
    /// case the precheck is skipped and restore behaves as it did
    /// pre-feat/restore-and-overquota (no quota enforcement).
    storage_usage_service: Option<Arc<StorageUsageService>>,
}

impl TrashService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        trash_repository: Arc<TrashDbRepository>,
        file_write_port: Arc<FileBlobWriteRepository>,
        folder_storage_port: Arc<FolderDbRepository>,
        blob_handler: Arc<BlobHandler>,
        content_cache: Option<Arc<FileContentCache>>,
        authz: Arc<PgAclEngine>,
        drive_repo: Arc<crate::infrastructure::repositories::pg::DrivePgRepository>,
    ) -> Self {
        Self {
            trash_repository,
            file_write_port,
            folder_storage_port,
            blob_handler,
            file_deleted_hook: None,
            content_cache,
            authz,
            drive_repo,
            bus: None,
            storage_usage_service: None,
        }
    }

    /// Sets the lifecycle hook dispatcher (thumbnails, audio metadata, …).
    pub fn with_file_deleted_hook(mut self, hook: Arc<dyn FileLifecycleHook>) -> Self {
        self.file_deleted_hook = Some(hook);
        self
    }

    /// Wire the message bus. Enables the `FolderDeleted` publish on
    /// `Topic::Folder(parent)` after a folder is trashed — folder-live
    /// views subscribe to the parent topic and refresh on receipt.
    /// Silent no-op if never called (unit tests skip this).
    pub fn with_message_bus(mut self, bus: Arc<dyn MessageBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Wire the storage-usage service. Enables the quota precheck on
    /// `restore_item` — without it, restore skips quota entirely
    /// (the behaviour pre-`feat/restore-and-overquota`). Production
    /// DI always calls this; tests that don't exercise quota wire a
    /// mock or omit.
    pub fn with_storage_usage_service(mut self, svc: Arc<StorageUsageService>) -> Self {
        self.storage_usage_service = Some(svc);
        self
    }

    /// Converts a TrashedItem entity to a DTO
    fn to_dto(&self, item: TrashedItem) -> TrashedItemDto {
        // Calculate days_until_deletion before moving item fields
        let days_until_deletion = item.days_until_deletion();

        // Determine the display field based on item type
        let category = match item.item_type() {
            TrashedItemType::Folder => ResourceCategory::Folder,
            // Empty MIME type, so the classifier falls through to the
            // extension arms — trash rows carry no stored mime.
            TrashedItemType::File => category_for(item.name(), ""),
        };

        // Move the owned Strings out of the consumed item — the getter
        // `.to_string()` clones paid 2 extra allocations per trash row.
        let parts = item.into_parts();
        TrashedItemDto {
            id: parts.id.to_string(),
            original_id: parts.original_id.to_string(),
            item_type: match parts.item_type {
                TrashedItemType::File => "file".to_string(),
                TrashedItemType::Folder => "folder".to_string(),
            },
            name: parts.name,
            original_path: parts.original_path,
            trashed_at: parts.trashed_at,
            days_until_deletion,
            category,
        }
    }
}

/// Delete a native item: into the trash, or for good only where there is no
/// trash. A failing trash is an error and never a reason to delete for good.
/// Returns whether the item is in the trash now.
pub async fn trash_or_delete(
    trash: Option<&TrashService>,
    item_id: &str,
    item_type: &str,
    caller_id: Uuid,
    delete_for_good: impl Future<Output = Result<()>>,
) -> Result<bool> {
    let Some(trash) = trash else {
        warn!("Trash service not available, using permanent delete");
        return delete_for_good.await.map(|()| false);
    };
    trash.move_to_trash(item_id, item_type, caller_id).await?;
    Ok(true)
}

impl TrashUseCase for TrashService {
    #[instrument(skip(self))]
    async fn get_trash_items(&self, user_id: Uuid) -> Result<Vec<TrashedItemDto>> {
        debug!("Getting trash items for user: {}", user_id);

        let items = self.trash_repository.get_trash_items(&user_id).await?;

        let dtos = items.into_iter().map(|item| self.to_dto(item)).collect();

        Ok(dtos)
    }

    // TODO: change item_type into Resource enum
    #[instrument(skip(self))]
    async fn move_to_trash(&self, item_id: &str, item_type: &str, user_id: Uuid) -> Result<()> {
        info!(
            "Moving to trash: type={}, id={}, user={}",
            item_type, item_id, user_id
        );
        debug!("User UUID validation: {}", user_id);

        // Note: We now verify file/folder ownership BEFORE moving to trash.
        // This prevents users from trashing items they do not own (IDOR).

        // Parse UUIDs with detailed error handling. The parsed value is
        // re-derived per branch below; this early check preserves the 400
        // (validation) error shape for malformed ids.
        debug!("Validating item UUID: {}", item_id);
        if let Err(e) = Uuid::parse_str(item_id) {
            error!("Invalid item UUID: {} - Error: {}", item_id, e);
            return Err(DomainError::validation_error(format!(
                "Invalid item ID: {}",
                e
            )));
        }

        match item_type {
            "file" => {
                info!("Processing file to move to trash: {}", item_id);

                let file_id = Uuid::parse_str(item_id)
                    .map_err(|_| DomainError::not_found("File", item_id))?;
                self.authz
                    .require(
                        Subject::User(user_id),
                        Permission::Delete,
                        Resource::File(file_id),
                    )
                    .await?;

                // Soft-delete model: the is_trashed flag on the row IS the
                // trash membership — there is no separate trash index to
                // register into (`TrashRepository::add_to_trash` is a
                // documented no-op). The previous shape still fetched the
                // full file entity and built a `TrashedItem` only to feed
                // that no-op: one wasted SELECT per trash operation.
                //
                // §14: caller_id stamps `updated_by` on the trashed row.
                info!("Physically moving file to trash: {}", item_id);
                match self.file_write_port.move_to_trash(item_id, user_id).await {
                    Ok(_) => {
                        debug!("File physically moved to trash successfully: {}", item_id);
                    }
                    // Already in the trash, a repeated delete.
                    Err(e) if e.kind == ErrorKind::NotFound => return Ok(()),
                    Err(e) => {
                        error!("Error physically moving file to trash: {} - {}", item_id, e);
                        return Err(DomainError::new(
                            ErrorKind::InternalError,
                            "File",
                            format!("Error moving file {} to trash: {}", item_id, e),
                        ));
                    }
                }

                info!("File completely moved to trash: {}", item_id);
                Ok(())
            }
            "folder" => {
                // check deletion permition
                let folder_id = Uuid::parse_str(item_id)
                    .map_err(|_| DomainError::not_found("Folder", item_id))?;
                self.authz
                    .require(
                        Subject::User(user_id),
                        Permission::Delete,
                        Resource::Folder(folder_id),
                    )
                    .await?;

                // Snapshot the parent BEFORE the trash UPDATE — the row
                // still exists at this point (soft-delete flips
                // `is_trashed`, keeps the parent_id). We need parent_id
                // to publish `FolderDeleted` on `Topic::Folder(parent)`
                // after commit, so subscribers of the folder view refresh.
                // If the bus isn't wired, skip the read to save a query.
                let parent_snapshot = if self.bus.is_some() {
                    match self.folder_storage_port.get_folder(item_id).await {
                        Ok(folder) => folder.parent_id().and_then(|s| Uuid::parse_str(s).ok()),
                        Err(e) => {
                            debug!("trash-folder parent lookup failed: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };
                debug!(
                    "trash-folder parent snapshot for {}: {:?}",
                    item_id, parent_snapshot
                );

                // Soft-delete model — same as the file branch above: the
                // cascade UPDATE below is the whole operation; no folder
                // fetch or trash-index write needed.
                //
                // §14: caller_id stamps `updated_by` on every cascade-trashed row.
                match self
                    .folder_storage_port
                    .move_to_trash(item_id, user_id)
                    .await
                {
                    Ok(()) => {}
                    // Already in the trash, a repeated delete.
                    Err(e) if e.kind == ErrorKind::NotFound => return Ok(()),
                    Err(e) => {
                        return Err(DomainError::new(
                            ErrorKind::InternalError,
                            "Folder",
                            format!("Error moving folder {} to trash: {}", item_id, e),
                        ));
                    }
                }

                debug!("Folder moved to trash: {}", item_id);

                // Bus publish AFTER the trash commits. Root folders
                // have `parent_id = None`; the trash endpoint refuses
                // those via the mount / drive-root guards, but keep
                // the `Some` gate anyway so a future permissive path
                // doesn't panic here.
                if let (Some(bus), Some(parent_uuid)) = (&self.bus, parent_snapshot) {
                    debug!(
                        "publishing FolderDeleted folder={} parent={} actor={} (2 topics)",
                        folder_id, parent_uuid, user_id
                    );
                    let event = MessageBusEvent::FolderDeleted {
                        folder_id,
                        parent_id: parent_uuid,
                        actor: user_id,
                    };
                    // Publish on BOTH the parent's topic AND the deleted
                    // folder's own topic:
                    //
                    //   * Parent topic — viewers of the parent see the
                    //     child disappear from their listing (existing
                    //     behavior, verified by tests).
                    //   * Deleted-folder topic — viewers INSIDE the
                    //     folder that just got trashed are stranded on a
                    //     folder that no longer exists. Delivering the
                    //     same `folder_deleted` event on this topic lets
                    //     the FE `onFolderDeleted` handler detect
                    //     `data.folder_id === currentId` and navigate
                    //     away with a toast (same UX as `onRevoked`
                    //     surfaces for grant-revocation eviction).
                    //     Otherwise the sub would silently stop
                    //     receiving events and the tab would sit on a
                    //     zombie view.
                    bus.publish(&Topic::Folder(parent_uuid), event.clone());
                    bus.publish(&Topic::Folder(folder_id), event);
                } else {
                    debug!(
                        "trash-folder publish skipped: bus={} parent={:?}",
                        self.bus.is_some(),
                        parent_snapshot
                    );
                }
                Ok(())
            }
            _ => Err(DomainError::validation_error(format!(
                "Invalid item type: {}",
                item_type
            ))),
        }
    }

    #[instrument(skip(self))]
    async fn restore_item(&self, trash_id: &str, user_id: Uuid) -> Result<()> {
        info!("Restoring item {} for user {}", trash_id, user_id);

        let trash_uuid = match Uuid::parse_str(trash_id) {
            Ok(id) => {
                info!("Trash UUID parsed successfully: {}", id);
                id
            }
            Err(e) => {
                error!("Invalid trash ID format: {} - {}", trash_id, e);
                return Err(DomainError::validation_error(format!(
                    "Invalid trash ID: {}",
                    e
                )));
            }
        };

        let user_uuid = user_id;

        // Get the trash item
        info!("Retrieving trash item from repository: ID={}", trash_id);
        let item_result = self.trash_repository.get_trash_item(&trash_uuid).await;

        match item_result {
            Ok(Some(item)) => {
                info!(
                    "Found item in trash: ID={}, Type={:?}, OriginalID={}",
                    trash_id,
                    item.item_type(),
                    item.original_id()
                );

                // D2b stage 3: gate the restore on Delete permission against
                // the item's original resource. The drive precheck in
                // `pg_acl_engine` resolves Owner-on-drive → Delete-permission,
                // so a drive Owner can restore items they didn't originally
                // trash (per `drive.md §12`). 404-on-deny via `authz.require`
                // matches the lookup-NotFound shape.
                let original = item.original_id();
                let resource = match item.item_type() {
                    TrashedItemType::File => Resource::File(original),
                    TrashedItemType::Folder => Resource::Folder(original),
                };
                self.authz
                    .require(Subject::User(user_id), Permission::Delete, resource)
                    .await?;

                // Restore based on type
                match item.item_type() {
                    TrashedItemType::File => {
                        // Restore the file to its original location
                        let file_id = item.original_id().to_string();
                        let original_path = item.original_path().to_string();

                        // Quota precheck. The trashed file's bytes are
                        // about to re-count against the drive and (for
                        // personal drives) the user envelope. The
                        // quota-reconcile sweep filters out `is_trashed`
                        // rows, so `used_bytes` may already have dropped
                        // after trash; restoring over the current cap
                        // compounds the overage. Skipping the precheck
                        // and letting the restore succeed would reinstate
                        // the bytes to a drive the user can't legitimately
                        // claim slot for. Mirror the upload-path order:
                        // envelope first, drive second — both must pass.
                        //
                        // Service is `Option<Arc<StorageUsageService>>` to
                        // match the existing stub pattern — tests that
                        // don't wire it skip the check.
                        if let Some(storage_svc) = &self.storage_usage_service {
                            let original_uuid = item.original_id();
                            if let Some((size, folder_uuid)) =
                                storage_svc.trashed_file_destination(original_uuid).await?
                            {
                                let size_u64 = size.max(0) as u64;
                                storage_svc
                                    .check_storage_quota(user_id, size_u64)
                                    .await
                                    .map_err(|e| DomainError::new(e.kind, "File", e.message))?;
                                storage_svc
                                    .check_drive_quota_by_folder(folder_uuid, size_u64)
                                    .await
                                    .map_err(|e| DomainError::new(e.kind, "File", e.message))?;
                            }
                            // `None` from `trashed_file_destination` =
                            // the row is live (already restored) or
                            // doesn't exist; the restore call below
                            // handles that case via NotFound, matching
                            // the pre-feat/restore-and-overquota
                            // behaviour.
                        }

                        info!(
                            "Restoring file from trash: ID={}, OriginalPath={}",
                            file_id, original_path
                        );
                        match self
                            .file_write_port
                            .restore_from_trash(&file_id, &original_path, user_id)
                            .await
                        {
                            Ok(_) => {
                                info!("Successfully restored file from trash: {}", file_id);
                            }
                            Err(e) => {
                                // Check if the error is because the file is not found
                                if format!("{}", e).contains("not found") {
                                    info!(
                                        "File not found in trash, may already have been restored: {}",
                                        file_id
                                    );
                                    // We continue so we can clean up the trash entry
                                } else {
                                    // Preserve the inner `kind` so semantic errors
                                    // (notably `AlreadyExists` from the repo's 23505
                                    // translation — the restore-into-live-collision
                                    // case) surface as the right wire shape rather
                                    // than collapsing to 500 InternalError. Same
                                    // bug class as the pre-fix
                                    // `folder_service::rename_folder_with_perms`
                                    // (commit 9043d1a9).
                                    error!("Error restoring file from trash: {} - {}", file_id, e);
                                    return Err(DomainError::new(
                                        e.kind,
                                        "File",
                                        format!(
                                            "Error restoring file {} from trash: {}",
                                            file_id, e
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    TrashedItemType::Folder => {
                        // Restore the folder to its original location
                        let folder_id = item.original_id().to_string();
                        let original_path = item.original_path().to_string();

                        // Quota precheck. The subtree's bytes about to
                        // re-count are those files
                        // `restore_from_trash` would un-trash:
                        // cascade-trashed descendants only (files with
                        // `original_folder_id IS NULL`). Independently-
                        // trashed descendants stay in trash and are
                        // excluded from the quota math.
                        // `pending_restore_folder_subtree_bytes` mirrors
                        // the WHERE clause of
                        // `folder_db_repository::restore_from_trash` so
                        // the quota computation matches exactly what the
                        // UPDATE would un-trash.
                        //
                        // `check_drive_quota_by_folder` resolves the
                        // drive from the folder itself (trash doesn't
                        // change `drive_id`), so passing the folder's
                        // id lands on the right drive even though the
                        // folder is currently trashed.
                        if let Some(storage_svc) = &self.storage_usage_service {
                            let original_uuid = item.original_id();
                            let subtree_bytes = storage_svc
                                .pending_restore_folder_subtree_bytes(original_uuid)
                                .await?;
                            let subtree_u64 = subtree_bytes.max(0) as u64;
                            if subtree_u64 > 0 {
                                storage_svc
                                    .check_storage_quota(user_id, subtree_u64)
                                    .await
                                    .map_err(|e| DomainError::new(e.kind, "Folder", e.message))?;
                                storage_svc
                                    .check_drive_quota_by_folder(original_uuid, subtree_u64)
                                    .await
                                    .map_err(|e| DomainError::new(e.kind, "Folder", e.message))?;
                            }
                            // Empty subtree (`subtree_u64 == 0`) can
                            // never exceed quota — skip the two
                            // service calls rather than invoke them
                            // for a trivially-passing check.
                        }

                        info!(
                            "Restoring folder from trash: ID={}, OriginalPath={}",
                            folder_id, original_path
                        );
                        match self
                            .folder_storage_port
                            .restore_from_trash(&folder_id, &original_path, user_id)
                            .await
                        {
                            Ok(_) => {
                                info!("Successfully restored folder from trash: {}", folder_id);
                            }
                            Err(e) => {
                                // Check if the error is because the folder is not found
                                if format!("{}", e).contains("not found") {
                                    info!(
                                        "Folder not found in trash, may already have been restored: {}",
                                        folder_id
                                    );
                                    // We continue so we can clean up the trash entry
                                } else {
                                    // Preserve the inner `kind` — see the file
                                    // branch above for the full rationale.
                                    error!(
                                        "Error restoring folder from trash: {} - {}",
                                        folder_id, e
                                    );
                                    return Err(DomainError::new(
                                        e.kind,
                                        "Folder",
                                        format!(
                                            "Error restoring folder {} from trash: {}",
                                            folder_id, e
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }

                // Always remove the item from the trash index to maintain consistency
                info!(
                    "Removing item from trash index after restoration: {}",
                    trash_id
                );
                match self
                    .trash_repository
                    .restore_from_trash(&trash_uuid, &user_uuid)
                    .await
                {
                    Ok(_) => {
                        info!("Successfully removed entry from trash index: {}", trash_id);
                    }
                    Err(e) => {
                        error!(
                            "Error removing entry from trash index: {} - {}",
                            trash_id, e
                        );
                        return Err(DomainError::new(
                            ErrorKind::InternalError,
                            "Trash",
                            format!("Error removing trash entry after restoration: {}", e),
                        ));
                    }
                }

                info!("Item successfully restored from trash: {}", trash_id);
                Ok(())
            }
            Ok(None) => {
                // If the item isn't found in trash, we can just return success
                info!(
                    "Item not found in trash index, considering as already restored: {}",
                    trash_id
                );
                Ok(())
            }
            Err(e) => {
                // Something went wrong with the repository
                error!(
                    "Error retrieving item from trash repository: {} - {}",
                    trash_id, e
                );
                Err(e)
            }
        }
    }

    #[instrument(skip(self))]
    async fn delete_permanently(&self, trash_id: &str, user_id: Uuid) -> Result<()> {
        info!(
            "Permanently deleting item {} for user {}",
            trash_id, user_id
        );

        let trash_uuid = match Uuid::parse_str(trash_id) {
            Ok(id) => {
                info!("Trash UUID parsed successfully: {}", id);
                id
            }
            Err(e) => {
                error!("Invalid trash ID format: {} - {}", trash_id, e);
                return Err(DomainError::validation_error(format!(
                    "Invalid trash ID: {}",
                    e
                )));
            }
        };

        let user_uuid = user_id;

        // Get the trash item
        info!("Retrieving trash item from repository: ID={}", trash_id);
        let item_result = self.trash_repository.get_trash_item(&trash_uuid).await;

        match item_result {
            Ok(Some(item)) => {
                info!(
                    "Found item in trash: ID={}, Type={:?}, OriginalID={}",
                    trash_id,
                    item.item_type(),
                    item.original_id()
                );

                // D2b stage 3: gate the permanent-delete on Delete permission
                // against the item's original resource (mirrors `restore_item`
                // above). Drive Owners can hard-delete shared-drive items
                // they didn't trash.
                let original = item.original_id();
                let resource = match item.item_type() {
                    TrashedItemType::File => Resource::File(original),
                    TrashedItemType::Folder => Resource::Folder(original),
                };
                self.authz
                    .require(Subject::User(user_id), Permission::Delete, resource)
                    .await?;

                // Permanently delete based on type
                match item.item_type() {
                    TrashedItemType::File => {
                        // Permanently delete the file
                        let file_id = item.original_id().to_string();

                        info!("Permanently deleting file: {}", file_id);
                        match self.file_write_port.delete_file_permanently(&file_id).await {
                            Ok(_) => {
                                info!("Successfully deleted file permanently: {}", file_id);
                                // Invalidate content cache for the deleted file.
                                if let Some(cc) = &self.content_cache {
                                    cc.invalidate(&file_id).await;
                                }
                            }
                            Err(e) => {
                                // File already gone — still remove the trash index
                                // entry. Match on the typed error kind, not the
                                // message text, so a reworded message can't
                                // silently turn this into a hard failure.
                                if e.kind == ErrorKind::NotFound {
                                    info!(
                                        "File not found, may already have been deleted: {}",
                                        file_id
                                    );
                                } else {
                                    // Return error for other types of errors
                                    error!("Error permanently deleting file: {} - {}", file_id, e);
                                    return Err(DomainError::new(
                                        ErrorKind::InternalError,
                                        "File",
                                        format!(
                                            "Error deleting file {} permanently: {}",
                                            file_id, e
                                        ),
                                    ));
                                }
                            }
                        }

                        if let Some(hook) = &self.file_deleted_hook {
                            hook.on_file_deleted(&file_id);
                        }
                    }
                    TrashedItemType::Folder => {
                        // Permanently delete the folder
                        let folder_id = item.original_id().to_string();

                        // Snapshot the cascade's file ids BEFORE the bulk
                        // DELETE so `on_file_deleted` fires per cascaded
                        // file (same shape as the bulk `clear_trash_in`
                        // path at line ~804). Skipped when no hook is
                        // registered — the enumeration is a SQL round-trip
                        // we don't want to pay for nothing.
                        let cascaded_file_ids: Vec<String> = if self.file_deleted_hook.is_some() {
                            self.folder_storage_port
                                .list_file_ids_in_subtree(&folder_id)
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };

                        info!("Permanently deleting folder: {}", folder_id);
                        match self
                            .folder_storage_port
                            .delete_folder_permanently(&folder_id)
                            .await
                        {
                            Ok(_) => {
                                info!("Successfully deleted folder permanently: {}", folder_id);
                            }
                            Err(e) => {
                                // Folder already gone — still remove the trash
                                // index entry. Typed-kind match (see file branch).
                                if e.kind == ErrorKind::NotFound {
                                    info!(
                                        "Folder not found, may already have been deleted: {}",
                                        folder_id
                                    );
                                } else {
                                    // Return error for other types of errors
                                    error!(
                                        "Error permanently deleting folder: {} - {}",
                                        folder_id, e
                                    );
                                    return Err(DomainError::new(
                                        ErrorKind::InternalError,
                                        "Folder",
                                        format!(
                                            "Error deleting folder {} permanently: {}",
                                            folder_id, e
                                        ),
                                    ));
                                }
                            }
                        }

                        if let Some(hook) = &self.file_deleted_hook {
                            for file_id in &cascaded_file_ids {
                                hook.on_file_deleted(file_id);
                            }
                        }
                    }
                }

                // Always remove the item from trash index to maintain consistency
                info!("Removing entry from trash index: {}", trash_id);
                match self
                    .trash_repository
                    .delete_permanently(&trash_uuid, &user_uuid)
                    .await
                {
                    Ok(_) => {
                        info!("Successfully removed entry from trash index: {}", trash_id);
                    }
                    Err(e) => {
                        error!(
                            "Error removing entry from trash index: {} - {}",
                            trash_id, e
                        );
                        return Err(DomainError::new(
                            ErrorKind::InternalError,
                            "Trash",
                            format!("Error removing trash entry: {}", e),
                        ));
                    }
                };

                info!("Item permanently deleted from trash: {}", trash_id);
                Ok(())
            }
            Ok(None) => {
                // If the item isn't found in trash, we can just return success
                info!(
                    "Item not found in trash, considering as already deleted: {}",
                    trash_id
                );
                Ok(())
            }
            Err(e) => {
                // Something went wrong with the repository
                error!(
                    "Error retrieving item from trash repository: {} - {}",
                    trash_id, e
                );
                Err(e)
            }
        }
    }

    #[instrument(skip(self))]
    async fn empty_trash(&self, user_id: Uuid) -> Result<()> {
        info!("Emptying trash for user {}", user_id);

        // D2b stage 3: resolve the set of drives the caller can permanently
        // delete content in. "Empty trash" means "drop every trashed item
        // I have Delete on" — Owner role's bundle includes Delete; Editor /
        // Viewer / Contributor / Commenter do not. So this filter picks out
        // the drives where the caller is effectively Owner (direct or via a
        // group). Single-drive users: this resolves to just their personal
        // drive, identical to the legacy `WHERE user_id = $1` scope.
        let drive_ids = self.drives_with_delete_for(user_id).await?;
        if drive_ids.is_empty() {
            info!("empty_trash: caller has Delete on no drive — nothing to do");
            return Ok(());
        }
        self.clear_trash_in(&drive_ids, user_id).await
    }

    #[instrument(skip(self))]
    async fn empty_trash_for_drive(&self, user_id: Uuid, drive_id: Uuid) -> Result<()> {
        // Per-drive trash empty — the Drive group-by on `/trash` exposes
        // this as a per-row affordance so multi-drive owners can clear
        // one drive without touching the others.
        //
        // Route through `authz.require(Delete, Drive)` so the denial
        // shape stays consistent with every other write verb: 403 when
        // the caller has Read on the drive (viewer/editor holding no
        // Delete), 404 when they don't (anti-enum). Before 2026-07-16
        // this method rolled its own `drives_with_delete_for` check +
        // hardcoded `NotFound` — that predated the graduated-denial
        // engine change and returned 404 unconditionally even for a
        // Viewer who could see the drive in `/api/drives`. The engine
        // now emits `authz.denied` with `visibility="visible"|"hidden"`
        // and the standard mapping renders it as 403 or 404.
        self.authz
            .require(
                Subject::User(user_id),
                Permission::Delete,
                Resource::Drive(drive_id),
            )
            .await?;
        info!("Emptying trash for drive {} (user {})", drive_id, user_id);
        self.clear_trash_in(&[drive_id], user_id).await
    }
}

impl TrashService {
    /// Drives where the caller has `Permission::Delete` (via any role
    /// bundle, direct or group-mediated). Shared by `empty_trash` and
    /// `empty_trash_for_drive`; lifting the lookup out of both methods
    /// keeps the two HTTP surfaces semantically consistent and avoids
    /// duplicating the subject-expansion plumbing.
    async fn drives_with_delete_for(&self, user_id: Uuid) -> Result<Vec<Uuid>> {
        let drives = self
            .drive_repo
            .list_readable_by(user_id)
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "Trash",
                    format!("Failed to resolve accessible drives: {e:?}"),
                )
            })?;
        Ok(drives
            .iter()
            .filter(|d| {
                d.caller_role
                    .is_some_and(|r| r.expand().contains(&Permission::Delete))
            })
            .map(|d| d.drive.id)
            .collect())
    }

    /// Bulk-clear trash within the given drives, running every side
    /// effect once: trashed-file id list (for hooks), `clear_trash`
    /// SQL, dedup GC, content-cache invalidation, file-deleted hook.
    /// The two `TrashUseCase` entry points compose this with their
    /// respective drive-id scopes — call-once, no duplication.
    async fn clear_trash_in(&self, drive_ids: &[Uuid], user_id: Uuid) -> Result<()> {
        // Collect ALL trashed file IDs BEFORE bulk-deleting so hooks
        // (thumbnail cleanup, etc.) can run afterward. We use
        // `get_all_trashed_file_ids` (not `get_trash_items`) because the
        // trash_items view excludes files inside a trashed folder —
        // those files will still be deleted by `clear_trash` via the
        // folder CASCADE, but their hooks would otherwise be missed.
        let trashed_file_ids: Vec<String> = if self.file_deleted_hook.is_some() {
            match self
                .trash_repository
                .get_all_trashed_file_ids(drive_ids)
                .await
            {
                Ok(ids) => ids,
                Err(e) => {
                    warn!("Could not list trashed files for hook cleanup: {}", e);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        // clear_trash() performs bulk SQL DELETEs in 2 queries (post D2b stage 3):
        //   1. DELETE FROM storage.files  WHERE drive_id = ANY($1) AND is_trashed = TRUE
        //   2. DELETE FROM storage.folders WHERE drive_id = ANY($1) AND is_trashed = TRUE
        //
        // Folder deletion cascades (FK ON DELETE CASCADE) to child folders and
        // their files. The PG trigger `trg_files_decrement_blob_ref` automatically
        // decrements blob ref_counts for every deleted file row.
        self.trash_repository.clear_trash(drive_ids).await?;

        // The PG trigger decremented ref_counts but cannot delete disk
        // files or thumbnails. `garbage_collect()` removes any blobs
        // whose ref_count reached 0, along with their blob-keyed
        // thumbnail files. Failure here is non-fatal — the rows are
        // gone in any case; the next GC pass mops up.
        if let Err(e) = self.blob_handler.garbage_collect().await {
            warn!("clear_trash_in: garbage_collect failed: {:?}", e);
        }

        if let Some(cc) = &self.content_cache {
            for file_id in &trashed_file_ids {
                cc.invalidate(file_id).await;
            }
        }
        if let Some(hook) = &self.file_deleted_hook {
            for file_id in &trashed_file_ids {
                hook.on_file_deleted(file_id);
            }
        }

        info!(
            "Trash cleared across {} drive(s) for user {}",
            drive_ids.len(),
            user_id
        );
        Ok(())
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Cursor-paginated trash listing  (GET /api/trash/resources)
// ════════════════════════════════════════════════════════════════════════════
impl TrashService {
    /// Cursor-paginated list of the user's trashed resources.
    ///
    /// No `authz.require()` here — trashed items are strictly user-scoped and
    /// the repository enforces `WHERE user_id = $1`. This matches the pattern
    /// used by favorites and recent listing endpoints. Mutations (restore,
    /// delete permanently, move to trash) keep their per-item authz checks.
    ///
    /// Returns `(page items, next_cursor_encoded)`.
    pub async fn list_resources_paged(
        &self,
        user_id: Uuid,
        limit: usize,
        cursor: Option<TrashCursor>,
        order_by: TrashOrderBy,
        kinds: Option<&[ResourceKind]>,
        reverse: bool,
    ) -> Result<(Vec<TrashResourceItemDto>, Option<String>)> {
        // D2b: scope by drives the caller can read (resolved through
        // role_grants on resource_type='drive', including group-mediated
        // grants). Empty set → empty page without a SQL round-trip.
        let drive_ids: Vec<Uuid> = match self.drive_repo.list_readable_by(user_id).await {
            Ok(drives) => drives.iter().map(|d| d.drive.id).collect(),
            Err(e) => {
                return Err(DomainError::internal_error(
                    "Trash",
                    format!("Failed to resolve accessible drives: {e:?}"),
                ));
            }
        };

        // Fetch one extra row to detect whether a next page exists.
        let mut rows = self
            .trash_repository
            .list_resources_paged(
                &drive_ids,
                user_id,
                limit + 1,
                cursor.as_ref(),
                order_by,
                kinds,
                reverse,
            )
            .await?;

        let next_cursor = if rows.len() > limit {
            let last = &rows[limit - 1];
            let c = build_trash_cursor(last, order_by, reverse);
            rows.truncate(limit);
            Some(c.encode())
        } else {
            None
        };

        let items: Vec<TrashResourceItemDto> = rows.into_iter().map(row_to_item_dto).collect();

        Ok((items, next_cursor))
    }
}

/// Build the next-page cursor from the last row of the current page.
/// `reverse` is stored in the cursor so subsequent pages use the same direction.
fn build_trash_cursor(
    row: &TrashResourceRow,
    order_by: TrashOrderBy,
    reverse: bool,
) -> TrashCursor {
    // §7: no sanitising arm here any more. This used to re-validate the
    // axis and silently rewrite anything unrecognised to "expires_at",
    // which meant a bad value produced a 200 with the wrong order. The
    // type now makes an invalid axis unrepresentable, so the check it was
    // performing cannot fail.
    TrashCursor {
        order_by,
        resource_id: row.resource_id,
        sort_str: row.sort_str.clone(),
        sort_int: row.sort_int,
        sort_ts: row.sort_ts,
        reverse,
    }
}

/// Convert a raw repository row into the API DTO.
fn row_to_item_dto(row: TrashResourceRow) -> TrashResourceItemDto {
    // `row` is owned and dropped at fn end, so move its String fields into the
    // DTO instead of cloning (the favorites / recent / folder row mappers
    // already move these same fields — trash was missed). benches/ROUND19.md §M4.
    let path = row.path.unwrap_or_default();
    if row.resource_type == "folder" {
        let resource_id = row.resource_id.to_string();
        let dto = FolderDto {
            etag: resource_id.clone(),
            id: resource_id,
            name: row.name,
            path,
            parent_id: row.parent_id.map(|u| u.to_string()),
            // D2b: the trash listing query now SELECTs `drive_id` (the
            // unified view exposes it). Surfaced so per-drive grouping
            // in the `/trash` UI doesn't need an extra lookup per row.
            drive_id: row.drive_id,
            created_at: row.resource_created_at,
            modified_at: row.modified_at,
            // The trash listing carries no subtree rollup, and trashed
            // folders are never reachable over DAV, so the row's own mtime
            // stands in rather than a claim about descendants.
            tree_modified_at: row.modified_at,
            category: ResourceCategory::Folder,
            created_by: row.created_by,
            updated_by: row.updated_by,
            is_favorite: row.is_favorite,
            is_shared: row.is_shared,
        };
        TrashResourceItemDto {
            resource_type: ResourceTypeDto::Folder,
            trashed_at: row.trashed_at,
            expires_at: row.expires_at,
            drive_id: row.drive_id,
            resource: ResourceContentDto::Folder(dto),
        }
    } else {
        let mime = row
            .mime_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        let size_bytes = row.size.max(0) as u64;
        // Route ETag through `File::etag_for_listing` so trash items
        // match GET/HEAD/PROPFIND ETags — a client restoring a file
        // may conditional-request it immediately after.
        let etag = File::etag_for_listing(row.blob_hash.as_deref(), row.modified_at);
        let content_hash = row.blob_hash.unwrap_or_default();
        // Compute before the literal moves `row.name` out.
        let category = category_for(&row.name, mime);
        let dto = FileDto {
            id: row.resource_id.to_string(),
            name: row.name,
            path,
            size: size_bytes,
            mime_type: intern_mime(mime),
            folder_id: row.parent_id.map(|u| u.to_string()),
            created_at: row.resource_created_at,
            modified_at: row.modified_at,
            category,
            content_hash,
            etag,
            created_by: row.created_by,
            updated_by: row.updated_by,
            is_favorite: row.is_favorite,
            is_shared: row.is_shared,
        };
        TrashResourceItemDto {
            resource_type: ResourceTypeDto::File,
            trashed_at: row.trashed_at,
            expires_at: row.expires_at,
            drive_id: row.drive_id,
            resource: ResourceContentDto::File(dto),
        }
    }
}

#[cfg(test)]
mod trash_or_delete_tests {
    use super::*;

    /// Its database is unreachable, so every move to the trash fails.
    fn broken_trash() -> TrashService {
        let folders = Arc::new(FolderDbRepository::new(offline_pool()));
        TrashService::new(
            Arc::new(TrashDbRepository::new_stub()),
            Arc::new(FileBlobWriteRepository::new_stub()),
            folders.clone(),
            Arc::new(BlobHandler::new_stub()),
            None,
            offline_authz(folders),
            Arc::new(
                crate::infrastructure::repositories::pg::DrivePgRepository::new(offline_pool()),
            ),
        )
    }

    fn offline_pool() -> Arc<sqlx::PgPool> {
        Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(200))
                .connect_lazy("postgres://oxicloud@127.0.0.1:1/oxicloud")
                .unwrap(),
        )
    }

    fn offline_authz(folders: Arc<FolderDbRepository>) -> Arc<PgAclEngine> {
        use crate::infrastructure::repositories::pg::{
            FileBlobReadRepository, SubjectGroupPgRepository,
        };
        Arc::new(PgAclEngine::new(
            offline_pool(),
            folders,
            Arc::new(FileBlobReadRepository::new_stub()),
            Arc::new(SubjectGroupPgRepository::new(offline_pool())),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
    }

    /// Any error of the trash, a lost database connection included, made the
    /// delete permanent.
    #[tokio::test]
    async fn a_failing_trash_deletes_nothing() {
        let trash = broken_trash();
        for kind in ["file", "folder"] {
            let id = Uuid::new_v4().to_string();
            let result = trash_or_delete(Some(&trash), &id, kind, Uuid::new_v4(), async {
                panic!("the {kind} was deleted for good")
            })
            .await;
            assert!(result.is_err(), "{kind}");
        }
    }

    #[tokio::test]
    async fn without_a_trash_the_delete_is_permanent() {
        let gone = trash_or_delete(None, "id", "file", Uuid::new_v4(), async { Ok(()) }).await;
        assert!(!gone.unwrap());
    }
}
