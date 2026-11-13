use crate::application::dtos::cursor::PageCursor;
use crate::application::dtos::drive_dto::DriveKindDto;
use crate::application::dtos::favorites_dto::ItemKind;
use crate::application::dtos::folder_dto::{
    AccessSourceDriveDto, AccessSourceDto, AccessSourceKind, AccessSourceSubjectDto,
    AccessSourceSubjectKind, CreateFolderDto, EffectiveLinkDto, FolderAncestorDto,
    FolderAncestorsDto, FolderDto, FolderOrderBy, FolderResourceCursor, FolderResourceRow,
    ListResourcesOptions, MoveFolderDto, RenameFolderDto,
};
use crate::application::dtos::grant_dto::{GrantDto, RoleDto};
use crate::application::dtos::timestamp_helpers::epoch_to_datetime;
use crate::application::dtos::upload_preflight_dto::{
    MAX_PREFLIGHT_DEPTH, MAX_PREFLIGHT_PATH_LEN, MAX_PREFLIGHT_PATHS, PreflightExistingFileDto,
    PreflightExistingFolderDto, PreflightKindConflictDto, UploadPreflightRequest,
    UploadPreflightResponse,
};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::external_mount_ports::MountEntry;
use crate::application::ports::file_lifecycle::FileLifecycleHook;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::services::external_mount_router::{MountRouter, ResolvedId};
use crate::application::services::file_lifecycle_service::FileLifecycleService;
use crate::application::services::mount_dto::{
    audit_mount_write, mount_entry_folder_dto, mount_folder_dto, mount_parent_id,
};
use crate::application::services::mount_registry::MountConfig;
use crate::application::services::share_mount_service::{
    LinkEtags, ResolvedMount, ShareMountService,
};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::repositories::folder_repository::FolderRepository;
use crate::domain::services::authorization::{
    Grant, Permission, Resource, ResourceKind, Role, Subject,
};
use crate::domain::services::external_mount_id::{NodeId, encode_child_id};
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::domain::services::path_service::{
    StoragePath, normalize_storage_name, validate_storage_name,
};
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use std::sync::Arc;
use uuid::Uuid;

/// Implementation of the use case for folder operations
pub struct FolderService {
    folder_storage: Arc<FolderDbRepository>,
    authz: Arc<PgAclEngine>,
    /// External-mount classifier. Lets folder operations branch a mount-root or
    /// `ext:` id onto the provider instead of the PostgreSQL repositories.
    mount_router: Arc<MountRouter>,
    /// File lifecycle dispatcher. Carried so `delete_folder_with_perms`
    /// can fire `on_file_deleted` for every file the PG cascade is about
    /// to reap. Always present — the dispatcher itself is a no-op when
    /// no hooks are registered, so callers don't need an Option branch.
    file_lifecycle: Arc<FileLifecycleService>,
    /// Drive repository — used by D5's `forbid_cross_drive_move` gate
    /// on `move_folder_with_perms`. Optional so stubs / test factories
    /// can build the service without wiring the full drive repo; in
    /// that case the cross-drive move check is skipped (the policy is
    /// silently off). Production DI wires it via `with_drive_repo`.
    drive_repo: Option<Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>>,
    /// Storage-usage service — used to pre-check the destination
    /// drive's `used_bytes + subtree_bytes ≤ quota_bytes` invariant
    /// on cross-drive MOVE. Silently skipped when unwired (stubs).
    storage_usage:
        Option<Arc<crate::application::services::storage_usage_service::StorageUsageService>>,
    /// Message bus. When wired, `create_folder_with_perms`
    /// publishes a `FolderCreated` event on `Topic::Folder(parent_id)`
    /// after the DB commit — subscribers see the new folder appear in
    /// their live folder view. Optional so stub / test factories can
    /// build the service without a bus; a `None` bus is a silent no-op
    /// on the publish path (no fan-out, no audit).
    bus: Option<Arc<dyn crate::application::ports::message_bus_ports::MessageBus>>,
    /// Share mount resolution (docs/plan/share-mounts.md). `None` = feature off.
    share_mounts: Option<Arc<ShareMountService>>,
}

impl FolderService {
    /// Creates a new folder service
    pub fn new(
        folder_storage: Arc<FolderDbRepository>,
        authz: Arc<PgAclEngine>,
        file_lifecycle: Arc<FileLifecycleService>,
        mount_router: Arc<MountRouter>,
    ) -> Self {
        Self {
            folder_storage,
            authz,
            mount_router,
            file_lifecycle,
            drive_repo: None,
            storage_usage: None,
            bus: None,
            share_mounts: None,
        }
    }

    pub fn with_share_mounts(mut self, svc: Arc<ShareMountService>) -> Self {
        self.share_mounts = Some(svc);
        self
    }

    /// R1: `Some(target)` when `id` is a share mount the caller may look through;
    /// `NotFound` when it is a mount the caller may not see (R0).
    pub async fn resolve_share_mount(
        &self,
        caller: Subject,
        id: &str,
    ) -> Result<Option<ResolvedMount>, DomainError> {
        match &self.share_mounts {
            Some(svc) => svc.resolve(caller, id).await,
            None => Ok(None),
        }
    }

    pub async fn link_etags<'a>(
        &self,
        caller_id: Uuid,
        folder_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<LinkEtags, DomainError> {
        match &self.share_mounts {
            Some(svc) => svc.link_etags(caller_id, folder_ids).await,
            None => Ok(LinkEtags::default()),
        }
    }

    pub async fn apply_link_etag(
        &self,
        caller_id: Uuid,
        folder: &mut FolderDto,
    ) -> Result<(), DomainError> {
        self.link_etags(caller_id, [folder.id.as_str()])
            .await?
            .apply(folder);
        Ok(())
    }

    /// A page of subfolders with link etags applied, plus the link etags of `also_id`, in one query.
    pub async fn list_folders_batch_with_link_etags(
        &self,
        parent_id: Option<&str>,
        caller_id: Uuid,
        after_name: Option<&str>,
        limit: usize,
        also_id: Option<&str>,
    ) -> Result<(Vec<FolderDto>, LinkEtags), DomainError> {
        let mut page = self
            .list_folders_batch_with_perms(parent_id, caller_id, after_name, limit)
            .await?;
        let etags = self
            .link_etags(
                caller_id,
                also_id
                    .into_iter()
                    .chain(page.iter().map(|f| f.id.as_str())),
            )
            .await?;
        page.iter_mut().for_each(|f| etags.apply(f));
        Ok((page, etags))
    }

    /// Wire the message bus. Enables live folder-view updates:
    /// after `create_folder_with_perms` commits, a `FolderCreated` event
    /// fires on `Topic::Folder(parent_id)`. Off in stubs / tests.
    pub fn with_message_bus(
        mut self,
        bus: Arc<dyn crate::application::ports::message_bus_ports::MessageBus>,
    ) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Borrow the external-mount classifier (handlers branch on this before
    /// treating an id as a native UUID).
    pub fn mount_router(&self) -> &MountRouter {
        &self.mount_router
    }

    /// Authorize a mutation inside a mount. All operations within a mount gate
    /// on the mount-root folder grant (the `cfg.mount_id` resource).
    async fn require_mount_perm(
        &self,
        cfg: &MountConfig,
        perm: Permission,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        self.authz
            .require(
                Subject::User(caller_id),
                perm,
                Resource::Folder(cfg.mount_id),
            )
            .await
    }

    /// If `id` addresses a mount directory (root or `ext:` child), return the
    /// mount config and the node id of that directory. `None` for native ids.
    fn mount_node_for(&self, id: &str) -> Option<(Arc<MountConfig>, NodeId)> {
        match self.mount_router.classify(id) {
            ResolvedId::Regular => None,
            ResolvedId::MountRoot { cfg } => Some((cfg, NodeId::default())),
            ResolvedId::MountChild { cfg, node_id } => Some((cfg, node_id)),
        }
    }

    /// Resolve a move destination within the SAME mount as `cfg`, returning the
    /// destination parent's node id. Errors (`UnsupportedOperation`) if the
    /// destination is absent, native, or in a different mount.
    fn mount_dest_node(
        &self,
        cfg: &MountConfig,
        parent_id: Option<&str>,
    ) -> Result<NodeId, DomainError> {
        let Some(parent_id) = parent_id else {
            return Err(cross_boundary_move_err());
        };
        match self.mount_router.classify(parent_id) {
            ResolvedId::MountRoot { cfg: dest } if dest.mount_id == cfg.mount_id => {
                Ok(NodeId::default())
            }
            ResolvedId::MountChild { cfg: dest, node_id } if dest.mount_id == cfg.mount_id => {
                Ok(node_id)
            }
            _ => Err(cross_boundary_move_err()),
        }
    }

    /// Wires the drive repository, enabling D5
    /// `forbid_cross_drive_move` enforcement on
    /// `move_folder_with_perms`. Without it, the gate is silently
    /// skipped.
    pub fn with_drive_repo(
        mut self,
        drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
    ) -> Self {
        self.drive_repo = Some(drive_repo);
        self
    }

    /// Wires the storage-usage service so `move_folder_with_perms`
    /// can pre-check the destination drive's quota on cross-drive
    /// folder moves.
    pub fn with_storage_usage(
        mut self,
        storage_usage: Arc<
            crate::application::services::storage_usage_service::StorageUsageService,
        >,
    ) -> Self {
        self.storage_usage = Some(storage_usage);
        self
    }

    /// Batch counterpart of `get_folder`: resolve many folder ids in ONE
    /// query instead of one per id. Like `get_folder` it performs no
    /// per-folder authorization — both current callers (ACL grant listing,
    /// NextCloud favorites REPORT) resolve ids already vetted by the
    /// authorization engine or the favorites table. Missing or trashed ids
    /// are absent from the result; callers re-associate by `id`.
    pub async fn get_folders_by_ids(&self, ids: &[String]) -> Result<Vec<FolderDto>, DomainError> {
        let folders = self.folder_storage.get_folders_by_ids(ids).await?;
        Ok(folders.into_iter().map(FolderDto::from).collect())
    }

    /// Helper: parse a folder id string into a `Resource::Folder`. Returns
    /// `DomainError::not_found` on parse error (anti-enumeration — the same
    /// error as "folder does not exist").
    fn folder_resource(id: &str) -> Result<Resource, DomainError> {
        Uuid::parse_str(id)
            .map(Resource::Folder)
            .map_err(|_| DomainError::not_found("Folder", id))
    }

    /// Creates a stub implementation for testing and middleware
    pub fn new_stub() -> impl FolderUseCase {
        struct FolderServiceStub;

        impl FolderUseCase for FolderServiceStub {
            async fn require_permission(
                &self,
                _callers: &[Subject],
                _permission: Permission,
                _folder_id: &str,
            ) -> Result<Subject, DomainError> {
                Ok(Subject::User(Uuid::nil()))
            }
            async fn create_folder_with_perms(
                &self,
                _dto: CreateFolderDto,
                _user_id: Uuid,
            ) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn get_folder(&self, _id: &str) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn get_folder_with_perms(
                &self,
                _id: &str,
                _caller: Subject,
            ) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn get_folder_by_path(
                &self,
                _path: &str,
                _drive_id: Uuid,
            ) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn list_folders(
                &self,
                _parent_id: Option<&str>,
            ) -> Result<Vec<FolderDto>, DomainError> {
                Ok(vec![])
            }

            async fn list_folders_with_perms(
                &self,
                _parent_id: Option<&str>,
                _owner_id: Uuid,
            ) -> Result<Vec<FolderDto>, DomainError> {
                Ok(vec![])
            }

            async fn list_folders_paginated(
                &self,
                _parent_id: Option<&str>,
                _pagination: &crate::application::dtos::pagination::PaginationRequestDto,
            ) -> Result<
                crate::application::dtos::pagination::PaginatedResponseDto<FolderDto>,
                DomainError,
            > {
                Ok(
                    crate::application::dtos::pagination::PaginatedResponseDto::new(
                        vec![],
                        0,
                        10,
                        0,
                    ),
                )
            }

            async fn list_folders_paginated_with_perms(
                &self,
                _parent_id: Option<&str>,
                _owner_id: Uuid,
                _pagination: &crate::application::dtos::pagination::PaginationRequestDto,
            ) -> Result<
                crate::application::dtos::pagination::PaginatedResponseDto<FolderDto>,
                DomainError,
            > {
                Ok(
                    crate::application::dtos::pagination::PaginatedResponseDto::new(
                        vec![],
                        0,
                        10,
                        0,
                    ),
                )
            }

            async fn rename_folder_with_perms(
                &self,
                _id: &str,
                _dto: RenameFolderDto,
                _caller_id: Uuid,
            ) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn move_folder_with_perms(
                &self,
                _id: &str,
                _dto: MoveFolderDto,
                _caller_id: Uuid,
            ) -> Result<FolderDto, DomainError> {
                Ok(FolderDto::empty())
            }

            async fn delete_folder_with_perms(
                &self,
                _id: &str,
                _caller_id: Uuid,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        FolderServiceStub
    }
}

impl FolderUseCase for FolderService {
    /// Verifies the caller has the given permition on a resource
    /// `folder_id`. `None` is the caller's root namespace and always allowed.
    ///
    /// Returns `Ok(())` when permitted, `DomainError::not_found(...)` when not
    /// (anti-enumeration — same error as "folder doesn't exist").
    ///
    /// Used by handlers that need a fail-fast pre-check BEFORE spooling
    /// large request bodies (file upload, chunked upload). The authoritative
    /// check happens again inside the upload/management services before any
    /// DB write — this is a UX/resource optimization, not a security boundary.
    async fn require_permission(
        &self,
        callers: &[Subject],
        permission: Permission,
        folder_id: &str,
    ) -> Result<Subject, DomainError> {
        // Mount ids (root UUID and `ext:` children) authorise against the
        // mount-root folder grant (#793) — the REST prechecks on folder
        // listing, folder metadata and uploads into a mount subfolder all
        // pass through here.
        let resource = self
            .mount_router
            .folder_authz_resource(folder_id)
            .ok_or_else(|| DomainError::not_found("Folder", folder_id))?;
        self.authz.require_any(callers, permission, resource).await
    }

    /// Creates a new folder
    async fn create_folder_with_perms(
        &self,
        mut dto: CreateFolderDto,
        caller_id: Uuid,
    ) -> Result<FolderDto, DomainError> {
        if let Err(reason) = validate_storage_name(&dto.name) {
            return Err(DomainError::validation_error(format!(
                "Invalid folder name '{}': {reason}",
                dto.name
            )));
        }

        let Some(parent_id) = dto.parent_id.as_deref() else {
            return Err(DomainError::validation_error(
                "Root folder creation is reserved for registration",
            ));
        };

        // R1: creating "into" a share mount creates under its target.
        if let Some(m) = self
            .resolve_share_mount(Subject::User(caller_id), parent_id)
            .await?
        {
            dto.parent_id = Some(m.target_id.to_string());
        }
        let parent_id = dto.parent_id.as_deref().unwrap_or_default();

        // External mount: create the directory on the provider, not in PG.
        match self.mount_router.classify(parent_id) {
            ResolvedId::Regular => {}
            ResolvedId::MountRoot { cfg } => {
                if dto.on_conflict == ConflictPolicy::Rename {
                    return Err(DomainError::validation_error(
                        "on_conflict=rename is not supported on external mounts",
                    ));
                }
                self.require_mount_perm(&cfg, Permission::Create, caller_id)
                    .await?;
                let stat = cfg
                    .provider
                    .create_dir(&NodeId::default(), &dto.name)
                    .await?;
                audit_mount_write("mkdir", &cfg, caller_id, stat.node_id.as_str());
                return Ok(mount_folder_dto(&cfg, parent_id, &stat));
            }
            ResolvedId::MountChild { cfg, node_id } => {
                if dto.on_conflict == ConflictPolicy::Rename {
                    return Err(DomainError::validation_error(
                        "on_conflict=rename is not supported on external mounts",
                    ));
                }
                self.require_mount_perm(&cfg, Permission::Create, caller_id)
                    .await?;
                let stat = cfg.provider.create_dir(&node_id, &dto.name).await?;
                audit_mount_write("mkdir", &cfg, caller_id, stat.node_id.as_str());
                return Ok(mount_folder_dto(&cfg, parent_id, &stat));
            }
        }

        let parent_resource = Self::folder_resource(parent_id)?;
        self.authz
            .require(
                Subject::User(caller_id),
                Permission::Create,
                parent_resource,
            )
            .await?;

        // Snapshot the parent UUID before the move so the post-commit
        // publish can address `Topic::Folder(parent_uuid)` without
        // re-borrowing `dto.parent_id` (which is moved into
        // `create_folder`).
        let parent_uuid_for_publish = Uuid::parse_str(parent_id).ok();

        let folder = self
            .folder_storage
            .create_folder_on_conflict(dto.name, dto.parent_id, caller_id, dto.on_conflict)
            .await?;

        // Publish AFTER commit — never before, never inside the write.
        // Silent no-op if the bus isn't wired (stubs/tests) or the
        // parent uuid didn't parse (won't happen — AuthZ above already
        // parsed it — but the None-fallthrough keeps the publish path
        // infallible).
        if let (Some(bus), Some(parent_uuid), Ok(folder_uuid)) = (
            &self.bus,
            parent_uuid_for_publish,
            Uuid::parse_str(folder.id()),
        ) {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            bus.publish(
                &Topic::Folder(parent_uuid),
                MessageBusEvent::FolderCreated {
                    folder_id: folder_uuid,
                    name: folder.name().to_owned(),
                    parent_id: parent_uuid,
                    actor: caller_id,
                },
            );
        }

        Ok(FolderDto::from(folder))
    }

    async fn list_subtree_folders(&self, folder_id: &str) -> Result<Vec<FolderDto>, DomainError> {
        let folders = self.folder_storage.list_subtree_folders(folder_id).await?;
        Ok(folders.into_iter().map(FolderDto::from).collect())
    }

    /// Gets a folder by its ID
    async fn get_folder(&self, id: &str) -> Result<FolderDto, DomainError> {
        let folder = self.folder_storage.get_folder(id).await.map_err(|e| {
            DomainError::internal_error(
                "FolderStorage",
                format!("Failed to get folder with ID: {}: {}", id, e),
            )
        })?;

        Ok(FolderDto::from(folder))
    }

    /// Gets a folder by its ID, enforcing that `caller_id` has `Read` access
    /// (via ownership or a grant — including cascading from ancestor folders).
    async fn get_folder_with_perms(
        &self,
        id: &str,
        caller: Subject,
    ) -> Result<FolderDto, DomainError> {
        // An `ext:` mount directory has no `storage.folders` row: authorise
        // on the mount root and stat it on the provider (#793). The mount
        // root itself is a real row and falls through.
        if let ResolvedId::MountChild { cfg, node_id } = self.mount_router.classify(id) {
            self.authz
                .require(caller, Permission::Read, Resource::Folder(cfg.mount_id))
                .await?;
            let stat = cfg.provider.stat(&node_id).await?;
            if !stat.is_dir {
                return Err(DomainError::not_found("Folder", id));
            }
            let parent = mount_parent_id(&cfg, stat.node_id.as_str());
            return Ok(mount_folder_dto(&cfg, &parent, &stat));
        }
        self.authz
            .require(caller, Permission::Read, Self::folder_resource(id)?)
            .await?;
        let Some(m) = self.resolve_share_mount(caller, id).await? else {
            return self.get_folder(id).await;
        };
        // Mount identity, target content fields (docs/plan/share-mounts.md R1).
        let mut dto = self.get_folder(id).await?;
        let target = self.get_folder(&m.target_id.to_string()).await?;
        dto.etag = target.etag;
        dto.modified_at = target.modified_at;
        dto.mount = Some(crate::application::dtos::folder_dto::MountDto {
            kind: m.kind.as_str().to_owned(),
            target_id: Some(m.target_id),
            target_drive_id: Some(m.target_drive_id),
        });
        Ok(dto)
    }

    /// Gets a folder by its path, scoped to a drive.
    async fn get_folder_by_path(
        &self,
        path: &str,
        drive_id: Uuid,
    ) -> Result<FolderDto, DomainError> {
        // External mount: a path that descends past a mount root (non-empty
        // remainder) resolves on the provider. The mount root itself is a real
        // folder row, so the empty-remainder case falls through to the DB.
        if let Some((cfg, remainder)) = self.mount_router.find_path(drive_id, path)
            && !remainder.is_empty()
        {
            let node = cfg.provider.resolve_path(&remainder);
            let stat = cfg.provider.stat(&node).await?;
            if !stat.is_dir {
                return Err(DomainError::not_found("Folder", path));
            }
            let parent = mount_parent_id(&cfg, stat.node_id.as_str());
            return Ok(mount_folder_dto(&cfg, &parent, &stat));
        }

        let storage_path = StoragePath::from_string(path);

        let folder = self
            .folder_storage
            .get_folder_by_path(&storage_path, drive_id)
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "FolderStorage",
                    format!("Failed to get folder at path: {}: {}", path, e),
                )
            })?;

        Ok(FolderDto::from(folder))
    }

    /// Lists folders within a parent folder
    async fn list_folders(&self, parent_id: Option<&str>) -> Result<Vec<FolderDto>, DomainError> {
        let folders = self
            .folder_storage
            .list_folders(parent_id)
            .await
            .map_err(|e| {
                tracing::warn!("errror while fetching folders {}", e);
                DomainError::internal_error(
                    "FolderStorage",
                    format!("Failed to list folders in parent: {:?}: {}", parent_id, e),
                )
            })?;

        // Convert to DTOs
        Ok(folders.into_iter().map(FolderDto::from).collect())
    }

    /// Lists folders scoped to a specific owner.
    ///
    /// **Note (post PR 3):** the self-heal block that auto-created a
    /// home folder when listing returned empty has been removed.
    /// `PersonalDriveLifecycleHook` (registered on `UserLifecycleService`)
    /// now provisions the folder on `on_user_created` / `on_user_login`,
    /// idempotently, so the listing path no longer needs to self-heal.
    async fn list_folders_with_perms(
        &self,
        parent_id: Option<&str>,
        caller_id: Uuid,
    ) -> Result<Vec<FolderDto>, DomainError> {
        if let Some(parent_id_unwrapped) = parent_id {
            // check authorisation
            self.authz
                .require(
                    Subject::User(caller_id),
                    Permission::Read,
                    Self::folder_resource(parent_id_unwrapped)?,
                )
                .await?;
            return self.list_folders(parent_id).await;
        }
        // No parent → list the caller's readable root folders. The
        // predicate scopes by drive-membership grants (post-PR-B),
        // closing the pre-D7 gap where the legacy `user_id` filter
        // surfaced admin-created folders that admin had no role on.
        let folders = self
            .folder_storage
            .list_root_folders_for_caller(caller_id)
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "FolderStorage",
                    format!("Failed to list root folders for caller '{caller_id}': {e}"),
                )
            })?;
        Ok(folders.into_iter().map(FolderDto::from).collect())
    }

    /// Lists folders with pagination
    async fn list_folders_paginated(
        &self,
        parent_id: Option<&str>,
        pagination: &crate::application::dtos::pagination::PaginationRequestDto,
    ) -> Result<crate::application::dtos::pagination::PaginatedResponseDto<FolderDto>, DomainError>
    {
        let pagination = pagination.validate_and_adjust();

        let (folders, total_items) = self
            .folder_storage
            .list_folders_paginated(parent_id, pagination.offset(), pagination.limit(), true)
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "FolderStorage",
                    format!(
                        "Failed to list folders with pagination in parent: {:?}: {}",
                        parent_id, e
                    ),
                )
            })?;

        let total = total_items.unwrap_or(folders.len());

        let response = crate::application::dtos::pagination::PaginatedResponseDto::new(
            folders.into_iter().map(FolderDto::from).collect(),
            pagination.page,
            pagination.page_size,
            total,
        );

        Ok(response)
    }

    /// Keyset-paged sub-folder listing (name order), caller-scoped.
    ///
    /// AuthZ mirrors `list_folders_paginated_with_perms`: one
    /// `authz.require(Read)` on the parent per batch; root scope goes
    /// through the caller's drive-membership listing.
    async fn list_folders_batch_with_perms(
        &self,
        parent_id: Option<&str>,
        caller_id: Uuid,
        after_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<FolderDto>, DomainError> {
        // External mount: list subdirectories from the provider. This is the
        // folder half of the WebDAV / NextCloud PROPFIND Depth:1 loop; the file
        // half lives in `FileRetrievalService::list_files_batch_with_perms` and
        // already branched here. The keyset refactor dropped this branch from
        // the batch path (#792) — Depth:1 on a mount listed files but no
        // directories. Authz collapses on the mount root; provider order is
        // not guaranteed, so sort before slicing on `after_name`.
        if let Some(pid) = parent_id
            && let Some((cfg, node)) = self.mount_node_for(pid)
        {
            self.require_mount_perm(&cfg, Permission::Read, caller_id)
                .await?;
            let mut dirs: Vec<_> = cfg
                .provider
                .list_dir(&node)
                .await?
                .into_iter()
                .filter(|e| e.is_dir)
                .collect();
            dirs.sort_by_key(|e| e.name.to_lowercase());
            let start = match after_name {
                Some(name) => dirs
                    .iter()
                    .position(|e| name.eq_ignore_ascii_case(&e.name))
                    .map(|i| i + 1)
                    .unwrap_or(0),
                None => 0,
            };
            return Ok(dirs
                .into_iter()
                .skip(start)
                .take(limit)
                .map(|e| mount_entry_folder_dto(&cfg, pid, &e))
                .collect());
        }

        match parent_id {
            Some(pid) => {
                self.authz
                    .require(
                        Subject::User(caller_id),
                        Permission::Read,
                        Self::folder_resource(pid)?,
                    )
                    .await?;
                let folders = self
                    .folder_storage
                    .list_folders_batch(parent_id, caller_id, after_name, limit)
                    .await
                    .map_err(|e| {
                        DomainError::internal_error(
                            "FolderStorage",
                            format!("Failed to batch-list folders in parent {pid}: {e}"),
                        )
                    })?;
                Ok(folders.into_iter().map(FolderDto::from).collect())
            }
            None => {
                // Root scope: one row per readable drive — a handful.
                let mut all = self
                    .folder_storage
                    .list_root_folders_for_caller(caller_id)
                    .await
                    .map_err(|e| {
                        DomainError::internal_error(
                            "FolderStorage",
                            format!("Failed to batch-list root folders for '{caller_id}': {e}"),
                        )
                    })?;
                all.sort_by(|a, b| a.name().cmp(b.name()));
                Ok(all
                    .into_iter()
                    .filter(|f| after_name.is_none_or(|a| f.name() > a))
                    .take(limit)
                    .map(FolderDto::from)
                    .collect())
            }
        }
    }

    /// Lists folders with pagination, scoped to a specific owner.
    async fn list_folders_paginated_with_perms(
        &self,
        parent_id: Option<&str>,
        owner_id: Uuid,
        pagination: &crate::application::dtos::pagination::PaginationRequestDto,
    ) -> Result<crate::application::dtos::pagination::PaginatedResponseDto<FolderDto>, DomainError>
    {
        let pagination = pagination.validate_and_adjust();

        // External mount: list subdirectories from the provider (used by the
        // WebDAV/NextCloud PROPFIND Depth:1 folder loop).
        if let Some(pid) = parent_id
            && let Some((cfg, node)) = self.mount_node_for(pid)
        {
            self.require_mount_perm(&cfg, Permission::Read, owner_id)
                .await?;
            let entries = cfg.provider.list_dir(&node).await?;
            let mut dirs: Vec<FolderDto> = entries
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| mount_entry_folder_dto(&cfg, pid, e))
                .collect();
            let total = dirs.len();
            let (offset, limit) = (pagination.offset(), pagination.limit());
            let page: Vec<FolderDto> = dirs.drain(..).skip(offset).take(limit).collect();
            return Ok(
                crate::application::dtos::pagination::PaginatedResponseDto::new(
                    page,
                    pagination.page,
                    pagination.page_size,
                    total,
                ),
            );
        }

        if let Some(parent_id_unwrapped) = parent_id {
            self.authz
                .require(
                    Subject::User(owner_id),
                    Permission::Read,
                    Self::folder_resource(parent_id_unwrapped)?,
                )
                .await?;
            return self.list_folders_paginated(parent_id, &pagination).await;
        } else {
            let (folders, total_items) = self
                .folder_storage
                .list_root_folders_for_caller_paginated(
                    owner_id,
                    pagination.offset(),
                    pagination.limit(),
                    true,
                )
                .await
                .map_err(|e| {
                    DomainError::internal_error(
                        "FolderStorage",
                        format!(
                            "Failed to list root folders for caller '{}' with pagination: {}",
                            owner_id, e
                        ),
                    )
                })?;

            let total = total_items.unwrap_or(folders.len());

            let response = crate::application::dtos::pagination::PaginatedResponseDto::new(
                folders.into_iter().map(FolderDto::from).collect(),
                pagination.page,
                pagination.page_size,
                total,
            );

            Ok(response)
        }
    }

    /// Renames a folder after verifying the caller has `Update` permission.
    async fn rename_folder_with_perms(
        &self,
        id: &str,
        dto: RenameFolderDto,
        caller_id: Uuid,
    ) -> Result<FolderDto, DomainError> {
        if let Err(reason) = validate_storage_name(&dto.name) {
            return Err(DomainError::validation_error(format!(
                "Invalid folder name '{}': {reason}",
                dto.name
            )));
        }

        // External mount: rename on the provider. The mount root cannot be
        // renamed through here (it's a real folder row managed elsewhere).
        match self.mount_router.classify(id) {
            ResolvedId::Regular => {}
            ResolvedId::MountRoot { .. } => {
                return Err(DomainError::operation_not_supported(
                    "Folder",
                    "a mount root cannot be renamed through this endpoint",
                ));
            }
            ResolvedId::MountChild { cfg, node_id } => {
                self.require_mount_perm(&cfg, Permission::Update, caller_id)
                    .await?;
                let stat = cfg.provider.rename(&node_id, &dto.name).await?;
                let parent = mount_parent_id(&cfg, stat.node_id.as_str());
                audit_mount_write("rename", &cfg, caller_id, stat.node_id.as_str());
                return Ok(mount_folder_dto(&cfg, &parent, &stat));
            }
        }

        // Drive roots double as the drive's display name (per drive.md §3,
        // `drives.name` is sourced from `storage.folders.name` of the row
        // pointed at by `root_folder_id`). Per drive.md §6 the rename is
        // Owner-only — but with `Permission::Update` that's leaky because
        // every Editor of the drive has Update on every folder in the
        // drive, including the root. So we promote the requirement to
        // `Manage` for root folders. A root is identified by
        // `parent_id IS NULL`; that's the same property the drive seeder
        // and the drive-of-resource resolver rely on, so no schema-level
        // assumption shifts here.
        let folder = self.folder_storage.get_folder(id).await.map_err(|e| {
            DomainError::internal_error(
                "FolderStorage",
                format!("Failed to look up folder before rename: {id}: {e}"),
            )
        })?;
        let required_perm = if folder.parent_id().is_none() {
            Permission::Manage
        } else {
            Permission::Update
        };

        self.authz
            .require(
                Subject::User(caller_id),
                required_perm,
                Self::folder_resource(id)?,
            )
            .await?;

        let renamed = self
            .folder_storage
            .rename_folder(id, dto.name, caller_id)
            .await
            .map_err(|e| {
                // Preserve the inner `kind` — `AlreadyExists` from a
                // duplicate-name rename is a legitimate client-side
                // failure that must surface as 409 + `error_type:
                // AlreadyExists` (which the SPA keys the friendly "An
                // item with that name is already there" copy off), NOT
                // 500 `InternalError`. Pre-fix every repo error was
                // coerced to `InternalError`, hiding `AlreadyExists`,
                // `NotFound`, and `AccessDenied` cases from clients.
                // Only the message is enriched with operator context;
                // the kind flows through unchanged.
                DomainError::new(
                    e.kind,
                    "FolderStorage",
                    format!("Failed to rename folder with ID: {}: {}", id, e),
                )
            })?;

        if let Some(svc) = &self.share_mounts
            && let Ok(target_id) = Uuid::parse_str(renamed.id())
            && folder.name() != renamed.name()
        {
            svc.notify_target_renamed_detached(
                target_id,
                folder.name().to_owned(),
                renamed.name().to_owned(),
                caller_id,
            );
        }

        // Root folders double as the drive's display name (see the
        // `required_perm` branch above and `drive_pg_repository.rs`
        // `readable_cache` + `default_drive_cache` docs).
        // `drives.name` is sourced from `folders.name` of the root
        // folder, so a rename affects BOTH caches — every user's
        // readable-drive list AND the per-user default-drive lookup.
        // Both are 30 s TTL; without the invalidation, `GET /api/drives`
        // returns the stale name for up to that window after a root
        // rename. Surfaced by `tests/api/drives_membership.hurl`
        // Step 23. Regression from commit `12dc648c` ("perf: round 4 —
        // drive-selector cache") which added the caches without
        // wiring the root-rename invalidation.
        if folder.parent_id().is_none()
            && let Some(drive_repo) = &self.drive_repo
        {
            drive_repo.invalidate_readable_all();
            drive_repo.invalidate_default_drive_all();
        }

        // Bus publish AFTER commit. Root folders (`parent_id() = None`)
        // have no parent folder topic to publish on — the drive's
        // display-name change is handled by the readable/default-drive
        // cache invalidations above, not the bus. Silent no-op if the
        // bus isn't wired.
        if let (Some(bus), Some(parent_str)) = (&self.bus, folder.parent_id())
            && let (Ok(folder_uuid), Ok(parent_uuid)) =
                (Uuid::parse_str(renamed.id()), Uuid::parse_str(parent_str))
        {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            bus.publish(
                &Topic::Folder(parent_uuid),
                MessageBusEvent::FolderRenamed {
                    folder_id: folder_uuid,
                    old_name: folder.name().to_owned(),
                    new_name: renamed.name().to_owned(),
                    parent_id: parent_uuid,
                    actor: caller_id,
                },
            );
        }

        Ok(FolderDto::from(renamed))
    }

    /// Moves a folder to a new parent. Requires `Update` on the source and
    /// `Create` on the destination parent (if any).
    async fn move_folder_with_perms(
        &self,
        id: &str,
        dto: MoveFolderDto,
        caller_id: Uuid,
    ) -> Result<FolderDto, DomainError> {
        // External mount: moves must stay within a single mount. The provider
        // relocates; cross-backend moves (mount ↔ native, or between mounts) are
        // forbidden in v1.
        match self.mount_router.classify(id) {
            ResolvedId::Regular => {
                // Native source: forbid moving INTO a mount.
                if let Some(parent_id) = &dto.parent_id
                    && self.mount_router.is_mount_id(parent_id)
                {
                    return Err(cross_boundary_move_err());
                }
            }
            ResolvedId::MountRoot { .. } => {
                return Err(DomainError::operation_not_supported(
                    "Folder",
                    "a mount root cannot be moved",
                ));
            }
            ResolvedId::MountChild { cfg, node_id } => {
                let dest = self.mount_dest_node(&cfg, dto.parent_id.as_deref())?;
                self.require_mount_perm(&cfg, Permission::Update, caller_id)
                    .await?;
                self.require_mount_perm(&cfg, Permission::Create, caller_id)
                    .await?;
                let stat = cfg.provider.move_within(&node_id, &dest).await?;
                audit_mount_write("move", &cfg, caller_id, stat.node_id.as_str());
                let parent = mount_parent_id(&cfg, stat.node_id.as_str());
                return Ok(mount_folder_dto(&cfg, &parent, &stat));
            }
        }

        // Share mounts (docs/plan/share-mounts.md R2): nothing moves into a mount,
        // and a mount never leaves its personal drive.
        if let Some(svc) = &self.share_mounts {
            if let Some(parent_id) = &dto.parent_id
                && svc.is_mount(parent_id).await?
            {
                return Err(DomainError::conflict(
                    "Folder",
                    "cannot move into a share mount",
                ));
            }
            if svc.is_mount(id).await?
                && let Some(parent_id) = &dto.parent_id
            {
                let (src, dst) = tokio::join!(
                    self.folder_storage.get_folder(id),
                    self.folder_storage.get_folder(parent_id)
                );
                let sd = src
                    .map_err(|_| DomainError::not_found("Folder", id))?
                    .drive_id();
                let dd = dst
                    .map_err(|_| DomainError::not_found("Folder", parent_id.as_str()))?
                    .drive_id();
                if sd != dd {
                    return Err(DomainError::conflict(
                        "Folder",
                        "a share mount stays in its personal drive",
                    ));
                }
            }
        }

        let source_resource = Self::folder_resource(id)?;
        self.authz
            .require(
                Subject::User(caller_id),
                Permission::Update,
                source_resource,
            )
            .await?;

        if let Some(parent_id) = &dto.parent_id {
            // Cannot move a folder into itself (cycle guard).
            if parent_id == id {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "Folder",
                    "Cannot move a folder into itself",
                ));
            }
            let parent_resource = Self::folder_resource(parent_id)?;
            self.authz
                .require(
                    Subject::User(caller_id),
                    Permission::Create,
                    parent_resource,
                )
                .await?;
            // TODO: full descendant-cycle check (moving a folder into one of its own descendants)
        }

        // D5 `forbid_cross_drive_move` + D6 `resource.moved_between_drives`
        // audit share the same src/dst lookup. Gate before the move,
        // audit after a successful move when the two drives differ.
        // Skipped for parent_id=None (root namespace, same-drive
        // semantics) and when drive_repo isn't wired (stubs/tests) —
        // same shape as `move_file_with_perms`.
        let mut cross_drive: Option<(Uuid, Uuid)> = None;
        if let Some(drive_repo) = &self.drive_repo
            && let Some(parent_id) = &dto.parent_id
        {
            let src_folder_uuid =
                Uuid::parse_str(id).map_err(|_| DomainError::not_found("Folder", id))?;
            let dst_folder_uuid = Uuid::parse_str(parent_id)
                .map_err(|_| DomainError::not_found("Folder", parent_id.as_str()))?;
            // Independent point reads — overlapped so the pre-move drive
            // resolution pays one round-trip, not two (ROUND10, same shape
            // as `move_file_with_perms`).
            let (src_res, dst_res) = tokio::join!(
                drive_repo.get_drive_id_and_policies_for_folder(src_folder_uuid),
                drive_repo.drive_id_for_folder(dst_folder_uuid),
            );
            let (src_drive_id, src_policies) = src_res.map_err(|e| {
                DomainError::internal_error("Drive", format!("source drive lookup: {e:?}"))
            })?;
            let dst_drive_id = dst_res.map_err(|e| {
                DomainError::internal_error("Drive", format!("destination drive lookup: {e:?}"))
            })?;
            if src_drive_id != dst_drive_id {
                src_policies.refuse_cross_drive_move(
                    crate::domain::entities::drive::CrossDriveMoveGateContext {
                        caller_id,
                        resource_type: "folder",
                        resource_id: src_folder_uuid,
                        src_drive_id,
                        dst_drive_id,
                    },
                )?;
                // Destination drive quota: sum the moved subtree's
                // non-trashed files and refuse if the destination
                // couldn't hold them. Same 507 shape as the file
                // path + upload path — DomainError::QuotaExceeded
                // maps at the AppError boundary.
                if let Some(storage_usage) = &self.storage_usage {
                    let subtree_bytes = storage_usage.folder_subtree_bytes(src_folder_uuid).await?;
                    if let Ok(subtree_u64) = u64::try_from(subtree_bytes) {
                        storage_usage
                            .check_drive_quota(dst_drive_id, subtree_u64)
                            .await?;
                    }
                }
                cross_drive = Some((src_drive_id, dst_drive_id));
            }
        }

        // Snapshot source parent BEFORE the move — the post-move
        // `folder.parent_id()` is the destination. Best-effort: if the
        // lookup fails or the folder has no parent (root — can't be
        // moved anyway per drive_semantics), the publish path below
        // silently skips.
        let source_parent_uuid = self
            .folder_storage
            .get_folder(id)
            .await
            .ok()
            .and_then(|f| f.parent_id().and_then(|p| Uuid::parse_str(p).ok()));

        let parent_ref = dto.parent_id.as_deref();
        let folder = self
            .folder_storage
            .move_folder(id, parent_ref, caller_id)
            .await
            .map_err(|e| {
                // Same preservation as `rename_folder` above — a
                // same-name move into a destination that already holds
                // a sibling with that name is `AlreadyExists`, not an
                // internal server error. See the comment at the rename
                // site for the full rationale.
                DomainError::new(
                    e.kind,
                    "FolderStorage",
                    format!("Failed to move folder with ID: {}: {}", id, e),
                )
            })?;

        // Bus fan-out on BOTH source and destination folder
        // topics. Same shape as `FileMoved` — subscribers to either
        // see the event exactly once. Silent no-op when the bus isn't
        // wired, the source snapshot failed, or the destination is
        // drive-root (`folder.parent_id() = None`).
        if let (Some(bus), Some(source_uuid), Some(dest_str)) =
            (&self.bus, source_parent_uuid, folder.parent_id())
            && let (Ok(folder_uuid), Ok(dest_uuid)) =
                (Uuid::parse_str(folder.id()), Uuid::parse_str(dest_str))
            && source_uuid != dest_uuid
        {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            let event = MessageBusEvent::FolderMoved {
                folder_id: folder_uuid,
                name: folder.name().to_owned(),
                from: source_uuid,
                to: dest_uuid,
                actor: caller_id,
            };
            bus.publish(&Topic::Folder(source_uuid), event.clone());
            bus.publish(&Topic::Folder(dest_uuid), event);
        }

        // Cross-drive move flushes the authz engine's `owner_cache`
        // — every descendant's cached `Resource → drive_id` mapping
        // just got stale via the cascade trigger, and we don't (yet)
        // walk the subtree to invalidate individually. Small perf
        // cost (single JOIN per resource touched over the next
        // minute) versus a stale-authz bug where destination-drive
        // Owner cascades don't apply to moved content.
        if cross_drive.is_some() {
            self.authz.invalidate_owner_cache_all().await;
        }

        // D6 audit: only emit when the move crossed a drive boundary.
        // The cascade trigger has already propagated drive_id to the
        // subtree at this point (see migration
        // `20260807000000_cascade_drive_id_on_folder_move.sql`).
        if let Some((src_drive_id, dst_drive_id)) = cross_drive {
            tracing::info!(
                target: "audit",
                event = "resource.moved_between_drives",
                resource_type = "folder",
                resource_id = %folder.id(),
                src_drive_id = %src_drive_id,
                dst_drive_id = %dst_drive_id,
                by = %caller_id,
                "📦 folder moved between drives",
            );
        }

        Ok(FolderDto::from(folder))
    }

    /// Deletes a folder after verifying the caller has `Delete` permission.
    /// The DB trigger `trg_cleanup_grants_folder` cleans up `access_grants`
    /// rows targeting the deleted folder automatically.
    ///
    /// Enumerates the subtree's file ids BEFORE the bulk DELETE so
    /// `on_file_deleted` fires per file the PG cascade is about to reap —
    /// without this, file-id-keyed lifecycle data (e.g. `ext-{file_id}.jpg`
    /// video thumbnails, moka cache entries) leaks past the cascade.
    /// Same shape `clear_trash_in` uses (`trash_service.rs:804-846`).
    async fn delete_folder_with_perms(&self, id: &str, caller_id: Uuid) -> Result<(), DomainError> {
        // External mount: delete on the provider (permanent — mounts have no
        // trash). The mount root is a real folder row and is not deletable here.
        match self.mount_router.classify(id) {
            ResolvedId::Regular => {}
            ResolvedId::MountRoot { .. } => {
                return Err(DomainError::operation_not_supported(
                    "Folder",
                    "a mount root cannot be deleted through this endpoint",
                ));
            }
            ResolvedId::MountChild { cfg, node_id } => {
                self.require_mount_perm(&cfg, Permission::Delete, caller_id)
                    .await?;
                cfg.provider.delete(&node_id).await?;
                audit_mount_write("delete", &cfg, caller_id, node_id.as_str());
                return Ok(());
            }
        }

        // Share mount: deleting the row is an unmount (docs/plan/share-mounts.md R2).
        if let Some(svc) = &self.share_mounts
            && svc.is_mount(id).await?
        {
            let mount_id = Uuid::parse_str(id).map_err(|_| DomainError::not_found("Folder", id))?;
            return svc.unmount(caller_id, mount_id).await;
        }

        self.authz
            .require(
                Subject::User(caller_id),
                Permission::Delete,
                Self::folder_resource(id)?,
            )
            .await?;

        // Snapshot the file ids BEFORE the bulk DELETE — the rows are gone
        // afterward. Failure to enumerate is non-fatal (logged in the repo
        // method); the delete proceeds and only file-id-keyed cleanup is
        // skipped (blob-keyed thumbnails still get reaped by GC).
        let cascaded_file_ids = self
            .folder_storage
            .list_file_ids_in_subtree(id)
            .await
            .unwrap_or_default();

        // Pre-delete snapshot for the bus publish — post-DELETE the
        // row is gone and we can't recover `parent_id`. Best-effort;
        // failures fall through to a silent skip below.
        let publish_snapshot: Option<(Uuid, Uuid)> =
            self.folder_storage.get_folder(id).await.ok().and_then(|f| {
                let folder_uuid = Uuid::parse_str(f.id()).ok()?;
                let parent_uuid = Uuid::parse_str(f.parent_id()?).ok()?;
                Some((folder_uuid, parent_uuid))
            });

        self.folder_storage.delete_folder(id).await.map_err(|e| {
            DomainError::internal_error(
                "FolderStorage",
                format!("Failed to delete folder with ID: {}: {}", id, e),
            )
        })?;

        for file_id in &cascaded_file_ids {
            self.file_lifecycle.on_file_deleted(file_id);
        }

        // Bus publish AFTER the DELETE commits. Root folders
        // (no parent) can't be deleted through this endpoint per the
        // mount / drive-root guards above, so `publish_snapshot` is
        // effectively always Some for regular deletes.
        if let (Some(bus), Some((folder_uuid, parent_uuid))) = (&self.bus, publish_snapshot) {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            bus.publish(
                &Topic::Folder(parent_uuid),
                MessageBusEvent::FolderDeleted {
                    folder_id: folder_uuid,
                    parent_id: parent_uuid,
                    actor: caller_id,
                },
            );
        }

        Ok(())
    }
}

/// The error returned when a move would cross a storage backend boundary
/// (mount ↔ native, or between two different mounts). Forbidden in v1.
fn cross_boundary_move_err() -> DomainError {
    DomainError::operation_not_supported(
        "Folder",
        "moving between external mounts and regular storage is not supported",
    )
}

// ── FolderService — cursor-paginated resource listing ────────────────────────

impl FolderService {
    /// Ancestor chain for the shared breadcrumb component. Returns the
    /// list of folders from the caller-visible root (drive root or
    /// share boundary) down to the leaf, plus an `access_source`
    /// describing HOW the caller reached that topmost ancestor.
    ///
    /// AuthZ: requires `Read` on the leaf. Anti-enum via `NotFound` on
    /// denial (the `require` helper turns denials into 404 to match
    /// listing endpoints — same pattern used by `get_folder_with_perms`).
    ///
    /// Boundary detection: the recursive SQL walks all the way to the
    /// drive root and reports two Read predicates per ancestor
    /// (`has_folder_grant`, `has_drive_grant`). We drop ancestors that
    /// have NEITHER — that's a folder the caller can't Read, which by
    /// definition means everything above it is also invisible to them.
    /// The last surviving ancestor is the "root of this caller's view."
    ///
    /// Access-source kind: `Drive` when the topmost accessible ancestor's
    /// Read came (even in part) from drive-membership; `DirectShare`
    /// otherwise. `Token` is reserved for future public-link callers.
    /// Subject enrichment (grantor / group name) is deferred — MVP
    /// returns `subject: None` and the FE renders a generic tooltip.
    pub async fn get_ancestors_with_perms(
        &self,
        leaf_id: &str,
        caller: Subject,
        include_grants: bool,
    ) -> Result<FolderAncestorsDto, DomainError> {
        // Gate: caller must have Read on the leaf. Denial → 404 (anti-enum).
        //
        // `folder_authz_resource` collapses all three id shapes onto one
        // `Resource` (#831): a native UUID becomes `Resource::Folder(uuid)`;
        // a mount root OR a mount child (`ext:…`) both become
        // `Resource::Folder(cfg.mount_id)`. That makes the ancestor
        // endpoint's gate the same one `/resources` and the WebDAV
        // handlers use — a stranger denied there is denied here with
        // the same 404 shape. Historical bug (#837): this method
        // called `folder_resource(leaf_id)` which `Uuid::parse_str`'d
        // the id and mapped non-UUIDs to NotFound, so every mount
        // subfolder returned 404 even for the owner.
        let resource = self
            .mount_router
            .folder_authz_resource(leaf_id)
            .ok_or_else(|| DomainError::not_found("Folder", leaf_id))?;
        self.authz
            .require(caller, Permission::Read, resource)
            .await?;

        // `include_grants` RAISES the permission this endpoint needs.
        // Read earns you the breadcrumb; it does not earn you the access
        // list. Enumerating who else can reach a folder is exactly what
        // `Permission::Share` gates on `GET /api/grants`, and routing the
        // same data through a different endpoint must not launder that
        // requirement — otherwise any viewer could list every subject
        // with access, plus the names of ancestors above them.
        //
        // Checked here rather than in the handler because AuthZ lives in
        // the service layer (see `src/AGENTS.md` § AuthZ enforcement
        // points) — a second caller of this method inherits the gate
        // instead of having to remember it.
        if include_grants {
            self.authz
                .require(caller, Permission::Share, resource)
                .await?;
        }

        // Where the native walk starts, and whether we need to append
        // synthetic mount-child entries after it.
        //
        //   * MountChild: walk the mount ROOT's native ancestors (so
        //     the breadcrumb still carries the drive / share boundary
        //     above the mount), then synthesise one entry per path
        //     segment of the decoded `node_id`.
        //   * MountRoot: walk the mount root's native row directly —
        //     identical to Regular from this point on.
        //   * Regular: walk the leaf's own UUID.
        let (walk_root, mount_tail) = match self.mount_router.classify(leaf_id) {
            ResolvedId::MountChild { cfg, node_id } => (cfg.mount_id, Some((cfg, node_id))),
            ResolvedId::MountRoot { cfg } => (cfg.mount_id, None),
            ResolvedId::Regular => {
                let uuid = Uuid::parse_str(leaf_id)
                    .map_err(|_| DomainError::not_found("Folder", leaf_id))?;
                (uuid, None)
            }
        };

        let mut rows = self
            .folder_storage
            .fetch_ancestor_walk(caller, walk_root)
            .await?;
        if rows.is_empty() {
            return Err(DomainError::not_found("Folder", leaf_id));
        }
        // Repo returns root-first (ORDER BY depth DESC). Walk from index 0
        // (topmost) and drop entries with NO Read grant — that's the
        // share/drive boundary, everything above is invisible.
        let boundary = rows
            .iter()
            .position(|r| r.has_folder_grant || r.has_drive_grant)
            .unwrap_or(rows.len());
        rows.drain(..boundary);
        if rows.is_empty() {
            // Shouldn't happen: `authz.require(Read, leaf)` above passed,
            // so at least the leaf must have some Read source. Defensive
            // 404 rather than emit an empty chain.
            return Err(DomainError::not_found("Folder", leaf_id));
        }

        // The topmost surviving row is the root of the caller's view.
        // Its grant profile drives `AccessSource`.
        let top = &rows[0];
        // Copied out now: the grants collection below runs after `rows`
        // has been consumed into the ancestor DTOs. Every row in a chain
        // shares one drive (a folder tree cannot span drives), so the
        // top row's is the chain's.
        let top_drive_id = top.drive_id;

        // Subject enrichment: identify the specific grant that gave the
        // caller access to `top`, then resolve its subject's display
        // name in the same query. Drives the tooltip on the breadcrumb
        // root chip ("Shared with you by Alice" / "Shared with your
        // team via Design"). No `expires_at` filter — the ancestor
        // walk's guard already proved the caller is authorized to see
        // this ancestor, so the follow-up name lookup is display-only
        // (see `feedback_trust_grant_janitor_no_expires_at_read`).
        let (grant_resource_type, grant_resource_id) = if top.has_drive_grant {
            ("drive", top.drive_id)
        } else {
            ("folder", top.id)
        };
        let grant_by = match caller.user_id() {
            Some(uid) => {
                self.folder_storage
                    .fetch_grant_by(uid, grant_resource_type, grant_resource_id)
                    .await?
            }
            // Deliberately left unresolved for a public-share visitor. This
            // lookup exists to name the person who shared ("via Design"),
            // and it does `SELECT username FROM auth.users WHERE id =
            // granted_by` — which would publish the owner's identity to an
            // anonymous caller. `None` renders as "no named sharer", the
            // correct answer for a link that is anonymous by design.
            None => None,
        };
        let subject = grant_by
            .as_ref()
            .map(
                |(subject_type_str, subject_id, name, _role)| AccessSourceSubjectDto {
                    kind: match subject_type_str.as_str() {
                        "group" => AccessSourceSubjectKind::Group,
                        _ => AccessSourceSubjectKind::User,
                    },
                    id: *subject_id,
                    name: name.clone(),
                },
            );
        // Caller's role via the boundary grant. `Role::parse` returns
        // None only if the SQL stored a role we don't understand — the
        // ENUM constraint makes that a schema drift, not a runtime case
        // to chase. Silent None keeps the endpoint working with an older
        // deployment if a future role is added ahead of the code.
        let caller_role = grant_by
            .as_ref()
            .and_then(|(_, _, _, role_str)| Role::parse(role_str))
            .map(RoleDto::from);

        let access_source = if caller.token_id().is_some() {
            // A public-share visitor. Reported as its own kind rather than
            // `DirectShare`: the two are not the same thing to a client, and
            // `DirectShare` implies a named sharer the FE would try to render
            // ("shared with you by X") for a caller who is never told one.
            //
            // `has_drive_grant` is false here by construction — token grants
            // are matched on `has_folder_grant` only (`fetch_ancestor_walk`),
            // which is what makes the breadcrumb truncate at the share root —
            // so this arm cannot steal a drive-membership case from below.
            AccessSourceDto {
                kind: AccessSourceKind::Token,
                drive: None,
                // Both already `None` on this path: `grant_by` is skipped for
                // a token caller, and `caller_role` derives from it. Written
                // literally so the guarantee is visible here and does not
                // depend on reading the branch 40 lines up.
                subject: None,
                caller_role: None,
            }
        } else if top.has_drive_grant {
            // Drive-membership Read — even if a direct folder grant also
            // exists, the drive channel is the more useful "how did I
            // get here" signal (it names the drive the caller sees in
            // their picker). Fetch the drive header for id/name/kind.
            // `.map` (not `match`) — the drive-vanished-mid-query fallback
            // is a straight `None`, no side effects; clippy's manual_map
            // lint prefers this shape.
            let drive = self
                .folder_storage
                .fetch_drive_header(top.drive_id)
                .await?
                .map(|(id, name, kind_str)| AccessSourceDriveDto {
                    id,
                    name,
                    kind: match kind_str.as_str() {
                        "personal" => DriveKindDto::Personal,
                        _ => DriveKindDto::Shared,
                    },
                });
            AccessSourceDto {
                kind: AccessSourceKind::Drive,
                drive,
                subject,
                caller_role,
            }
        } else {
            // Direct folder-level grant (share). Subject carries who
            // shared it (user or group), enabling "shared with you by X"
            // in the FE tooltip.
            AccessSourceDto {
                kind: AccessSourceKind::DirectShare,
                drive: None,
                subject,
                caller_role,
            }
        };

        // Collected BEFORE `rows` is consumed below, and only over rows
        // that survived the visibility trim — that restriction is what
        // makes this safe to hand back (see `fetch_grants_on_resources`).
        let (effective_grants, effective_links) = if include_grants {
            let folder_ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
            let raw = self
                .folder_storage
                .fetch_grants_on_resources(&folder_ids, top_drive_id)
                .await?;

            // Token grants are public links, not people. Split here so
            // neither list makes a client re-partition before rendering.
            let (link_rows, subject_rows): (Vec<_>, Vec<_>) =
                raw.into_iter().partition(|g| g.subject_type == "token");

            let links = link_rows
                .into_iter()
                .filter_map(|g| {
                    Some(EffectiveLinkDto {
                        grant_id: g.id,
                        share_id: g.subject_id,
                        name: g.share_name,
                        // A token grant with no share row is a dangling
                        // reference — the share was deleted without its
                        // grant. Treat as unprotected rather than
                        // claiming a password it may not have.
                        has_password: g.share_has_password.unwrap_or(false),
                        resource: Resource::from_parts(&g.resource_type, g.resource_id)?.into(),
                        expires_at: g.expires_at,
                    })
                })
                .collect();

            let grants = subject_rows
                .into_iter()
                .filter_map(|g| {
                    // Build the DOMAIN `Grant`, then let the existing
                    // `From<Grant> for GrantDto` produce the wire shape.
                    // Assembling `GrantDto` field-by-field here would be
                    // a second definition of that shape, free to drift
                    // from the one `GET /api/grants` serves — and a
                    // client consuming both would see the same row two
                    // ways. One conversion, one contract.
                    //
                    // A row whose subject/resource/role fails to parse is
                    // schema drift — a value this binary predates.
                    // Dropped rather than surfaced: an access list reads
                    // as complete, so a half-built entry is worse than a
                    // missing one, and the ENUM plus FKs make it
                    // unreachable short of a rollback.
                    Some(GrantDto::from(Grant {
                        id: g.id,
                        subject: Subject::from_parts(&g.subject_type, g.subject_id)?,
                        resource: Resource::from_parts(&g.resource_type, g.resource_id)?,
                        role: Role::parse(&g.role)?,
                        granted_by: g.granted_by,
                        granted_at: g.granted_at,
                        expires_at: g.expires_at,
                    }))
                })
                .collect();

            (Some(grants), Some(links))
        } else {
            (None, None)
        };

        let mut ancestors: Vec<FolderAncestorDto> = rows
            .into_iter()
            .map(|r| FolderAncestorDto {
                id: r.id.to_string(),
                name: r.name,
                parent_id: r.parent_id.map(|u| u.to_string()),
                drive_id: r.drive_id,
                is_shared: r.is_shared,
            })
            .collect();

        // Mount-child tail: append one synthetic entry per path segment
        // of the decoded `node_id`. Each entry's parent is the previous
        // one in the chain; the first segment's parent is the mount
        // root (last native ancestor). `drive_id` is carried from the
        // mount root — every entry below a mount lives in the same
        // drive as its mount by definition.
        //
        // No AuthZ loop here: the top-of-method gate already proved
        // `Permission::Read` on `Resource::Folder(cfg.mount_id)`, and
        // that single grant covers every path below the mount root
        // (mount provides the AuthZ scope; the provider owns the
        // namespace underneath).
        //
        // No `effective_grants` entries are added below the mount root:
        // grants live on the mount root and above, which the native
        // walk already enumerated. A synthetic row holds no row of
        // its own.
        if let Some((cfg, node_id)) = mount_tail {
            let mut prev_id = ancestors
                .last()
                .map(|a| a.id.clone())
                .unwrap_or_else(|| cfg.mount_id.to_string());
            let synthetic_drive_id = ancestors.last().map(|a| a.drive_id).unwrap_or(cfg.drive_id);
            let mut acc = String::new();
            for segment in node_id.as_str().split('/').filter(|s| !s.is_empty()) {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(segment);
                let child_id = encode_child_id(cfg.mount_id, acc.clone());
                ancestors.push(FolderAncestorDto {
                    id: child_id.clone(),
                    name: segment.to_string(),
                    parent_id: Some(prev_id),
                    drive_id: synthetic_drive_id,
                    // Same reasoning as `effective_grants` above: grants
                    // live on the mount root and higher, which the native
                    // walk already enumerated. A synthetic crumb holds no
                    // row of its own, so it is never "shared" itself.
                    is_shared: false,
                });
                prev_id = child_id;
            }
        }

        Ok(FolderAncestorsDto {
            ancestors,
            access_source,
            effective_grants,
            effective_links,
        })
    }

    /// Cursor-paginated listing of sub-folders **and** files inside `parent_id`.
    ///
    /// Enforces `Permission::Read` on the parent folder before querying.
    /// `order_by` controls both the SQL `ORDER BY` and the cursor encoding.
    /// `kinds` filters the result to only the specified resource types.
    pub async fn list_resources_paged_with_perms(
        &self,
        parent_id: &str,
        caller: Subject,
        opts: ListResourcesOptions<'_>,
    ) -> Result<(Vec<FolderResourceRow>, Option<String>), DomainError> {
        // R1: a share mount lists its target (authorised against the caller below).
        let redirected = self
            .resolve_share_mount(caller, parent_id)
            .await?
            .map(|m| m.target_id.to_string());
        let parent_id: &str = redirected.as_deref().unwrap_or(parent_id);

        // 1. AuthZ — same check as list_folders_with_perms
        self.authz
            .require(caller, Permission::Read, Self::folder_resource(parent_id)?)
            .await?;

        let pid =
            Uuid::parse_str(parent_id).map_err(|_| DomainError::not_found("Folder", parent_id))?;

        let ListResourcesOptions {
            limit,
            cursor,
            order_by,
            kinds,
            reverse,
        } = opts;

        // 2. Fetch limit+1 rows so we can detect has_next
        let mut rows = self
            .folder_storage
            .list_resources_paged(
                pid,
                caller,
                limit + 1,
                cursor.as_ref(),
                order_by,
                kinds,
                reverse,
                self.share_mounts
                    .as_ref()
                    .is_some_and(|m| m.links_enabled()),
            )
            .await?;

        // 3. Detect has_next, build encoded next cursor
        let next_cursor = if rows.len() > limit {
            let last = &rows[limit - 1];
            let c = build_folder_resource_cursor(last, order_by, reverse);
            rows.truncate(limit);
            Some(c.encode())
        } else {
            None
        };

        Ok((rows, next_cursor))
    }

    /// List one directory inside an external mount (the mount root when
    /// `node_id` is empty, or a nested virtual folder otherwise).
    ///
    /// Authorization collapses onto the mount-root folder: a caller who may
    /// `Read` the mount root may browse everything inside it. The provider
    /// reads the live backend; entries are sorted in memory and paginated with
    /// a name-keyset cursor (directories are bounded, see provider cap).
    ///
    /// Returns the page of raw [`MountEntry`]s plus an encoded next cursor; the
    /// handler maps each entry to a `FolderResourceItemDto` with a synthetic
    /// `ext:` id.
    pub async fn list_mount_dir_with_perms(
        &self,
        cfg: &MountConfig,
        node_id: &NodeId,
        caller_id: Uuid,
        opts: ListResourcesOptions<'_>,
    ) -> Result<(Vec<MountEntry>, Option<String>), DomainError> {
        // AuthZ — everything in the mount is gated by the mount-root folder.
        self.authz
            .require(
                Subject::User(caller_id),
                Permission::Read,
                Resource::Folder(cfg.mount_id),
            )
            .await?;

        let entries = cfg.provider.list_dir(node_id).await?;
        let cursor_name = opts.cursor.as_ref().and_then(|c| c.sort_str.as_deref());
        Ok(paginate_mount_entries(
            entries,
            opts.kinds,
            opts.order_by,
            opts.reverse,
            opts.limit,
            cursor_name,
        ))
    }

    /// Compare a batch of incoming relative file paths against the existing
    /// subtree under `folder_id`.
    ///
    /// - Enforces `Permission::Create` on `folder_id` in the service layer.
    /// - Returns `supported: false` for external mounts (`ext:` / mount root).
    /// - Resolves existing folders, existing live files (with `content_hash`,
    ///   `size`, `modified_at`, `can_update`), and file↔folder kind mismatches.
    pub async fn upload_preflight_with_perms(
        &self,
        folder_id: &str,
        caller_id: Uuid,
        request: UploadPreflightRequest,
    ) -> Result<UploadPreflightResponse, DomainError> {
        use std::collections::{HashMap, HashSet};

        if request.paths.len() > MAX_PREFLIGHT_PATHS {
            return Err(DomainError::validation_error(format!(
                "Too many paths in preflight request ({}; maximum {MAX_PREFLIGHT_PATHS})",
                request.paths.len()
            )));
        }

        let mut parsed_files: Vec<(String, String, String)> =
            Vec::with_capacity(request.paths.len());
        let mut seen_files: HashSet<String> = HashSet::new();
        let mut relative_dirs_set: HashSet<String> = HashSet::new();
        let mut relative_dirs: Vec<String> = Vec::new();

        for raw in &request.paths {
            let segs = normalize_and_validate_preflight_path(raw)?;
            let rel_file = segs.join("/");
            if !seen_files.insert(rel_file.clone()) {
                continue;
            }
            for depth in 1..segs.len() {
                let rel_dir = segs[..depth].join("/");
                if relative_dirs_set.insert(rel_dir.clone()) {
                    relative_dirs.push(rel_dir);
                }
            }
            let file_name = segs.last().cloned().unwrap_or_default();
            let parent_rel = if segs.len() > 1 {
                segs[..segs.len() - 1].join("/")
            } else {
                String::new()
            };
            parsed_files.push((rel_file, parent_rel, file_name));
        }

        // AuthZ: caller must hold Create permission on the destination folder.
        let resource = self
            .mount_router
            .folder_authz_resource(folder_id)
            .ok_or_else(|| DomainError::not_found("Folder", folder_id))?;
        self.authz
            .require(Subject::User(caller_id), Permission::Create, resource)
            .await?;

        // External mounts have no PostgreSQL ltree / BLAKE3 index: signal
        // unsupported cleanly so the SPA takes its fallback path.
        if matches!(
            self.mount_router.classify(folder_id),
            ResolvedId::MountRoot { .. } | ResolvedId::MountChild { .. }
        ) {
            return Ok(UploadPreflightResponse {
                supported: false,
                existing_folders: Vec::new(),
                existing_files: Vec::new(),
                kind_conflicts: Vec::new(),
            });
        }

        if parsed_files.is_empty() {
            return Ok(UploadPreflightResponse {
                supported: true,
                existing_folders: Vec::new(),
                existing_files: Vec::new(),
                kind_conflicts: Vec::new(),
            });
        }

        let root_uuid =
            Uuid::parse_str(folder_id).map_err(|_| DomainError::not_found("Folder", folder_id))?;
        let file_pairs: Vec<(String, String)> = parsed_files
            .iter()
            .map(|(_, parent_rel, file_name)| (parent_rel.clone(), file_name.clone()))
            .collect();

        let rows = self
            .folder_storage
            .preflight_lookup_subtree(root_uuid, &relative_dirs, &file_pairs)
            .await?;

        let folder_id_by_full_path: HashMap<&str, Uuid> = rows
            .folders
            .iter()
            .map(|f| (f.path.as_str(), f.id))
            .collect();

        let full_path_for = |rel: &str| -> String {
            if rel.is_empty() {
                rows.root_path.clone()
            } else if rows.root_path.is_empty() || rows.root_path == "/" {
                rel.to_string()
            } else {
                format!("{}/{rel}", rows.root_path)
            }
        };

        let mut existing_folders = Vec::new();
        for rel_dir in &relative_dirs {
            let full = full_path_for(rel_dir);
            if let Some(&id) = folder_id_by_full_path.get(full.as_str()) {
                existing_folders.push(PreflightExistingFolderDto {
                    relative_path: rel_dir.clone(),
                    id: id.to_string(),
                });
            }
        }

        let file_by_parent_name: HashMap<(Uuid, &str), &_> = rows
            .files
            .iter()
            .map(|f| ((f.folder_id, f.name.as_str()), f))
            .collect();

        let folder_id_for_rel_parent = |parent_rel: &str| -> Option<Uuid> {
            if parent_rel.is_empty() {
                Some(root_uuid)
            } else {
                let full = full_path_for(parent_rel);
                folder_id_by_full_path.get(full.as_str()).copied()
            }
        };

        let mut kind_conflicts = Vec::new();
        // 1. Incoming directories colliding with existing files.
        for rel_dir in &relative_dirs {
            let (parent_rel, dir_name) = match rel_dir.rsplit_once('/') {
                Some((p, n)) => (p, n),
                None => ("", rel_dir.as_str()),
            };
            if let Some(pid) = folder_id_for_rel_parent(parent_rel)
                && let Some(existing_file) = file_by_parent_name.get(&(pid, dir_name))
            {
                kind_conflicts.push(PreflightKindConflictDto {
                    relative_path: rel_dir.clone(),
                    existing_kind: ItemKind::File,
                    existing_id: existing_file.id.to_string(),
                });
            }
        }

        // 2. Incoming files colliding with existing folders OR existing files.
        let mut matched_files = Vec::new();
        for (rel_file, parent_rel, file_name) in &parsed_files {
            let full_file = full_path_for(rel_file);
            if let Some(&existing_folder_id) = folder_id_by_full_path.get(full_file.as_str()) {
                kind_conflicts.push(PreflightKindConflictDto {
                    relative_path: rel_file.clone(),
                    existing_kind: ItemKind::Folder,
                    existing_id: existing_folder_id.to_string(),
                });
                continue;
            }
            if let Some(pid) = folder_id_for_rel_parent(parent_rel)
                && let Some(&row) = file_by_parent_name.get(&(pid, file_name.as_str()))
            {
                matched_files.push((rel_file, row));
            }
        }

        let mut existing_files = Vec::with_capacity(matched_files.len());
        if !matched_files.is_empty() {
            // Evaluate folder-level Update once to avoid N+1 AuthZ checks on
            // standard Editor/Owner folders; fall back per-file for
            // Contributor roles or file-specific grants.
            let root_can_update = self
                .authz
                .check(
                    Subject::User(caller_id),
                    Permission::Update,
                    Resource::Folder(root_uuid),
                )
                .await?;

            for (rel_file, row) in matched_files {
                let can_update = if root_can_update {
                    true
                } else {
                    self.authz
                        .check(
                            Subject::User(caller_id),
                            Permission::Update,
                            Resource::File(row.id),
                        )
                        .await?
                };
                existing_files.push(PreflightExistingFileDto {
                    relative_path: rel_file.clone(),
                    id: row.id.to_string(),
                    folder_id: row.folder_id.to_string(),
                    name: row.name.clone(),
                    size: row.size.max(0) as u64,
                    modified_at: epoch_to_datetime(row.modified_at.max(0) as u64),
                    content_hash: row.blob_hash.clone(),
                    can_update,
                });
            }
        }

        Ok(UploadPreflightResponse {
            supported: true,
            existing_folders,
            existing_files,
            kind_conflicts,
        })
    }
}

/// Validate and NFC-normalize one incoming relative path from
/// [`UploadPreflightRequest`]. Rejects absolute paths, backslashes, empty
/// segments (`//`), traversal segments (`.` / `..`), null bytes, and excessive
/// depth or byte length.
pub fn normalize_and_validate_preflight_path(raw: &str) -> Result<Vec<String>, DomainError> {
    if raw.is_empty() {
        return Err(DomainError::validation_error(
            "Preflight path must not be empty",
        ));
    }
    if raw.len() > MAX_PREFLIGHT_PATH_LEN {
        return Err(DomainError::validation_error(format!(
            "Preflight path exceeds {MAX_PREFLIGHT_PATH_LEN} bytes"
        )));
    }
    if raw.starts_with('/') || raw.ends_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(DomainError::validation_error(format!(
            "Invalid preflight relative path '{raw}'"
        )));
    }

    let mut segments = Vec::new();
    for seg in raw.split('/') {
        if let Err(reason) = validate_storage_name(seg) {
            return Err(DomainError::validation_error(format!(
                "Invalid path segment '{seg}': {reason}"
            )));
        }
        segments.push(normalize_storage_name(seg));
        if segments.len() > MAX_PREFLIGHT_DEPTH {
            return Err(DomainError::validation_error(format!(
                "Preflight path exceeds maximum depth of {MAX_PREFLIGHT_DEPTH}"
            )));
        }
    }
    Ok(segments)
}

/// Filter, sort, and page a directory's worth of mount entries, returning the
/// page plus an encoded next cursor. Pure (no I/O / authz) so it can be tested
/// exhaustively.
///
/// The cursor is a **name keyset**: names are unique within a directory, so the
/// last emitted name is a stable resume key under any sort dimension. Resume is
/// best-effort — if the cursor's entry was deleted out-of-band the page restarts
/// from the top (documented; avoids an infinite loop).
fn paginate_mount_entries(
    mut entries: Vec<MountEntry>,
    kinds: Option<&[ResourceKind]>,
    order_by: FolderOrderBy,
    reverse: bool,
    limit: usize,
    cursor_name: Option<&str>,
) -> (Vec<MountEntry>, Option<String>) {
    if let Some(kinds) = kinds {
        let want_files = kinds.contains(&ResourceKind::File);
        let want_folders = kinds.contains(&ResourceKind::Folder);
        entries.retain(|e| if e.is_dir { want_folders } else { want_files });
    }

    sort_mount_entries(&mut entries, order_by, reverse);

    let start = match cursor_name {
        Some(name) => entries
            .iter()
            .position(|e| name.eq_ignore_ascii_case(&e.name))
            .map(|i| i + 1)
            .unwrap_or(0),
        None => 0,
    };

    let has_more = entries.len() > start + limit;
    let page: Vec<MountEntry> = entries.into_iter().skip(start).take(limit).collect();

    let next_cursor = if has_more {
        page.last().map(|last| {
            FolderResourceCursor {
                order_by: order_by.to_owned(),
                resource_id: Uuid::nil(),
                sort_str: Some(last.name.clone()),
                sort_int: None,
                sort_ts: None,
                reverse,
            }
            .encode()
        })
    } else {
        None
    };

    (page, next_cursor)
}

/// Sort mount entries in place. Folders sort before files for the `name`/`type`
/// dimensions; otherwise by the requested key with name as the tie-breaker.
/// `reverse` flips the final order.
fn sort_mount_entries(entries: &mut [MountEntry], order_by: FolderOrderBy, reverse: bool) {
    use std::cmp::Ordering;
    let name_key = |e: &MountEntry| e.name.to_lowercase();
    entries.sort_by(|a, b| {
        let primary = match order_by {
            FolderOrderBy::ModifiedAt => a.modified_at.cmp(&b.modified_at),
            FolderOrderBy::CreatedAt => a.created_at.cmp(&b.created_at),
            FolderOrderBy::Size => a.size.cmp(&b.size),
            // `name` and `type` both mean folders first, then by name —
            // an external mount exposes no category to order by, so the
            // two collapse here. Spelled out rather than left as `_` so a
            // new axis is a compile error that must decide what a mount
            // listing should do with it.
            FolderOrderBy::Name | FolderOrderBy::Type => b.is_dir.cmp(&a.is_dir),
        };
        let ord = primary.then_with(|| name_key(a).cmp(&name_key(b)));
        if ord == Ordering::Equal {
            Ordering::Equal
        } else if reverse {
            ord.reverse()
        } else {
            ord
        }
    });
}

/// Build the next-page cursor from the last row of the current page.
/// `reverse` is stored in the cursor so subsequent pages use the same order.
fn build_folder_resource_cursor(
    row: &FolderResourceRow,
    order_by: FolderOrderBy,
    reverse: bool,
) -> FolderResourceCursor {
    // §7: exhaustive on `FolderOrderBy`, no catch-all. The `_` arm this
    // replaced doubled as the `name` default AND the unknown-axis case, so
    // an invalid axis minted a name cursor whose sort_int held
    // `folder_first` while the repository ordered by something else — the
    // keyset/ORDER BY mismatch §2 fixed on this very endpoint.
    //
    // Only the three sort-field slots vary; the axis is just the (Copy)
    // parameter, where each arm used to re-spell it as a literal that
    // could drift from the arm matching it.
    let (sort_str, sort_int, sort_ts) = match order_by {
        // sort_int = folder_first (0 = folder, 1 = file)
        FolderOrderBy::Name => (
            Some(row.sort_str.clone()),
            Some(i64::from(row.folder_first)),
            None,
        ),
        FolderOrderBy::Type => (Some(row.sort_str.clone()), Some(row.type_order), None),
        FolderOrderBy::ModifiedAt => (None, None, Some(row.modified_at)),
        FolderOrderBy::CreatedAt => (None, None, Some(row.created_at)),
        FolderOrderBy::Size => (None, Some(row.size), None),
    };
    FolderResourceCursor {
        order_by,
        resource_id: row.id,
        sort_str,
        sort_int,
        sort_ts,
        reverse,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PersonalDriveLifecycleHook
//
// Owns home-folder provisioning policy. Replaces:
//   - the 4 eager `create_personal_folder` calls in AuthApplicationService
//     (register / setup_create_admin / admin_create_user / OIDC JIT)
//   - the self-heal at `list_folders_with_perms` when no root folders exist
//
// Lives in this file (not under a centralised `lifecycle/` directory)
// because the folder service owns home-folder policy — see the
// "owner-located convention" note in
// `docs/architecture/user-lifecycle.md`.
// ─────────────────────────────────────────────────────────────────────────────

use async_trait::async_trait;

use crate::application::ports::user_lifecycle::{DeletionMode, LogoutReason, UserLifecycleHook};
use crate::domain::entities::user::User;

/// Lifecycle hook: provisions a user's default Personal drive at first
/// login (replaces the legacy `My Folder - <username>` wrapper as of D0).
///
/// Two writes happen on first provisioning:
///   1. A row in `storage.drives` with `kind='personal'`,
///      `default_for_user=<uid>`, and the user's quota carried over from
///      `auth.users.storage_quota_bytes`.
///   2. An Owner role grant in `storage.role_grants` so the user can
///      read/write/manage their own drive (the engine's owner short-
///      circuit applies to folders/files but not drives — see
///      `pg_acl_engine::check_inner` D0-6 rewrite).
///
/// Both writes are idempotent: `find_default_for_user` short-circuits
/// when the drive already exists; `set_role` is an UPSERT that no-ops
/// when the Owner row is already present.
pub struct PersonalDriveLifecycleHook {
    drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
    // The `AuthorizationEngine` trait isn't `dyn`-compatible (native
    // async-fn-in-trait methods are not object-safe), so we hold the
    // concrete engine. This matches the convention already used by
    // `AppState.authorization`. Only the idempotent-rerun path uses it
    // now; the create path goes through the repo's atomic CTE which
    // writes the role_grant inline.
    authorization: Arc<crate::infrastructure::services::pg_acl_engine::PgAclEngine>,
}

impl PersonalDriveLifecycleHook {
    pub fn new(
        drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
        authorization: Arc<crate::infrastructure::services::pg_acl_engine::PgAclEngine>,
    ) -> Self {
        Self {
            drive_repo,
            authorization,
        }
    }

    /// Idempotent provisioning shared by `on_user_created` and
    /// `on_user_login`. External users are skipped per tip #2 in the
    /// trait docstring — they have no resources of their own, only
    /// grants on other users' resources.
    async fn provision_if_needed(&self, user: &User) -> Result<(), DomainError> {
        use crate::domain::repositories::drive_repository::DriveRepositoryError;
        use crate::domain::services::authorization::{Resource, Role, Subject};

        if user.is_external() {
            return Ok(());
        }

        // Idempotent shortcut: if the user already has a default drive,
        // the atomic CTE already ran on a prior turn. The CTE writes
        // the Owner role_grant inline, so there's nothing to repair —
        // but we still re-emit the grant via `set_role` (UPSERT-safe)
        // to cover the historical case where a pre-CTE provisioning
        // path partially completed (drive created, grant missing).
        match self.drive_repo.find_default_for_user(user.id()).await {
            Ok(drive_with_name) => {
                self.authorization
                    .set_role(
                        user.id(),
                        Subject::User(user.id()),
                        Role::Owner,
                        Resource::Drive(drive_with_name.drive.id),
                        None,
                    )
                    .await
                    .map(|_grant| ())?;
                return Ok(());
            }
            Err(DriveRepositoryError::NotFound(_)) => { /* fall through to create */ }
            Err(e) => {
                return Err(DomainError::internal_error(
                    "PersonalDriveHook",
                    format!("find_default lookup: {e}"),
                ));
            }
        }

        // One atomic CTE — drive row + root folder ("Personal",
        // parent_id=NULL, drive_id pinned) + drives.root_folder_id
        // wire-up + Owner role_grant. Single SQL statement, atomic
        // against server crash mid-sequence (docs/plan/drive.md §3).
        //
        // `quota_bytes = None` (NULL in the DB) is the invariant for
        // every personal drive per plan §7: the cap for a user's
        // personal storage lives on `auth.users.storage_quota_bytes`
        // (the user envelope), not on the drive row. Passing
        // `Some(user.storage_quota_bytes())` here previously baked
        // the user quota into `drives.quota_bytes` and — combined
        // with the "0 = unlimited" convention on the user check but
        // "0 = literal zero" convention on the drive check — turned
        // "unlimited user" into "0-byte drive" (see #595). The
        // migration `20260916000000_null_personal_drive_quota.sql`
        // heals existing rows and adds a CHECK constraint pinning
        // this invariant at the schema layer.
        let drive_with_name = self
            .drive_repo
            .create_personal_drive_atomic(user.id(), None)
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "PersonalDriveHook",
                    format!("create_personal_drive_atomic: {e}"),
                )
            })?;

        tracing::info!(
            target: "user_lifecycle",
            hook = "personal_drive",
            user_id = %user.id(),
            drive_id = %drive_with_name.drive.id,
            root_folder_id = %drive_with_name.drive.root_folder_id,
            "Default personal drive + root folder + owner grant provisioned (atomic CTE)"
        );
        Ok(())
    }
}

#[async_trait]
impl UserLifecycleHook for PersonalDriveLifecycleHook {
    fn name(&self) -> &'static str {
        "personal_drive"
    }

    async fn on_user_created(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    /// Login is the safety net — if `on_user_created` failed at any
    /// earlier point (or the user was created in a flow that pre-dated
    /// this hook), provisioning happens here on next login.
    async fn on_user_login(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    /// External → internal upgrade. `on_user_created` fired at signup
    /// with `is_external=true` and short-circuited in
    /// `provision_if_needed`. The user is now internal — same helper
    /// runs, but this time the `is_external` guard passes through and
    /// the atomic CTE creates their default drive + root folder +
    /// owner grant. Idempotent by construction: a rerun after a partial
    /// failure hits the `find_default_for_user` short-circuit.
    async fn on_upgraded_to_internal(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    async fn on_user_logout(&self, _user: &User, _reason: LogoutReason) -> Result<(), DomainError> {
        // Drives don't react to logout. Explicit no-op per the
        // "no defaults" convention.
        Ok(())
    }

    async fn on_user_deleted(
        &self,
        user: &User,
        mode: DeletionMode,
        _tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), DomainError> {
        // `storage.drives.default_for_user` has ON DELETE CASCADE
        // referencing `auth.users(id)`, and `storage.folders.drive_id`
        // / `storage.files.drive_id` both have ON DELETE CASCADE on
        // `storage.drives(id)` (M3). So a user delete cascades:
        // user → drive → folders → files in one transaction.
        //
        // The hook emits a per-mode tracing event so audit can tell
        // AdminDelete (currently recoverable only via DB-level rollback
        // before commit) from GdprPurge (no sweeper exists yet — the
        // variant is reserved for a future PR that adds retention).
        tracing::info!(
            target: "user_lifecycle",
            hook = "personal_drive",
            user_id = %user.id(),
            mode = ?mode,
            "Personal drive (and tree) will be removed via FK CASCADE on user delete"
        );
        Ok(())
    }
}

#[cfg(test)]
mod mount_listing_tests {
    use super::{paginate_mount_entries, sort_mount_entries};
    use crate::application::dtos::cursor::PageCursor;
    use crate::application::dtos::folder_dto::{FolderOrderBy, FolderResourceCursor};
    use crate::application::ports::external_mount_ports::MountEntry;
    use crate::domain::services::authorization::ResourceKind;
    use crate::domain::services::external_mount_id::NodeId;

    fn entry(name: &str, is_dir: bool, size: u64, modified: u64) -> MountEntry {
        MountEntry {
            name: name.to_string(),
            node_id: NodeId(name.to_string()),
            is_dir,
            size,
            modified_at: modified,
            created_at: modified,
        }
    }

    fn names(entries: &[MountEntry]) -> Vec<String> {
        entries.iter().map(|e| e.name.clone()).collect()
    }

    #[test]
    fn sorts_folders_first_then_name_case_insensitive() {
        let mut e = vec![
            entry("Banana.txt", false, 1, 1),
            entry("apple", true, 0, 1),
            entry("Cherry", true, 0, 1),
            entry("almond.txt", false, 1, 1),
        ];
        sort_mount_entries(&mut e, FolderOrderBy::Name, false);
        assert_eq!(names(&e), ["apple", "Cherry", "almond.txt", "Banana.txt"]);
    }

    #[test]
    fn reverse_flips_order() {
        let mut e = vec![
            entry("a", false, 1, 1),
            entry("b", false, 1, 1),
            entry("d", true, 0, 1),
        ];
        sort_mount_entries(&mut e, FolderOrderBy::Name, true);
        // folders-first then name, reversed.
        assert_eq!(names(&e), ["b", "a", "d"]);
    }

    #[test]
    fn sorts_by_size_modified_created() {
        let mut by_size = vec![
            entry("big", false, 100, 1),
            entry("small", false, 1, 1),
            entry("mid", false, 50, 1),
        ];
        sort_mount_entries(&mut by_size, FolderOrderBy::Size, false);
        assert_eq!(names(&by_size), ["small", "mid", "big"]);

        let mut by_mtime = vec![
            entry("new", false, 1, 300),
            entry("old", false, 1, 100),
            entry("mid", false, 1, 200),
        ];
        sort_mount_entries(&mut by_mtime, FolderOrderBy::ModifiedAt, false);
        assert_eq!(names(&by_mtime), ["old", "mid", "new"]);

        let mut by_ctime = vec![entry("z", false, 1, 9), entry("a", false, 1, 5)];
        sort_mount_entries(&mut by_ctime, FolderOrderBy::CreatedAt, false);
        assert_eq!(names(&by_ctime), ["a", "z"]);
    }

    #[test]
    fn filters_by_kind() {
        let make = || vec![entry("dir", true, 0, 1), entry("file.txt", false, 1, 1)];
        let (files_only, _) = paginate_mount_entries(
            make(),
            Some(&[ResourceKind::File]),
            FolderOrderBy::Name,
            false,
            50,
            None,
        );
        assert_eq!(names(&files_only), ["file.txt"]);

        let (folders_only, _) = paginate_mount_entries(
            make(),
            Some(&[ResourceKind::Folder]),
            FolderOrderBy::Name,
            false,
            50,
            None,
        );
        assert_eq!(names(&folders_only), ["dir"]);

        let (both, _) = paginate_mount_entries(
            make(),
            Some(&[ResourceKind::File, ResourceKind::Folder]),
            FolderOrderBy::Name,
            false,
            50,
            None,
        );
        assert_eq!(both.len(), 2);
    }

    #[test]
    fn paginates_with_name_keyset_cursor() {
        let all = || {
            vec![
                entry("a", false, 1, 1),
                entry("b", false, 1, 1),
                entry("c", false, 1, 1),
                entry("d", false, 1, 1),
                entry("e", false, 1, 1),
            ]
        };

        // Page 1: limit 2 → [a, b], cursor present.
        let (p1, c1) = paginate_mount_entries(all(), None, FolderOrderBy::Name, false, 2, None);
        assert_eq!(names(&p1), ["a", "b"]);
        let c1 = c1.expect("cursor after first page");
        let decoded = FolderResourceCursor::decode(&c1).expect("decodes");
        assert_eq!(decoded.sort_str.as_deref(), Some("b"));
        assert!(!decoded.reverse);

        // Page 2: resume after "b" → [c, d], cursor present.
        let (p2, c2) =
            paginate_mount_entries(all(), None, FolderOrderBy::Name, false, 2, Some("b"));
        assert_eq!(names(&p2), ["c", "d"]);
        assert!(c2.is_some());

        // Page 3: resume after "d" → [e], no further cursor.
        let (p3, c3) =
            paginate_mount_entries(all(), None, FolderOrderBy::Name, false, 2, Some("d"));
        assert_eq!(names(&p3), ["e"]);
        assert!(c3.is_none());
    }

    #[test]
    fn no_cursor_when_page_is_last() {
        let e = vec![entry("a", false, 1, 1), entry("b", false, 1, 1)];
        let (page, cursor) = paginate_mount_entries(e, None, FolderOrderBy::Name, false, 50, None);
        assert_eq!(page.len(), 2);
        assert!(cursor.is_none());
    }

    #[test]
    fn deleted_cursor_entry_restarts_best_effort() {
        // Cursor names "zzz" which is not present → start from the top.
        let e = vec![entry("a", false, 1, 1), entry("b", false, 1, 1)];
        let (page, _) =
            paginate_mount_entries(e, None, FolderOrderBy::Name, false, 50, Some("zzz"));
        assert_eq!(names(&page), ["a", "b"]);
    }

    #[test]
    fn empty_directory_yields_empty_page() {
        let (page, cursor) =
            paginate_mount_entries(vec![], None, FolderOrderBy::Name, false, 50, None);
        assert!(page.is_empty());
        assert!(cursor.is_none());
    }

    #[test]
    fn limit_larger_than_len_returns_all_without_cursor() {
        let e = vec![entry("a", false, 1, 1), entry("b", false, 1, 1)];
        let (page, cursor) = paginate_mount_entries(e, None, FolderOrderBy::Name, false, 100, None);
        assert_eq!(page.len(), 2);
        assert!(cursor.is_none());
    }

    #[test]
    fn kind_filter_excluding_all_yields_empty() {
        let e = vec![entry("only_dir", true, 0, 1)];
        let (page, cursor) = paginate_mount_entries(
            e,
            Some(&[ResourceKind::File]),
            FolderOrderBy::Name,
            false,
            50,
            None,
        );
        assert!(page.is_empty());
        assert!(cursor.is_none());
    }

    #[test]
    fn cursor_preserves_reverse_flag() {
        let e = vec![
            entry("a", false, 1, 1),
            entry("b", false, 1, 1),
            entry("c", false, 1, 1),
        ];
        let (_p, c) = paginate_mount_entries(e, None, FolderOrderBy::Name, true, 1, None);
        let decoded = FolderResourceCursor::decode(&c.unwrap()).unwrap();
        assert!(decoded.reverse);
        assert_eq!(decoded.order_by, FolderOrderBy::Name);
    }
}

#[cfg(all(test, feature = "integration_tests"))]
mod mount_authz_integration {
    use super::*;
    use crate::application::dtos::folder_dto::{FolderOrderBy, ListResourcesOptions};
    use crate::application::services::external_mount_router::{MountRouter, ResolvedId};
    use crate::application::services::file_retrieval_service::FileRetrievalService;
    use crate::application::services::mount_registry::MountRegistry;
    use crate::domain::repositories::drive_repository::DriveRepository;
    use crate::domain::repositories::folder_repository::FolderRepository;
    use crate::domain::services::authorization::Subject;
    use crate::domain::services::external_mount_id::{NodeId, encode_child_id};
    use crate::infrastructure::repositories::pg::{
        DrivePgRepository, ExternalMountPgRepository, FileBlobReadRepository,
        SubjectGroupPgRepository,
    };
    use crate::infrastructure::services::mount_provider_factory::DefaultMountProviderFactory;
    use crate::mount_it_support::{
        Provisioned, fresh_db, insert_mount, make_user, provision_folder,
    };
    use std::sync::Arc;

    fn opts<'a>() -> ListResourcesOptions<'a> {
        ListResourcesOptions {
            limit: 50,
            cursor: None,
            order_by: FolderOrderBy::Name,
            kinds: None,
            reverse: false,
        }
    }

    /// Build a real PgAclEngine over the live pool. The folder-ancestry cascade
    /// uses the engine's own pool; the file repo is a stub (not exercised by
    /// folder checks).
    fn acl(pool: &Arc<sqlx::PgPool>) -> Arc<PgAclEngine> {
        Arc::new(PgAclEngine::new(
            pool.clone(),
            Arc::new(FolderDbRepository::new(pool.clone())),
            Arc::new(FileBlobReadRepository::new_stub()),
            Arc::new(SubjectGroupPgRepository::new(pool.clone())),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
    }

    /// Provision a mount over `host`, build a wired FolderService, and return
    /// `(folder_service, mount_root_uuid_string, owner_id)`.
    async fn wire_mount(
        pool: &Arc<sqlx::PgPool>,
        host: &std::path::Path,
    ) -> (FolderService, String, Uuid) {
        let p = provision_folder(pool, "owner", "Media").await;
        insert_mount(pool, &p, host.to_str().unwrap()).await;
        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let router = Arc::new(MountRouter::new(registry));
        let fs = FolderService::new(
            Arc::new(FolderDbRepository::new(pool.clone())),
            acl(pool),
            Arc::new(
                crate::application::services::file_lifecycle_service::FileLifecycleService::new(),
            ),
            router,
        );
        (fs, p.mount_folder_id.to_string(), p.owner_id)
    }

    /// P2 write path: owner can mkdir/rename/delete inside a mount (reflected on
    /// the host fs); a stranger is denied; the mount root cannot be renamed.
    #[tokio::test]
    async fn owner_mkdir_rename_delete_on_mount() {
        use crate::application::dtos::folder_dto::{CreateFolderDto, RenameFolderDto};
        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        let (fs, mount_id, owner) = wire_mount(&pool, host.path()).await;

        // mkdir under the mount root.
        let created = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "docs".into(),
                    parent_id: Some(mount_id.clone()),
                    on_conflict: Default::default(),
                },
                owner,
            )
            .await
            .expect("owner may mkdir");
        assert!(host.path().join("docs").is_dir());
        assert!(created.id.starts_with("ext:"));
        assert_eq!(created.parent_id.as_deref(), Some(mount_id.as_str()));

        // Stranger may NOT mkdir.
        let stranger = make_user(&pool, "stranger").await;
        let denied = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "evil".into(),
                    parent_id: Some(mount_id.clone()),
                    on_conflict: Default::default(),
                },
                stranger,
            )
            .await;
        assert!(denied.is_err());
        assert!(!host.path().join("evil").exists());

        // rename the created dir.
        let renamed = fs
            .rename_folder_with_perms(
                &created.id,
                RenameFolderDto {
                    name: "papers".into(),
                },
                owner,
            )
            .await
            .expect("owner may rename");
        assert!(host.path().join("papers").is_dir());
        assert!(!host.path().join("docs").exists());

        // The mount root itself cannot be renamed through this path.
        assert!(
            fs.rename_folder_with_perms(
                &mount_id,
                RenameFolderDto {
                    name: "nope".into()
                },
                owner
            )
            .await
            .is_err()
        );

        // delete (permanent — mounts have no trash).
        fs.delete_folder_with_perms(&renamed.id, owner)
            .await
            .expect("owner may delete");
        assert!(!host.path().join("papers").exists());
    }

    /// P2: file rename/delete and streaming upload on a mount, with authz.
    #[tokio::test]
    async fn file_rename_delete_and_upload_on_mount() {
        use crate::application::ports::external_mount_ports::MountByteStream;
        use crate::application::ports::file_ports::FileManagementUseCase;
        use crate::application::services::external_upload_service::ExternalUploadService;
        use crate::application::services::file_management_service::FileManagementService;
        use crate::infrastructure::repositories::pg::FileBlobWriteRepository;
        use bytes::Bytes;
        use futures::stream;

        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("a.txt"), b"hello").unwrap();

        let p = provision_folder(&pool, "owner", "Media").await;
        insert_mount(&pool, &p, host.path().to_str().unwrap()).await;
        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let router = Arc::new(MountRouter::new(registry.clone()));
        let cfg = registry.get(&p.mount_folder_id).expect("registered");

        let mgmt = FileManagementService::with_trash(
            Arc::new(FileBlobWriteRepository::new_stub()),
            None,
            None,
            None,
            None,
            acl(&pool),
        )
        .with_mount_router(router.clone());

        let file_id = encode_child_id(p.mount_folder_id, "a.txt");

        // Owner renames the mount file.
        let renamed = mgmt
            .rename_file_with_perms(&file_id, p.owner_id, "b.txt")
            .await
            .expect("owner may rename");
        assert!(host.path().join("b.txt").exists());
        assert!(!host.path().join("a.txt").exists());
        assert_eq!(renamed.content_hash, "");

        // Stranger may not delete.
        let stranger = make_user(&pool, "stranger").await;
        assert!(
            mgmt.delete_file_with_perms(&renamed.id, stranger)
                .await
                .is_err()
        );
        assert!(host.path().join("b.txt").exists());

        // Owner deletes (permanent — no trash).
        mgmt.delete_file_with_perms(&renamed.id, p.owner_id)
            .await
            .expect("owner may delete");
        assert!(!host.path().join("b.txt").exists());

        // Streaming upload straight to the provider.
        let upload = ExternalUploadService::new(acl(&pool));
        let body: MountByteStream<'static> =
            Box::pin(stream::once(async { Ok(Bytes::from_static(b"uploaded")) }));
        let dto = upload
            .write_file(&cfg, &NodeId::default(), "new.txt", body, p.owner_id)
            .await
            .expect("owner may upload");
        assert_eq!(dto.size, 8);
        assert_eq!(
            std::fs::read(host.path().join("new.txt")).unwrap(),
            b"uploaded"
        );

        // Stranger upload denied.
        let body2: MountByteStream<'static> =
            Box::pin(stream::once(async { Ok(Bytes::from_static(b"x")) }));
        assert!(
            upload
                .write_file(&cfg, &NodeId::default(), "evil.txt", body2, stranger)
                .await
                .is_err()
        );
        assert!(!host.path().join("evil.txt").exists());
    }

    /// P3: the WebDAV/NextCloud-facing path + listing methods resolve mount
    /// paths and enumerate provider children (PROPFIND Depth:1), and content
    /// streams from the provider.
    #[tokio::test]
    async fn webdav_path_resolution_and_listing() {
        use crate::application::dtos::pagination::PaginationRequestDto;
        use crate::application::ports::file_ports::FileRetrievalUseCase;
        use crate::application::services::file_retrieval_service::FileRetrievalService;
        use futures::TryStreamExt;

        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::create_dir(host.path().join("sub")).unwrap();
        std::fs::write(host.path().join("a.txt"), b"top").unwrap();
        std::fs::write(host.path().join("sub/b.txt"), b"nested!").unwrap();

        let p = provision_folder(&pool, "owner", "Media").await;
        insert_mount(&pool, &p, host.path().to_str().unwrap()).await;
        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let router = Arc::new(MountRouter::new(registry));
        let folder_service = FolderService::new(
            Arc::new(FolderDbRepository::new(pool.clone())),
            acl(&pool),
            Arc::new(
                crate::application::services::file_lifecycle_service::FileLifecycleService::new(),
            ),
            router.clone(),
        );
        let retrieval = FileRetrievalService::new_with_authz_for_test(
            Arc::new(FileBlobReadRepository::new_stub()),
            acl(&pool),
        )
        .with_mount_router(router.clone());

        // The mount root's materialized path; descend into it.
        let root = folder_service
            .get_folder(&p.mount_folder_id.to_string())
            .await
            .unwrap();

        // get_folder_by_path resolves a mount subdirectory → synthetic ext: id.
        let sub = folder_service
            .get_folder_by_path(&format!("{}/sub", root.path), p.drive_id)
            .await
            .expect("resolve sub dir by path");
        assert!(sub.id.starts_with("ext:"));
        assert_eq!(sub.name, "sub");

        // get_file_by_path resolves a mount file.
        let file = retrieval
            .get_file_by_path(&format!("{}/a.txt", root.path), p.drive_id)
            .await
            .expect("resolve file by path");
        assert!(file.id.starts_with("ext:"));
        assert_eq!(file.size, 3);

        // PROPFIND Depth:1 folder loop: list subdirectories of the mount root.
        let dirs = folder_service
            .list_folders_paginated_with_perms(
                Some(&p.mount_folder_id.to_string()),
                p.owner_id,
                &PaginationRequestDto::default(),
            )
            .await
            .expect("list mount subdirs");
        assert_eq!(
            dirs.items
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["sub"]
        );

        // PROPFIND Depth:1 file loop: list files of the mount root.
        let files = retrieval
            .list_files_batch_with_perms(
                Some(&p.mount_folder_id.to_string()),
                p.owner_id,
                None,
                100,
            )
            .await
            .expect("list mount files");
        assert_eq!(
            files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["a.txt"]
        );

        // Content streams from the provider (WebDAV GET) — resolve the nested
        // file by path, then stream it by its ext: id.
        let nested = retrieval
            .get_file_by_path(&format!("{}/sub/b.txt", root.path), p.drive_id)
            .await
            .expect("nested file");
        let content: Vec<u8> = Box::into_pin(retrieval.get_file_stream(&nested.id).await.unwrap())
            .map_ok(|b| b.to_vec())
            .try_concat()
            .await
            .unwrap();
        assert_eq!(content, b"nested!");
    }

    /// P2: a move that would cross the mount boundary is forbidden.
    #[tokio::test]
    async fn cross_boundary_move_forbidden() {
        use crate::application::dtos::folder_dto::{CreateFolderDto, MoveFolderDto};
        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::create_dir(host.path().join("inside")).unwrap();
        let (fs, mount_id, owner) = wire_mount(&pool, host.path()).await;

        let child_id = encode_child_id(Uuid::parse_str(&mount_id).unwrap(), "inside");

        // Moving a mount child to the user's native root (parent_id = None) is
        // a cross-backend move → UnsupportedOperation.
        let err = fs
            .move_folder_with_perms(&child_id, MoveFolderDto { parent_id: None }, owner)
            .await
            .expect_err("cross-boundary move must be forbidden");
        assert_eq!(
            err.kind,
            crate::domain::errors::ErrorKind::UnsupportedOperation
        );

        // A native folder cannot be moved INTO the mount either.
        let native = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "n".into(),
                    parent_id: Some(mount_id.clone()),
                    on_conflict: Default::default(),
                },
                owner,
            )
            .await;
        // (n is created inside the mount; that's a normal mkdir, allowed.)
        assert!(native.is_ok());
    }

    /// Full read path: owner can list a mount's live contents; a stranger with
    /// no grant is denied. Exercises the REAL authorization cascade
    /// (`authz.require(Resource::Folder(mount_id))`) over ltree ancestry.
    #[tokio::test]
    async fn owner_lists_mount_contents_stranger_denied() {
        let (_c, pool) = fresh_db().await;

        // Real host directory the mount points at.
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(host.path().join("sub")).unwrap();

        let p = provision_folder(&pool, "owner", "Media").await;
        insert_mount(&pool, &p, host.path().to_str().unwrap()).await;

        // Build the registry from the DB (also exercises reload + provider build).
        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let router = Arc::new(MountRouter::new(registry.clone()));
        let folder_service = FolderService::new(
            Arc::new(FolderDbRepository::new(pool.clone())),
            acl(&pool),
            Arc::new(
                crate::application::services::file_lifecycle_service::FileLifecycleService::new(),
            ),
            router.clone(),
        );

        let cfg = registry.get(&p.mount_folder_id).expect("mount registered");

        // The mount root UUID classifies as a MountRoot.
        assert!(matches!(
            router.classify(&p.mount_folder_id.to_string()),
            ResolvedId::MountRoot { .. }
        ));

        // Owner lists the live directory contents.
        let (entries, _cursor) = folder_service
            .list_mount_dir_with_perms(&cfg, &NodeId::default(), p.owner_id, opts())
            .await
            .expect("owner may list");
        let mut names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["a.txt", "sub"]);

        // A stranger with no grant on the mount-root folder is denied
        // (NotFound — anti-enumeration).
        let stranger = make_user(&pool, "stranger").await;
        let err = folder_service
            .list_mount_dir_with_perms(&cfg, &NodeId::default(), stranger, opts())
            .await
            .expect_err("stranger must be denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
    }

    /// #792 regression pin: the keyset (batch) folder listing — the folder
    /// half of the WebDAV / NextCloud PROPFIND Depth:1 loop — must branch to
    /// the provider for mount directories exactly like the file half does.
    /// Before the fix it queried `storage.folders` for children of the mount
    /// root, found none, and Depth:1 listed files but no subdirectories.
    /// Covers the mount root, an `ext:` child, the `after_name` cursor and the
    /// stranger-denied path (NotFound — anti-enumeration).
    #[tokio::test]
    async fn batch_folder_listing_descends_into_mount() {
        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::create_dir(host.path().join("beta")).unwrap();
        std::fs::create_dir(host.path().join("Alpha")).unwrap();
        std::fs::create_dir(host.path().join("Alpha").join("nested")).unwrap();
        std::fs::write(host.path().join("file.txt"), b"not a folder").unwrap();
        let (fs, mount_id, owner) = wire_mount(&pool, host.path()).await;

        // Mount root: directories only, case-insensitive name order.
        let page = fs
            .list_folders_batch_with_perms(Some(&mount_id), owner, None, 50)
            .await
            .expect("owner may list");
        let names: Vec<_> = page.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "beta"]);
        assert!(
            page.iter()
                .all(|f| f.parent_id.as_deref() == Some(mount_id.as_str())),
            "children of the mount root point back at the root UUID"
        );

        // Keyset cursor resumes after the named entry.
        let rest = fs
            .list_folders_batch_with_perms(Some(&mount_id), owner, Some("Alpha"), 50)
            .await
            .expect("owner may page");
        let names: Vec<_> = rest.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["beta"]);

        // An `ext:` child directory lists ITS subdirectories (#794's PROPFIND
        // on a path below the root relies on this once the handler resolves it).
        let child_id = encode_child_id(Uuid::parse_str(&mount_id).unwrap(), "Alpha");
        let nested = fs
            .list_folders_batch_with_perms(Some(&child_id), owner, None, 50)
            .await
            .expect("owner may list child");
        let names: Vec<_> = nested.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["nested"]);

        // No grant on the mount root → denied, as NotFound.
        let stranger = make_user(&pool, "stranger").await;
        let err = fs
            .list_folders_batch_with_perms(Some(&mount_id), stranger, None, 50)
            .await
            .expect_err("stranger must be denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
    }

    /// #793 regression pin: the REST prechecks (`require_permission`) and
    /// `get_folder_with_perms` must accept `ext:` mount ids. Before the fix
    /// both parsed the id as a UUID and answered NotFound, so the SPA could
    /// open a mount root but not a single subfolder (or upload into one).
    #[tokio::test]
    async fn rest_prechecks_accept_mount_child_ids() {
        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::create_dir(host.path().join("sub")).unwrap();
        std::fs::write(host.path().join("sub").join("f.txt"), b"x").unwrap();
        let (fs, mount_id, owner) = wire_mount(&pool, host.path()).await;
        let mount_uuid = Uuid::parse_str(&mount_id).unwrap();
        let sub = encode_child_id(mount_uuid, "sub");

        // Precheck passes for the owner, on the root UUID and on the child.
        for id in [mount_id.as_str(), sub.as_str()] {
            let granted = fs
                .require_permission(&[Subject::User(owner)], Permission::Read, id)
                .await
                .expect("owner passes the precheck");
            assert_eq!(granted, Subject::User(owner));
        }

        // Folder metadata of a mount subdirectory comes from the provider.
        let dto = fs
            .get_folder_with_perms(&sub, Subject::User(owner))
            .await
            .expect("owner reads mount subfolder");
        assert_eq!(dto.name, "sub");
        assert_eq!(dto.id, sub);
        assert_eq!(dto.parent_id.as_deref(), Some(mount_id.as_str()));

        // A file id is not a folder.
        let file_as_folder = encode_child_id(mount_uuid, "sub/f.txt");
        let err = fs
            .get_folder_with_perms(&file_as_folder, Subject::User(owner))
            .await
            .expect_err("file is not a folder");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);

        // Stranger: denied on both paths, as NotFound.
        let stranger = make_user(&pool, "stranger").await;
        let err = fs
            .require_permission(&[Subject::User(stranger)], Permission::Read, &sub)
            .await
            .expect_err("stranger denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
        let err = fs
            .get_folder_with_perms(&sub, Subject::User(stranger))
            .await
            .expect_err("stranger denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);

        // Garbage ids still NotFound, never 500.
        let err = fs
            .require_permission(&[Subject::User(owner)], Permission::Read, "garbage")
            .await
            .expect_err("garbage id");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
    }

    /// A mount attached to a shared drive inherits that drive's grants rather
    /// than the identity of the administrator who configured the provider.
    #[tokio::test]
    async fn shared_drive_member_lists_mount_non_member_denied() {
        let (_c, pool) = fresh_db().await;
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("shared.txt"), b"shared").unwrap();

        let admin_id = make_user(&pool, "mount-admin").await;
        let member_id = make_user(&pool, "drive-member").await;
        let drive = DrivePgRepository::new(pool.clone())
            .create_shared_drive_atomic("Shared media", Subject::User(member_id), None, admin_id)
            .await
            .expect("create shared drive");
        let folder = FolderDbRepository::new(pool.clone())
            .create_folder(
                "Media".to_string(),
                Some(drive.drive.root_folder_id.to_string()),
                admin_id,
            )
            .await
            .expect("create mount root in shared drive");
        let mount_folder_id = Uuid::parse_str(folder.id()).expect("folder UUID");
        let provisioned = Provisioned {
            owner_id: admin_id,
            drive_id: drive.drive.id,
            mount_folder_id,
        };
        insert_mount(&pool, &provisioned, host.path().to_str().unwrap()).await;

        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let folder_service = FolderService::new(
            Arc::new(FolderDbRepository::new(pool.clone())),
            acl(&pool),
            Arc::new(
                crate::application::services::file_lifecycle_service::FileLifecycleService::new(),
            ),
            Arc::new(MountRouter::new(registry.clone())),
        );
        let cfg = registry.get(&mount_folder_id).expect("mount registered");

        let (entries, _) = folder_service
            .list_mount_dir_with_perms(&cfg, &NodeId::default(), member_id, opts())
            .await
            .expect("shared drive member may list mount");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "shared.txt");

        let non_member = make_user(&pool, "non-member").await;
        let err = folder_service
            .list_mount_dir_with_perms(&cfg, &NodeId::default(), non_member, opts())
            .await
            .expect_err("non-member must be denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
    }

    /// Download path authz: owner can stat/open a mount file; stranger denied.
    #[tokio::test]
    async fn owner_reads_mount_file_stranger_denied() {
        let (_c, pool) = fresh_db().await;

        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("doc.txt"), b"payload").unwrap();

        let p = provision_folder(&pool, "owner", "Media").await;
        insert_mount(&pool, &p, host.path().to_str().unwrap()).await;

        let registry = Arc::new(MountRegistry::empty());
        registry
            .reload(
                &ExternalMountPgRepository::new(pool.clone()),
                &DefaultMountProviderFactory::new(),
            )
            .await;
        let cfg = registry.get(&p.mount_folder_id).expect("registered");

        let retrieval = FileRetrievalService::new_with_authz_for_test(
            Arc::new(FileBlobReadRepository::new_stub()),
            acl(&pool),
        );

        let node = NodeId::from("doc.txt");

        // Owner: stat succeeds with the real size.
        let stat = retrieval
            .stat_mount_file_with_perms(&cfg, &node, p.owner_id)
            .await
            .expect("owner may stat");
        assert_eq!(stat.size, 7);
        assert!(!stat.is_dir);

        // Owner: open succeeds (smoke — stream is consumed elsewhere).
        assert!(
            retrieval
                .open_mount_file_with_perms(&cfg, &node, p.owner_id, None)
                .await
                .is_ok()
        );

        // The synthetic id for this file round-trips through the router.
        let ext_id = encode_child_id(p.mount_folder_id, "doc.txt");
        assert!(matches!(
            MountRouter::new(registry.clone()).classify(&ext_id),
            ResolvedId::MountChild { .. }
        ));

        // Stranger: denied.
        let stranger = make_user(&pool, "stranger").await;
        let err = retrieval
            .stat_mount_file_with_perms(&cfg, &node, stranger)
            .await
            .expect_err("stranger denied");
        assert_eq!(err.kind, crate::domain::errors::ErrorKind::NotFound);
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Integration test — verifies the folder-cascade hook fix lands `on_file_deleted`
// for every file the PG cascade reaps when a folder is permanently deleted.
//
// Background: `delete_folder_with_perms` issues a bulk SQL DELETE that the PG
// `ON DELETE CASCADE` fans out to descendant folders + files. Without
// service-layer enumeration, file-id-keyed lifecycle data (thumbnails keyed
// on `ext-{file_id}.jpg`, moka cache entries, future per-file metadata)
// silently leaks. See [[bug-folder-cascade-hooks-missing]] in agent memory.
//
// How to run:
//   bash tests/common/spawn-db.sh
//   cargo test --features integration_tests \
//       -p oxicloud --lib folder_service::cascade_hook_integration_tests
// ────────────────────────────────────────────────────────────────────────────
#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod cascade_hook_integration_tests {
    use super::*;
    use crate::application::ports::blob_storage_ports::BlobStorageBackend;
    use crate::application::ports::file_lifecycle::FileLifecycleHook;
    use crate::infrastructure::repositories::pg::SubjectGroupPgRepository;
    use crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository;
    use crate::infrastructure::services::blob_handler::BlobHandler;
    use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::Row;
    use sqlx::postgres::PgPoolOptions;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// Records every `on_file_deleted` call so the test can assert the
    /// exact set of file ids the cascade fired hooks for. Other lifecycle
    /// methods are no-ops — this fix only touches the deletion path.
    #[derive(Default)]
    struct RecordingHook {
        deleted: Mutex<Vec<String>>,
    }

    impl FileLifecycleHook for RecordingHook {
        fn on_file_created(
            &self,
            _file_id: &str,
            _blob_hash: &str,
            _content_type: &str,
            _is_new_blob: bool,
        ) {
        }
        fn on_file_copied(
            &self,
            _file_id: &str,
            _blob_hash: &str,
            _content_type: &str,
            _source_file_id: &str,
        ) {
        }
        fn on_file_updated(
            &self,
            _file_id: &str,
            _blob_hash: &str,
            _content_type: &str,
            _source: crate::application::ports::file_lifecycle::WriteSource,
        ) {
        }
        fn on_file_deleted(&self, file_id: &str) {
            self.deleted.lock().unwrap().push(file_id.to_string());
        }
    }

    async fn test_pool() -> Arc<sqlx::PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        Arc::new(pool)
    }

    /// Returns `(user_id, drive_id, drive_root_folder_id)` — same default
    /// Personal drive every internal user gets post-D0 (provisioned by
    /// `PersonalDriveLifecycleHook`).
    async fn seed_user(pool: &sqlx::PgPool) -> (Uuid, Uuid, Uuid) {
        sqlx::query(
            "SELECT u.id AS user_id, d.id AS drive_id, d.root_folder_id
               FROM auth.users u
               JOIN storage.drives d ON d.default_for_user = u.id
              LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .map(|r| {
            (
                r.get::<Uuid, _>("user_id"),
                r.get::<Uuid, _>("drive_id"),
                r.get::<Uuid, _>("root_folder_id"),
            )
        })
        .expect("auth.users + storage.drives must be seeded (init-test-schema.sh)")
    }

    /// Build a real `PgAclEngine` against the test pool so
    /// `delete_folder_with_perms` can actually evaluate Owner — the user
    /// from `seed_user` owns the default drive, so `Permission::Delete`
    /// on its descendants resolves through the Owner short-circuit.
    async fn build_authz(
        pool: Arc<sqlx::PgPool>,
        dir: &TempDir,
        folder_repo: Arc<FolderDbRepository>,
    ) -> Arc<PgAclEngine> {
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join("blobs")));
        backend.initialize().await.expect("init backend");
        let dedup = Arc::new(BlobHandler::new(backend, pool.clone(), pool.clone()));
        let file_repo = Arc::new(FileBlobReadRepository::new(
            pool.clone(),
            dedup,
            folder_repo.clone(),
        ));
        let group_repo = Arc::new(SubjectGroupPgRepository::new(pool.clone()));
        Arc::new(PgAclEngine::new(
            pool,
            folder_repo,
            file_repo,
            group_repo,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
    }

    /// Seed a file row under `folder_id`. `blob_hash` is just a string —
    /// `storage.files.blob_hash` is VARCHAR(64) without a FK, so no blob
    /// row is required. The cascade decrement trigger no-ops when the
    /// hash is unknown.
    async fn seed_file_under(
        pool: &sqlx::PgPool,
        user_id: Uuid,
        drive_id: Uuid,
        folder_id: Uuid,
        label: &str,
    ) -> Uuid {
        let blob_hash = blake3::hash(format!("cascade-{label}-{}", Uuid::new_v4()).as_bytes())
            .to_hex()
            .to_string();
        // Post-D7: `user_id` omitted — the column is nullable and
        // provenance flows through `created_by` / `updated_by`.
        sqlx::query_scalar(
            "INSERT INTO storage.files
                 (name, drive_id, folder_id, blob_hash, size, created_by, updated_by)
             VALUES ($1, $2, $3, $4, $5, $6, $6)
             RETURNING id",
        )
        .bind(format!(
            "rust-test-cascade-{label}-{}",
            &Uuid::new_v4().to_string()[..8]
        ))
        .bind(drive_id)
        .bind(folder_id)
        .bind(&blob_hash)
        .bind(42i64)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("seed file row")
    }

    #[tokio::test]
    async fn delete_folder_with_perms_fires_hook_for_cascaded_files() {
        let pool = test_pool().await;
        let dir = TempDir::new().unwrap();
        let (user_id, drive_id, drive_root) = seed_user(&pool).await;

        let folder_repo = Arc::new(FolderDbRepository::new(pool.clone()));
        let authz = build_authz(pool.clone(), &dir, folder_repo.clone()).await;
        let recorder: Arc<RecordingHook> = Arc::new(RecordingHook::default());
        let fls = Arc::new(
            crate::application::services::file_lifecycle_service::FileLifecycleService::new()
                .with_hook(recorder.clone() as Arc<dyn FileLifecycleHook>),
        );
        let service = FolderService::new(
            folder_repo.clone(),
            authz,
            fls,
            Arc::new(MountRouter::new(Arc::new(
                crate::application::services::mount_registry::MountRegistry::empty(),
            ))),
        );

        // Build parent/child via the production create path — it stamps
        // provenance and computes paths the same way as live uploads.
        let parent = folder_repo
            .create_folder(
                format!(
                    "rust-test-cascade-parent-{}",
                    &Uuid::new_v4().to_string()[..8]
                ),
                Some(drive_root.to_string()),
                user_id,
            )
            .await
            .expect("create parent");
        let child = folder_repo
            .create_folder(
                format!(
                    "rust-test-cascade-child-{}",
                    &Uuid::new_v4().to_string()[..8]
                ),
                Some(parent.id().to_string()),
                user_id,
            )
            .await
            .expect("create child");
        let child_uuid = Uuid::parse_str(child.id()).expect("child uuid");

        // Two files: one directly under the parent, one nested under
        // child. The cascade should reap both; the hook must fire for both.
        let parent_uuid = Uuid::parse_str(parent.id()).expect("parent uuid");
        let direct_file = seed_file_under(&pool, user_id, drive_id, parent_uuid, "direct").await;
        let nested_file = seed_file_under(&pool, user_id, drive_id, child_uuid, "nested").await;

        // Act — the production code path under test.
        service
            .delete_folder_with_perms(parent.id(), user_id)
            .await
            .expect("delete_folder_with_perms");

        // Assert — every cascaded file id appears in the hook record.
        let captured = recorder.deleted.lock().unwrap().clone();
        assert!(
            captured.contains(&direct_file.to_string()),
            "expected on_file_deleted for direct-child file {direct_file}, got {captured:?}"
        );
        assert!(
            captured.contains(&nested_file.to_string()),
            "expected on_file_deleted for nested file {nested_file}, got {captured:?}"
        );
    }
}

#[cfg(test)]
mod upload_preflight_unit_tests {
    use super::normalize_and_validate_preflight_path;
    use crate::application::dtos::upload_preflight_dto::MAX_PREFLIGHT_DEPTH;

    #[test]
    fn valid_relative_paths_split_and_nfc_normalize() {
        assert_eq!(
            normalize_and_validate_preflight_path("readme.txt").unwrap(),
            vec!["readme.txt"]
        );
        assert_eq!(
            normalize_and_validate_preflight_path("Photos/2026/cafe\u{0301}.jpg").unwrap(),
            vec!["Photos", "2026", "café.jpg"]
        );
    }

    #[test]
    fn rejects_traversal_absolute_backslash_empty_and_overdeep_paths() {
        for bad in [
            "",
            "/",
            "/abs/file.txt",
            "trailing/",
            "a//b.txt",
            "../secret",
            "a/../b",
            "a/./b",
            "a\\b.txt",
            "bad\0name",
        ] {
            assert!(
                normalize_and_validate_preflight_path(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }

        let deep = vec!["dir"; MAX_PREFLIGHT_DEPTH + 1].join("/");
        assert!(normalize_and_validate_preflight_path(&deep).is_err());
    }
}

#[cfg(all(test, feature = "integration_tests"))]
mod share_mount_redirect_it {
    use super::*;
    use crate::application::dtos::folder_dto::{CreateFolderDto, ListResourcesOptions};
    use crate::application::services::external_mount_router::MountRouter;
    use crate::application::services::mount_registry::MountRegistry;
    use crate::application::services::share_mount_service::ShareMountService;
    use crate::common::errors::ErrorKind;
    use crate::domain::services::authorization::{Resource, Role, Subject};
    use crate::infrastructure::repositories::pg::share_mount_pg_repository::trigger_tests::{
        make_user_with_drive, personal_root,
    };
    use crate::infrastructure::repositories::pg::{
        DrivePgRepository, FileBlobReadRepository, ShareMountPgRepository, SubjectGroupPgRepository,
    };
    use crate::mount_it_support::{fresh_db, provision_folder};

    fn acl(pool: &Arc<sqlx::PgPool>) -> Arc<PgAclEngine> {
        Arc::new(PgAclEngine::new(
            pool.clone(),
            Arc::new(FolderDbRepository::new(pool.clone())),
            Arc::new(FileBlobReadRepository::new_stub()),
            Arc::new(SubjectGroupPgRepository::new(pool.clone())),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
    }

    fn wire(pool: &Arc<sqlx::PgPool>) -> (FolderService, Arc<ShareMountService>, Arc<PgAclEngine>) {
        wire_mode(pool, crate::common::config::LinksMode::Auto)
    }

    fn wire_mode(
        pool: &Arc<sqlx::PgPool>,
        mode: crate::common::config::LinksMode,
    ) -> (FolderService, Arc<ShareMountService>, Arc<PgAclEngine>) {
        let authz = acl(pool);
        let sm = Arc::new(ShareMountService::new(
            Arc::new(ShareMountPgRepository::new(pool.clone())),
            Arc::new(DrivePgRepository::new(pool.clone())),
            authz.clone(),
            Arc::new(FolderDbRepository::new(pool.clone())),
            None,
            mode,
        ));
        let fs = FolderService::new(
            Arc::new(FolderDbRepository::new(pool.clone()).with_links_mode(mode)),
            authz.clone(),
            Arc::new(
                crate::application::services::file_lifecycle_service::FileLifecycleService::new(),
            ),
            Arc::new(MountRouter::new(Arc::new(MountRegistry::empty()))),
        )
        .with_share_mounts(sm.clone());
        (fs, sm, authz)
    }

    fn opts() -> ListResourcesOptions<'static> {
        ListResourcesOptions {
            limit: 50,
            cursor: None,
            order_by: FolderOrderBy::Name,
            kinds: None,
            reverse: false,
        }
    }

    async fn renamed_rows(
        n: &crate::application::services::notification_application_service::NotificationApplicationService,
        user: Uuid,
        want: usize,
    ) -> usize {
        use crate::domain::repositories::notification_repository::NotificationListFilter;
        let mut got = 0;
        for _ in 0..20 {
            got = n
                .list_for_user(user, NotificationListFilter::default())
                .await
                .unwrap()
                .len();
            if got >= want {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        got
    }

    #[tokio::test]
    async fn rename_through_folder_service_notifies_link_recipients_only() {
        use crate::application::dtos::folder_dto::RenameFolderDto;
        use crate::application::ports::message_bus_ports::NoopReplicator;
        use crate::application::services::notification_application_service::NotificationApplicationService;
        use crate::infrastructure::repositories::pg::NotificationPgRepository;
        use crate::infrastructure::services::in_process_message_bus::InProcessMessageBus;
        let (_c, pool) = fresh_db().await;
        let alice = provision_folder(&pool, "alice", "Docs").await;
        let bob = make_user_with_drive(&pool, "bob").await;
        let (fs, sm, authz) = wire(&pool);
        let notifs = Arc::new(NotificationApplicationService::new(
            Arc::new(NotificationPgRepository::new(pool.clone())),
            InProcessMessageBus::with_replicator(Arc::new(NoopReplicator)),
        ));
        sm.set_notifications(notifs.clone());
        authz
            .set_role(
                alice.owner_id,
                Subject::User(bob),
                Role::Editor,
                Resource::Folder(alice.mount_folder_id),
                None,
            )
            .await
            .unwrap();
        sm.settle(bob, alice.mount_folder_id).await.unwrap();
        let (bob_drive, _) = personal_root(&pool, bob).await;
        let link = sm.repo.existing_mounts(bob_drive).await.unwrap().remove(0);
        let target = alice.mount_folder_id.to_string();
        let rename = |name: &str| RenameFolderDto { name: name.into() };

        // recipient renames own link row: no notification
        fs.rename_folder_with_perms(&link.mount_id.to_string(), rename("Mine"), bob)
            .await
            .unwrap();
        // same name: none
        fs.rename_folder_with_perms(&target, rename("Docs"), alice.owner_id)
            .await
            .unwrap();
        // editor renames the target they also link to: none for themselves
        fs.rename_folder_with_perms(&target, rename("Docs B"), bob)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(renamed_rows(&notifs, bob, 1).await, 0);
        // owner renames: recipient notified
        fs.rename_folder_with_perms(&target, rename("Docs C"), alice.owner_id)
            .await
            .unwrap();
        assert_eq!(renamed_rows(&notifs, bob, 1).await, 1);
        assert_eq!(renamed_rows(&notifs, alice.owner_id, 1).await, 0);
    }

    #[tokio::test]
    async fn off_mode_link_id_is_not_found_for_get_list_and_create_parent() {
        let (_c, pool) = fresh_db().await;
        let alice = provision_folder(&pool, "alice", "Docs").await;
        let bob = make_user_with_drive(&pool, "bob").await;
        let (bob_drive, bob_root) = personal_root(&pool, bob).await;
        let (fs, sm, authz) = wire_mode(&pool, crate::common::config::LinksMode::Off);
        authz
            .set_role(
                alice.owner_id,
                Subject::User(bob),
                Role::Editor,
                Resource::Folder(alice.mount_folder_id),
                None,
            )
            .await
            .unwrap();
        let link = sm
            .repo
            .create_mount(bob_drive, bob_root, alice.mount_folder_id, bob)
            .await
            .unwrap()
            .mount_id
            .to_string();
        let caller = Subject::User(bob);
        let e = fs.get_folder_with_perms(&link, caller).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
        let e = fs
            .list_resources_paged_with_perms(&link, caller, opts())
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
        let e = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "x".into(),
                    parent_id: Some(link.clone()),
                    on_conflict: Default::default(),
                },
                bob,
            )
            .await
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
        let (rows, _) = fs
            .list_resources_paged_with_perms(&bob_root.to_string(), caller, opts())
            .await
            .map_err(|e| e.to_string())
            .unwrap();
        assert!(rows.iter().all(|r| r.id.to_string() != link));
    }

    #[tokio::test]
    async fn mount_lists_target_children_gets_mount_block_and_hides_from_others() {
        let (_c, pool) = fresh_db().await;
        let alice = provision_folder(&pool, "alice", "Docs").await;
        let bob = make_user_with_drive(&pool, "bob").await;
        let carol = make_user_with_drive(&pool, "carol").await;
        let (fs, sm, authz) = wire(&pool);
        // Docs/Q3 in alice's drive
        let q3 = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "Q3".into(),
                    parent_id: Some(alice.mount_folder_id.to_string()),
                    on_conflict: Default::default(),
                },
                alice.owner_id,
            )
            .await
            .unwrap();
        authz
            .set_role(
                alice.owner_id,
                Subject::User(bob),
                Role::Editor,
                Resource::Folder(alice.mount_folder_id),
                None,
            )
            .await
            .unwrap();
        sm.settle(bob, alice.mount_folder_id).await.unwrap();
        let (bob_drive, bob_root) = personal_root(&pool, bob).await;
        let mount = sm.repo.existing_mounts(bob_drive).await.unwrap().remove(0);
        let mount_id = mount.mount_id.to_string();

        // R1: listing the mount lists the target's children
        let (rows, _) = fs
            .list_resources_paged_with_perms(&mount_id, Subject::User(bob), opts())
            .await
            .map_err(|e| e.to_string())
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id.to_string(), q3.id);

        // get: mount identity + mount block + target etag
        let dto = fs
            .get_folder_with_perms(&mount_id, Subject::User(bob))
            .await
            .unwrap();
        assert_eq!(dto.id, mount_id);
        assert_eq!(dto.name, "Docs");
        let m = dto.mount.expect("mount block");
        assert_eq!(m.kind, "shared_folder");
        assert_eq!(m.target_id, Some(alice.mount_folder_id));
        let target = fs
            .get_folder_with_perms(
                &alice.mount_folder_id.to_string(),
                Subject::User(alice.owner_id),
            )
            .await
            .unwrap();
        assert_eq!(dto.etag, target.etag);

        // create folder "into" the mount lands under the target
        let created = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "FromBob".into(),
                    parent_id: Some(mount_id.clone()),
                    on_conflict: Default::default(),
                },
                bob,
            )
            .await
            .unwrap();
        assert_eq!(
            created.parent_id.as_deref(),
            Some(alice.mount_folder_id.to_string().as_str())
        );

        // R0: carol with Read on bob's root sees neither the row nor the mount
        authz
            .set_role(
                bob,
                Subject::User(carol),
                Role::Viewer,
                Resource::Folder(bob_root),
                None,
            )
            .await
            .unwrap();
        let err = fs
            .get_folder_with_perms(&mount_id, Subject::User(carol))
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        let kind = match fs
            .list_resources_paged_with_perms(&mount_id, Subject::User(carol), opts())
            .await
        {
            Ok(_) => panic!("carol must not list through bob's mount"),
            Err(e) => e.kind,
        };
        assert_eq!(kind, ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn mount_row_guards_rename_move_delete() {
        use crate::application::dtos::folder_dto::{MoveFolderDto, RenameFolderDto};
        let (_c, pool) = fresh_db().await;
        let alice = provision_folder(&pool, "alice", "Docs").await;
        let bob = make_user_with_drive(&pool, "bob").await;
        let (fs, sm, authz) = wire(&pool);
        authz
            .set_role(
                alice.owner_id,
                Subject::User(bob),
                Role::Editor,
                Resource::Folder(alice.mount_folder_id),
                None,
            )
            .await
            .unwrap();
        sm.settle(bob, alice.mount_folder_id).await.unwrap();
        let (bob_drive, bob_root) = personal_root(&pool, bob).await;
        let mount = sm.repo.existing_mounts(bob_drive).await.unwrap().remove(0);
        let mount_id = mount.mount_id.to_string();

        // rename is recipient-local
        fs.rename_folder_with_perms(
            &mount_id,
            RenameFolderDto {
                name: "Alice docs".into(),
            },
            bob,
        )
        .await
        .unwrap();
        let target = fs
            .get_folder_with_perms(
                &alice.mount_folder_id.to_string(),
                Subject::User(alice.owner_id),
            )
            .await
            .unwrap();
        assert_eq!(target.name, "Docs");

        // moving a plain folder into the mount is refused
        let own = fs
            .create_folder_with_perms(
                CreateFolderDto {
                    name: "Own".into(),
                    parent_id: Some(bob_root.to_string()),
                    on_conflict: Default::default(),
                },
                bob,
            )
            .await
            .unwrap();
        let err = fs
            .move_folder_with_perms(
                &own.id,
                MoveFolderDto {
                    parent_id: Some(mount_id.clone()),
                },
                bob,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Conflict);

        // moving the mount out of the personal drive is refused
        let err = fs
            .move_folder_with_perms(
                &mount_id,
                MoveFolderDto {
                    parent_id: Some(alice.mount_folder_id.to_string()),
                },
                bob,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Conflict);

        // moving the mount inside the personal drive works
        fs.move_folder_with_perms(
            &mount_id,
            MoveFolderDto {
                parent_id: Some(own.id.clone()),
            },
            bob,
        )
        .await
        .unwrap();

        // copying the mount (or into it) is refused before any repository access
        let fm = crate::application::services::file_management_service::FileManagementService::with_trash(
            Arc::new(crate::infrastructure::repositories::pg::FileBlobWriteRepository::new_stub()),
            None,
            Some(Arc::new(FileBlobReadRepository::new_stub())),
            None,
            None,
            authz.clone(),
        )
        .with_share_mounts(sm.clone());
        use crate::application::ports::file_ports::FileManagementUseCase as _;
        let err = fm
            .copy_folder_tree_with_perms(&mount_id, bob, Some(bob_root.to_string()), None)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Conflict);

        // delete = unmount + decline; target untouched
        fs.delete_folder_with_perms(&mount_id, bob).await.unwrap();
        assert!(sm.repo.mount_info(mount.mount_id).await.unwrap().is_none());
        assert!(
            sm.repo
                .declined_targets(bob, &[alice.mount_folder_id])
                .await
                .unwrap()
                .contains(&alice.mount_folder_id)
        );
        fs.get_folder_with_perms(
            &alice.mount_folder_id.to_string(),
            Subject::User(alice.owner_id),
        )
        .await
        .unwrap();
    }
}
