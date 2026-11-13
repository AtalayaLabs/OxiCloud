/**
 * API wire types — ported from static/js/core/types.js.
 *
 * This is the legacy, hand-ported subset used by endpoint modules that have not
 * migrated to the Hey API client yet. New generated types and SDK functions
 * live in `./generated`; refresh them from the Rust OpenAPI with
 * `just api-client`.
 */

// `import type`, not a value import: `endpoints/grants.ts` already pulls
// `ItemType` from this file, so a value import would close a runtime
// cycle. Type-only imports are erased entirely, leaving nothing to cycle.
import type { Grant } from './endpoints/grants';

// Server-side resource classification, re-exported from the generated SDK
// rather than written out here.
//
// A machine key, never display text: route it through `typeLabel` for a
// localised string. `Unknown` is reachable — content the server could not
// identify used to be labelled `Document`, which was a confident lie.
//
// It WAS hand-written as a 19-member union, and `check-types-overlap`
// rejected it: a hand-written twin of a generated type is drift waiting to
// happen, because a server-side change regenerates one and leaves the other
// stale while `$lib/api/types` imports resolve to the stale one. Since this
// union is generated from `display_helpers::ResourceCategory` via the
// OpenAPI schema, the generated copy is the only one that can be right.
// Same pattern as `FolderItem` below.
import type { ResourceCategory } from './generated/openapi/types.gen';
export type { ResourceCategory };

export type ItemType = 'file' | 'folder';

export interface LightItem {
	id: string;
	name: string;
	type: ItemType;
	parentId: string;
}

// Authoritative on the generated SDK. `FolderDto` carries the same
// 15 fields with matching types (all primitives — no cascading
// hand-written type references), so the alias is pure name-forward
// with zero shape change. §Phase 3 of the generated-types
// normalisation. Local import so other hand-written interfaces in
// this file can keep referencing `FolderItem`.
import type { FolderDto as FolderItem } from './generated/openapi/types.gen';
export type { FolderItem };

export interface FileItem {
	category: ResourceCategory;
	/** RFC 3339 UTC timestamp (wire form after the DTO ISO-8601 pivot). */
	created_at: string;
	id: string;
	mime_type: string;
	/** RFC 3339 UTC timestamp. */
	modified_at: string;
	name: string;
	// §14 provenance — see FolderItem for semantics. Replaced the
	// retired `owner_id` field in D7.
	created_by: string | null;
	updated_by: string | null;
	folder_id: string;
	path: string;
	size: number;
	/**
	 * Deprecated on `FileItem` — `sort_date` moved to the item-level
	 * envelope on `/api/photos/resources` (§1 of
	 * `docs/plan/photos-resources-migration.md`), where `PhotoItem`
	 * declares it as a required RFC 3339 string. The field was only ever
	 * populated here by the legacy `/api/photos` route, which §4
	 * removed.
	 *
	 * Typed `string | number` solely so the two can coexist: `PhotoItem
	 * extends FileItem` must narrow to something assignable to this, and
	 * existing test fixtures and benches seed a bare number. The wire
	 * only ever sends the string — see {@link photoTimestamp}, which
	 * accepts both for that reason and prefers neither silently.
	 */
	sort_date?: string | number;
	etag: string;
	content_hash: string;
	/** See `FolderItem.is_favorite` — same wire contract. */
	is_favorite: boolean;
	/** See `FolderItem.is_shared` — same wire contract. */
	is_shared: boolean;
	/** Search-only: plain-text fragment around a content match. */
	snippet?: string;
	/** Search-only: "name" or "content". */
	match_source?: string;
}

export interface ShareItem {
	access_count: number;
	/** RFC 3339 UTC timestamp. */
	created_at: string;
	created_by: string;
	/** RFC 3339 UTC timestamp; `null` → never expires. */
	expires_at: string | null;
	/** `null` → unlimited. */
	max_downloads: number | null;
	download_count: number;
	has_password: boolean;
	id: string;
	item_id: string;
	item_name: string;
	item_type: ItemType;
	token: string | null;
	url: string;
}

// Authoritative on the generated SDK — Group B of the Phase 3
// rename-pattern sweep. The handwritten shape diverged in two
// benign ways: `item_type: ItemType` ('file' | 'folder') widens
// to `item_type: string`, and `password` / `expires_at` move from
// `: string | null` (required nullable) to `?: string | null`
// (optional nullable). Both are strict widenings on the input side,
// so every current caller passing a literal `'file'`/`'folder'`
// item_type or an explicit `null` for the other two still fits.
import type { CreateShareDto as CreateShare } from './generated/openapi/types.gen';
export type { CreateShare };

// Authoritative on the generated SDK. Identical shape, no
// cascading dependencies — pure name-forward.
export type { UpdateShareDto as UpdateShare } from './generated/openapi/types.gen';

// Authoritative on the generated SDK — Phase 3 Group D. Both FavoriteItem
// and RecentItem shared the exact same diff pattern: `item_type: ItemType`
// → `item_type: ItemKind` (same 2-value enum via the Rust-side `ItemKind`
// derive) + 5-6 required-nullable fields widen to optional-nullable
// (`item_name`, `item_size`, `item_mime_type`, `parent_id`, `item_path`,
// and on favorites also `modified_at`). Call-sites doing bare truthy
// checks on the nullables keep working; the handful reading `.item_path`
// unconditionally now narrow via `?.` which is already common idiom.
// Local import so `FavoritesResponse` / `RecentResponse` below keep
// resolving the short names.
import type {
	FavoriteItemDto as FavoriteItem,
	RecentItemDto as RecentItem
} from './generated/openapi/types.gen';
export type { FavoriteItem, RecentItem };

// Authoritative on the generated SDK — Phase 3 Group D. Two reshapes:
// `resource_type: ItemType` ('file'|'folder') widens to `ResourceTypeDto`
// (6-value union — all legitimate trash kinds are a strict subset so
// current `.resource_type` switches still cover reality), and
// `resource: FileItem | FolderItem` widens to `ResourceContentDto`
// (= FileDto | FolderDto | DriveDto). The display-enriched field
// (`category`) is present on both
// FileDto and FolderDto, so UI rows that read it keep working;
// DriveDto is a phantom branch — drives never go into trash, so a
// `kind === 'drive'` match is dead code at runtime but legal at the
// type level.
import type { TrashResourceItemDto as TrashResourceItem } from './generated/openapi/types.gen';
export type { TrashResourceItem };

export interface TrashResourcesResponse {
	items: TrashResourceItem[];
	next_cursor?: string;
}

// Authoritative on the generated SDK. The handwritten alias was a
// 2-value `'user' | 'admin'` union missing the `owner` row that
// `auth.users.role` has carried since the Owner role landed. The
// generated `UserRoleDto` is 3-value and matches reality.
export type { UserRoleDto as Role } from './generated/openapi/types.gen';

// ─────────────────────────────────────────────────────────────────────────
// Three-layer user family — mirrors src/application/dtos/user_dto.rs.
// See docs/plan/userdto-refactor.md.
//
// `PublicUser`  — public identity. Every authenticated caller may see it.
//                 Returned by /api/users/{id}, share responses, group
//                 members, magic-link invitees, recipient enrichment.
// `FullUser`    — `{ user: PublicUser, ...admin+self extras }`. Returned
//                 as Vec by /api/admin/users; embedded in `SelfUser`.
// `SelfUser`    — `{ full: FullUser, ...self-only extras }`. Returned by
//                 /api/auth/me and by every auth response.
//
// Adding a field? Decide by audience:
//   * Any authenticated caller may see it about another user → PublicUser.
//   * Only admin (about another user) AND self (about self) → FullUser.
//   * Only self about themselves → SelfUser.
// ─────────────────────────────────────────────────────────────────────────

// Authoritative on the generated SDK — Group B of the Phase 3
// rename-pattern sweep. The handwritten shape differed only in three
// optional fields (`username`, `given_name`, `family_name`) that the
// generated DTO types as `?: string | null` instead of `?: string`.
// Call-sites doing a bare truthy check on these keep working (null
// is falsy); the few that typed a variable off `.username` directly
// absorb a `| null` in the inferred type.
//
// Local import so other hand-written interfaces in this file
// (`FullUser.user: PublicUser`, `AccessSourceSubject` neighbours)
// keep resolving the name.
import type { PublicUserDto as PublicUser } from './generated/openapi/types.gen';
export type { PublicUser };

// Authoritative on the generated SDK — Phase 3 Group D. The handwritten
// shape differed in five cosmetic places: `user: PublicUser` cascades
// to `PublicUserDto` (already aliased), `federation_kind` becomes
// `FederationKindDto` (same 3 values, now null-tolerant), and three
// optional strings widen to `?: X | null`. All field docs are carried
// on the generated side via utoipa — see `src/application/dtos/user_dto.rs`.
import type { FullUserDto as FullUser } from './generated/openapi/types.gen';
export type { FullUser };

// Authoritative on the generated SDK — Group C of the Phase 3
// rename-pattern sweep. The handwritten shape differed only in
// `full: FullUser` (now resolves to `FullUserDto` — see sibling
// cascade below) and `ui_preferences: Record<string, unknown>` which
// the generated type widens to `unknown`. `Record<string, unknown>`
// is assignable INTO `unknown`, so every current consumer that
// writes-through or reads with narrowing still compiles.
import type { SelfUserDto as SelfUser } from './generated/openapi/types.gen';
export type { SelfUser };

/** Backwards-compat alias while migrating call-sites. Prefer `PublicUser`
 * for public-identity contexts (sharee, group member, invitee) or
 * `SelfUser` when reading `/api/auth/me`. Delete once no consumers reference
 * the bare `User` name. */
export type User = PublicUser;

export interface AdminUsersPage {
	total: number;
	users: FullUser[];
}

// Authoritative on the generated SDK. The handwritten shape only
// differed in `user: SelfUser` vs `user: SelfUserDto` — those two
// are structurally compatible (`SelfUser` differs only in one
// sibling-renamed field, see Group C of the Phase 3 reclassification).
// All field docs — including the detailed `force_password_change`
// explanation — are already carried by the generated type via utoipa.
export type { AuthResponseDto as AuthResponse } from './generated/openapi/types.gen';

// §7 part 3g: the hand-written `SortBy` union lived here and had to be
// kept in step with the server by hand. DELETED rather than re-exported
// under the old name — a pass-through alias is still a second name for
// one concept, and the point is that there is exactly one. Its two call
// sites now import the generated `SearchOrderBy` directly.
//
// Direction remains the orthogonal `reverse` boolean: the `_desc` suffix
// pattern was retired 2026-07-26, and part 3e deleted the last dead arms
// that still matched it.

/**
 * Per-item search metadata inline on every hit in the normalized
 * `/api/search` envelope. Mirrors backend `SearchMeta` — see
 * `application/dtos/search_dto.rs`.
 */
// `SearchMeta` and `SearchResourceItem` were re-exported here purely so
// consumers importing from `$lib/api/types` kept working across the SDK
// migration. Both are gone: a pass-through alias is a second name for one
// concept, and the point of the generated SDK is that there is exactly
// one. `SearchResourceItem` had a single consumer (the /search route,
// now importing it directly) and `SearchMeta` had none at all.
//
// Worth keeping in mind at the call site, since this comment used to
// carry it: the generated `SearchResourceItem.resource` is
// `ResourceContentDto` — a `FileDto | FolderDto | DriveDto` untagged
// union, not the pre-SDK two-arm `FileItem | FolderItem`. A search
// result CAN be a Drive. Code that discriminates on `resource_type`
// handles the wider union already; code that pattern-matched on two
// arms needs updating, and TS surfaces the delta.
//
// `SearchResourcesResponse` STAYS an alias rather than a pass-through:
// it renames a different type. openapi-ts emits its own
// `SearchResourcesResponse` as a status-code wrapper
// (`{ 200: SearchResourcesDto }[keyof …]`), not the payload shape, so
// importing that name directly from the SDK would give callers the
// wrong thing. The alias resolves a genuine name collision.
export type { SearchResourcesDto as SearchResourcesResponse } from './generated/openapi/types.gen';

export type DriveKind = 'personal' | 'shared';

/**
 * Full role set from `storage.grant_role` — every value that can appear
 * on a `role_grants` row regardless of `resource_type` (drive, folder,
 * file, playlist, calendar, address_book, …). Use this for folder-level
 * and file-level `caller_role` fields where all five values are valid.
 * Matches `RoleDto` in the backend.
 */
export type GrantRole = 'owner' | 'editor' | 'contributor' | 'commenter' | 'viewer';

/**
 * Role assignable at DRIVE scope — a strict subset of `GrantRole`.
 * Drives only meaningfully take the three management-ladder tiers:
 * - `owner`  — full control (rename, delete, quota, membership).
 * - `editor` — can create/modify content anywhere in the drive.
 * - `viewer` — read-only access to the whole drive.
 *
 * `contributor` (create-in-folder-without-touching-siblings) and
 * `commenter` (react without modifying) are folder/file-scope
 * semantics: they describe fine-grained access to a specific item,
 * not to a whole drive. Grants of those roles happen at folder or
 * file scope via a separate `role_grants` row, not at the drive
 * boundary. Do NOT widen this type without a matching backend
 * check — the DB ENUM permits all 5 today, so the constraint is
 * conventional.
 *
 * Use `GrantRole` for folder/file-level `caller_role` fields.
 */
export type DriveRole = 'owner' | 'editor' | 'viewer';

/** Subject of a grant. Mirrors `SubjectDto`. */
export type SubjectKind = 'user' | 'group' | 'token';
export interface DriveMemberSubject {
	type: SubjectKind;
	id: string;
}

/**
 * One row from `GET /api/drives`. Mirrors `DriveDto` in
 * `src/application/dtos/drive_dto.rs`. `default_for_user` is the caller's
 * id when present, `null`/undefined otherwise — used to pick the default
 * personal drive without hard-coding name conventions.
 *
 * `caller_role` is the strongest role the calling user holds on this drive
 * (direct + group-mediated, collapsed). Drives the permission-aware UI
 * gating on `/config/drive/<id>` and similar pages. `undefined` in
 * contexts where the caller is the granter rather than a member (e.g.
 * outgoing-grants listing).
 */
// Authoritative on the generated SDK — Group C of the Phase 3
// rename-pattern sweep. The handwritten shape differed in three
// cosmetic places: `kind: DriveKind` → `kind: DriveKindDto` (same
// 2-string union), `caller_role?: DriveRole | null` → `caller_role?:
// null | RoleDto` (the generated RoleDto carries all 5 role values;
// at a drive it will only ever be one of the drive-scoped subset in
// practice — the server narrows), and `policies: Record<string,
// unknown>` → `policies: unknown`. All three widen at the type level
// without changing wire semantics. Local import so other hand-written
// interfaces in this file (DriveSummary, DriveMembership) keep
// resolving `Drive` by its short name.
import type { DriveDto as Drive } from './generated/openapi/types.gen';
export type { Drive };

/**
 * Typed mirror of the known drive policy keys. Every field defaults to
 * `false` (= "opted out" for the `include_in_*` keys, "allowed" for the
 * `forbid_*` keys). The wire shape returned by
 * `PATCH /api/drives/{id}/policies` carries every known key; the request
 * body uses [`DrivePoliciesPartial`] so unsupplied keys aren't disturbed
 * (the backend uses a JSONB `||` merge — see
 * `drive_pg_repository.rs::update_policies`).
 *
 * See `docs/plan/drive.md` §8 for the `forbid_*` gates and §15 for the
 * `include_in_*_index` scope flags.
 */
// Shape is authoritative on the generated SDK (every policy is
// optional there — a partial payload is a legal "patch" that leaves
// unlisted keys untouched). Re-exported under the same name for
// consumers importing from `$lib/api/types`; local import so the
// `DrivePoliciesPartial` alias below can keep its definition.
import type { DrivePolicies } from './generated/openapi/types.gen';
export type { DrivePolicies };

/**
 * Body shape for the admin policy editor — every key optional so omitting
 * a field leaves that policy untouched (the backend uses a JSONB merge).
 */
export type DrivePoliciesPartial = Partial<DrivePolicies>;

/**
 * What changing a per-kind default WOULD do, from
 * `PUT /api/admin/drive-policies/defaults/{kind}?dry_run=true`.
 */
// Authoritative on the generated SDK — Phase 3 Group D. The inline
// `by_knob` sub-shape and the handwritten `PolicyDrift` interface
// both get retired in favour of their generated siblings:
//
//   PolicyDrift              → WeakerDriveDto
//   { knob, follows, overrides } (inline) → PolicyKnobImpactDto
//
// `PolicyDrift` is kept as an alias for `WeakerDriveDto` because it's
// imported directly by `AdminDrivePoliciesPanel.svelte` and
// `endpoints/admin.ts` under that name. The one real widening is
// `kind: DriveKind` → `kind: string` on the generated side (Rust-side
// opportunity for a future enum tightening).
import type {
	PolicyDefaultsImpactDto as PolicyDefaultsImpact,
	WeakerDriveDto as PolicyDrift
} from './generated/openapi/types.gen';
export type { PolicyDefaultsImpact, PolicyDrift };

/**
 * Request body for `POST /api/drives` (D3a). Mirrors `CreateDriveDto` in
 * `src/interfaces/api/handlers/drive_handler.rs`. `kind: 'personal'` is a
 * recognised wire shape but returns 501 today (the authz model + quota
 * source for secondary personals are still open product questions).
 */
export interface CreateDriveBody {
	kind: DriveKind;
	name: string;
	owner: DriveMemberSubject;
	quota_bytes?: number | null;
}

/**
 * One row from `GET /api/drives/{id}/members`. Mirrors `GrantDto` in
 * `src/application/dtos/grant_dto.rs` — the shape is the same as any
 * other role-grant; drive membership just constrains `resource.type` to
 * `"drive"`.
 */
export interface DriveMember {
	id: string;
	subject: DriveMemberSubject;
	resource: { type: 'drive'; id: string };
	role: DriveRole;
	granted_by: string;
	granted_at: string;
	expires_at?: string | null;
}

// ─── Folder ancestors (breadcrumb endpoint) ──────────────────────────────
// Wire shape of `GET /api/folders/{id}/ancestors`. Mirrors the backend
// `FolderAncestorsDto` — see `src/application/dtos/folder_dto.rs`. One
// round-trip returns the whole caller-visible parent chain plus an
// `access_source` telling the breadcrumb component which root icon /
// tooltip to render.

// Authoritative on the generated SDK. All four fields are
// primitives, no cascading dependencies — pure name-forward. The
// generated version types `parent_id?: string | null` where the
// pre-SDK hand-written was `parent_id: string | null` (always
// present): matches the server's actual emit (JSON `null` on the
// drive-root ancestor, not a dropped key). Local import so other
// hand-written interfaces in this file can keep referencing
// `FolderAncestor`.
import type { FolderAncestorDto as FolderAncestor } from './generated/openapi/types.gen';
export type { FolderAncestor };

/**
 * How the caller reached the topmost accessible ancestor.
 * - `drive` — via drive membership (own personal, secondary personal, or
 *   shared drive). `drive` field carries the drive's id/name/kind for
 *   the root icon.
 * - `direct_share` — via a folder-level `role_grants` row (share).
 *   `subject` may name the grantee (self or a group) once subject
 *   enrichment lands; MVP leaves it null.
 * - `token` — reserved for public-link callers. Not emitted today.
 *
 * Shape is authoritative on the generated SDK; local import so the
 * `AccessSource` interface below can keep its typed `kind` field,
 * plus a re-export so `$lib/api/types` consumers still resolve the
 * name here.
 */
import type { AccessSourceKind } from './generated/openapi/types.gen';
export type { AccessSourceKind };

// Authoritative on the generated SDK — Group A of the Phase 3
// rename-pattern sweep. The handwritten `AccessSourceDrive.kind`
// typed its enum as the handwritten `DriveKind`; the generated
// equivalent uses `DriveKindDto` (same string-union shape).
// `AccessSourceSubject.kind` was the inline literal `'user' | 'group'`;
// the generated version factors it out as `AccessSourceSubjectKind`
// (same two values).
//
// Import-then-export because the `AccessSource` interface below still
// references both names locally; a bare `export type { … as … }`
// doesn't bind the alias into module scope.
import type {
	AccessSourceDriveDto as AccessSourceDrive,
	AccessSourceSubjectDto as AccessSourceSubject
} from './generated/openapi/types.gen';
export type { AccessSourceDrive, AccessSourceSubject };

// Authoritative on the generated SDK — Group C of the Phase 3
// rename-pattern sweep. The handwritten shape differed only in
// three nullable-optional widenings: `drive?: AccessSourceDrive` →
// `drive?: null | AccessSourceDriveDto`, same for `subject`, and
// `caller_role?: GrantRole | null` → `caller_role?: null | RoleDto`.
// `AccessSourceDrive` / `AccessSourceSubject` already alias to their
// Dto siblings (Group A), and `RoleDto` carries the full 5-value
// GrantRole set. Local import so `FolderAncestorsResponse` below
// keeps resolving the short name.
import type { AccessSourceDto as AccessSource } from './generated/openapi/types.gen';
export type { AccessSource };

/**
 * Response envelope of `GET /api/folders/{id}/ancestors`. `ancestors`
 * is root-first, leaf-last (length ≥ 1). `access_source` describes
 * the boundary at element 0 (drive root or share boundary).
 */
export interface FolderAncestorsResponse {
	ancestors: FolderAncestor[];
	access_source: AccessSource;
	/**
	 * Every grant that reaches the leaf — its own, each visible
	 * ancestor's, and the drive's.
	 *
	 * Present ONLY when fetched via `getFolderAncestorsWithGrants()`
	 * (`?include_grants=true`); `undefined` on the breadcrumb's plain
	 * call. Each entry's `resource` names where it sits, so:
	 *
	 *   - `resource.id === leafId`            → direct
	 *   - `resource.type === 'folder'`, other → inherited; resolve the
	 *                                           folder name from `ancestors`
	 *   - `resource.type === 'drive'`         → from the drive
	 */
	effective_grants?: Grant[];
	/**
	 * Public links reaching the leaf, from the same walk. Separate from
	 * `effective_grants` because a link is not a subject — no name to
	 * resolve, no role to change, nobody to notify.
	 *
	 * Same presence rule: only via `getFolderAncestorsWithGrants()`.
	 */
	effective_links?: EffectiveLink[];
}

// Authoritative on the generated SDK — Phase 3 Group D. The handwritten
// shape only diverged in two cosmetic ways: `name?: string` widens to
// `?: string | null`, and the inline `resource: { type, id }` is factored
// out as the generated `ResourceDto` with the same two fields.
// Local import so the sibling `FolderAncestorsResponse` interface above
// keeps resolving the short name.
import type { EffectiveLinkDto as EffectiveLink } from './generated/openapi/types.gen';
export type { EffectiveLink };

// ─── Job registry (Part 1 + Part 2) ────────────────────────────────────────
//
// Maps `src/infrastructure/scheduler/*` DTOs. See
// `docs/plan/job-registry.md` for the backend contract.
//
// `JobSummary`, `JobParam`, `JobParamType`, `JobParamDefault`,
// `JobParamValue`, `JobOutcome`, `Mutates`, `PausedRunBrief`,
// `StartupTrigger` and `ScheduledVia` are NO LONGER hand-written here.
// `GET /api/admin/jobs` now declares `body = Vec<JobSummary>`, so the
// generator publishes all ten and consumers import them from
// `$lib/api/generated/openapi/types.gen` directly.
//
// They were hand-written for as long as the endpoint said `body =
// Object`, and the cost was exactly what `check-types-overlap.mjs`
// warns about: `JobParam.allowed` shipped with the panel's
// text-box-vs-`<select>` branch depending on it, and the spec knew
// nothing about it.
//
// `RunStatus` is published too — `JobSummary.last_run_status` is typed
// with it rather than `String`, so the panel's switch over the six
// states stays exhaustive instead of widening to `string`.
//
// What remains below is genuinely frontend-shaped or not yet published:
// `JobParamValues` (a request-side map with no server type) and the
// `/runs` + `/findings` shapes, whose endpoints still declare
// `body = Object`.

/** Values for one trigger, keyed by declared parameter name. */
export type JobParamValues = Record<string, boolean | number | string>;

// `RunSummary` below still carries the run's status, and the status
// vocabulary IS published now — so take it from the generator rather
// than restating the six values here.
import type { RunStatus } from './generated/openapi/types.gen';

/**
 * `RunSummary` — one row per recoverable-job run from
 * `GET /api/admin/jobs/{name}/runs`. Terminal + non-terminal rows both
 * appear. `stats` / `params` are opaque JSON — job-specific shape;
 * consumers should key off `job_name` to decide what to render.
 * `cursor_hex` is present only when the run has advanced past the
 * initial state (paused mid-scan is the typical case).
 */
export interface RunSummary {
	id: string;
	job_name: string;
	status: RunStatus;
	started_at: string;
	last_progress_at: string;
	completed_at?: string;
	stats: Record<string, unknown>;
	params: Record<string, unknown>;
	cursor_hex?: string;
	error_message?: string;
	/** Stable key for why the run stopped — `backend_unavailable`,
	 *  `backend_timeout`, `job_failed`, `server_restart`.
	 *
	 *  Switch on this, never on `error_message`, which is prose and free
	 *  to be reworded. Absent on an operator pause, which is how a
	 *  human-stopped run is told apart from one the environment stopped:
	 *  both are `Paused` in `status`. */
	error_reason?: string;
	/** Populated when the tenant reported a countable subject at run
	 *  start (`RecoverableJobHandler::count_total`). Absent when the
	 *  tenant can't count — the UI hides the progress bar and falls
	 *  back to raw `scanned_count`. */
	progress?: RunProgress;
}

/**
 * Confidence level of a `RunProgress` fraction. Wire lowercase per
 * the `#[serde(rename_all = "lowercase")]` on the Rust enum.
 *
 * - `count` — `scanned_count / total_rows` where `total_rows` came
 *   from a definitive `COUNT(*)` on the subject table.
 * - `approximate` — proxy-derived total (e.g. `storage_consistency`
 *   using DB blob count as a stand-in for backend object count).
 *   Fraction can legitimately exceed 1.0 at run end — the deviation
 *   quantifies the drift the check is looking for.
 */
export type ProgressKind = 'count' | 'approximate';

export interface RunProgress {
	fraction: number;
	kind: ProgressKind;
	scanned: number;
	total: number;
}

/**
 * `Finding` — one row from `GET /api/admin/jobs/{name}/runs/{id}/findings`.
 * Persisted by consistency tenants via `store.record_finding()`. Consumers
 * key off `kind` to know the shape of `detail` (per-tenant JSON — e.g.
 * `stale_used_bytes` carries `{cached, actual, delta}`; `missing_blob`
 * carries `{blob_hash}`; …).
 */
export interface Finding {
	id: string;
	run_id: string;
	kind: string;
	severity: string;
	resource_id?: string;
	detail: Record<string, unknown>;
	created_at: string;
}

/**
 * Admin sessions-panel row shape. Backend: `SessionSummaryDto` in
 * `src/application/dtos/session_dto.rs`. Deliberately narrower than
 * the DB row — the refresh token is never serialised, and the full
 * DPoP thumbprint is truncated to an 8-char prefix so admins viewing
 * other users' sessions can't exfiltrate the full binding fingerprint.
 */
// Authoritative on the generated SDK — Phase 3 Group D. The three
// nullable fields (`created_ip`, `last_seen_ip`, `user_agent`, `dpop_jkt_prefix`)
// widen from `: string | null` to `?: string | null`; `origin`
// moves from an inline 6-string union to the generated `SessionOrigin`
// alias (same 6 values). Local import so `AdminSessionsPage` below
// keeps resolving the short name.
import type {
	SessionSummaryDto as SessionSummary,
	SessionsPageDto
} from './generated/openapi/types.gen';
export type { SessionSummary };

/**
 * Wire response of BOTH session listings — `GET /api/admin/sessions` and
 * `GET /api/auth/sessions`, which return the same rows.
 *
 * Now the generated type. It was hand-written here because both responses
 * documented `body = Object`, so the SDK typed them
 * `{[key: string]: unknown}` and this file had to restate the shape to
 * give the admin panel something to compile against. A restated wire
 * shape compiles whatever the server actually does, which is the failure
 * mode — so the server declares `SessionsPageDto` and this is an alias.
 *
 * `access_token_expiry_secs` was a field here, feeding a "revoke takes
 * effect within {N} seconds" notice. Per-session revocation removed the
 * delay: the server stamps `revoked_at`, carries the revoked sids on the
 * cached user flags and drops that cache on revoke, so the access token is
 * refused on the next request. Advertising a delay that no longer exists
 * would have an operator responding to a compromise wait for nothing.
 */
export type AdminSessionsPage = SessionsPageDto;

// ── /api/config — public server-configuration discovery ────────────────────

// Authoritative on the generated SDK — Phase 3 Group D.
//
// Server-config cluster: `ServerFeatures` / `ServerAuth` / `ServerStatus`
// / `ServerStatusProgress` / `ServerStatusHolder` all become their
// generated siblings. The server-status header pieces (`HolderHeader`
// / `ProgressHeader`) are deliberately HTTP-header-flavoured names on
// the Rust side; aliasing them to the old descriptive names keeps the
// FE vocabulary intact.
//
// Field-level diffs vs the handwritten shapes are all additive /
// nullable widenings — `banners_version?: string` → `?: string | null`,
// `holder?: ServerStatusHolder` → `?: null | HolderHeader`, etc. The
// handwritten `OpaqueMode` string union stays alongside — the generated
// `AuthDto.opaque_mode: string` doesn't tighten it yet (Rust-side
// opportunity for a future enum pass).
import type {
	AuthDto as ServerAuth,
	FeaturesDto as ServerFeatures,
	HeaderPayload as ServerStatus,
	HolderHeader as ServerStatusHolder,
	ProgressHeader as ServerStatusProgress
} from './generated/openapi/types.gen';
export type { ServerAuth, ServerFeatures, ServerStatus, ServerStatusHolder, ServerStatusProgress };

/** One operator-authored banner. Severity drives the visual
 *  variant (warning / notification). `body` holds raw markdown
 *  per locale; the FE picks the viewer's preferred_locale with
 *  `en` as the hard-coded fallback. */
// Authoritative on the generated SDK. The wire-level difference
// vs the pre-SDK hand-written shape:
//   - `severity` becomes the named `OpsBannerSeverity` enum (same
//     'warning' | 'notification' union, re-exported).
//   - `starts_at` / `expires_at` carry `string | null`, matching
//     the server emitting `null` for the "not scheduled / never
//     expires" cases rather than dropping the key.
// Local import so the `ServerStatus.banners` field above can keep
// its typed reference.
import type { OpsBanner, OpsBannerSeverity } from './generated/openapi/types.gen';
export type { OpsBanner, OpsBannerSeverity };

// OPAQUE deployment mode. Kept hand-written for now: the generated
// `AuthDto.opaque_mode` is `string` (the Rust side doesn't carry a
// typed enum yet). SPA code should treat this as the authoritative
// narrowing until the server tightens.
export type OpaqueMode = 'off' | 'migrate' | 'opaque_only';

// `ServerConfig` is the composite — the three sub-DTOs above are
// already aliased, so this one is a pure name-forward.
export type { ServerConfigDto as ServerConfig } from './generated/openapi/types.gen';

// ─── Notifications (Slice E) ─────────────────────────────────────
// Row shape mirrors `application/dtos` output of the Rust backend.
// `payload` stays a raw JSON object (`Record<string, unknown>`) —
// per-kind decoding is a UI concern (kind-specific components read
// what they need from the blob). Adding a new kind server-side does
// NOT churn this file; the FE renders a generic bell row for any
// unknown kind.
// Authoritative on the generated SDK — Phase 3 Group D. The only
// diffs were cosmetic: `payload: Record<string, unknown>` →
// `{ [key: string]: unknown }` and `read_at: string | null` →
// `read_at?: string | null`. Local import so `NotificationListResponse`
// below keeps resolving the short name AND so the SPA's handwritten
// alias wins over the browser's `Notification` global in composable
// scope (a bare `export type { ... as Notification }` doesn't bind
// into module scope and the lib.dom.d.ts global surfaces instead).
import type { NotificationDto as Notification } from './generated/openapi/types.gen';
export type { Notification };

export interface NotificationListResponse {
	items: Notification[];
	unread_count: number;
}

// `GET /api/notifications/unread` + `POST /api/notifications/mark-all-read`
// payload DTOs. The openapi-ts-emitted `UnreadCountResponse` /
// `MarkAllReadResponse` names are status-code wrappers (`{ 200: Dto }
// [keyof …]`), not the body shape — re-exporting the `*Dto` under
// the old names so consumers get the actual payload type.
export type {
	UnreadCountDto as UnreadCountResponse,
	MarkAllReadResponseDto as MarkAllReadResponse
} from './generated/openapi/types.gen';

/** Canonical kind slugs — mirror `domain::entities::notification::kind`. */
export const NOTIFICATION_KIND = {
	SHARE_GRANTED: 'share_granted',
	NEW_LOGIN_FROM_NEW_DEVICE: 'new_login_from_new_device',
	JOB_COMPLETED_FOR_YOU: 'job_completed_for_you',
	STORAGE_QUOTA_THRESHOLD: 'storage_quota_threshold',
	LINK_TARGET_RENAMED: 'link_target_renamed'
} as const;

export type { LinkTargetRenamedPayload } from './generated/openapi/types.gen';

// `share_granted` notification payload. Authoritative on the
// generated SDK; the hand-written mirror this replaced carried
// `?: string` where the generated version uses `?: string | null`
// — matches what the server actually emits (JSON `null`, not
// dropped keys). See `docs/plan/templated-messages.md § Making
// payloads a real Rust struct` for the original rationale.
export type { SharegrantedPayload } from './generated/openapi/types.gen';

export type {
	AppearanceDto,
	SelectThemeDto,
	ThemeDiagnosticDto
} from './generated/openapi/types.gen';
