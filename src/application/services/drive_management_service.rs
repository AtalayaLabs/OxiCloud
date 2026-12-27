//! D2 — drive membership management service.
//!
//! Translates `POST/PATCH/DELETE /api/drives/{id}/members` into role-grant
//! writes on `resource_type='drive'`, layering D2's business rules on top:
//!
//! - **Personal-drive guard** (§2): drives with `kind='personal'` are
//!   single-user single-owner by invariant; any member mutation is refused
//!   at the service edge with `403`. Listing a personal drive's members is
//!   still allowed (returns exactly the owner row) so the UI can render the
//!   same shape across drive kinds without per-kind branching.
//!
//! - **Last-owner protection** (shared drives): removing or demoting the
//!   final `Role::Owner` would leave the drive unmanageable. Refused at the
//!   service edge — the caller has to promote someone else to Owner first,
//!   or delete the drive.
//!
//! - **Authorization**: caller must hold `Permission::Manage` on the drive
//!   to mutate; `Permission::Read` to list. `AuthorizationEngine::require`
//!   emits the canonical `authz.denied` audit line on rejection.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::share_ports::ShareStoragePort;
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::entities::drive::{
    DriveKind, ExternalSharingGateContext, PublicLinkGateContext, SharingGateContext,
};
use crate::domain::entities::subject_group::INTERNAL_GROUP_ID;
use crate::domain::repositories::drive_repository::{DriveRepository, DriveRepositoryError};
use crate::domain::repositories::subject_group_repository::SubjectGroupRepository;
use crate::domain::repositories::user_repository::UserRepositoryError;
use crate::domain::services::authorization::{Grant, Permission, Resource, Role, Subject};
use crate::infrastructure::repositories::pg::DrivePgRepository;
use crate::infrastructure::repositories::pg::SharePgRepository;
use crate::infrastructure::repositories::pg::SubjectGroupPgRepository;
use crate::infrastructure::repositories::pg::UserPgRepository;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

pub struct DriveManagementService {
    drive_repo: Arc<DrivePgRepository>,
    authz: Arc<PgAclEngine>,
    /// Needed to validate that a Group owner subject is non-empty at
    /// create-drive time — refusing creation with an empty group avoids
    /// constructing an orphan-owned drive (the "drive must always have
    /// ≥1 effective Owner-user" invariant from day one).
    group_repo: Arc<SubjectGroupPgRepository>,
    /// `users.is_external`, for `forbid_external_sharing`.
    user_repo: Arc<UserPgRepository>,
    /// Whether a link has a password, for `require_public_link_password`.
    share_repo: Arc<SharePgRepository>,
    /// Quota given to a shared drive created without one; `0` keeps such
    /// drives unlimited. Env: `OXICLOUD_DEFAULT_SHARED_DRIVE_QUOTA_BYTES`.
    default_shared_drive_quota: i64,
}

impl DriveManagementService {
    pub fn new(
        drive_repo: Arc<DrivePgRepository>,
        authz: Arc<PgAclEngine>,
        group_repo: Arc<SubjectGroupPgRepository>,
        user_repo: Arc<UserPgRepository>,
        share_repo: Arc<SharePgRepository>,
    ) -> Self {
        Self {
            drive_repo,
            authz,
            group_repo,
            user_repo,
            share_repo,
            default_shared_drive_quota: 0,
        }
    }

    /// Sets the quota a shared drive gets when the create request omits one.
    pub fn with_default_shared_drive_quota(mut self, quota_bytes: i64) -> Self {
        self.default_shared_drive_quota = quota_bytes;
        self
    }

    /// `POST /api/drives` — create a shared drive owned by a group.
    ///
    /// **AuthZ (D3a)**: OxiCloud-admin only. The plan (`drive.md §6`)
    /// reads "admin or group owner triggers" — D3a starts with the
    /// admin-only path; group-owner triggering can extend the gate
    /// later without changing the wire shape or the service method
    /// signature. `caller_is_admin` is resolved by the HTTP handler
    /// from `CurrentCaller.kind` and passed in; the service trusts it
    /// (defense-in-depth check stays at the route layer).
    ///
    /// Quota: an omitted `quota_bytes` falls back to the configured
    /// default; an explicit value ≤ 0 means unlimited, as in
    /// [`Self::update_quota`].
    ///
    /// Audit log: `drive.created` with the drive id, the owner group,
    /// and the granted_by (the admin caller).
    pub async fn create_shared_drive(
        &self,
        caller_id: Uuid,
        caller_is_admin: bool,
        name: &str,
        owner_subject: Subject,
        quota_bytes: Option<i64>,
    ) -> Result<crate::domain::repositories::drive_repository::DriveWithRootName, DomainError> {
        if !caller_is_admin {
            tracing::info!(
                target: "audit",
                event = "drive_create.rejected",
                reason = "not_admin",
                caller_id = %caller_id,
                owner_type = owner_subject.type_str(),
                owner_id = %owner_subject.id(),
                "👮🏻‍♂️ refused shared-drive create: caller is not an OxiCloud admin",
            );
            return Err(DomainError::access_denied(
                "Drive",
                "Only OxiCloud administrators can create shared drives.",
            ));
        }

        self.refuse_powerless_owner(caller_id, owner_subject, "drive_create.rejected")
            .await?;

        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(DomainError::validation_error("Drive name is required."));
        }

        let quota_bytes =
            Some(quota_bytes.unwrap_or(self.default_shared_drive_quota)).filter(|&q| q > 0);

        let drive = self
            .drive_repo
            .create_shared_drive_atomic(trimmed, owner_subject, quota_bytes, caller_id)
            .await
            .map_err(|e| DomainError::internal_error("Drive", format!("create failed: {e:?}")))?;

        tracing::info!(
            target: "audit",
            event = "drive.created",
            kind = "shared",
            drive_id = %drive.drive.id,
            owner_type = owner_subject.type_str(),
            owner_id = %owner_subject.id(),
            granted_by = %caller_id,
            "🆕 shared drive created '{}' owned by {} {}",
            trimmed, owner_subject.type_str(), owner_subject.id(),
        );

        Ok(drive)
    }

    /// `GET /api/drives/{id}/members` — every role grant on the drive.
    pub async fn list_members(
        &self,
        caller_id: Uuid,
        drive_id: Uuid,
    ) -> Result<Vec<Grant>, DomainError> {
        let resource = Resource::Drive(drive_id);
        self.authz
            .require(Subject::User(caller_id), Permission::Read, resource)
            .await?;
        self.authz.list_grants_on_resource(resource).await
    }

    /// `POST /api/drives/{id}/members` (create) or
    /// `PATCH /api/drives/{id}/members/{subject_id}` (role change).
    ///
    /// `set_role` is idempotent — `(subject, resource)` is unique — so the
    /// two HTTP shapes share one service method. Returns the resulting grant.
    ///
    /// `caller_is_admin = true` skips the per-drive `Manage` check
    /// (used by `/api/admin/drives/{id}/members` so an admin who
    /// created the drive for someone else can still edit owners).
    /// Personal-drive guard and last-owner protection still apply —
    /// admin bypass is about *access*, not invariants. The audit log
    /// flags admin-driven changes via `via_admin = true` so a reader
    /// can tell what fired the mutation. The caller (HTTP handler) is
    /// authoritative for `caller_is_admin`; the route gate is the
    /// source of truth and the service trusts the flag.
    pub async fn set_member_role(
        &self,
        caller_id: Uuid,
        caller_is_admin: bool,
        drive_id: Uuid,
        subject: Subject,
        role: Role,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Grant, DomainError> {
        let resource = Resource::Drive(drive_id);
        if !caller_is_admin {
            self.authz
                .require(Subject::User(caller_id), Permission::Manage, resource)
                .await?;
        }

        self.refuse_if_personal(drive_id, "set_member_role").await?;
        // Internal has users without rows to count, and may be added as an owner.
        if role == Role::Owner && subject != Subject::Group(INTERNAL_GROUP_ID) {
            self.refuse_powerless_owner(caller_id, subject, "drive_membership.rejected")
                .await?;
        }

        // Here rather than in the grant handlers, so the member routes
        // are held to the same policies. See `docs/plan/drive.md` §8.
        self.refuse_grant_by_policy(caller_id, resource, Some(subject), expires_at)
            .await?;

        // D5: `forbid_owner_role_change` — locks the Owner roster
        // against non-admin callers. Fires when this write would add a
        // new Owner (role == Owner) OR demote a current Owner
        // (subject is currently Owner and role != Owner).
        self.refuse_if_forbid_owner_role_change(
            drive_id,
            subject,
            Some(role),
            caller_id,
            caller_is_admin,
            "set_member_role",
        )
        .await?;

        // Last-owner protection, checked and written in one transaction. An
        // expiry on the last owner counts too: it orphans the drive later.
        // Applies to admin-bypass as well.
        let grant = self
            .authz
            .set_drive_role_keeping_owner(caller_id, drive_id, subject, role, expires_at)
            .await?
            .ok_or_else(|| last_owner_refused(drive_id, subject, caller_id))?;

        // Drop the entire drive-role cache for this drive so the new
        // grant is visible on the very next `check` — without this, a
        // caller that gets Owner via `POST /api/drives/{id}/members`
        // then immediately acts on drive content (WebDAV cross-drive
        // MOVE, admin-driven cleanup, drive management) hits the
        // stale "no role for this subject on this drive" entry
        // seeded at some earlier `check`. TTL rescues eventually,
        // but the storage_cleanup_check.sh drain pattern hits this
        // race within a single test-second and fails on `authz.denied`
        // for admin's cascade to files inside.
        self.authz
            .invalidate_drive_role_cache_for_drive(drive_id)
            .await;
        // Same freshness contract for the repo's readable-drives cache:
        // the subject's drive list changed with this grant.
        match subject {
            Subject::User(uid) => self.drive_repo.invalidate_readable_for_user(uid).await,
            _ => self.drive_repo.invalidate_readable_all(),
        }

        // D6 §11: canonical `drive.member_added` audit event covers
        // every successful membership write (add + role-refresh, since
        // the underlying `set_role` is UPSERT — distinguishing the two
        // would require an additional read and bring no extra ops
        // value). `via_admin` carries the bypass signal that used to
        // live in a separate `drive_membership.set_via_admin` event;
        // log aggregators now have one canonical name per operation.
        tracing::info!(
            target: "audit",
            event = "drive.member_added",
            drive_id = %drive_id,
            subject_type = subject.type_str(),
            subject_id = %subject.id(),
            role = role.as_str(),
            via_admin = caller_is_admin,
            by = %caller_id,
            expires_at = ?expires_at,
            "🤝 drive member added",
        );
        Ok(grant)
    }

    /// `DELETE /api/drives/{id}/members/{subject_id}`. Idempotent — removing
    /// a subject with no current grant succeeds (matches `clear_role`).
    ///
    /// `caller_is_admin` mirrors `set_member_role`: skips the per-drive
    /// `Manage` check but keeps personal-drive guard + last-owner
    /// protection. Audit emits `drive_membership.removed_via_admin`
    /// when the bypass fires.
    pub async fn remove_member(
        &self,
        caller_id: Uuid,
        caller_is_admin: bool,
        drive_id: Uuid,
        subject: Subject,
    ) -> Result<(), DomainError> {
        let resource = Resource::Drive(drive_id);
        if !caller_is_admin {
            self.authz
                .require(Subject::User(caller_id), Permission::Manage, resource)
                .await?;
        }

        self.refuse_if_personal(drive_id, "remove_member").await?;

        // D5: `forbid_owner_role_change` — locks the Owner roster
        // against non-admin callers. Fires when this would remove a
        // current Owner.
        self.refuse_if_forbid_owner_role_change(
            drive_id,
            subject,
            None, // None = removal, not a role write
            caller_id,
            caller_is_admin,
            "remove_member",
        )
        .await?;

        if !self
            .authz
            .clear_drive_role_keeping_owner(drive_id, subject)
            .await?
        {
            return Err(last_owner_refused(drive_id, subject, caller_id));
        }

        // Mirror of `set_member_role`'s cache invalidation: after
        // clearing a role we MUST drop the `drive_role_cache` entries
        // targeting this drive, otherwise the just-removed subject's
        // former role stays visible until TTL expires. Same anti-drift
        // reason as the sibling add path above.
        self.authz
            .invalidate_drive_role_cache_for_drive(drive_id)
            .await;
        // And the repo's readable-drives cache: the drive must vanish
        // from the removed subject's list immediately.
        match subject {
            Subject::User(uid) => self.drive_repo.invalidate_readable_for_user(uid).await,
            _ => self.drive_repo.invalidate_readable_all(),
        }

        // D6 §11: canonical `drive.member_removed` audit event covers
        // every successful removal (owner-driven or admin bypass).
        // `via_admin` replaces the separate
        // `drive_membership.removed_via_admin` event — single name,
        // one boolean field for the bypass signal.
        tracing::info!(
            target: "audit",
            event = "drive.member_removed",
            drive_id = %drive_id,
            subject_type = subject.type_str(),
            subject_id = %subject.id(),
            via_admin = caller_is_admin,
            by = %caller_id,
            "👋 drive member removed",
        );
        Ok(())
    }

    /// `DELETE /api/drives/{id}` and `DELETE /api/admin/drives/{id}`.
    ///
    /// Policy (drive.md §6 + memos):
    /// - Caller must hold `Permission::Manage` on the drive — typically
    ///   the Owner. `caller_is_admin = true` bypasses this check; the
    ///   route gate is the access control then. Audit emits
    ///   `drive.deleted_via_admin` when the bypass fires.
    /// - The user's default Personal drive (`drives.default_for_user
    ///   IS NOT NULL`) is refused with `405` — deleting your home is a
    ///   category error. Secondary personal drives + shared drives
    ///   follow the same content-empty rule below.
    /// - The drive must be empty (no live folders other than the root,
    ///   no live files). Trashed rows are excluded — owners can
    ///   delete a drive whose trash bin still holds rows; the trash GC
    ///   cleans them up after the retention window. Non-empty drives
    ///   return `409 Conflict` so the UI can prompt the owner to
    ///   move/trash content first.
    ///
    /// On success the drive row, its root folder, and every
    /// `role_grants` row scoped to the drive are removed in one
    /// transaction.
    pub async fn delete_drive(
        &self,
        caller_id: Uuid,
        caller_is_admin: bool,
        drive_id: Uuid,
    ) -> Result<(), DomainError> {
        let resource = Resource::Drive(drive_id);
        if !caller_is_admin {
            self.authz
                .require(Subject::User(caller_id), Permission::Manage, resource)
                .await?;
        }

        let drive = self.drive_repo.get_by_id(drive_id).await.map_err(|e| {
            DomainError::internal_error("Drive", format!("Failed to fetch drive: {e:?}"))
        })?;

        if drive.drive.default_for_user.is_some() {
            tracing::info!(
                target: "audit",
                event = "drive_delete.rejected",
                reason = "default_personal_drive",
                drive_id = %drive_id,
                by = %caller_id,
                "👮🏻‍♂️ refused delete on default personal drive {drive_id}",
            );
            return Err(DomainError::operation_not_supported(
                "Drive",
                "The default Personal drive cannot be deleted.",
            ));
        }

        let empty = self.drive_repo.is_empty(drive_id).await.map_err(|e| {
            DomainError::internal_error("Drive", format!("Failed to check emptiness: {e:?}"))
        })?;
        if !empty {
            tracing::info!(
                target: "audit",
                event = "drive_delete.rejected",
                reason = "drive_not_empty",
                drive_id = %drive_id,
                by = %caller_id,
                "👮🏻‍♂️ refused delete on non-empty drive {drive_id}",
            );
            return Err(DomainError::new(
                crate::common::errors::ErrorKind::Conflict,
                "Drive",
                "Drive is not empty — move or trash its contents before deleting.",
            ));
        }

        self.drive_repo
            .delete_atomic(drive_id)
            .await
            .map_err(|e| DomainError::internal_error("Drive", format!("delete failed: {e:?}")))?;

        // Drop every cached drive-role entry for this drive so the next
        // /api/drives listing for any subject doesn't show a row pointing
        // at a deleted drive_id. Single-key cache invalidations are safe
        // even when no entry matches.
        self.authz
            .invalidate_drive_role_cache_for_drive(drive_id)
            .await;

        tracing::info!(
            target: "audit",
            event = if caller_is_admin {
                "drive.deleted_via_admin"
            } else {
                "drive.deleted"
            },
            drive_id = %drive_id,
            by = %caller_id,
            "🗑 drive deleted",
        );
        Ok(())
    }

    /// `PATCH /api/drives/{id}/policies`. OxiCloud-admin only.
    ///
    /// The drive's `policies` JSONB bag is a compliance surface — same
    /// category as `drives.quota_bytes` and `users.storage_quota_bytes`
    /// (§7). Owner mutation would make the policies self-policing
    /// (an owner could disable `forbid_external_sharing`, share, and
    /// re-enable), so mutation is restricted to the tenant operator.
    /// The handler is the gate (refuses non-admin callers with 404 for
    /// anti-enumeration); this method trusts that gate and writes
    /// unconditionally.
    ///
    /// JSONB-level merge preserves unknown keys; only the partial
    /// supplied is overwritten. Returns the post-merge typed view.
    /// Audit emits `drive.policy_changed` with the post-merge bag for
    /// steady-state observability.
    ///
    /// Ed's call, 2026-07-17: intentional deviation from the AGENTS.md
    /// "AuthZ in service layer" rule for this specific endpoint —
    /// the handler-layer admin check stays, this method stays trusting.
    /// See memory `feedback_drive_policies_admin_at_handler`.
    pub async fn update_policies(
        &self,
        caller_id: Uuid,
        drive_id: Uuid,
        partial: serde_json::Value,
    ) -> Result<crate::domain::entities::drive::DrivePolicies, DomainError> {
        let merged = self
            .drive_repo
            .update_policies(drive_id, &partial)
            .await
            .map_err(|e| match e {
                DriveRepositoryError::NotFound(_) => {
                    DomainError::not_found("Drive", drive_id.to_string())
                }
                other => DomainError::internal_error(
                    "Drive",
                    format!("update_policies failed: {other:?}"),
                ),
            })?;

        // Flush the cached typed policy view so the very next mutating
        // authz check on any resource in this drive sees the fresh
        // `read_only` value (and every other policy field). Without this,
        // a policy change would take up to `DRIVE_POLICIES_CACHE_TTL` (30 s)
        // to take effect on the hot path — unacceptable for the read_only
        // freeze, which admins expect to be effective immediately.
        self.authz
            .invalidate_drive_policies_cache_for_drive(drive_id)
            .await;

        // Logs the EFFECTIVE policy after the change, not just the keys
        // this call touched — an audit reader wants "what is in force on
        // this drive now", and a value inherited from the kind's default
        // governs it exactly as much as one set here.
        tracing::info!(
            target: "audit",
            event = "drive.policy_changed",
            drive_id = %drive_id,
            by = %caller_id,
            forbid_sharing = merged.forbid_sharing,
            forbid_external_sharing = merged.forbid_external_sharing,
            forbid_public_links = merged.forbid_public_links,
            forbid_cross_drive_move = merged.forbid_cross_drive_move,
            forbid_owner_role_change = merged.forbid_owner_role_change,
            include_in_photo_index = merged.include_in_photo_index,
            include_in_music_index = merged.include_in_music_index,
            read_only = merged.read_only,
            max_public_link_days = ?merged.max_public_link_days,
            require_public_link_password = merged.require_public_link_password,
            "📜 drive policies updated",
        );
        Ok(merged)
    }

    /// `PATCH /api/drives/{id}/quota`. OxiCloud-admin only.
    ///
    /// `quota_bytes = None` (or ≤ 0 from the wire, normalised to None
    /// here) means unlimited — matches the DB convention where a NULL
    /// `drives.quota_bytes` row is treated as no cap by
    /// `storage_usage_service`.
    ///
    /// **Refuses personal drives** with `InvalidInput`. Personal
    /// drives carry `NULL` on the row by design (memory
    /// `project_user_envelope_quota_model`) — the effective cap comes
    /// from the owner user's `storage_quota_bytes`, editable via
    /// `PUT /api/admin/users/{id}/quota`. Allowing a per-personal-drive
    /// quota here would fork the model into two competing enforcement
    /// paths; keep the envelope model intact.
    ///
    /// **Soft-quota semantic on reduction.** A newly-lowered quota
    /// can land BELOW the drive's current `used_bytes` — this method
    /// accepts that without failing. `storage_usage_service` gates
    /// new writes on `used + delta ≤ quota`, so a shared drive
    /// already over its freshly-reduced cap can only shrink (delete)
    /// until it comes back under; no existing content is retroactively
    /// touched. Ed's call: intentional design, matches how filesystems
    /// treat quota shrink (Linux xfs quota tools do the same).
    ///
    /// Follows the same handler-gates-admin deviation from AGENTS.md
    /// as `update_policies` — see memory
    /// `feedback_drive_policies_admin_at_handler`. The handler
    /// refuses non-admin callers with 404 anti-enumeration; this
    /// method trusts that gate and writes unconditionally on
    /// shared-kind drives.
    ///
    /// Emits `drive.quota_changed` for steady-state observability.
    /// Returns the persisted post-mutation quota so the handler can
    /// echo it in the API response.
    pub async fn update_quota(
        &self,
        caller_id: Uuid,
        drive_id: Uuid,
        quota_bytes: Option<i64>,
    ) -> Result<Option<i64>, DomainError> {
        // Normalise sentinel values: `0` and negative numbers on the
        // wire all mean "unlimited" — same convention the storage
        // service uses on the query side (see `check_drive_quota`).
        // Doing this once here (rather than in every caller) keeps the
        // audit line + DB row consistent.
        let quota_bytes = quota_bytes.filter(|&q| q > 0);

        let drive = self
            .drive_repo
            .get_by_id(drive_id)
            .await
            .map_err(|e| match e {
                DriveRepositoryError::NotFound(_) => {
                    DomainError::not_found("Drive", drive_id.to_string())
                }
                other => DomainError::internal_error(
                    "Drive",
                    format!("Failed to fetch drive: {other:?}"),
                ),
            })?;

        // Personal drives are refused with `InvalidInput` — a 400 that
        // the handler doesn't need to translate specially. Audit line
        // captures the attempt so an operator can see if someone is
        // trying to circumvent the envelope model.
        if drive.drive.kind == crate::domain::entities::drive::DriveKind::Personal {
            tracing::info!(
                target: "audit",
                event = "drive.quota_change_rejected",
                reason = "personal_drive_uses_user_envelope",
                drive_id = %drive_id,
                by = %caller_id,
                "👮🏻‍♂️ refused quota edit on personal drive {drive_id} — use PUT /api/admin/users/{{id}}/quota",
            );
            return Err(DomainError::validation_error(
                "Personal drive quota is not editable here — set the owner user's storage envelope via PUT /api/admin/users/{id}/quota instead.",
            ));
        }

        let persisted = self
            .drive_repo
            .update_quota(drive_id, quota_bytes)
            .await
            .map_err(|e| match e {
                DriveRepositoryError::NotFound(_) => {
                    DomainError::not_found("Drive", drive_id.to_string())
                }
                other => {
                    DomainError::internal_error("Drive", format!("update_quota failed: {other:?}"))
                }
            })?;

        // Under-usage note in the audit line: an admin should be able
        // to spot from `grep audit drive.quota_changed` whether the
        // new cap put the drive into the "over quota, delete-only"
        // state, so the numbers (used, new quota) are both present.
        tracing::info!(
            target: "audit",
            event = "drive.quota_changed",
            drive_id = %drive_id,
            by = %caller_id,
            new_quota_bytes = ?persisted,
            used_bytes = drive.drive.used_bytes,
            over_quota = persisted.map(|q| drive.drive.used_bytes > q).unwrap_or(false),
            "💾 drive quota updated",
        );

        Ok(persisted)
    }

    /// Every drive policy that bears on a grant write, for create and update
    /// alike: `POST /api/grants`, `PUT /api/grants/role` and all drive-member
    /// routes go through here. A policy tightened after a grant exists leaves
    /// that grant working, but any later write to it is held to the policy.
    ///
    /// `subject` is `None` for an email recipient not resolved yet, so the
    /// refusal comes before an external account is provisioned for it.
    pub async fn refuse_grant_by_policy(
        &self,
        caller_id: Uuid,
        resource: Resource,
        subject: Option<Subject>,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), DomainError> {
        let policies = match resource {
            Resource::File(id) => self.drive_repo.get_policies_for_file(id).await,
            Resource::Folder(id) => self.drive_repo.get_policies_for_folder(id).await,
            Resource::Drive(id) => self
                .drive_repo
                .get_by_id(id)
                .await
                .map(|d| d.drive.typed_policies()),
            // Top-level per user, outside any drive: no policy applies.
            Resource::Calendar(_) | Resource::AddressBook(_) | Resource::Playlist(_) => {
                if let Some(Subject::Token(share_id)) = subject {
                    self.refuse_foreign_link(caller_id, share_id).await?;
                }
                return Ok(());
            }
        }
        .map_err(|e| DomainError::internal_error("Drive", format!("policy lookup: {e:?}")))?;
        let is_drive = matches!(resource, Resource::Drive(_));

        // Drive membership is what `forbid_sharing` leaves open.
        if !is_drive {
            policies.refuse_sharing(SharingGateContext {
                caller_id,
                resource_type: resource.type_str(),
                resource_id: resource.id(),
            })?;
        }

        match subject {
            // A grant to a link's token IS a public link.
            Some(Subject::Token(share_id)) => {
                let ctx = PublicLinkGateContext {
                    caller_id,
                    item_type: resource.type_str(),
                    item_id: resource.id(),
                };
                policies.refuse_public_links(ctx)?;
                self.refuse_foreign_link(caller_id, share_id).await?;
                if policies.require_public_link_password {
                    let has_password = self.share_repo.has_password(share_id).await?;
                    policies.refuse_passwordless_link(ctx, has_password)?;
                }
                policies.refuse_link_expiry(ctx, expires_at)
            }
            Some(Subject::User(uid)) if policies.forbid_external_sharing => {
                let flags = self.user_repo.get_user_flags(uid).await.map_err(|e| {
                    DomainError::internal_error("User", format!("flags lookup: {e:?}"))
                })?;
                policies.refuse_external_sharing(
                    Subject::User(uid),
                    flags.is_external,
                    ExternalSharingGateContext {
                        caller_id,
                        stage: if is_drive {
                            "drive_member"
                        } else {
                            "late_user"
                        },
                        drive_id: is_drive.then_some(resource.id()),
                        resource_type: (!is_drive).then_some(resource.type_str()),
                        resource_id: (!is_drive).then_some(resource.id()),
                    },
                )
            }
            None if policies.forbid_external_sharing => {
                tracing::info!(
                    target: "audit",
                    event = "grant.rejected",
                    reason = "forbid_external_sharing",
                    stage = "early_email",
                    caller_id = %caller_id,
                    resource_type = resource.type_str(),
                    resource_id = %resource.id(),
                    "👮🏻‍♂️ email-grant refused: drive policy forbid_external_sharing",
                );
                Err(DomainError::operation_not_supported(
                    "Grant",
                    "This drive does not allow external sharing.",
                ))
            }
            _ => Ok(()),
        }
    }

    // ── Business rules ──────────────────────────────────────────────────────

    /// Only its creator may let a link open more. The end date and the drive
    /// rules of every grant bind the whole link, so anybody could end it, and
    /// its id is in the public answer.
    async fn refuse_foreign_link(
        &self,
        caller_id: Uuid,
        share_id: Uuid,
    ) -> Result<(), DomainError> {
        let own = self
            .share_repo
            .find_share_by_id_for_user(share_id, caller_id)
            .await;
        if matches!(&own, Err(e) if e.kind == ErrorKind::NotFound) {
            tracing::info!(
                target: "audit",
                event = "grant.rejected",
                reason = "foreign_link",
                caller_id = %caller_id,
                share_id = %share_id,
                "👮🏻‍♂️ grant refused: the link belongs to somebody else or does not exist",
            );
        }
        own.map(drop)
    }

    /// A drive needs an owner who can act: an existing user, or a group with at
    /// least one user in it.
    async fn refuse_powerless_owner(
        &self,
        caller_id: Uuid,
        owner: Subject,
        event: &'static str,
    ) -> Result<(), DomainError> {
        let (reason, message) = match owner {
            Subject::Token(_) => (
                "invalid_owner_kind",
                "Drive owner must be a user or a group, not a token.",
            ),
            Subject::User(id) => match self.user_repo.get_user_flags(id).await {
                Ok(_) => return Ok(()),
                Err(UserRepositoryError::NotFound(_)) => {
                    ("owner_unknown", "Drive owner must be an existing user.")
                }
                Err(e) => return Err(e.into()),
            },
            Subject::Group(id) => {
                let users = self
                    .group_repo
                    .list_transitive_users(id)
                    .await
                    .map_err(|e| {
                        DomainError::internal_error("Drive", format!("group lookup failed: {e:?}"))
                    })?;
                if !users.is_empty() {
                    return Ok(());
                }
                (
                    "owner_group_empty",
                    "Owner group has no members — the drive would have no effective Owner.",
                )
            }
        };
        tracing::info!(
            target: "audit",
            event = event,
            reason = reason,
            caller_id = %caller_id,
            owner_type = owner.type_str(),
            owner_id = %owner.id(),
            "👮🏻‍♂️ refused drive owner: {message}",
        );
        Err(DomainError::validation_error(message))
    }

    /// Personal drives are single-user single-owner; any member mutation is
    /// a category error (§2). Returns `Forbidden` with an audit line.
    async fn refuse_if_personal(&self, drive_id: Uuid, op: &str) -> Result<(), DomainError> {
        let drive = self.drive_repo.get_by_id(drive_id).await.map_err(|e| {
            DomainError::internal_error("Drive", format!("Failed to fetch drive: {e:?}"))
        })?;
        if matches!(drive.drive.kind, DriveKind::Personal) {
            tracing::info!(
                target: "audit",
                event = "drive_membership.rejected",
                reason = "personal_drive_immutable",
                operation = %op,
                drive_id = %drive_id,
                "👮🏻‍♂️ refused {op} on personal drive {drive_id}",
            );
            return Err(DomainError::operation_not_supported(
                "Drive",
                "Personal drives have a fixed single-owner membership and cannot be modified.",
            ));
        }
        Ok(())
    }

    /// D5 `forbid_owner_role_change`. Fetches drive policies (one PK
    /// probe), bails out early when the policy is off or the caller is
    /// admin, then determines whether the requested op actually
    /// mutates the Owner roster:
    ///
    /// - `new_role = Some(Role::Owner)` — Owner add or refresh. Owner
    ///   roster mutation.
    /// - `new_role = Some(Role::X)` and subject is currently Owner —
    ///   demotion. Owner roster mutation.
    /// - `new_role = None` (remove) and subject is currently Owner —
    ///   removal. Owner roster mutation.
    ///
    /// In any of those cases, defers to
    /// `DrivePolicies::refuse_owner_role_change` for the audit + error.
    async fn refuse_if_forbid_owner_role_change(
        &self,
        drive_id: Uuid,
        subject: Subject,
        new_role: Option<Role>,
        caller_id: Uuid,
        caller_is_admin: bool,
        operation: &'static str,
    ) -> Result<(), DomainError> {
        // Fast bypass for the tenant operator.
        if caller_is_admin {
            return Ok(());
        }
        let drive = self.drive_repo.get_by_id(drive_id).await.map_err(|e| {
            DomainError::internal_error("Drive", format!("Failed to fetch drive: {e:?}"))
        })?;
        let policies = drive.drive.typed_policies();
        if !policies.forbid_owner_role_change {
            return Ok(());
        }

        // Determine whether this op touches the Owner roster. An Owner
        // add (role == Owner) always does; a non-Owner write or a
        // removal only does when the subject currently holds Owner —
        // fetched lazily on the second case to skip the round-trip
        // when we already know the answer.
        let touches_owner = if matches!(new_role, Some(Role::Owner)) {
            true
        } else {
            let grants = self
                .authz
                .list_grants_on_resource(Resource::Drive(drive_id))
                .await?;
            grants
                .iter()
                .any(|g| g.subject == subject && matches!(g.role, Role::Owner))
        };
        if !touches_owner {
            return Ok(());
        }

        policies.refuse_owner_role_change(
            crate::domain::entities::drive::OwnerRoleChangeGateContext {
                caller_id,
                caller_is_admin,
                drive_id,
                operation,
                subject_type: subject.type_str(),
                subject_id: subject.id(),
            },
        )
    }
}

/// Audit + error for a change that would leave a shared drive without an
/// Owner (no one could ever grant permissions again).
fn last_owner_refused(drive_id: Uuid, subject: Subject, caller_id: Uuid) -> DomainError {
    tracing::info!(
        target: "audit",
        event = "drive_membership.rejected",
        reason = "last_owner",
        drive_id = %drive_id,
        caller_id = %caller_id,
        subject_type = subject.type_str(),
        subject_id = %subject.id(),
        "👮🏻‍♂️ refused last-owner removal on drive {drive_id}",
    );
    DomainError::validation_error(
        "A shared drive must keep at least one Owner — promote another \
         member to Owner first, or delete the drive.",
    )
}
