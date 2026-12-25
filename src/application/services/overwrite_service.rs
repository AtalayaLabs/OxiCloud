//! MOVE/COPY onto an existing destination, shared by the native WebDAV and
//! NextCloud doors.
//!
//! `Overwrite: T` used to delete the destination before the move or copy was
//! authorised, so a refused request still lost it (#1015). Here every check
//! runs first; then the destination is hidden (not deleted) and only dropped
//! once the operation succeeded. Any later failure brings it back.

use std::future::Future;
use std::sync::Arc;

use tracing::{Instrument, error};
use uuid::Uuid;

use crate::application::dtos::folder_dto::{CreateFolderDto, MoveFolderDto, RenameFolderDto};
use crate::application::ports::file_ports::FileManagementUseCase;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::services::file_management_service::{FileAside, FileManagementService};
use crate::application::services::folder_service::{FolderAside, FolderService};
use crate::common::errors::DomainError;
use crate::domain::services::authorization::{Permission, Subject};
use crate::domain::services::external_mount_id::is_external_id;

/// A resolved file or folder, by id.
#[derive(Debug, Clone)]
pub enum Node {
    File(String),
    Folder(String),
}

impl Node {
    fn id(&self) -> &str {
        match self {
            Node::File(id) | Node::Folder(id) => id,
        }
    }
}

/// Where a moved resource ends up.
#[derive(Debug, Clone)]
pub enum Destination {
    /// Rename only.
    SameParent,
    /// New parent folder; `None` is the root namespace.
    Parent(Option<String>),
}

/// The existing resource a MOVE/COPY replaces.
#[derive(Debug, Clone)]
pub struct Replaced {
    pub node: Node,
    /// Leave a replaced FILE in the trash instead of deleting it for good.
    pub keep_file_in_trash: bool,
}

enum Aside {
    File(FileAside),
    Folder(FolderAside),
}

#[derive(Clone)]
pub struct OverwriteService {
    files: Arc<FileManagementService>,
    folders: Arc<FolderService>,
}

impl OverwriteService {
    pub fn new(files: Arc<FileManagementService>, folders: Arc<FolderService>) -> Self {
        Self { files, folders }
    }

    /// Move `source` (currently called `source_name`) to `to` as `name`.
    pub async fn move_with_perms(
        &self,
        source: Node,
        source_name: String,
        to: Destination,
        name: String,
        replaced: Option<Replaced>,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        let this = self.clone();
        run_to_completion(async move {
            if replaced.is_some() {
                this.check_move(&source, &to, caller_id).await?;
            }
            let op = this.do_move(&source, &source_name, to, &name, caller_id);
            this.replacing(replaced, caller_id, op).await
        })
        .await
    }

    /// Copy `source` into `parent_id` as `name`. `recursive = false` creates
    /// only the folder itself (`Depth: 0`).
    pub async fn copy_with_perms(
        &self,
        source: Node,
        parent_id: Option<String>,
        name: String,
        recursive: bool,
        replaced: Option<Replaced>,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        let this = self.clone();
        run_to_completion(async move {
            if let Some(replaced) = &replaced {
                // File contents cannot be copied into a mount; refuse while
                // the entry there still exists.
                if is_external_id(replaced.node.id())
                    && (recursive || matches!(source, Node::File(_)))
                {
                    return Err(DomainError::operation_not_supported(
                        "File",
                        "copying onto an external mount is not supported",
                    ));
                }
                this.check_copy(&source, parent_id.as_deref(), recursive, caller_id)
                    .await?;
            }
            let op = this.do_copy(&source, parent_id, name, recursive, caller_id);
            this.replacing(replaced, caller_id, op).await
        })
        .await
    }

    async fn check_move(
        &self,
        source: &Node,
        to: &Destination,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        let caller = [Subject::User(caller_id)];
        match (source, to) {
            (Node::File(id), Destination::Parent(parent)) => {
                self.files
                    .check_move(id, parent.as_deref(), caller_id)
                    .await?;
            }
            (Node::Folder(id), Destination::Parent(parent)) => {
                self.folders
                    .check_move(id, parent.as_deref(), caller_id)
                    .await?;
            }
            (Node::File(id), Destination::SameParent) => {
                self.files
                    .require_permission(&caller, Permission::Update, id)
                    .await?;
            }
            (Node::Folder(id), Destination::SameParent) => {
                self.folders
                    .require_permission(&caller, Permission::Update, id)
                    .await?;
            }
        }
        Ok(())
    }

    async fn check_copy(
        &self,
        source: &Node,
        parent_id: Option<&str>,
        recursive: bool,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        match source {
            Node::File(id) => self.files.check_copy(id, parent_id, caller_id).await,
            Node::Folder(id) if recursive => {
                self.files.check_copy_tree(id, parent_id, caller_id).await
            }
            Node::Folder(_) => {
                if let Some(parent_id) = parent_id {
                    self.folders
                        .require_permission(
                            &[Subject::User(caller_id)],
                            Permission::Create,
                            parent_id,
                        )
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn do_move(
        &self,
        source: &Node,
        source_name: &str,
        to: Destination,
        name: &str,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        match source {
            Node::File(id) => {
                if let Destination::Parent(parent_id) = to {
                    self.files
                        .move_file_with_perms(id, caller_id, parent_id)
                        .await?;
                }
                if source_name != name {
                    self.files
                        .rename_file_with_perms(id, caller_id, name)
                        .await?;
                }
            }
            Node::Folder(id) => {
                if let Destination::Parent(parent_id) = to {
                    self.folders
                        .move_folder_with_perms(id, MoveFolderDto { parent_id }, caller_id)
                        .await?;
                }
                if source_name != name {
                    let dto = RenameFolderDto {
                        name: name.to_owned(),
                    };
                    self.folders
                        .rename_folder_with_perms(id, dto, caller_id)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn do_copy(
        &self,
        source: &Node,
        parent_id: Option<String>,
        name: String,
        recursive: bool,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        match source {
            Node::File(id) => {
                self.files
                    .copy_file_with_perms(id, caller_id, parent_id, Some(name))
                    .await?;
            }
            Node::Folder(id) if recursive => {
                self.files
                    .copy_folder_tree_with_perms(id, caller_id, parent_id, Some(name))
                    .await?;
            }
            Node::Folder(_) => {
                let dto = CreateFolderDto {
                    name,
                    parent_id,
                    on_conflict: Default::default(),
                };
                self.folders
                    .create_folder_with_perms(dto, caller_id)
                    .await?;
            }
        }
        Ok(())
    }

    /// Run `op` with `replaced` out of the way: gone if `op` succeeds, back in
    /// place if it fails.
    async fn replacing(
        &self,
        replaced: Option<Replaced>,
        caller_id: Uuid,
        op: impl Future<Output = Result<(), DomainError>>,
    ) -> Result<(), DomainError> {
        let Some(replaced) = replaced else {
            return op.await;
        };
        // ponytail: mounts have no trash to hide an entry in, so only the
        // up-front checks protect it; needs a provider-side atomic replace.
        if is_external_id(replaced.node.id()) {
            match &replaced.node {
                Node::File(id) => self.files.delete_file_with_perms(id, caller_id).await?,
                Node::Folder(id) => self.folders.delete_folder_with_perms(id, caller_id).await?,
            }
            return op.await;
        }

        let aside = match &replaced.node {
            Node::File(id) => Aside::File(self.files.set_aside_with_perms(id, caller_id).await?),
            Node::Folder(id) => {
                Aside::Folder(self.folders.set_aside_with_perms(id, caller_id).await?)
            }
        };

        if let Err(e) = op.await {
            let restored = match &aside {
                Aside::File(a) => self.files.restore_aside(a, caller_id).await,
                Aside::Folder(a) => self.folders.restore_aside(a, caller_id).await,
            };
            if let Err(restore_err) = restored {
                error!(
                    resource_id = %replaced.node.id(),
                    error = %restore_err,
                    "overwrite failed and its destination could not be put back; it is in the trash"
                );
            }
            return Err(e);
        }

        let discarded = match aside {
            Aside::File(a) => {
                self.files
                    .discard_aside(a, replaced.keep_file_in_trash, caller_id)
                    .await
            }
            Aside::Folder(a) => self.folders.discard_aside(a, caller_id).await,
        };
        // The move/copy itself is done; a leftover stays recoverable in the trash.
        if let Err(e) = discarded {
            error!(
                resource_id = %replaced.node.id(),
                error = %e,
                "overwrite succeeded but the replaced resource is still in the trash"
            );
        }
        Ok(())
    }
}

/// A client that disconnects drops the handler future. Detach the work so it
/// cannot stop between hiding the destination and replacing it.
async fn run_to_completion(
    work: impl Future<Output = Result<(), DomainError>> + Send + 'static,
) -> Result<(), DomainError> {
    tokio::spawn(work.in_current_span())
        .await
        .map_err(|e| DomainError::internal_error("Overwrite", format!("task failed: {e}")))?
}
