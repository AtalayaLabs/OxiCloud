use crate::application::dtos::cursor::{CursorListResponse, CursorQuery, PageCursor};
use crate::application::dtos::display_helpers::ResourceCategory;
use crate::application::dtos::grant_dto::{
    GrantDto, ResourceContentDto, ResourceDto, ResourceTypeDto, RoleDto,
};
use crate::application::dtos::timestamp_helpers::{
    datetime_to_epoch, epoch_to_datetime, epoch_zero,
};
use crate::domain::entities::folder::Folder;
use crate::domain::services::authorization::ResourceKind;
use crate::domain::services::name_conflict::ConflictPolicy;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

/// DTO for folder creation requests
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateFolderDto {
    /// Name of the folder to create
    pub name: String,

    /// Parent folder ID (None for root level)
    pub parent_id: Option<String>,

    /// Conflict handling policy when a sibling already exists (`fail` by default,
    /// `rename` to atomically elect `name (2)`, `name (3)`, …).
    #[serde(default)]
    pub on_conflict: ConflictPolicy,
}

/// DTO for folder rename requests
#[derive(Debug, Deserialize, ToSchema)]
pub struct RenameFolderDto {
    /// New name for the folder
    pub name: String,
}

/// DTO for folder move requests
#[derive(Debug, Deserialize, ToSchema)]
pub struct MoveFolderDto {
    /// New parent folder ID (None for root level)
    pub parent_id: Option<String>,
}

/// Marks a folder as a mount (docs/plan/share-mounts.md § API).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MountDto {
    /// `"shared_folder"`, `"shared_drive"` or `"external"`.
    pub kind: String,
    /// Target folder the mount answers for; absent for external mounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<Uuid>,
    /// Drive of the target; absent for external mounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_drive_id: Option<Uuid>,
}

/// DTO for folder responses
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FolderDto {
    /// Folder ID
    pub id: String,

    /// Folder name
    pub name: String,

    /// Path to the folder (relative)
    pub path: String,

    /// Parent folder ID
    pub parent_id: Option<String>,

    /// Drive that owns this folder. The scope axis for path-based
    /// lookups across REST / WebDAV / NextCloud / CalDAV / CardDAV.
    /// Post-D0 `storage.folders.drive_id` is `NOT NULL`; stub /
    /// DTO-reconstructed folders carry `Uuid::nil()`.
    pub drive_id: Uuid,

    /// Creation timestamp (RFC 3339 UTC).
    pub created_at: DateTime<Utc>,

    /// Last modification timestamp (RFC 3339 UTC).
    ///
    /// The folder row's own `updated_at` — bumped by a rename or a move of
    /// *this* folder, not by anything happening inside it. For "did anything
    /// in this subtree change", use `tree_modified_at` below.
    pub modified_at: DateTime<Utc>,

    /// Descendant-rollup timestamp (RFC 3339 UTC): the most recent change
    /// anywhere in this folder's subtree.
    ///
    /// This is what a collection's content-modification time actually means —
    /// a folder's "content" is its children — so `D:getlastmodified` is
    /// sourced from here rather than from `modified_at`, which would report a
    /// rename of the folder itself as a content change. It is also the input
    /// to `etag` below, so the two agree by construction.
    ///
    /// See `docs/architecture/dates.md` § Collections.
    pub tree_modified_at: DateTime<Utc>,

    // ── Pre-computed display fields (Arc<str>: always identical values) ──
    /// Content category — a stable machine key, not display text; always
    /// "Folder". See `FileDto::category` for the contract.
    pub category: ResourceCategory,

    /// Opaque ETag for HTTP responses. Populated from `Folder::etag()`
    /// at conversion time so every WebDAV / NextCloud handler emits
    /// the same value, and exposed in REST JSON so the frontend can
    /// pass it back through `If-Match` on rename / move endpoints
    /// without a separate HEAD round-trip.
    pub etag: String,

    /// §14 provenance: user that originally created this folder.
    /// `None` when the referenced user has been deleted (FK is
    /// `ON DELETE SET NULL`) or for stub/legacy folders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Uuid>,

    /// §14 provenance: user that performed the most recent mutation
    /// that bumped `updated_at`. Authorship signal — distinct from
    /// `owner_id`. `None` when the referenced user is deleted or for
    /// stub/legacy folders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<Uuid>,

    /// Caller-scoped: `true` when the requesting user has favorited
    /// this folder. See `FileDto::is_favorite` for the full wire
    /// contract note (always present, never null; enrichment path
    /// covers listing rows via inline `EXISTS` and single-item
    /// endpoints via the `caller_flags` helper).
    pub is_favorite: bool,

    /// Resource-scoped: `true` when the folder has ANY explicit
    /// role-grant on it. Same wire contract as `is_favorite`.
    pub is_shared: bool,

    /// Present on mount rows only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = MountDto)]
    pub mount: Option<MountDto>,
}

impl From<Folder> for FolderDto {
    fn from(folder: Folder) -> Self {
        // Consume the entity by moving all fields — zero heap allocations
        // for id, name, path, parent_id (previously 3-4× .to_string()).
        let parts = folder.into_parts();

        // Single-allocation ETag straight from the owned parts. The old
        // shape (`folder.etag().to_string()`) built the String and then
        // cloned it — a pure double-alloc.
        let etag = Folder::compute_etag(&parts.id, parts.tree_modified_at);

        Self {
            id: parts.id,
            name: parts.name,
            path: parts.storage_path.into_joined(),
            parent_id: parts.parent_id,
            drive_id: parts.drive_id,
            // `Folder` keeps timestamps as epoch seconds internally;
            // on the wire the DTO is RFC 3339 UTC — convert once at
            // the DTO boundary. See `timestamp_helpers` for the rationale.
            created_at: epoch_to_datetime(parts.created_at),
            modified_at: epoch_to_datetime(parts.modified_at),
            tree_modified_at: epoch_to_datetime(parts.tree_modified_at),
            // Constant display field: refcount bump on an interned static
            // instead of a fresh Arc allocation per row.
            category: ResourceCategory::Folder,
            etag,
            created_by: parts.created_by,
            updated_by: parts.updated_by,
            // `From<Folder>` has no caller context. Handlers that
            // emit to the SPA MUST override via `caller_flags` before
            // Json response.
            is_favorite: false,
            is_shared: false,
            mount: None,
        }
    }
}

// To convert from FolderDto to Folder for batch handlers
impl From<FolderDto> for Folder {
    fn from(dto: FolderDto) -> Self {
        // `category` is a display field, not part of the domain entity,
        // and is ignored.
        Folder::from_dto(
            dto.id,
            dto.name,
            dto.path,
            dto.parent_id,
            datetime_to_epoch(dto.created_at),
            datetime_to_epoch(dto.modified_at),
        )
    }
}

impl FolderDto {
    /// Returns a copy of this DTO with the `path` field cleared.
    ///
    /// Used when a folder is returned to a share recipient: `path` reveals the
    /// full folder hierarchy above the shared folder which the recipient may
    /// not have access to.  `parent_id` is intentionally kept — it's needed
    /// for sub-folder navigation (covered by the cascade grant).
    #[must_use]
    pub fn without_hierarchy_info(self) -> Self {
        Self {
            path: String::new(),
            ..self
        }
    }

    /// Everything withheld from a caller holding only a share token.
    ///
    /// Strictly wider than [`Self::without_hierarchy_info`], which is used for
    /// signed-in share recipients: those callers have an account, so naming
    /// the people involved tells them nothing they could not ask the sharer.
    /// A public-share visitor is anonymous and may be anyone, so the owner's
    /// identifiers come off too.
    ///
    /// `created_by` / `updated_by` are bare UUIDs a visitor cannot resolve to
    /// a name — `/api/users/{id}` is off the anonymous allowlist. They are
    /// still worth withholding: they are *stable*, so the same id appearing
    /// across two unrelated public links correlates them to one person. That
    /// is a fact about the owner, disclosed to someone who only ever proved
    /// they hold a link.
    ///
    /// `parent_id` is deliberately kept — sub-folder navigation needs it, and
    /// it names a folder the cascade already grants.
    #[must_use]
    pub fn redacted_for_token(self) -> Self {
        Self {
            created_by: None,
            updated_by: None,
            ..self.without_hierarchy_info()
        }
    }

    /// Creates an empty folder DTO for stub implementations
    pub fn empty() -> Self {
        Self {
            mount: None,
            id: "stub-id".to_string(),
            name: "stub-folder".to_string(),
            path: "/stub/path".to_string(),
            parent_id: None,
            drive_id: Uuid::nil(),
            created_at: epoch_zero(),
            modified_at: epoch_zero(),
            tree_modified_at: epoch_zero(),
            category: ResourceCategory::Folder,
            etag: String::new(),
            created_by: None,
            updated_by: None,
            is_favorite: false,
            is_shared: false,
        }
    }
}

impl Default for FolderDto {
    fn default() -> Self {
        Self::empty()
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Cursor-paginated folder resources  (GET /api/folders/{id}/resources)
// ════════════════════════════════════════════════════════════════════════════

/// Raw row returned by the UNION ALL query that combines `storage.folders` and
/// `storage.files` for a given parent folder.  Used internally between the
/// repository and service/handler layers — never serialised directly.
pub struct FolderResourceRow {
    pub resource_type: String, // "folder" | "file"
    pub id: Uuid,
    pub name: String,
    /// Parent folder UUID (for both resource types).
    pub parent_id: Option<Uuid>,
    /// `None` for folders.
    pub mime_type: Option<String>,
    /// `-1` sentinel for folders (no physical size).
    pub size: i64,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
    /// Drive that owns this row. Same column as
    /// `storage.folders.drive_id` / `storage.files.drive_id`. Surfaced
    /// on the listing so a UI can tell when a child lives in a
    /// different drive than its parent (post-D6 cross-drive moves +
    /// copies make this reachable).
    pub drive_id: Uuid,
    /// Raw BLAKE3 content hash. `Some(_)` for file rows, `None` for
    /// folder rows. Populates `FileDto::content_hash` + `FileDto::etag`
    /// on the REST `/api/folders/{id}/resources` listing so API
    /// consumers can issue conditional requests against listed files.
    pub blob_hash: Option<String>,
    /// §14 provenance — who created the row. `None` when the creator was
    /// deleted (FK `ON DELETE SET NULL`). Populates
    /// `FileDto::created_by` / `FolderDto::created_by` on the listing so
    /// the UI can render the owner column without a follow-up query.
    pub created_by: Option<Uuid>,
    /// §14 provenance — who last touched the row.
    pub updated_by: Option<Uuid>,
    /// Caller-scoped: `true` when the requesting user has favorited
    /// this row. Populates `FileDto::is_favorite` / `FolderDto::is_favorite`
    /// on the listing without a follow-up query. Computed by the
    /// per-row `EXISTS` in `list_resources_paged`.
    pub is_favorite: bool,
    /// Resource-scoped: `true` when the row has any `storage.role_grants`
    /// entry — link share (`subject_type = 'token'`), user grant, group
    /// grant, or any role. Populates `FileDto::is_shared` /
    /// `FolderDto::is_shared`.
    pub is_shared: bool,
    // Pre-computed sort fields — returned by the SQL for cursor construction.
    /// `LOWER(name)` used by `name`/`type` sorts.
    pub sort_str: String,
    /// `category_order` for files, `0` for folders.
    pub type_order: i64,
    /// `0` for folders, `1` for files (used by `name` sort to keep folders first).
    pub folder_first: i32,
    /// Share mount target (folder rows only; `None` for plain folders and files).
    pub mount_target_id: Option<Uuid>,
    /// Drive of the mount target.
    pub mount_target_drive_id: Option<Uuid>,
    /// `"shared_folder"` | `"shared_drive"` for mount rows.
    pub mount_kind: Option<String>,
}

/// Sort axis for `GET /api/folders/{id}/resources` (§7).
///
/// Typed rather than `Option<String>` so an unknown axis is refused at
/// wire-decode time instead of silently falling back to the default. See
/// [`crate::application::dtos::trash_dto::TrashOrderBy`] for why these are
/// per-endpoint enums rather than one shared union.
///
/// This is the folder-contents listing — the hot path behind `/files` —
/// and the endpoint where §2 found a keyset predicate reading one column
/// while the ORDER BY named another. Typing the axis is what stops the
/// query builder and the cursor builder disagreeing about it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FolderOrderBy {
    /// Default — alphabetical with folders before files (`folder_first`),
    /// which is what a file browser is expected to do.
    #[default]
    Name,
    /// Grouped by category (`category_order`: Folder, Image, …) then
    /// alphabetical within a category.
    Type,
    /// The item's content clock (`content_modified_at`) — §2 repointed
    /// this off `updated_at`, so a rename or move no longer resurfaces a
    /// row; only a real content change does.
    ModifiedAt,
    /// When the row was created on this server (immutable).
    CreatedAt,
    /// By byte size. Folders carry a `-1` sentinel so they cluster
    /// together rather than interleaving at zero.
    Size,
}

/// Opaque keyset-pagination cursor for `/api/folders/{id}/resources`.
///
/// Encoded as base64url-JSON (same scheme as [`GrantCursor`]).
/// Fields are sparse: only the sort-relevant ones are serialised.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderResourceCursor {
    /// Sort dimension active when this cursor was produced. Typed so the
    /// cursor's axis and the query's axis are one type and cannot drift —
    /// the keyset predicate and the ORDER BY must name the same column or
    /// pagination skips or repeats rows. This endpoint is where §2 found
    /// that hazard, so the type matters more here than anywhere else.
    ///
    /// Wire-compatible with the previous `String` form: snake_case
    /// serialises to the identical token, so existing cursors decode.
    #[serde(default)]
    pub order_by: FolderOrderBy,
    /// UUID of the last item on the previous page (tie-breaker).
    pub resource_id: Uuid,
    /// `LOWER(name)` for `name`/`type` sorts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_str: Option<String>,
    /// Multipurpose integer sort key:
    /// - `name`:  `folder_first` (0 = folder, 1 = file)
    /// - `type`:  `category_order` (0 = Folder, 100 = Image …)
    /// - `size`:  file size in bytes, -1 for folders
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_int: Option<i64>,
    /// Timestamp for `modified_at` / `created_at` sorts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_ts: Option<DateTime<Utc>>,
    /// Whether the result set was reversed when this cursor was produced.
    /// Must be passed unchanged on subsequent page requests.
    #[serde(default)]
    pub reverse: bool,
}

impl PageCursor for FolderResourceCursor {}

/// Query parameters for `GET /api/folders/{id}/ancestors`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct AncestorsQuery {
    /// Include every grant that reaches this folder — its own, each
    /// visible ancestor's, and the drive's — in `effective_grants`.
    /// Default `false`.
    ///
    /// **Raises the permission the endpoint requires** from `Read` to
    /// `Share`: the breadcrumb only needs the chain, but listing who
    /// else holds access is what `Permission::Share` gates everywhere
    /// else. Enforced in `get_ancestors_with_perms`, not here.
    ///
    /// Send the literal `true` / `false`. `serde_urlencoded` rejects
    /// `1`, `yes` and `on` outright rather than guessing, and the
    /// whole query struct fails to deserialize when it does — so a
    /// truthy-looking `?include_grants=1` is a 400, not a silent false.
    #[serde(default)]
    pub include_grants: bool,
}

/// Query parameters for `GET /api/folders/{id}/resources`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct FolderResourcesQuery {
    /// Maximum items per page (1–200, default 50).
    #[serde(default = "CursorQuery::default_limit")]
    pub limit: u32,
    /// Opaque cursor from a previous response. Omit to start from the top.
    pub cursor: Option<String>,
    /// Sort / group-by dimension — see [`FolderOrderBy`]. Omit for
    /// `name`. An unknown value is a 400 naming the accepted set, not a
    /// silent fall back to the default.
    pub order_by: Option<FolderOrderBy>,
    /// Comma-separated resource types to include, e.g. `"file,folder"`.
    /// Omit to include both.
    pub resource_types: Option<String>,
    /// Reverse the sort order. Default `false` (normal order).
    /// Must be the same on all pages of the same result set — the cursor
    /// carries this flag so the server can validate consistency.
    #[serde(default)]
    pub reverse: bool,
}

impl FolderResourcesQuery {
    /// Returns `limit` clamped to `[1, 200]`.
    pub fn limit_clamped(&self) -> usize {
        self.limit.clamp(1, 200) as usize
    }

    /// Decode the optional cursor string. Invalid cursor → start from top.
    pub fn decode_cursor(&self) -> Option<FolderResourceCursor> {
        self.cursor
            .as_deref()
            .and_then(FolderResourceCursor::decode)
    }

    /// Parse `resource_types` into a `Vec<ResourceKind>`.
    /// Returns `None` when the field is absent (= include all types).
    pub fn resource_kinds(&self) -> Option<Vec<ResourceKind>> {
        self.resource_types.as_deref().map(|s| {
            s.split(',')
                .filter_map(|t| ResourceKind::parse(t.trim()))
                .collect()
        })
    }
}

/// Options for [`FolderService::list_resources_paged_with_perms`].
///
/// Groups the optional parameters so the function stays within clippy's
/// `too_many_arguments` limit while remaining easy to extend.
pub struct ListResourcesOptions<'a> {
    pub limit: usize,
    pub cursor: Option<FolderResourceCursor>,
    pub order_by: FolderOrderBy,
    pub kinds: Option<&'a [ResourceKind]>,
    pub reverse: bool,
}

/// One item in a `/resources` page — a file or folder with a `resource_type` tag.
/// Re-uses [`ResourceContentDto`] so the shape is identical to `SharedWithMeItemDto.resource`.
#[derive(Debug, Serialize, ToSchema)]
pub struct FolderResourceItemDto {
    pub resource_type: ResourceTypeDto,
    /// Full resource details. Shape is determined by `resource_type`.
    pub resource: ResourceContentDto,
}

/// Response envelope for `GET /api/folders/{id}/resources`.
pub type FolderResourcesDto = CursorListResponse<FolderResourceItemDto>;

// ═══════════════════════════════════════════════════════════════════════════
// Folder ancestor chain (`GET /api/folders/{id}/ancestors`)
// ═══════════════════════════════════════════════════════════════════════════
//
// Serves the shared breadcrumb component on `/files` (and, when re-wired,
// `/search`). One round-trip returns the whole caller-visible parent chain
// plus an `access_source` describing HOW the caller reached the topmost
// accessible ancestor (own drive / shared drive / direct folder share).
// See docs/plan/… — added 2026-07-26.

/// Single crumb in the walk from the drive root (or share-boundary) down
/// to the leaf. Present only for ancestors the caller has Read on; the
/// walk stops at the first inaccessible parent.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FolderAncestorDto {
    /// Folder id. A native folder is a UUID string; a folder inside
    /// an external mount is an `ext:<mount>:<token>` string (same
    /// shape every other mount-aware DTO uses — [`FolderDto::id`],
    /// [`crate::application::dtos::resource_dto::ResourceDto`]).
    /// Typed as a string so the single DTO shape carries both — see
    /// #837: the previous `Uuid`-only field type forced the ancestor
    /// walk to UUID-parse `leaf_id` before classify, so every mount
    /// subfolder answered 404.
    pub id: String,
    pub name: String,
    /// `None` on the drive-root folder. On boundary crumbs it's the id
    /// of the (invisible-to-caller) parent — clients don't render it
    /// but the field is preserved for debugging. Same string shape as
    /// [`Self::id`] (UUID or `ext:…`).
    pub parent_id: Option<String>,
    /// `true` when this folder carries ANY `storage.role_grants` row —
    /// link share (`subject_type = 'token'`), user grant, group grant or
    /// any role. Same predicate as [`FolderDto::is_shared`] on the
    /// resource listing, deliberately: the breadcrumb tints a per-crumb
    /// share icon from this, and a folder must not read as shared in a
    /// row and unshared in the breadcrumb above it.
    ///
    /// Subject-agnostic — "shared with anyone", not "shared with me" —
    /// and with **no expiry filter**, again matching the listing. An
    /// expired grant still shows as shared; the row existing is the
    /// fact being reported. (Contrast `access_source`, which answers how
    /// the CALLER got here and does filter on expiry.)
    ///
    /// `false` on synthetic external-mount crumbs: grants live on the
    /// mount root and above, and a mount child holds no row of its own.
    pub is_shared: bool,
    /// Drive the folder belongs to. Always populated (every folder has
    /// a drive_id in the D0+ schema). Lets clients derive the current
    /// drive from `ancestors.at(-1).drive_id` without a second
    /// `GET /api/folders/{id}` round-trip — the ancestors response is
    /// the authoritative "everything I need for the folder-context
    /// header" call. See 2026-07-26 UX pass on /files load traffic.
    pub drive_id: Uuid,
}

/// How the caller reached the topmost accessible ancestor. Drives the
/// breadcrumb's root icon + tooltip.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccessSourceKind {
    /// Caller reached the topmost ancestor via drive membership (own
    /// personal drive OR a shared drive they are a member of). The
    /// `drive` field carries the drive info; render its `kind`-specific
    /// icon + name.
    Drive,
    /// Caller reached the topmost ancestor via a direct folder-level
    /// `role_grants` row (share). No drive-membership Read on any
    /// ancestor. The `subject` field (if known) says who was granted
    /// (self or a group); render the share icon.
    DirectShare,
    /// Caller reached the topmost ancestor with a public-share token —
    /// they are browsing a link, not an account.
    ///
    /// `drive` and `subject` are always absent: a visitor is told neither
    /// which drive the folder lives in nor who shared it (naming the sharer
    /// would publish the owner's identity to an anonymous caller).
    ///
    /// Treat this kind itself as the read-only signal. `caller_role` is not
    /// populated for a token caller — inferring read-only from the kind keeps
    /// one source of truth, rather than restating an invariant that lives in
    /// `ShareService::create_shared_link` (which always grants Viewer).
    Token,
}

/// Drive info for `AccessSourceKind::Drive`. Split out so serde can drop
/// it (`skip_serializing_if = "Option::is_none"`) when the kind isn't drive.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccessSourceDriveDto {
    pub id: Uuid,
    pub name: String,
    pub kind: crate::application::dtos::drive_dto::DriveKindDto,
}

/// Access-source detail returned alongside the ancestors chain.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccessSourceDto {
    pub kind: AccessSourceKind,
    /// Populated when `kind == Drive`. Null otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive: Option<AccessSourceDriveDto>,
    /// SHARER — the user who created the grant that gave the caller
    /// access at the boundary (`storage.role_grants.granted_by`). Kind
    /// is always `User` today: `granted_by` references `auth.users` and
    /// a group can't perform an action. Null when the boundary can't be
    /// resolved to a single grant (e.g. `token` access).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<AccessSourceSubjectDto>,
    /// Caller's own role via the boundary grant (`role_grants.role` on
    /// the same row that carries `granted_by`). Lets the FE render
    /// permission-aware affordances — "you can Edit / Comment /
    /// View this share" — without a second lookup. Reflects the boundary
    /// grant only: aggregate effective role via other channels may be
    /// stronger. Null on `token` access.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_role: Option<RoleDto>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccessSourceSubjectKind {
    User,
    Group,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccessSourceSubjectDto {
    pub kind: AccessSourceSubjectKind,
    pub id: Uuid,
    /// Display name (username / group name). MVP leaves this out — the
    /// endpoint returns `subject: None` entirely rather than emitting a
    /// half-populated `{id, name: null}`.
    pub name: Option<String>,
}

/// Response envelope for `GET /api/folders/{id}/ancestors`.
///
/// `ancestors` is root-first (drive root or share boundary as element
/// 0), leaf-last. Length ≥ 1 (the leaf itself is always included).
/// `access_source` describes the boundary at element 0.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FolderAncestorsDto {
    pub ancestors: Vec<FolderAncestorDto>,
    pub access_source: AccessSourceDto,
    /// Every grant that reaches the leaf: its own, each visible
    /// ancestor's, and the drive's. Answers "who can get at this
    /// folder, and through what?" — a question the per-resource grant
    /// listing cannot, because it only ever reports direct rows.
    ///
    /// **Present only for `?include_grants=true`.** Omitted otherwise
    /// because the breadcrumb calls this endpoint on every folder
    /// navigation and must not start paying for a grants query it never
    /// reads.
    ///
    /// No separate "source" field: each [`GrantDto`] already names the
    /// resource it sits on, so a client tells direct from inherited by
    /// comparing `resource.id` against the leaf, and resolves an
    /// inherited grant's display name from `ancestors` — which it
    /// already has in the same response.
    ///
    /// Safe by construction: the ancestor walk drops folders the caller
    /// cannot Read (see `get_ancestors_with_perms`), and this only
    /// collects grants for ancestors that survived. A caller can never
    /// learn of a folder — or of who holds access to one — that they
    /// could not already see.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_grants: Option<Vec<GrantDto>>,
    /// Public links that reach the leaf, from the same walk.
    ///
    /// Split out of `effective_grants` rather than mixed in: a link is
    /// not a subject. It has no name to resolve, no role to change and
    /// nobody to notify, and clients render it in a different place
    /// entirely. Keeping both in one list made every consumer
    /// re-partition by `subject.type` before it could draw anything.
    ///
    /// Same presence rule as `effective_grants` — only for
    /// `?include_grants=true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_links: Option<Vec<EffectiveLinkDto>>,
}

/// A public link on an ancestor folder (or the drive) that also reaches
/// the requested folder.
///
/// Carries the share's own metadata — a token grant alone would give a
/// client nothing to show but an opaque id.
///
/// **Not [`ShareDto`](crate::application::dtos::share_dto::ShareDto),
/// deliberately.** That type carries `token` and `url` — the live
/// secret — which is right when handing someone a link they own, and
/// wrong here. The caller holds `Share` on a DESCENDANT; the ancestor's
/// link may publish the whole ancestor tree, so "something above you is
/// published, here is where" is the honest payload and a working URL is
/// an escalation they never visited that folder to earn. Both fields
/// are non-`Option` there, so reuse would mean `""` — a value a client
/// could build a broken link from.
///
/// `expires_at` is the GRANT's, not the share row's. The two can
/// diverge, and the grant is what actually gates access.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EffectiveLinkDto {
    /// `storage.role_grants.id` of the token grant. Stable list key.
    pub grant_id: Uuid,
    /// The share this link belongs to (`storage.shares.id`, which is the
    /// token grant's subject).
    pub share_id: Uuid,
    /// Operator-given link name. `None` when the creator never set one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether opening the link requires a password.
    pub has_password: bool,
    /// Where the link lives — the folder or drive carrying the grant.
    /// Clients resolve a folder's display name from `ancestors`.
    pub resource: ResourceDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod wire_shape_tests {
    //! Byte-level snapshot of the FolderDto JSON wire shape — companion
    //! to `file_dto::wire_shape_tests`. Freezes the ISO-8601 timestamp
    //! contract so an accidental re-flip of the serializer trips here.

    use super::*;

    #[test]
    fn timestamps_serialize_as_rfc3339_utc_strings() {
        let mut dto = FolderDto::empty();
        dto.created_at = epoch_to_datetime(1_700_000_000);
        dto.modified_at = epoch_to_datetime(1_700_086_400);
        let json = serde_json::to_value(dto).unwrap();
        assert_eq!(json["created_at"], "2023-11-14T22:13:20Z");
        assert_eq!(json["modified_at"], "2023-11-15T22:13:20Z");
    }

    #[test]
    fn optional_expiry_serialises_iso_string_when_set() {
        // Option<DateTime<Utc>>::Some → RFC 3339 string on the wire;
        // None omits the field entirely via `#[serde(skip_serializing_if)]`.
        // Smoke-test the general Option<DateTime<Utc>> contract via a
        // lightweight scope-local struct so we don't drag EffectiveLinkDto's
        // deeper fixture surface into this timestamp-focused snapshot.
        #[derive(serde::Serialize)]
        struct Row {
            #[serde(skip_serializing_if = "Option::is_none")]
            expires_at: Option<DateTime<Utc>>,
        }
        let none = serde_json::to_value(Row { expires_at: None }).unwrap();
        assert!(none.get("expires_at").is_none(), "wire: {none}");
        let some = serde_json::to_value(Row {
            expires_at: Some(epoch_to_datetime(1_700_000_000)),
        })
        .unwrap();
        assert_eq!(some["expires_at"], "2023-11-14T22:13:20Z");
    }
}
