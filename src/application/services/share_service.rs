use std::sync::Arc;

use thiserror::Error;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::application::services::search_service::SearchService;
use crate::domain::repositories::drive_repository::{DriveRepository, DriveRepositoryError};
use crate::domain::repositories::folder_repository::FolderRepository;
use crate::domain::services::authorization::{Permission, Resource, Role, Subject};
use crate::infrastructure::repositories::pg::DrivePgRepository;
use crate::infrastructure::repositories::pg::SharePgRepository;
use crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::infrastructure::services::share_ring;
use crate::{
    application::{
        dtos::{
            pagination::PaginatedResponseDto,
            share_dto::{CreateShareDto, ShareDto, UnlockedShare, UpdateShareDto},
        },
        ports::{
            auth_ports::PasswordHasherPort,
            authorization_ports::AuthorizationEngine,
            share_ports::{ShareStoragePort, ShareUseCase},
            storage_ports::FileReadPort,
        },
    },
    common::{
        config::AppConfig,
        errors::{DomainError, ErrorKind},
    },
    domain::entities::drive::{DrivePolicies, PublicLinkGateContext},
    domain::entities::share::{Share, ShareItemType},
};

#[derive(Debug, Error)]
pub enum ShareServiceError {
    #[error("Share not found: {0}")]
    NotFound(String),
    #[error("Item not found: {0}")]
    ItemNotFound(String),
    #[error("Access denied: {0}")]
    AccessDenied(String),
    #[error("Invalid password: {0}")]
    InvalidPassword(String),
    #[error("Share expired")]
    Expired,
    #[error("Repository error: {0}")]
    Repository(String),
    #[error("Invalid item type: {0}")]
    InvalidItemType(String),
    #[error("Validation error: {0}")]
    Validation(String),
}

impl From<ShareServiceError> for DomainError {
    fn from(error: ShareServiceError) -> Self {
        match error {
            ShareServiceError::NotFound(s) => DomainError::not_found("Share", s),
            ShareServiceError::ItemNotFound(s) => DomainError::not_found("Item", s),
            ShareServiceError::AccessDenied(s) => DomainError::access_denied("Share", s),
            ShareServiceError::InvalidPassword(s) => DomainError::access_denied("Share", s),
            ShareServiceError::Expired => {
                DomainError::access_denied("Share", "Share has expired".to_string())
            }
            ShareServiceError::Repository(s) => DomainError::internal_error("Share", s),
            ShareServiceError::InvalidItemType(s) => DomainError::validation_error(s),
            ShareServiceError::Validation(s) => DomainError::validation_error(s),
        }
    }
}

/// Maximum number of concurrent Argon2 hashing operations.
///
/// Each Argon2id hash consumes ~19 MB of RAM and ~300 ms of CPU.
/// Limiting concurrency prevents RAM exhaustion and thread-pool saturation
/// under burst traffic (e.g. many share-creation requests with passwords).
const MAX_CONCURRENT_HASHES: usize = 2;

/// A gallery sends its ring with every thumbnail; same window as the engine's
/// cascade grant cache. A password change overwrites the entry at once.
const PASSWORD_VERSION_TTL: std::time::Duration = std::time::Duration::from_secs(30);

pub struct ShareService {
    config: Arc<AppConfig>,
    /// `AppConfig::base_url()` snapshot, taken once at construction —
    /// the method re-reads `OXICLOUD_BASE_URL` from the environment (a
    /// global env-lock + String build) and was being called per DTO row
    /// in the share listings. Process-invariant, so snapshot it.
    base_url: String,
    share_repository: Arc<SharePgRepository>,
    file_repository: Arc<FileBlobReadRepository>,
    folder_repository: Arc<FolderDbRepository>,
    /// Drive repository — D5 enforcement reads the drive's `policies`
    /// JSONB before any per-resource action that a policy can gate
    /// (e.g. `forbid_public_links` for token-share creation).
    drive_repository: Arc<DrivePgRepository>,
    password_hasher: Arc<Argon2PasswordHasher>,
    /// ReBAC engine — used to create/revoke token grants that mirror public
    /// share links so that `GET /api/grants/outgoing` reflects them.
    authorization: Arc<PgAclEngine>,
    /// Bounds the number of in-flight Argon2 password hashes to avoid
    /// saturating the blocking thread pool and consuming excessive RAM.
    hash_semaphore: Arc<Semaphore>,
    /// Optional search-cache invalidator. Every share create/delete flips
    /// what `is_shared` returns on the calling user's cached search
    /// result pages; without this hook the sharer sees a stale share
    /// badge for up to the search cache's 5-minute TTL. `None` when
    /// search is disabled (`OXICLOUD_ENABLE_SEARCH=false`).
    ///
    /// Only the CALLER's cache is invalidated — recipients of a share
    /// still get stale-until-TTL for now (would need a per-resource
    /// invalidation index; deferred).
    search: Option<Arc<SearchService>>,
    /// Current `share_ring::password_version` per link, `None` = no password.
    password_versions: moka::sync::Cache<Uuid, Option<String>>,
}

impl ShareService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Arc<AppConfig>,
        share_repository: Arc<SharePgRepository>,
        file_repository: Arc<FileBlobReadRepository>,
        folder_repository: Arc<FolderDbRepository>,
        drive_repository: Arc<DrivePgRepository>,
        password_hasher: Arc<Argon2PasswordHasher>,
        authorization: Arc<PgAclEngine>,
        search: Option<Arc<SearchService>>,
    ) -> Self {
        Self {
            base_url: config.base_url(),
            config,
            share_repository,
            file_repository,
            folder_repository,
            drive_repository,
            password_hasher,
            authorization,
            hash_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HASHES)),
            search,
            password_versions: moka::sync::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(PASSWORD_VERSION_TTL)
                .build(),
        }
    }

    /// Verifies that the item to share exists
    async fn verify_item_exists(
        &self,
        item_id: &str,
        item_type: &ShareItemType,
    ) -> Result<(), ShareServiceError> {
        match item_type {
            ShareItemType::File => {
                self.file_repository
                    .get_file(item_id) // Using the correct method from the FileStoragePort trait
                    .await
                    .map_err(|_| {
                        ShareServiceError::ItemNotFound(format!(
                            "File with ID {} not found",
                            item_id
                        ))
                    })?;
            }
            ShareItemType::Folder => {
                self.folder_repository
                    .get_folder(item_id) // Using the correct method from the FolderStoragePort trait
                    .await
                    .map_err(|_| {
                        ShareServiceError::ItemNotFound(format!(
                            "Folder with ID {} not found",
                            item_id
                        ))
                    })?;
            }
        }
        Ok(())
    }

    /// Hash a password via the injected `PasswordHasherPort`, bounded by a
    /// semaphore so at most `MAX_CONCURRENT_HASHES` Argon2 operations run
    /// concurrently. This keeps RAM usage predictable (~19 MB × 2 = ~38 MB max)
    /// and avoids starving the Tokio blocking thread pool.
    async fn hash_password_async(&self, password: &str) -> Result<String, DomainError> {
        let _permit = self.hash_semaphore.acquire().await.map_err(|_| {
            DomainError::internal_error("ShareService", "Hash semaphore closed".to_string())
        })?;
        self.password_hasher.hash_password(password).await
    }

    /// Fetch a share and verify that `requester_id` owns it.
    ///
    /// SECURITY: returns `NotFound` (not `Forbidden`) when the share exists
    /// but belongs to a different user — this prevents share-ID enumeration
    /// attacks where an attacker probes IDs and uses 403-vs-404 to learn
    /// which ones are valid.
    async fn fetch_owned_share(&self, id: Uuid, requester_id: Uuid) -> Result<Share, DomainError> {
        let share = self
            .share_repository
            .find_share_by_id_for_user(id, requester_id)
            .await?;

        Ok(share)
    }

    /// Effective policies of the drive holding what a link opens, with the
    /// context its gates log.
    async fn link_policies(
        &self,
        caller_id: Uuid,
        target: Resource,
    ) -> Result<(DrivePolicies, PublicLinkGateContext), DomainError> {
        let policies = match target {
            Resource::File(id) => self.drive_repository.get_policies_for_file(id).await,
            Resource::Folder(id) => self.drive_repository.get_policies_for_folder(id).await,
            Resource::Drive(id) => self
                .drive_repository
                .get_by_id(id)
                .await
                .map(|d| d.drive.typed_policies()),
            // Outside any drive: no policy applies.
            Resource::Calendar(_) | Resource::AddressBook(_) | Resource::Playlist(_) => {
                Ok(DrivePolicies::default())
            }
        };
        let policies = policies.map_err(|e| match e {
            DriveRepositoryError::NotFound(id) => ShareServiceError::ItemNotFound(id),
            e => ShareServiceError::Repository(e.to_string()),
        })?;
        Ok((
            policies,
            PublicLinkGateContext {
                caller_id,
                item_type: target.type_str(),
                item_id: target.id(),
            },
        ))
    }

    fn password_version(&self, share: &Share) -> Option<String> {
        share
            .password_hash()
            .map(|h| share_ring::password_version(&self.config.auth.jwt_secret, share.id(), h))
    }

    /// Resolve a public token, refusing an expired link.
    async fn find_unexpired_share(&self, token: &str) -> Result<Share, DomainError> {
        let share = self
            .share_repository
            .find_share_by_token(token)
            .await
            .map_err(|e| {
                ShareServiceError::NotFound(format!("Share with token {} not found: {}", token, e))
            })?;

        if share.is_expired() {
            return Err(ShareServiceError::Expired.into());
        }
        Ok(share)
    }

    pub fn issue_unlock_jwt(
        &self,
        share_token: &str,
        password_version: Option<&str>,
    ) -> Result<String, DomainError> {
        crate::infrastructure::services::share_unlock_cookie::issue_jwt(
            &self.config.auth.jwt_secret,
            share_token,
            password_version,
            crate::infrastructure::services::share_unlock_cookie::DEFAULT_TTL_SECS,
        )
    }

    /// The shares a ring cookie still unlocks: signature and expiry hold and
    /// no password changed since. `None` = not a ring of ours; an empty list =
    /// every entry went stale. `Err` = the passwords could not be read.
    pub async fn live_ring(&self, jwt: &str) -> Result<Option<share_ring::Ring>, DomainError> {
        let secret = &self.config.auth.jwt_secret;
        let Some(ring) = share_ring::verify(secret, jwt) else {
            return Ok(None);
        };

        let mut current = std::collections::HashMap::with_capacity(ring.entries.len());
        let mut unknown = Vec::new();
        for e in &ring.entries {
            match self.password_versions.get(&e.id) {
                Some(version) => {
                    current.insert(e.id, version);
                }
                None => unknown.push(e.id),
            }
        }
        if !unknown.is_empty() {
            for (id, hash) in self.share_repository.password_hashes(&unknown).await? {
                let version = hash.map(|h| share_ring::password_version(secret, id, &h));
                // `or_insert`, not `insert`: a concurrent password change has
                // already stored a newer version than the one read here.
                let entry = self.password_versions.entry(id).or_insert(version);
                current.insert(id, entry.into_value());
            }
        }
        // A deleted link has no version and stays listed: its grant is gone,
        // so the engine refuses it.
        Ok(Some(ring.live(|id| current.get(&id).cloned().flatten())))
    }

    /// Add `share_id` to the caller's share ring, minting one if absent.
    ///
    /// Called only after the share has actually been unlocked — either it had
    /// no password, or `/verify` accepted one. The returned JWT is the
    /// visitor's anonymous session: `auth_middleware` reads it back and builds
    /// an `Anonymous` principal from it, and `CallerSubjects` turns each id
    /// into a `Subject::Token` the ReBAC engine already has grants for.
    ///
    /// `existing` is the caller's current ring cookie, if any, so that opening
    /// a second share keeps the first — one cookie, not one per share.
    pub fn grant_ring(
        &self,
        existing: Option<&str>,
        share_id: Uuid,
        password_version: Option<String>,
    ) -> Result<String, DomainError> {
        share_ring::append(
            &self.config.auth.jwt_secret,
            existing,
            share_id,
            password_version,
            share_ring::DEFAULT_TTL_SECS,
        )
    }

    pub async fn get_shared_link_with_unlock(
        &self,
        token: &str,
        unlock_jwt: Option<&str>,
    ) -> Result<UnlockedShare, DomainError> {
        let share = self.find_unexpired_share(token).await?;
        let password_version = self.password_version(&share);
        let unlocked = unlock_jwt.is_some_and(|jwt| {
            crate::infrastructure::services::share_unlock_cookie::verify_jwt(
                &self.config.auth.jwt_secret,
                token,
                password_version.as_deref(),
                jwt,
            )
        });
        if share.has_password() && !unlocked {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Share",
                "This share is password protected",
            ));
        }
        Ok(UnlockedShare {
            share: ShareDto::from_entity(&share, &self.base_url),
            password_version,
        })
    }

    /// Enforce and consume one download for a token-authorized content fetch.
    ///
    /// `explicit_share` is the link whose page asked for the bytes
    /// (`?share=<id>`) and is authoritative when the caller actually holds it
    /// and it grants `Read` on the resource. Without that, the request has no
    /// way to say which of several links it belongs to, and a browser holding
    /// two links to the same file charged the wrong counter.
    pub async fn register_download(
        &self,
        resource: Resource,
        callers: &[Subject],
        authorized_as: Subject,
        explicit_share: Option<Uuid>,
    ) -> Result<(), DomainError> {
        if let Some(share_id) = explicit_share
            && callers.iter().any(|s| s.token_id() == Some(share_id))
            && self
                .authorization
                .check(Subject::Token(share_id), Permission::Read, resource)
                .await?
        {
            return self.charge_download(share_id, resource).await;
        }

        match authorized_as.token_id() {
            Some(share_id) => self.charge_download(share_id, resource).await,
            None => Ok(()),
        }
    }

    async fn charge_download(&self, share_id: Uuid, resource: Resource) -> Result<(), DomainError> {
        if self.share_repository.consume_download(share_id).await? {
            return Ok(());
        }
        tracing::info!(
            target: "audit",
            event = "share.download_rejected",
            reason = "download_limit_reached",
            share_id = %share_id,
            resource_type = resource.type_str(),
            resource_id = %resource.id(),
            "👮🏻‍♂️ public link download refused: allowance exhausted",
        );
        Err(DomainError::new(
            ErrorKind::AccessDenied,
            "Share",
            "Download limit reached",
        ))
    }
}

fn link_target(item_type: &ShareItemType, item_id: Uuid) -> Resource {
    match item_type {
        ShareItemType::File => Resource::File(item_id),
        ShareItemType::Folder => Resource::Folder(item_id),
    }
}

/// The drive's link rules, applied to what an edit changes: a link older than
/// a rule keeps working and stays editable, but cannot be loosened further.
fn refuse_loosening_edit(
    policies: &DrivePolicies,
    ctx: PublicLinkGateContext,
    share: &Share,
    dto: &UpdateShareDto,
) -> Result<(), DomainError> {
    let opened = share.has_password() && dto.password.as_deref() == Some("");
    let prolonged = dto.expires_at.is_some_and(|new| {
        share
            .expires_at()
            .is_some_and(|old| new.timestamp() > old as i64)
    });
    let more_downloads = dto.max_downloads.is_some_and(|new| {
        share
            .max_downloads()
            .is_some_and(|old| new.is_none_or(|new| new > old))
    });
    if opened || prolonged || more_downloads {
        policies.refuse_public_links(ctx)?;
    }
    if let Some(password) = &dto.password {
        policies.refuse_passwordless_link(ctx, !password.is_empty())?;
    }
    if dto.expires_at.is_some() {
        policies.refuse_link_expiry(ctx, dto.expires_at)?;
    }
    Ok(())
}

/// Audit a wrong link password and build its error. Neither the password nor
/// the token is logged: the token alone opens the link's landing page.
fn reject_bad_password(share: &Share) -> DomainError {
    tracing::info!(
        target: "audit",
        event = "share.verify_rejected",
        reason = "bad_password",
        share_id = %share.id(),
        item_type = %share.item_type(),
        item_id = %share.item_id(),
        "👮🏻‍♂️ public link unlock refused: wrong password",
    );
    DomainError::new(ErrorKind::AccessDenied, "Share", "Invalid share password")
}

impl ShareUseCase for ShareService {
    async fn create_shared_link(
        &self,
        user_id: Uuid,
        dto: CreateShareDto,
    ) -> Result<ShareDto, DomainError> {
        if dto.max_downloads == Some(0) {
            return Err(ShareServiceError::Validation(
                "max_downloads must be at least 1".to_string(),
            )
            .into());
        }

        let item_type = ShareItemType::try_from(dto.item_type.as_str())
            .map_err(|e| ShareServiceError::InvalidItemType(e.to_string()))?;

        self.verify_item_exists(&dto.item_id, &item_type).await?;

        // AuthZ: only callers with `Share` on the resource may mint a
        // public link. Without this gate, an ex-Viewer who kept a
        // guessed UUID could launder a temporary read into a
        // permanent anonymous URL that survives their own grant
        // revocation. `Permission::Share` is bundled with the
        // `owner` and `editor` role_grants only. `require` returns
        // `not_found` on denial (anti-enum, matches the shape used
        // by every other share route). See `docs/plan/authz_audit/`.
        let item_uuid_for_authz = Uuid::parse_str(&dto.item_id)
            .map_err(|_| ShareServiceError::Validation("Invalid item UUID".to_string()))?;
        let resource_for_authz = match item_type {
            ShareItemType::File => Resource::File(item_uuid_for_authz),
            ShareItemType::Folder => Resource::Folder(item_uuid_for_authz),
        };
        self.authorization
            .require(
                Subject::User(user_id),
                Permission::Share,
                resource_for_authz,
            )
            .await?;

        // D5: `forbid_public_links` policy gate. The drive owner can
        // disable anonymous-link creation on every resource in their
        // drive without per-resource intervention. Lookup is one JOIN
        // (`get_policies_for_file` / `_for_folder` — single round-trip);
        // the decision + audit + canonical error live on
        // `DrivePolicies::refuse_public_links` so every public-link entry
        // point (future NC OCS share, etc.) refuses with the same shape.
        let item_uuid = Uuid::parse_str(&dto.item_id)
            .map_err(|_| ShareServiceError::Validation("Invalid item UUID".to_string()))?;
        let (policies, gate_ctx) = self
            .link_policies(user_id, link_target(&item_type, item_uuid))
            .await?;
        policies.refuse_public_links(gate_ctx)?;

        // A link may exist (checked above) — now: may it be handed out
        // without a secret, and may it outlive the drive's cap?
        //
        // Refuse rather than clamp. The share dialog reads the drive's
        // effective policies and caps its own expiry picker, so the limit is
        // visible before the user commits; silently handing back a link that
        // expires sooner than they asked for would be a dialog quietly
        // disagreeing with the person using it.
        //
        // Write-time only, like every other policy gate. Links minted
        // before the policy tightened keep working — the consistency job
        // reports them rather than this path revoking them.
        policies.refuse_passwordless_link(
            gate_ctx,
            !dto.password.as_deref().unwrap_or("").is_empty(),
        )?;
        policies.refuse_link_expiry(gate_ctx, dto.expires_at)?;

        let password_hash = match dto.password {
            Some(p) => Some(self.hash_password_async(&p).await?),
            None => None,
        };

        let share = Share::new(
            dto.item_id.clone(),
            dto.item_name.clone(),
            item_type,
            user_id,
            password_hash,
        )
        .map_err(|e| ShareServiceError::Validation(e.to_string()))?
        .with_max_downloads(dto.max_downloads);

        let saved_share = self
            .share_repository
            .save_share(&share)
            .await
            .map_err(|e| ShareServiceError::Repository(e.to_string()))?;

        // Anonymous link tokens always get the Viewer role (read-only).
        // The `trg_cleanup_grants_token` trigger cleans up this grant when
        // the share row is later deleted.
        let item_id_uuid = Uuid::parse_str(saved_share.item_id())
            .map_err(|_| ShareServiceError::Validation("Invalid item UUID".to_string()))?;
        let resource = match saved_share.item_type() {
            ShareItemType::File => Resource::File(item_id_uuid),
            ShareItemType::Folder => Resource::Folder(item_id_uuid),
        };
        // `dto.expires_at` is already `DateTime<Utc>` on the wire now.
        let expires_dt = dto.expires_at;
        self.authorization
            .set_role(
                user_id,
                Subject::Token(saved_share.id()),
                Role::Viewer,
                resource,
                expires_dt,
            )
            .await
            .map_err(|e| ShareServiceError::Repository(e.to_string()))?;

        // Sharer's search cache no longer reflects `is_shared` truthfully
        // for the affected resource — flush their entries. Recipients are
        // still stale-until-TTL (see the struct field comment).
        if let Some(search) = &self.search {
            search.invalidate_for_user(user_id).await;
        }

        // Return DTO with the requested expires_at (grant subquery on the share
        // row would return NULL at this point since INSERT ran before the grant).
        let mut response = ShareDto::from_entity(&saved_share, &self.base_url);
        response.expires_at = dto.expires_at;
        Ok(response)
    }

    async fn get_shared_link(&self, id: Uuid, requester_id: Uuid) -> Result<ShareDto, DomainError> {
        // SECURITY: ownership-verified lookup — returns 404 if the share
        // doesn't exist OR belongs to another user.
        let share = self.fetch_owned_share(id, requester_id).await?;

        // Check if it has expired
        if share.is_expired() {
            return Err(ShareServiceError::Expired.into());
        }

        // Convert the entity to DTO for the response
        Ok(ShareDto::from_entity(&share, &self.base_url))
    }

    async fn get_shared_link_by_token(&self, token: &str) -> Result<ShareDto, DomainError> {
        Ok(self.get_shared_link_with_unlock(token, None).await?.share)
    }

    async fn get_shared_links_for_item(
        &self,
        item_id: &str,
        item_type: &ShareItemType,
        requester_id: Uuid,
    ) -> Result<Vec<ShareDto>, DomainError> {
        // SECURITY: only return shares created by the requester
        let shares = self
            .share_repository
            .find_shares_by_item_for_user(item_id, item_type, requester_id)
            .await
            .map_err(|e| ShareServiceError::Repository(e.to_string()))?;

        // Filter out expired links
        let active_shares: Vec<Share> = shares.into_iter().filter(|s| !s.is_expired()).collect();

        // Convert the entities to DTOs for the response
        let share_dtos = active_shares
            .iter()
            .map(|s| ShareDto::from_entity(s, &self.base_url))
            .collect();

        Ok(share_dtos)
    }

    async fn update_shared_link(
        &self,
        id: Uuid,
        requester_id: Uuid,
        dto: UpdateShareDto,
    ) -> Result<ShareDto, DomainError> {
        // SECURITY: ownership-verified lookup — prevents IDOR
        let mut share = self.fetch_owned_share(id, requester_id).await?;

        if dto.password.is_some() || dto.expires_at.is_some() || dto.max_downloads.is_some() {
            let item_id = Uuid::parse_str(share.item_id())
                .map_err(|_| ShareServiceError::Validation("Invalid item UUID".to_string()))?;
            // The token can hold grants on other items too, and password and end
            // date hold for all of them.
            let mut targets = vec![link_target(share.item_type(), item_id)];
            for grant in self
                .authorization
                .list_incoming_grants(Subject::Token(share.id()))
                .await?
            {
                if !targets.contains(&grant.resource) {
                    targets.push(grant.resource);
                }
            }
            for target in targets {
                let (policies, gate_ctx) = match self.link_policies(requester_id, target).await {
                    Ok(found) => found,
                    // The item is gone, so nothing there needs protection.
                    Err(e) if e.kind == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                refuse_loosening_edit(&policies, gate_ctx, &share, &dto)?;
            }
        }

        // Update password if provided (async, semaphore-bounded)
        if let Some(password) = dto.password {
            let password_hash = if password.is_empty() {
                None
            } else {
                Some(self.hash_password_async(&password).await?)
            };
            share = share.with_password(password_hash);
        }

        if let Some(limit) = dto.max_downloads {
            if limit == Some(0) {
                return Err(ShareServiceError::Validation(
                    "max_downloads must be at least 1".to_string(),
                )
                .into());
            }
            share = share.with_max_downloads(limit);
        }

        // Expiry is managed at the grant level; update all grants for this token.
        // `dto.expires_at` already arrives as `DateTime<Utc>`.
        let new_expires_at = dto.expires_at;
        if dto.expires_at.is_some() {
            self.authorization
                .set_expiry_for_subject(Subject::Token(share.id()), new_expires_at)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
        }

        let updated_share = self
            .share_repository
            .update_share(&share)
            .await
            .map_err(|e| ShareServiceError::Repository(e.to_string()))?;

        // Stops unlocks made under the previous password at once.
        self.password_versions
            .insert(share.id(), self.password_version(&updated_share));

        // Use the requested expires_at for the response (subquery in update_share
        // runs before set_expiry_for_subject committed, so entity may lag).
        let mut response = ShareDto::from_entity(&updated_share, &self.base_url);
        if dto.expires_at.is_some() {
            response.expires_at = dto.expires_at;
        }
        Ok(response)
    }

    async fn delete_shared_link(&self, id: Uuid, requester_id: Uuid) -> Result<(), DomainError> {
        // SECURITY: ownership-verified delete — only the creator can remove
        self.share_repository
            .delete_share_for_user(id, requester_id)
            .await?;

        // SECURITY: the token grant backing this share is removed by the
        // `trg_cleanup_role_grants_token` trigger on `storage.shares` — in
        // the DATABASE, so it never passes through `PgAclEngine::clear_role`
        // and never triggers the cascade-cache flush that `clear_role` does
        // for every other File/Folder revocation.
        //
        // The row disappearing is not enough: `cascade_grant_cache` is keyed
        // by decision, and a visitor who loaded one thumbnail has already
        // seeded `(Token(share), File(id), Read) => true`. Without this flush
        // the revoked link keeps working until that entry's 30 s TTL expires.
        //
        // This was latent until the share ring landed — token grants were
        // written at share creation and never read at request time, so a
        // stale token decision could not be consulted. Now it can.
        //
        // Flush-all mirrors `clear_role`: the cache cannot be targeted
        // without walking an unbounded set of descendants, and share
        // revocation is rare next to the thumbnail reads the cache serves.
        self.authorization
            .invalidate_cascade_grant_cache_all()
            .await;

        // Sharer's search cache no longer reflects `is_shared` truthfully
        // for the affected resource — flush their entries. Recipients are
        // still stale-until-TTL (see the struct field comment).
        if let Some(search) = &self.search {
            search.invalidate_for_user(requester_id).await;
        }

        Ok(())
    }

    async fn get_user_shared_links(
        &self,
        user_id: Uuid,
        page: usize,
        per_page: usize,
    ) -> Result<PaginatedResponseDto<ShareDto>, DomainError> {
        // Calculate offset for pagination
        let offset = (page - 1) * per_page;

        // Find the user's shared links
        let (shares, total) = self
            .share_repository
            .find_shares_by_user(user_id, offset, per_page)
            .await
            .map_err(|e| ShareServiceError::Repository(e.to_string()))?;

        // Convert the entities to DTOs
        let share_dtos: Vec<ShareDto> = shares
            .iter()
            .map(|s| ShareDto::from_entity(s, &self.base_url))
            .collect();

        // Create the paginated result
        let paginated = PaginatedResponseDto::new(share_dtos, page, per_page, total);

        Ok(paginated)
    }

    async fn verify_shared_link_password(
        &self,
        token: &str,
        password: &str,
    ) -> Result<UnlockedShare, DomainError> {
        let share = self.find_unexpired_share(token).await?;

        // No password set means nothing to check.
        if let Some(hash) = share.password_hash()
            && !self.password_hasher.verify_password(password, hash).await?
        {
            return Err(reject_bad_password(&share));
        }

        // The version comes from the row just checked, not a fresh read: a
        // password changed meanwhile must not be credited to this visitor.
        Ok(UnlockedShare {
            password_version: self.password_version(&share),
            share: ShareDto::from_entity(&share, &self.base_url),
        })
    }

    async fn register_shared_link_access(&self, token: &str) -> Result<(), DomainError> {
        // One atomic UPDATE (see `ShareStoragePort::increment_access_count`).
        // 0 rows = missing or expired — collapsed into NotFound, same
        // response shape either way (anti-enumeration; the landing handler
        // discards this result regardless).
        let updated = self.share_repository.increment_access_count(token).await?;
        if updated == 0 {
            return Err(ShareServiceError::NotFound(format!(
                "Share with token {} not found or expired",
                token
            ))
            .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::infrastructure::repositories::pg::SubjectGroupPgRepository;
    use std::sync::Mutex;

    pub(super) fn service(pool: &Arc<sqlx::PgPool>) -> ShareService {
        let mut config = AppConfig::default();
        config.auth.jwt_secret = "test-secret-do-not-use-in-prod-minimum-32-chars".into();
        let folders = Arc::new(FolderDbRepository::new(pool.clone()));
        let files = Arc::new(FileBlobReadRepository::new_stub());
        ShareService::new(
            Arc::new(config),
            Arc::new(SharePgRepository::new(pool.clone())),
            files.clone(),
            folders.clone(),
            Arc::new(DrivePgRepository::new(pool.clone())),
            Arc::new(Argon2PasswordHasher::new(8, 1, 1)),
            Arc::new(PgAclEngine::new(
                pool.clone(),
                folders,
                files,
                Arc::new(SubjectGroupPgRepository::new(pool.clone())),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )),
            None,
        )
    }

    /// Never connects: enough where every password version is cached.
    fn offline_service() -> ShareService {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://oxicloud@127.0.0.1:1/oxicloud")
            .unwrap();
        service(&Arc::new(pool))
    }

    fn edit(password: Option<&str>, days: Option<i64>) -> UpdateShareDto {
        UpdateShareDto {
            password: password.map(Into::into),
            expires_at: days.map(|d| chrono::Utc::now() + chrono::Duration::days(d)),
            max_downloads: Some(Some(5)),
        }
    }

    /// A link with a password, 10 days left and at most 5 downloads.
    fn limited_share() -> Share {
        Share::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4().to_string(),
            None,
            ShareItemType::File,
            "token".into(),
            Some("$argon2id$stored".into()),
            Some((chrono::Utc::now().timestamp() + 10 * 86_400) as u64),
            0,
            Uuid::nil(),
            0,
            Some(5),
            0,
        )
    }

    fn check_edit(policies: &DrivePolicies, dto: UpdateShareDto) -> Result<(), ErrorKind> {
        let ctx = PublicLinkGateContext {
            caller_id: Uuid::nil(),
            item_type: "file",
            item_id: Uuid::nil(),
        };
        refuse_loosening_edit(policies, ctx, &limited_share(), &dto).map_err(|e| e.kind)
    }

    /// #912: the drive's link rules ran at creation only, so an edit could
    /// strip the password and set any expiry.
    #[test]
    fn an_edit_cannot_loosen_a_link_past_the_drive_policy() {
        let policies = DrivePolicies {
            require_public_link_password: true,
            max_public_link_days: Some(7),
            ..Default::default()
        };
        let check = |dto| check_edit(&policies, dto);
        let refused = Err(ErrorKind::UnsupportedOperation);

        assert_eq!(check(edit(Some(""), None)), refused);
        assert_eq!(check(edit(None, Some(365))), refused);
        // One good field must not carry a bad one through.
        assert_eq!(check(edit(Some("New-1!"), Some(365))), refused);
        assert_eq!(check(edit(Some("New-1!"), Some(1))), Ok(()));
        // Touches neither, so a link from before the rules stays editable.
        assert_eq!(check(edit(None, None)), Ok(()));
    }

    /// #912: a drive that forbids links left old ones free to be opened up.
    #[test]
    fn an_edit_only_tightens_a_link_where_links_are_forbidden() {
        let downloads = |max| UpdateShareDto {
            max_downloads: Some(max),
            ..edit(None, None)
        };
        for policies in [
            DrivePolicies {
                forbid_public_links: true,
                ..Default::default()
            },
            DrivePolicies {
                forbid_sharing: true,
                ..Default::default()
            },
        ] {
            let check = |dto| check_edit(&policies, dto);
            let refused = Err(ErrorKind::UnsupportedOperation);
            assert_eq!(check(edit(Some(""), None)), refused);
            assert_eq!(check(edit(None, Some(20))), refused);
            assert_eq!(check(downloads(Some(6))), refused);
            assert_eq!(check(downloads(None)), refused);
            assert_eq!(check(edit(Some("New-1!"), Some(2))), Ok(()));
            assert_eq!(check(downloads(Some(1))), Ok(()));
        }
    }

    /// #912: a ring kept opening a link after its password had changed.
    #[tokio::test]
    async fn live_ring_drops_a_link_whose_password_changed() {
        let svc = offline_service();
        let (rotated, other) = (Uuid::new_v4(), Uuid::new_v4());
        svc.password_versions.insert(rotated, Some("old".into()));
        svc.password_versions.insert(other, None);
        let ring = svc.grant_ring(None, rotated, Some("old".into())).unwrap();
        let ring = svc.grant_ring(Some(&ring), other, None).unwrap();
        let live = async || svc.live_ring(&ring).await.unwrap().unwrap().shares;

        assert_eq!(live().await, vec![rotated, other]);
        svc.password_versions.insert(rotated, Some("new".into()));
        assert_eq!(live().await, vec![other]);
    }

    /// An unreadable password must neither open the link nor pass for "none".
    #[tokio::test]
    async fn live_ring_fails_when_the_password_cannot_be_read() {
        let svc = offline_service();
        let ring = svc.grant_ring(None, Uuid::new_v4(), None).unwrap();
        assert!(svc.live_ring(&ring).await.is_err());
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// #912: guessing link passwords left no trace in the audit log.
    #[test]
    fn a_wrong_link_password_is_audited_without_the_token() {
        let share = Share::new(
            Uuid::new_v4().to_string(),
            None,
            ShareItemType::File,
            Uuid::new_v4(),
            Some("$argon2id$stored".into()),
        )
        .unwrap();

        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let err = tracing::subscriber::with_default(subscriber, || reject_bad_password(&share));
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();

        // The handler maps this kind and wording to 401.
        assert_eq!(err.kind, ErrorKind::AccessDenied);
        assert!(err.message.contains("password"));
        assert!(log.contains("audit"), "{log}");
        assert!(log.contains("share.verify_rejected"), "{log}");
        assert!(log.contains("bad_password"), "{log}");
        assert!(log.contains(&share.id().to_string()), "{log}");
        assert!(!log.contains(share.token()), "{log}");
        assert!(!log.contains("argon2id"), "{log}");
    }
}

/// The real `ShareService` against Postgres; the module below tests a mirror.
#[cfg(all(test, feature = "integration_tests"))]
mod link_edit_integration_tests {
    use super::link_tests::service;
    use super::*;
    use sqlx::PgPool;

    async fn test_pool() -> Arc<PgPool> {
        let url = crate::integration_test_support::test_db_url();
        Arc::new(PgPool::connect(&url).await.expect("connect to test DB"))
    }

    struct Link {
        id: Uuid,
        token: String,
        owner: Uuid,
        drive: Uuid,
    }

    /// A passwordless link without expiry, on a drive with these policies.
    async fn seed(pool: &PgPool, policies: &str) -> Link {
        let owner: Uuid = sqlx::query_scalar("SELECT id FROM auth.users LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("test DB must have a user");
        // One transaction: the orphan-root trigger fires at COMMIT.
        let mut tx = pool.begin().await.unwrap();
        let drive: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.drives (kind, policies) VALUES ('personal', $1::jsonb) RETURNING id",
        )
        .bind(policies)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let root: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, drive_id, created_by, updated_by)
             VALUES ('link-edit-test', $1, $2, $2) RETURNING id",
        )
        .bind(drive)
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET root_folder_id = $1 WHERE id = $2")
            .bind(root)
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO storage.role_grants
                 (subject_type, subject_id, resource_type, resource_id, role, granted_by)
             VALUES ('user', $1, 'drive', $2, 'owner', $1)",
        )
        .bind(owner)
        .bind(drive)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let share = Share::new(root.to_string(), None, ShareItemType::Folder, owner, None).unwrap();
        SharePgRepository::new(Arc::new(pool.clone()))
            .save_share(&share)
            .await
            .unwrap();
        Link {
            id: share.id(),
            token: share.token().to_string(),
            owner,
            drive,
        }
    }

    async fn cleanup(pool: &PgPool, link: &Link) {
        for (sql, id) in [
            ("DELETE FROM storage.shares WHERE id = $1", link.id),
            (
                "DELETE FROM storage.folders WHERE drive_id = $1",
                link.drive,
            ),
            ("DELETE FROM storage.drives WHERE id = $1", link.drive),
        ] {
            sqlx::query(sql).bind(id).execute(pool).await.ok();
        }
    }

    fn edit() -> UpdateShareDto {
        UpdateShareDto {
            password: None,
            expires_at: None,
            max_downloads: None,
        }
    }

    fn password(p: &str) -> UpdateShareDto {
        UpdateShareDto {
            password: Some(p.into()),
            ..edit()
        }
    }

    /// A link can be granted on an item of another drive too. Password and end
    /// date hold for all its grants, so the rules of both drives count.
    #[tokio::test]
    async fn an_edit_follows_the_rules_of_every_drive_the_link_opens() {
        let pool = test_pool().await;
        let link = seed(&pool, "{}").await;
        let strict = seed(
            &pool,
            r#"{"require_public_link_password": true, "max_public_link_days": 7}"#,
        )
        .await;
        let svc = service(&pool);
        svc.update_shared_link(link.id, link.owner, password("LinkPass-1!"))
            .await
            .expect("setting a password");
        // An ended grant counts: a new end date brings it back.
        sqlx::query(
            "INSERT INTO storage.role_grants
                 (subject_type, subject_id, resource_type, resource_id, role, granted_by, expires_at)
             SELECT 'token', $1, 'folder', root_folder_id, 'viewer', $2, now() - interval '1 day'
               FROM storage.drives WHERE id = $3",
        )
        .bind(link.id)
        .bind(link.owner)
        .bind(strict.drive)
        .execute(pool.as_ref())
        .await
        .unwrap();

        // Left over from an item that is gone; the link stays editable.
        sqlx::query(
            "INSERT INTO storage.role_grants
                 (subject_type, subject_id, resource_type, resource_id, role, granted_by)
             VALUES ('token', $1, 'file', gen_random_uuid(), 'viewer', $2)",
        )
        .bind(link.id)
        .bind(link.owner)
        .execute(pool.as_ref())
        .await
        .unwrap();

        let expiry = |days| UpdateShareDto {
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(days)),
            ..edit()
        };
        let cleared = svc
            .update_shared_link(link.id, link.owner, password(""))
            .await;
        let too_long = svc
            .update_shared_link(link.id, link.owner, expiry(365))
            .await;
        let allowed = svc.update_shared_link(link.id, link.owner, expiry(1)).await;
        cleanup(&pool, &link).await;
        cleanup(&pool, &strict).await;

        let kinds = [cleared, too_long].map(|r| r.map(|_| ()).map_err(|e| e.kind));
        assert_eq!(
            kinds,
            [
                Err(ErrorKind::UnsupportedOperation),
                Err(ErrorKind::UnsupportedOperation)
            ]
        );
        allowed.expect("within the rules of both drives");
    }

    /// #912: the drive's link rules ran at creation only, so an edit could
    /// strip the password and set any expiry.
    #[tokio::test]
    async fn an_edit_cannot_loosen_a_link_past_the_drive_policy() {
        let pool = test_pool().await;
        let link = seed(
            &pool,
            r#"{"require_public_link_password": true, "max_public_link_days": 7}"#,
        )
        .await;
        let svc = service(&pool);
        let expiry = |days| UpdateShareDto {
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(days)),
            ..edit()
        };

        // The link predates the rules; an edit of something else passes.
        let other = UpdateShareDto {
            max_downloads: Some(Some(5)),
            ..edit()
        };
        let untouched = svc.update_shared_link(link.id, link.owner, other).await;
        let set = svc
            .update_shared_link(link.id, link.owner, password("LinkPass-1!"))
            .await;
        let cleared = svc
            .update_shared_link(link.id, link.owner, password(""))
            .await;
        let too_long = svc
            .update_shared_link(link.id, link.owner, expiry(365))
            .await;
        let allowed = svc.update_shared_link(link.id, link.owner, expiry(1)).await;
        cleanup(&pool, &link).await;

        assert!(!untouched.expect("unrelated edit").has_password);
        assert!(set.expect("setting a password").has_password);
        let refused = |r: Result<ShareDto, DomainError>, what: &str| {
            let e = r.expect_err(what);
            assert_eq!(e.kind, ErrorKind::UnsupportedOperation, "{what}: {e}");
        };
        refused(cleared, "clearing the password");
        refused(too_long, "expiry past the cap");
        assert!(allowed.expect("expiry inside the cap").has_password);
    }

    /// #912: rotating a link's password left everyone in who had used the old
    /// one, through the ring and through the unlock cookie.
    #[tokio::test]
    async fn a_new_password_ends_unlocks_made_with_the_old_one() {
        let pool = test_pool().await;
        let link = seed(&pool, "{}").await;
        let svc = service(&pool);
        let set = |p| svc.update_shared_link(link.id, link.owner, password(p));
        let shares = |r: Result<Option<share_ring::Ring>, DomainError>| r.unwrap().unwrap().shares;

        set("OldPass-123!").await.unwrap();
        let old = svc
            .verify_shared_link_password(&link.token, "OldPass-123!")
            .await
            .unwrap();
        let cookie = svc
            .issue_unlock_jwt(&link.token, old.password_version.as_deref())
            .unwrap();
        let ring = svc.grant_ring(None, link.id, old.password_version).unwrap();
        let before = shares(svc.live_ring(&ring).await);
        let cookie_before = svc
            .get_shared_link_with_unlock(&link.token, Some(&cookie))
            .await;

        set("NewPass-456!").await.unwrap();
        let after = shares(svc.live_ring(&ring).await);
        // No cached version here: this one reads the database.
        let after_restart = shares(service(&pool).live_ring(&ring).await);
        let cookie_after = svc
            .get_shared_link_with_unlock(&link.token, Some(&cookie))
            .await;
        let old_password = svc
            .verify_shared_link_password(&link.token, "OldPass-123!")
            .await;
        let new = svc
            .verify_shared_link_password(&link.token, "NewPass-456!")
            .await
            .unwrap();
        let ring = svc
            .grant_ring(Some(&ring), link.id, new.password_version)
            .unwrap();
        let again = shares(svc.live_ring(&ring).await);
        cleanup(&pool, &link).await;

        assert_eq!(before, vec![link.id]);
        assert!(cookie_before.is_ok());
        assert!(after.is_empty(), "ring from the old password");
        assert!(after_restart.is_empty(), "same, read from the database");
        assert!(cookie_after.is_err(), "unlock cookie from the old password");
        assert!(old_password.is_err());
        assert_eq!(again, vec![link.id], "the new password unlocks");
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::application::ports::auth_ports::PasswordHasherPort;
    use crate::application::ports::share_ports::ShareStoragePort;
    use crate::application::ports::storage_ports::FileReadPort;
    use crate::common::config::AppConfig;
    use crate::domain::repositories::folder_repository::FolderRepository;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// Test-only service that mirrors `ShareService` logic but accepts generic repos.
    struct ShareServiceForTest<SR, FR, FoR, PH> {
        #[allow(dead_code)]
        config: Arc<AppConfig>,
        base_url: String,
        share_repository: Arc<SR>,
        file_repository: Arc<FR>,
        folder_repository: Arc<FoR>,
        password_hasher: Arc<PH>,
        hash_semaphore: Arc<Semaphore>,
    }

    impl<SR, FR, FoR, PH> ShareServiceForTest<SR, FR, FoR, PH>
    where
        SR: ShareStoragePort,
        FR: FileReadPort,
        FoR: FolderRepository,
        PH: PasswordHasherPort,
    {
        fn new(
            config: Arc<AppConfig>,
            share_repository: Arc<SR>,
            file_repository: Arc<FR>,
            folder_repository: Arc<FoR>,
            password_hasher: Arc<PH>,
        ) -> Self {
            Self {
                base_url: config.base_url(),
                config,
                share_repository,
                file_repository,
                folder_repository,
                password_hasher,
                hash_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HASHES)),
            }
        }

        async fn verify_item_exists(
            &self,
            item_id: &str,
            item_type: &ShareItemType,
        ) -> Result<(), ShareServiceError> {
            match item_type {
                ShareItemType::File => {
                    self.file_repository.get_file(item_id).await.map_err(|_| {
                        ShareServiceError::ItemNotFound(format!(
                            "File with ID {} not found",
                            item_id
                        ))
                    })?;
                }
                ShareItemType::Folder => {
                    self.folder_repository
                        .get_folder(item_id)
                        .await
                        .map_err(|_| {
                            ShareServiceError::ItemNotFound(format!(
                                "Folder with ID {} not found",
                                item_id
                            ))
                        })?;
                }
            }
            Ok(())
        }

        async fn hash_password_async(&self, password: &str) -> Result<String, DomainError> {
            let _permit = self.hash_semaphore.acquire().await.map_err(|_| {
                DomainError::internal_error("ShareService", "Hash semaphore closed".to_string())
            })?;
            self.password_hasher.hash_password(password).await
        }
    }

    impl<SR, FR, FoR, PH> ShareUseCase for ShareServiceForTest<SR, FR, FoR, PH>
    where
        SR: ShareStoragePort,
        FR: FileReadPort,
        FoR: FolderRepository,
        PH: PasswordHasherPort,
    {
        async fn create_shared_link(
            &self,
            user_id: Uuid,
            dto: CreateShareDto,
        ) -> Result<ShareDto, DomainError> {
            let item_type = ShareItemType::try_from(dto.item_type.as_str())
                .map_err(|e| ShareServiceError::InvalidItemType(e.to_string()))?;
            self.verify_item_exists(&dto.item_id, &item_type).await?;
            let password_hash = match dto.password {
                Some(p) => Some(self.hash_password_async(&p).await?),
                None => None,
            };
            let share = Share::new(
                dto.item_id.clone(),
                dto.item_name.clone(),
                item_type,
                user_id,
                password_hash,
            )
            .map_err(|e| ShareServiceError::Validation(e.to_string()))?;
            let saved_share = self
                .share_repository
                .save_share(&share)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            Ok(ShareDto::from_entity(&saved_share, &self.base_url))
        }

        async fn get_shared_link(
            &self,
            id: Uuid,
            requester_id: Uuid,
        ) -> Result<ShareDto, DomainError> {
            let share = self
                .share_repository
                .find_share_by_id_for_user(id, requester_id)
                .await
                .map_err(|e| {
                    ShareServiceError::NotFound(format!("Share {} not found: {}", id, e))
                })?;
            if share.is_expired() {
                return Err(ShareServiceError::Expired.into());
            }
            Ok(ShareDto::from_entity(&share, &self.base_url))
        }

        async fn get_shared_link_by_token(&self, token: &str) -> Result<ShareDto, DomainError> {
            let share = self
                .share_repository
                .find_share_by_token(token)
                .await
                .map_err(|e| {
                    ShareServiceError::NotFound(format!("Share token {} not found: {}", token, e))
                })?;
            if share.is_expired() {
                return Err(ShareServiceError::Expired.into());
            }
            Ok(ShareDto::from_entity(&share, &self.base_url))
        }

        async fn get_shared_links_for_item(
            &self,
            item_id: &str,
            item_type: &ShareItemType,
            requester_id: Uuid,
        ) -> Result<Vec<ShareDto>, DomainError> {
            let shares = self
                .share_repository
                .find_shares_by_item_for_user(item_id, item_type, requester_id)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            Ok(shares
                .into_iter()
                .filter(|s| !s.is_expired())
                .map(|s| ShareDto::from_entity(&s, &self.base_url))
                .collect())
        }

        async fn update_shared_link(
            &self,
            id: Uuid,
            requester_id: Uuid,
            dto: UpdateShareDto,
        ) -> Result<ShareDto, DomainError> {
            let mut share = self
                .share_repository
                .find_share_by_id_for_user(id, requester_id)
                .await
                .map_err(|e| {
                    ShareServiceError::NotFound(format!("Share {} not found: {}", id, e))
                })?;
            if let Some(password) = dto.password {
                let hash = if password.is_empty() {
                    None
                } else {
                    Some(self.hash_password_async(&password).await?)
                };
                share = share.with_password(hash);
            }
            let updated = self
                .share_repository
                .update_share(&share)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            Ok(ShareDto::from_entity(&updated, &self.base_url))
        }

        async fn delete_shared_link(
            &self,
            id: Uuid,
            requester_id: Uuid,
        ) -> Result<(), DomainError> {
            self.share_repository
                .delete_share_for_user(id, requester_id)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            Ok(())
        }

        async fn get_user_shared_links(
            &self,
            user_id: Uuid,
            page: usize,
            per_page: usize,
        ) -> Result<PaginatedResponseDto<ShareDto>, DomainError> {
            let offset = (page - 1) * per_page;
            let (shares, total) = self
                .share_repository
                .find_shares_by_user(user_id, offset, per_page)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            let dtos = shares
                .iter()
                .map(|s| ShareDto::from_entity(s, &self.base_url))
                .collect();
            Ok(PaginatedResponseDto::new(dtos, page, per_page, total))
        }

        async fn verify_shared_link_password(
            &self,
            token: &str,
            password: &str,
        ) -> Result<UnlockedShare, DomainError> {
            let share = self
                .share_repository
                .find_share_by_token(token)
                .await
                .map_err(|e| {
                    ShareServiceError::NotFound(format!("Share token {} not found: {}", token, e))
                })?;
            if share.is_expired() {
                return Err(ShareServiceError::Expired.into());
            }
            if let Some(hash) = share.password_hash() {
                let valid = self.password_hasher.verify_password(password, hash).await?;
                if !valid {
                    return Err(DomainError::new(
                        crate::common::errors::ErrorKind::AccessDenied,
                        "Share",
                        "Invalid share password",
                    ));
                }
            }
            Ok(UnlockedShare {
                share: ShareDto::from_entity(&share, &self.base_url),
                password_version: None,
            })
        }

        async fn register_shared_link_access(&self, token: &str) -> Result<(), DomainError> {
            let share = self
                .share_repository
                .find_share_by_token(token)
                .await
                .map_err(|e| {
                    ShareServiceError::NotFound(format!("Share token {} not found: {}", token, e))
                })?;
            if share.is_expired() {
                return Err(ShareServiceError::Expired.into());
            }
            let updated = share.increment_access_count();
            self.share_repository
                .update_share(&updated)
                .await
                .map_err(|e| ShareServiceError::Repository(e.to_string()))?;
            Ok(())
        }
    }

    struct MockPasswordHasher;

    impl PasswordHasherPort for MockPasswordHasher {
        async fn hash_password(&self, password: &str) -> Result<String, DomainError> {
            Ok(format!("hashed_{}", password))
        }

        async fn verify_password(&self, _password: &str, _hash: &str) -> Result<bool, DomainError> {
            Ok(true)
        }
    }

    struct MockFileRepository;
    struct MockFolderRepository;

    impl FileReadPort for MockFileRepository {
        async fn get_file(
            &self,
            id: &str,
        ) -> Result<crate::domain::entities::file::File, DomainError> {
            if id == "test_file_id" {
                let file = crate::domain::entities::file::File::new(
                    id.to_string(),
                    "test.txt".to_string(),
                    crate::domain::services::path_service::StoragePath::from_string(
                        "/path/to/test.txt",
                    ),
                    123,
                    "text/plain".to_string(),
                    None,
                )
                .unwrap();
                Ok(file)
            } else {
                Err(DomainError::not_found("File", id))
            }
        }

        async fn get_file_or_trashed(
            &self,
            _id: &str,
        ) -> Result<crate::domain::entities::file::File, DomainError> {
            unimplemented!()
        }

        async fn list_files(
            &self,
            _folder_id: Option<&str>,
        ) -> Result<Vec<crate::domain::entities::file::File>, DomainError> {
            unimplemented!()
        }

        async fn get_file_stream(
            &self,
            _id: &str,
        ) -> Result<
            Box<dyn futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>,
            DomainError,
        > {
            unimplemented!()
        }

        async fn get_file_range_stream(
            &self,
            _id: &str,
            _start: u64,
            _end: Option<u64>,
        ) -> Result<
            Box<dyn futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>,
            DomainError,
        > {
            unimplemented!()
        }

        async fn get_file_path(
            &self,
            _id: &str,
        ) -> Result<crate::domain::services::path_service::StoragePath, DomainError> {
            unimplemented!()
        }

        async fn get_parent_folder_id(
            &self,
            _path: &str,
            _drive_id: uuid::Uuid,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }

        async fn get_folder_id_by_path(
            &self,
            _folder_path: &str,
            _drive_id: uuid::Uuid,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }

        async fn get_blob_hash(&self, _file_id: &str) -> Result<String, DomainError> {
            Ok(String::new())
        }

        async fn search_files_paginated(
            &self,
            _folder_id: Option<&str>,
            _criteria: &crate::application::dtos::search_dto::SearchCriteriaDto,
            _user_id: Uuid,
        ) -> Result<
            (
                Vec<crate::domain::entities::file::File>,
                Vec<(bool, bool)>,
                usize,
            ),
            DomainError,
        > {
            Ok((Vec::new(), Vec::new(), 0))
        }

        async fn stream_files_in_subtree(
            &self,
            _folder_id: &str,
        ) -> Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = Result<crate::domain::entities::file::File, DomainError>,
                        > + Send,
                >,
            >,
            DomainError,
        > {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    impl FolderRepository for MockFolderRepository {
        async fn create_folder(
            &self,
            _name: String,
            _parent_id: Option<String>,
            _caller_id: uuid::Uuid,
        ) -> Result<crate::domain::entities::folder::Folder, DomainError> {
            unimplemented!()
        }

        async fn get_folder(
            &self,
            id: &str,
        ) -> Result<crate::domain::entities::folder::Folder, DomainError> {
            if id == "test_folder_id" {
                let folder = crate::domain::entities::folder::Folder::new(
                    id.to_string(),
                    "test".to_string(),
                    crate::domain::services::path_service::StoragePath::from_string(
                        "/path/to/test",
                    ),
                    None,
                )
                .unwrap();
                Ok(folder)
            } else {
                Err(DomainError::not_found("Folder", id))
            }
        }

        async fn get_folder_by_path(
            &self,
            _storage_path: &crate::domain::services::path_service::StoragePath,
            _drive_id: uuid::Uuid,
        ) -> Result<crate::domain::entities::folder::Folder, DomainError> {
            unimplemented!()
        }

        async fn list_folders(
            &self,
            _parent_id: Option<&str>,
        ) -> Result<Vec<crate::domain::entities::folder::Folder>, DomainError> {
            unimplemented!()
        }

        async fn list_root_folders_for_caller(
            &self,
            _caller_id: Uuid,
        ) -> Result<Vec<crate::domain::entities::folder::Folder>, DomainError> {
            unimplemented!()
        }

        async fn list_folders_paginated(
            &self,
            _parent_id: Option<&str>,
            _offset: usize,
            _limit: usize,
            _include_total: bool,
        ) -> Result<(Vec<crate::domain::entities::folder::Folder>, Option<usize>), DomainError>
        {
            unimplemented!()
        }

        async fn list_root_folders_for_caller_paginated(
            &self,
            _caller_id: Uuid,
            _offset: usize,
            _limit: usize,
            _include_total: bool,
        ) -> Result<(Vec<crate::domain::entities::folder::Folder>, Option<usize>), DomainError>
        {
            unimplemented!()
        }

        async fn rename_folder(
            &self,
            _id: &str,
            _new_name: String,
            _caller_id: Uuid,
        ) -> Result<crate::domain::entities::folder::Folder, DomainError> {
            unimplemented!()
        }

        async fn move_folder(
            &self,
            _id: &str,
            _new_parent_id: Option<&str>,
            _caller_id: Uuid,
        ) -> Result<crate::domain::entities::folder::Folder, DomainError> {
            unimplemented!()
        }

        async fn delete_folder(&self, _id: &str) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn folder_exists(
            &self,
            _storage_path: &crate::domain::services::path_service::StoragePath,
            _drive_id: uuid::Uuid,
        ) -> Result<bool, DomainError> {
            unimplemented!()
        }

        async fn get_folder_path(
            &self,
            _id: &str,
        ) -> Result<crate::domain::services::path_service::StoragePath, DomainError> {
            unimplemented!()
        }

        async fn move_to_trash(
            &self,
            _folder_id: &str,
            _caller_id: Uuid,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn restore_from_trash(
            &self,
            _folder_id: &str,
            _original_path: &str,
            _caller_id: Uuid,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn delete_folder_permanently(&self, _folder_id: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    struct MockShareRepository {
        shares: Mutex<HashMap<String, Share>>,
        tokens: Mutex<HashMap<String, String>>, // token -> id mapping
    }

    impl MockShareRepository {
        fn new() -> Self {
            Self {
                shares: Mutex::new(HashMap::new()),
                tokens: Mutex::new(HashMap::new()),
            }
        }
    }

    impl ShareStoragePort for MockShareRepository {
        async fn save_share(&self, share: &Share) -> Result<Share, DomainError> {
            let mut shares = self.shares.lock().unwrap();
            let mut tokens = self.tokens.lock().unwrap();

            shares.insert(share.id().to_string(), share.clone());
            tokens.insert(share.token().to_string(), share.id().to_string());

            Ok(share.clone())
        }

        async fn find_share_by_token(&self, token: &str) -> Result<Share, DomainError> {
            let tokens = self.tokens.lock().unwrap();
            let shares = self.shares.lock().unwrap();

            let id = tokens
                .get(token)
                .ok_or_else(|| DomainError::not_found("Share", token))?;

            shares
                .get(id)
                .cloned()
                .ok_or_else(|| DomainError::not_found("Share", id.as_str()))
        }

        async fn find_share_by_id_for_user(
            &self,
            id: Uuid,
            user_id: Uuid,
        ) -> Result<Share, DomainError> {
            let shares = self.shares.lock().unwrap();
            let id_str = id.to_string();
            shares
                .get(&id_str)
                .filter(|s| s.created_by() == user_id)
                .cloned()
                .ok_or_else(|| DomainError::not_found("Share", &id_str))
        }

        async fn delete_share_for_user(&self, id: Uuid, user_id: Uuid) -> Result<(), DomainError> {
            let mut shares = self.shares.lock().unwrap();
            let mut tokens = self.tokens.lock().unwrap();
            let id_str = id.to_string();

            let share = shares
                .get(&id_str)
                .filter(|s| s.created_by() == user_id)
                .ok_or_else(|| DomainError::not_found("Share", &id_str))?;

            tokens.remove(share.token());
            shares.remove(&id_str);
            Ok(())
        }

        async fn find_shares_by_item_for_user(
            &self,
            item_id: &str,
            item_type: &ShareItemType,
            user_id: Uuid,
        ) -> Result<Vec<Share>, DomainError> {
            let shares = self.shares.lock().unwrap();
            let type_str = item_type.to_string();
            let result: Vec<Share> = shares
                .values()
                .filter(|s| {
                    s.item_id() == item_id
                        && s.item_type().to_string() == type_str
                        && s.created_by() == user_id
                })
                .cloned()
                .collect();
            Ok(result)
        }

        async fn consume_download(&self, share_id: Uuid) -> Result<bool, DomainError> {
            let mut shares = self.shares.lock().unwrap();
            let Some(share) = shares.get_mut(&share_id.to_string()) else {
                return Ok(false);
            };
            let used = share.download_count();
            let max = share.max_downloads();
            if max.is_some_and(|limit| used >= u64::from(limit)) {
                return Ok(false);
            }
            *share = share.clone().with_download_count(used + 1);
            Ok(true)
        }

        async fn update_share(&self, share: &Share) -> Result<Share, DomainError> {
            let mut shares = self.shares.lock().unwrap();

            let id_str = share.id().to_string();
            if !shares.contains_key(&id_str) {
                return Err(DomainError::not_found("Share", &id_str));
            }

            shares.insert(id_str, share.clone());

            Ok(share.clone())
        }

        async fn find_shares_by_user(
            &self,
            user_id: Uuid,
            offset: usize,
            limit: usize,
        ) -> Result<(Vec<Share>, usize), DomainError> {
            let shares = self.shares.lock().unwrap();

            let user_shares: Vec<Share> = shares
                .values()
                .filter(|s| s.created_by() == user_id)
                .cloned()
                .collect();

            let total = user_shares.len();

            // Apply pagination
            let paginated = user_shares.into_iter().skip(offset).take(limit).collect();

            Ok((paginated, total))
        }
    }

    #[tokio::test]
    async fn test_create_shared_link() {
        let config = Arc::new(AppConfig::default());

        let share_repo = Arc::new(MockShareRepository::new());
        let file_repo = Arc::new(MockFileRepository);
        let folder_repo = Arc::new(MockFolderRepository);
        let password_hasher = Arc::new(MockPasswordHasher);

        let service =
            ShareServiceForTest::new(config, share_repo, file_repo, folder_repo, password_hasher);

        // Test creating a file share
        let dto = CreateShareDto {
            item_id: "test_file_id".to_string(),
            item_name: Some("test_file.txt".to_string()),
            item_type: "file".to_string(),
            password: Some("secret".to_string()),
            expires_at: None,
            max_downloads: None,
        };

        let result = service.create_shared_link(Uuid::new_v4(), dto).await;
        assert!(result.is_ok());

        let share_dto = result.unwrap();
        assert_eq!(share_dto.item_id, "test_file_id");
        assert_eq!(share_dto.item_type, "file");
        assert!(share_dto.has_password);
        assert!(share_dto.url.starts_with("http://127.0.0.1:8086/s/"));
    }
}
