//! The caller's access to the rows of a DAV listing, for the properties that
//! advertise it: `DAV:current-user-privilege-set`, `oc:permissions` and
//! `ocs:share-permissions` (#897).
//!
//! PROPFIND is a hot path, so nothing here is asked per row. Grants only ever
//! add access, so what the caller holds on the listed collection is a floor
//! for everything below it. When that floor is not already full, one query per
//! page adds the grants held on the rows themselves.
//!
//! Rows reached through a flat listing (search, favorites) may also have a
//! grant on a folder *between* the listed collection and the row. That one is
//! not looked up: such a row advertises less than it could, never more, and a
//! PROPFIND on its own folder reports it exactly.

use std::collections::HashMap;
use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::folder_dto::FolderDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::services::external_mount_router::{MountRouter, ResolvedId};
use crate::common::errors::DomainError;
use crate::domain::entities::drive::DrivePolicies;
use crate::domain::repositories::drive_repository::DriveWithRootName;
use crate::domain::services::authorization::{ResourceAccess, ResourceKind, Subject};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

pub struct ListingAccess {
    authz: Arc<PgAclEngine>,
    mounts: Arc<MountRouter>,
    caller: Subject,
    own: ResourceAccess,
    /// Inherited access per drive. A row in any other drive gets nothing.
    floors: HashMap<Uuid, ResourceAccess>,
    /// A grant on a row itself could still add to the floor.
    row_grants_matter: bool,
}

impl ListingAccess {
    /// Access to `folder` and, from it, to the rows listed below it.
    /// The caller must already have been granted `Read` on `folder`.
    pub async fn of_collection(
        authz: &Arc<PgAclEngine>,
        mounts: &Arc<MountRouter>,
        caller_id: Uuid,
        folder: &FolderDto,
    ) -> Result<Self, DomainError> {
        let caller = Subject::User(caller_id);
        let resource = mounts
            .folder_authz_resource(&folder.id)
            .ok_or_else(|| DomainError::not_found("Folder", &folder.id))?;
        let floor = authz.effective_access(caller, resource).await?;
        let own = folder_limits(mounts, folder, floor);
        let in_mount = mounts.is_mount_id(&folder.id);
        // Below a mount the root's grant is the only one there is, and the
        // mount's own read-only flag applies to every row.
        let floor = if in_mount {
            ResourceAccess {
                pinned: false,
                ..own
            }
        } else {
            floor
        };
        Ok(Self {
            authz: Arc::clone(authz),
            mounts: Arc::clone(mounts),
            caller,
            own,
            floors: HashMap::from([(folder.drive_id, floor)]),
            row_grants_matter: !in_mount
                && !floor.is_full()
                && !authz.mutations_frozen(resource).await?,
        })
    }

    /// Access to the synthetic collection that lists the caller's drives.
    /// Nothing can be created in it; each row is the root of its own drive.
    pub fn of_drive_list(
        authz: &Arc<PgAclEngine>,
        mounts: &Arc<MountRouter>,
        caller_id: Uuid,
        drives: &[DriveWithRootName],
    ) -> Self {
        let floors = drives
            .iter()
            .filter(|d| !DrivePolicies::from_value(&d.drive.policies).read_only)
            .filter_map(|d| Some((d.drive.id, ResourceAccess::from_role(d.caller_role?))))
            .collect();
        Self {
            authz: Arc::clone(authz),
            mounts: Arc::clone(mounts),
            caller: Subject::User(caller_id),
            own: ResourceAccess::default(),
            floors,
            row_grants_matter: false,
        }
    }

    /// Access to a single file. The caller must already have been granted
    /// `Read` on it.
    pub async fn of_file(
        authz: &Arc<PgAclEngine>,
        mounts: &MountRouter,
        caller_id: Uuid,
        file: &FileDto,
    ) -> Result<ResourceAccess, DomainError> {
        if mounts
            .mount_child(&file.id)
            .is_some_and(|(cfg, _)| cfg.read_only)
        {
            return Ok(ResourceAccess::default());
        }
        let resource = mounts
            .file_authz_resource(&file.id)
            .ok_or_else(|| DomainError::not_found("File", &file.id))?;
        authz
            .effective_access(Subject::User(caller_id), resource)
            .await
    }

    /// Access to the listed collection itself.
    pub fn own(&self) -> ResourceAccess {
        self.own
    }

    /// Access to each folder of a page, in order.
    pub async fn folders(&self, rows: &[FolderDto]) -> Result<Vec<ResourceAccess>, DomainError> {
        let granted = self
            .row_grants(ResourceKind::Folder, rows.iter().map(|f| f.id.as_str()))
            .await?;
        Ok(rows
            .iter()
            .map(|f| {
                let access = self.row_access(f.drive_id, &f.id, &granted);
                folder_limits(&self.mounts, f, access)
            })
            .collect())
    }

    /// Access to each file of a page of direct children, in order.
    pub async fn files(&self, rows: &[FileDto]) -> Result<Vec<ResourceAccess>, DomainError> {
        let granted = self
            .row_grants(ResourceKind::File, rows.iter().map(|f| f.id.as_str()))
            .await?;
        // Children share the collection's drive, and `FileDto` has none.
        let drive = self.floors.keys().next().copied().unwrap_or_default();
        Ok(rows
            .iter()
            .map(|f| self.row_access(drive, &f.id, &granted))
            .collect())
    }

    /// Like [`Self::files`], for search and favorites, whose rows can come
    /// from another drive. Costs one more query.
    pub async fn files_any_drive(
        &self,
        rows: &[FileDto],
    ) -> Result<Vec<ResourceAccess>, DomainError> {
        let ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|f| Uuid::parse_str(&f.id).ok())
            .collect();
        let drives = self.authz.file_drives(&ids).await?;
        let granted = self
            .row_grants(ResourceKind::File, rows.iter().map(|f| f.id.as_str()))
            .await?;
        Ok(rows
            .iter()
            .map(|f| {
                let drive = Uuid::parse_str(&f.id)
                    .ok()
                    .and_then(|id| drives.get(&id).copied())
                    .unwrap_or_default();
                self.row_access(drive, &f.id, &granted)
            })
            .collect())
    }

    async fn row_grants(
        &self,
        kind: ResourceKind,
        ids: impl Iterator<Item = &str>,
    ) -> Result<HashMap<Uuid, ResourceAccess>, DomainError> {
        if !self.row_grants_matter {
            return Ok(HashMap::new());
        }
        let ids: Vec<Uuid> = ids.filter_map(|id| Uuid::parse_str(id).ok()).collect();
        self.authz
            .direct_grant_access(self.caller, kind, &ids)
            .await
    }

    fn row_access(
        &self,
        drive: Uuid,
        id: &str,
        granted: &HashMap<Uuid, ResourceAccess>,
    ) -> ResourceAccess {
        let Some(floor) = self.floors.get(&drive).copied() else {
            return ResourceAccess::default();
        };
        if granted.is_empty() {
            return floor;
        }
        Uuid::parse_str(id)
            .ok()
            .and_then(|id| granted.get(&id))
            .map_or(floor, |extra| floor.union(*extra))
    }
}

/// What holds for a folder whatever the caller's grants: a read-only mount
/// refuses every mutation, and a drive or mount root cannot be renamed, moved
/// or deleted from inside.
fn folder_limits(
    mounts: &MountRouter,
    folder: &FolderDto,
    access: ResourceAccess,
) -> ResourceAccess {
    let (read_only, mount_root) = if mounts.is_empty() {
        (false, false)
    } else {
        match mounts.classify(&folder.id) {
            ResolvedId::Regular => (false, false),
            ResolvedId::MountRoot { cfg } => (cfg.read_only, true),
            ResolvedId::MountChild { cfg, .. } => (cfg.read_only, false),
        }
    };
    let access = if read_only {
        ResourceAccess::default()
    } else {
        access
    };
    ResourceAccess {
        pinned: mount_root || folder.parent_id.is_none(),
        ..access
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::external_mount_ports::{
        ExternalMountRecord, ExternalMountRepositoryPort,
    };
    use crate::application::services::mount_registry::MountRegistry;
    use crate::domain::services::authorization::Role;
    use crate::domain::services::external_mount_id::encode_child_id;
    use crate::infrastructure::services::mount_provider_factory::DefaultMountProviderFactory;

    struct OneMount(ExternalMountRecord);
    #[async_trait::async_trait]
    impl ExternalMountRepositoryPort for OneMount {
        async fn list_all(&self) -> Result<Vec<ExternalMountRecord>, DomainError> {
            Ok(vec![self.0.clone()])
        }
    }

    async fn mounts(mount_id: Uuid, read_only: bool, dir: &tempfile::TempDir) -> Arc<MountRouter> {
        let registry = Arc::new(MountRegistry::empty());
        let record = ExternalMountRecord {
            mount_folder_id: mount_id,
            kind: "local_fs".to_string(),
            config: serde_json::json!({ "path": dir.path().to_str().unwrap() }),
            name: "M".to_string(),
            owner_id: Uuid::new_v4(),
            read_only,
            drive_id: Uuid::new_v4(),
            mount_path: "Personal/M".to_string(),
        };
        registry
            .reload(&OneMount(record), &DefaultMountProviderFactory::new())
            .await;
        Arc::new(MountRouter::new(registry))
    }

    fn folder(id: &str, drive_id: Uuid) -> FolderDto {
        FolderDto {
            id: id.to_string(),
            drive_id,
            parent_id: Some(Uuid::new_v4().to_string()),
            ..FolderDto::empty()
        }
    }

    fn listing(mounts: Arc<MountRouter>, floors: HashMap<Uuid, ResourceAccess>) -> ListingAccess {
        ListingAccess {
            authz: Arc::new(PgAclEngine::new_stub()),
            mounts,
            caller: Subject::User(Uuid::new_v4()),
            own: ResourceAccess::default(),
            floors,
            row_grants_matter: false,
        }
    }

    /// A read-only mount inside the caller's own drive: the drive's floor must
    /// not leak onto the mount root, nor onto anything in it.
    #[tokio::test]
    async fn a_read_only_mount_overrides_the_owner() {
        let owner = ResourceAccess::from_role(Role::Owner);
        let dir = tempfile::TempDir::new().unwrap();
        let mount_id = Uuid::new_v4();
        let drive = Uuid::new_v4();
        let rows = [
            folder(&Uuid::new_v4().to_string(), drive),
            folder(&mount_id.to_string(), drive),
            folder(&encode_child_id(mount_id, "sub"), drive),
        ];

        let floors = HashMap::from([(drive, owner)]);
        let ro = listing(mounts(mount_id, true, &dir).await, floors.clone());
        let access = ro.folders(&rows).await.unwrap();
        let pinned = |access| ResourceAccess {
            pinned: true,
            ..access
        };
        assert_eq!(access[0], owner);
        assert_eq!(access[1], pinned(ResourceAccess::default()));
        assert_eq!(access[2], ResourceAccess::default());

        // Control: the same mount, writable.
        let rw = listing(mounts(mount_id, false, &dir).await, floors);
        let access = rw.folders(&rows).await.unwrap();
        assert_eq!(access[1], pinned(owner));
        assert_eq!(access[2], owner);
    }

    /// Two people's personal drives share the root name, so a favorite from a
    /// foreign drive can pass the path filter. It must not get this drive's
    /// floor.
    #[tokio::test]
    async fn a_row_from_another_drive_gets_no_floor() {
        let mine = Uuid::new_v4();
        let owner = ResourceAccess::from_role(Role::Owner);
        let mounts = Arc::new(MountRouter::new(Arc::new(MountRegistry::empty())));
        let l = listing(mounts, HashMap::from([(mine, owner)]));
        let id = Uuid::new_v4().to_string();
        let access = l
            .folders(&[folder(&id, mine), folder(&id, Uuid::new_v4())])
            .await
            .unwrap();
        assert_eq!(access, [owner, ResourceAccess::default()]);
    }

    #[test]
    fn a_grant_on_the_row_adds_to_the_floor() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let drive = Uuid::new_v4();
        let mounts = Arc::new(MountRouter::new(Arc::new(MountRegistry::empty())));
        let l = listing(mounts, HashMap::from([(drive, ResourceAccess::default())]));
        let (granted, plain) = (Uuid::new_v4(), Uuid::new_v4());
        let editor = ResourceAccess::from_role(Role::Editor);
        let grants = HashMap::from([(granted, editor)]);
        assert_eq!(l.row_access(drive, &granted.to_string(), &grants), editor);
        assert_eq!(
            l.row_access(drive, &plain.to_string(), &grants),
            ResourceAccess::default()
        );
    }
}
