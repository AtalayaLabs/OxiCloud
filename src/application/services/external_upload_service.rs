//! Streams an upload straight to an external mount's provider, bypassing the
//! content-addressable store entirely (no BLAKE3 / dedup).
//!
//! The REST upload handler detects a mount destination BEFORE ingesting into the
//! CAS and routes here. Authorization stays in this service (the mount-root
//! `Create` grant); the handler only classifies and supplies the body stream.

use std::sync::Arc;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::external_mount_ports::{MountByteStream, MountStat, MountWrite};
use crate::application::services::mount_dto::{audit_mount_write, mount_file_dto, mount_parent_id};
use crate::application::services::mount_registry::MountConfig;
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::external_mount_id::NodeId;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use uuid::Uuid;

/// Writes uploaded bytes to a mount provider with authorization + auditing.
pub struct ExternalUploadService {
    authz: Arc<PgAclEngine>,
}

impl ExternalUploadService {
    /// Construct over the ReBAC engine.
    pub fn new(authz: Arc<PgAclEngine>) -> Self {
        Self { authz }
    }

    /// Authorize (on the mount root: `Create`, or `Update` to replace) then
    /// stream `body` to the provider as `name` under `parent_node`. Returns the
    /// synthesized `FileDto`.
    pub async fn write_file(
        &self,
        cfg: &MountConfig,
        parent_node: &NodeId,
        name: &str,
        body: MountByteStream<'_>,
        mode: MountWrite,
        caller_id: Uuid,
    ) -> Result<FileDto, DomainError> {
        let permission = match mode {
            MountWrite::Create => Permission::Create,
            MountWrite::Replace | MountWrite::ReplaceVersion { .. } => Permission::Update,
        };
        self.require(cfg, permission, caller_id).await?;

        let stat = cfg
            .provider
            .write_stream(parent_node, name, body, mode)
            .await?;
        audit_mount_write("upload", cfg, caller_id, stat.node_id.as_str());
        let parent = mount_parent_id(cfg, stat.node_id.as_str());
        Ok(mount_file_dto(cfg, &parent, &stat))
    }

    /// Move an entry to `parent_node`/`name` in one provider step, for the DAV
    /// MOVE verb. With `overwrite` a file may replace a file, which also needs
    /// `Delete`. Returns the new stat and whether something was replaced.
    pub async fn move_entry(
        &self,
        cfg: &MountConfig,
        node: &NodeId,
        parent_node: &NodeId,
        name: &str,
        overwrite: bool,
        caller_id: Uuid,
    ) -> Result<(MountStat, bool), DomainError> {
        self.require(cfg, Permission::Update, caller_id).await?;
        self.require(cfg, Permission::Create, caller_id).await?;
        let provider = &cfg.provider;
        let (stat, replaced) = match provider
            .move_within(node, parent_node, Some(name), false)
            .await
        {
            Err(e) if overwrite && e.kind == ErrorKind::AlreadyExists => {
                self.require(cfg, Permission::Delete, caller_id).await?;
                let stat = provider
                    .move_within(node, parent_node, Some(name), true)
                    .await?;
                (stat, true)
            }
            moved => (moved?, false),
        };
        audit_mount_write("move", cfg, caller_id, stat.node_id.as_str());
        Ok((stat, replaced))
    }

    /// Everything inside a mount is gated by the grant on its root folder.
    async fn require(
        &self,
        cfg: &MountConfig,
        permission: Permission,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        self.authz
            .require(
                Subject::User(caller_id),
                permission,
                Resource::Folder(cfg.mount_id),
            )
            .await
    }
}
