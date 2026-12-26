use crate::domain::entities::user::{FederationKind, User, UserRole};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;
use uuid::Uuid;

/// Wire-level view of [`FederationKind`]. Dedicated DTO rather than
/// deriving `Serialize + ToSchema` directly on the domain enum so the
/// hexagonal boundary stays clean — the domain stays free of
/// serde/utoipa dependencies, and widening the enum (e.g. adding a
/// new `SamlSso` variant) is a two-step migration (domain, then
/// wire) rather than a single commit that may silently break clients.
///
/// Wire spelling matches [`FederationKind::as_str`] exactly — the DB
/// CHECK constraint on `auth.users.federation_kind` is the ultimate
/// source of truth for the three canonical values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FederationKindDto {
    MagicLink,
    Ocm,
    Oidc,
}

impl From<FederationKind> for FederationKindDto {
    fn from(k: FederationKind) -> Self {
        match k {
            FederationKind::MagicLink => FederationKindDto::MagicLink,
            FederationKind::Ocm => FederationKindDto::Ocm,
            FederationKind::Oidc => FederationKindDto::Oidc,
        }
    }
}

/// Account role as carried on `PublicUserDto` and inbound on
/// `UpdateUserRoleDto`. Mirrors the three stored values of
/// [`UserRole`] — `Anonymous` is a session-only domain variant and
/// never appears on a persisted row, so it is deliberately absent
/// from this wire shape.
///
/// The DB CHECK constraint on `auth.users.role` is the ultimate
/// source of truth for the three canonical values; parse errors
/// through [`UserRoleDto::from_str`] mean a corrupt row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UserRoleDto {
    Owner,
    Admin,
    User,
}

impl UserRoleDto {
    /// Canonical wire spelling. Matches [`UserRole::as_str`] for the
    /// three stored variants.
    pub fn as_str(self) -> &'static str {
        match self {
            UserRoleDto::Owner => "owner",
            UserRoleDto::Admin => "admin",
            UserRoleDto::User => "user",
        }
    }
}

impl From<UserRoleDto> for UserRole {
    /// The DTO carries exactly the three roles a row may hold, so this is
    /// total — no `Anonymous` case to consider, which is the same reason
    /// `UserRole::from_stored` refuses `"anonymous"`.
    fn from(d: UserRoleDto) -> Self {
        match d {
            UserRoleDto::Owner => UserRole::Owner,
            UserRoleDto::Admin => UserRole::Admin,
            UserRoleDto::User => UserRole::User,
        }
    }
}

impl From<UserRole> for UserRoleDto {
    /// Lossy for `UserRole::Anonymous` — collapses to `User`, mirroring
    /// the pre-enum behaviour where the raw string column could only
    /// hold stored values anyway. Call sites that may see `Anonymous`
    /// (session-only paths) should not route through this conversion.
    fn from(r: UserRole) -> Self {
        match r {
            UserRole::Owner => UserRoleDto::Owner,
            UserRole::Admin => UserRoleDto::Admin,
            UserRole::User | UserRole::Anonymous => UserRoleDto::User,
        }
    }
}

impl std::str::FromStr for UserRoleDto {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "owner" => Ok(UserRoleDto::Owner),
            "admin" => Ok(UserRoleDto::Admin),
            "user" => Ok(UserRoleDto::User),
            other => Err(format!(
                "unexpected user role: {other} (expected 'owner', 'admin', or 'user')"
            )),
        }
    }
}

impl std::fmt::Display for UserRoleDto {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ────────────────────────────────────────────────────────────────────────
// Three-layer user DTO family — see docs/plan/userdto-refactor.md.
//
// `PublicUserDto`  — public identity. Every authenticated caller may see it.
//                    Returned by /api/users/{id}, share responses, group
//                    members, magic-link invitees, recipient enrichment.
// `FullUserDto`    — `{ user: PublicUserDto, ...admin+self extras }`.
//                    Returned as `Vec<FullUserDto>` by /api/admin/users;
//                    embedded in `SelfUserDto`. Closest DTO to the
//                    `auth.users` row.
// `SelfUserDto`    — `{ full: FullUserDto, ...self-only extras }`. Returned
//                    by /api/auth/me and by every AuthResponseDto path.
//
// Adding a field? Decide by audience:
//   * Any authenticated caller may see it about another user → `PublicUserDto`.
//   * Only admin (about another user) AND self (about self) → `FullUserDto`.
//   * Only self about themselves → `SelfUserDto`.
// ────────────────────────────────────────────────────────────────────────

/// Public identity — what any authenticated caller may see about ANOTHER
/// user. Returned by `/api/users/{id}` and everywhere a user is
/// referenced by another surface (share responses, group members,
/// magic-link invitees, recipient enrichment).
///
/// This is the audience-narrowest DTO: adding a field here means every
/// authenticated caller can see it about every visible user. Fields that
/// are meaningful only to the subject themselves (preferences, session
/// state) or only to an admin (auth adoption signals) belong on
/// [`SelfUserDto`] or [`FullUserDto`] respectively.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PublicUserDto {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub email: String,
    /// Account role. Mirrors the stored `auth.users.role` — `owner` is
    /// a legitimate value, kept out of the handwritten FE `Role` type
    /// pre-pivot. Kept public because the sharee / group-member
    /// vignette renders an admin badge.
    pub role: UserRoleDto,
    /// Avatar payload (base64 data-URI up to 512 KiB). Public so a share
    /// picker can render the recipient's face directly. Will move to a
    /// dedicated avatar endpoint in a future refactor — this shape is
    /// transitional.
    pub image: Option<String>,
    /// `true` for grant-only external recipients (magic-link, OIDC-only,
    /// future OCM federated). Renders the "external" badge on the vignette.
    pub is_external: bool,
    /// Optional first/given name. Social identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub given_name: Option<String>,
    /// Optional last/family name. Social identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family_name: Option<String>,
    /// Presence signal — TRUE when the server observed a request on any
    /// of this user's non-revoked sessions within the last
    /// [`ONLINE_WINDOW`](crate::application::dtos::session_dto::ONLINE_WINDOW)
    /// (5 min). Sourced from an EXISTS subquery when the DTO is built
    /// from a list-projection path; single-user endpoints that don't
    /// enrich presence ship `false`.
    #[serde(default)]
    pub is_online: bool,
}

/// Full user record — public identity + all fields BOTH an admin
/// (viewing another user) AND the subject themselves may see. Returned
/// as `Vec<FullUserDto>` by `/api/admin/users`; embedded in
/// [`SelfUserDto`] for `/api/auth/me`.
///
/// This is the DTO closest to the underlying `auth.users` row. Adding a
/// field here means an admin looking at any user can see it, and the
/// subject themselves can see it in their `/me` response — but the field
/// stays off the public [`PublicUserDto`] surface.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FullUserDto {
    /// Public identity — same set every authenticated caller sees.
    pub user: PublicUserDto,
    /// Which trust chain minted this user's federation identity —
    /// `"oidc" | "ocm" | "magic_link"` — or `None` for pure local users.
    /// Kept off `PublicUserDto` because a peer's federation kind is a
    /// soft org-affiliation leak; only self + admin need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub federation_kind: Option<FederationKindDto>,
    /// The authority that minted this user's `federation_subject` —
    /// issuer URL for OIDC (id_token `iss` claim), peer domain for OCM,
    /// `None` for local users. Same rationale as `federation_kind`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub federation_issuer: Option<String>,
    /// Subject's own locale preference. Only THEY or an admin managing
    /// them needs this — other callers use their own locale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_locale: Option<String>,
    /// When the user first demonstrated control of their email. Trust
    /// signal — meaningful to admin (auditing verification status) and
    /// to self (own record), but not to a share picker rendering a
    /// vignette.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_verified_at: Option<DateTime<Utc>>,
    /// Row bookkeeping.
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Activity signal — private to the subject; admin sees it too.
    pub last_login_at: Option<DateTime<Utc>>,
    /// Last observed request from this user, from ANY session, and where
    /// from. Distinct from `last_login_at`: this moves whenever the account
    /// does anything, that only on an interactive sign-in — so a desktop
    /// client syncing nightly keeps this fresh and that stale.
    ///
    /// Written by `LastSeenTracker`'s batched flush, so it lags by up to its
    /// 30 s window, and it comes from the APP clock while `last_login_at`
    /// comes from the database's. Don't subtract one from the other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    /// Omitted when absent rather than serialised as null, so the spec can
    /// declare this as the TYPE directly instead of a `oneOf` union with
    /// null — which OpenAPI 3.1 encodes correctly but which a diff tool can
    /// only describe as `any`, and an untyped field is worse for a client
    /// than an absent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = crate::application::dtos::ip_geoloc_dto::IpGeoLocDto)]
    pub last_seen_ip: Option<crate::application::dtos::ip_geoloc_dto::IpGeoLocDto>,
    /// Account-active flag — a deactivated user couldn't reach `/me`
    /// anyway, but admin needs to see it.
    pub active: bool,
    /// Storage quotas — personal financials. Admin manages others';
    /// self sees own.
    pub storage_quota_bytes: i64,
    pub storage_used_bytes: i64,
    /// TRUE when the account has a server-verifiable password
    /// (`password_hash IS NOT NULL`). Kept off `PublicUserDto` because
    /// per-user auth adoption leaks through directory endpoints.
    pub has_password: bool,
    pub sso_pending: bool,
    /// TRUE when the user has an OPAQUE envelope on file.
    pub opaque_registered: bool,
    /// TRUE when the user has completed ≥1 successful OPAQUE login.
    /// Distinct from `opaque_registered`: an admin can invalidate the
    /// envelope leaving the user registered=false but with historical
    /// migrated=true.
    pub opaque_migrated: bool,
}

/// Self view — everything the caller may see about themselves.
/// Returned by `/api/auth/me` and by every `AuthResponseDto` path
/// (login / refresh / OIDC callback / magic-link redemption).
///
/// Composed on top of [`FullUserDto`] so `/me` and `/admin/users` share
/// the SAME "full profile" contract for the fields both need — new
/// self+admin-visible fields go on `FullUserDto` and both endpoints get
/// them together. Fields here are pure self-scoped state: preferences,
/// session-scoped flags, and caller-scoped permissions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SelfUserDto {
    /// Full profile — same shape as one row of `/api/admin/users`.
    pub full: FullUserDto,
    /// Opaque UI preferences bag — my own UI state. Cross-device store
    /// for pure UI toggles (view mode, sidebar collapse, hide dotfiles,
    /// …). The server never inspects the contents. Always present on
    /// the wire; empty bag is `{}`, never `null`.
    ///
    /// `#[schema(value_type = Object)]`: see `drive_dto.rs::policies`
    /// for the full rationale — in short, this tightens the emitted
    /// schema from "any JSON value" to "an object with unknown keys"
    /// so TS SDK consumers get `{ [key: string]: unknown }` instead
    /// of a bare `unknown`.
    #[schema(value_type = Object)]
    pub ui_preferences: serde_json::Value,
    /// Whether I want share-notification emails.
    pub notify_on_share: bool,
    /// Session-scoped: my current session carries a DPoP thumbprint.
    /// SPA reads this on `session.load()` to skip a redundant
    /// `POST /api/auth/dpop/bind` when the session is already bound.
    pub is_dpop_bound: bool,
    /// Admin-set temp-password gate — SPA nav guard blocks everything
    /// but `/change-password` until this flips back. Cleared by a
    /// successful `POST /api/auth/change-password`.
    pub force_password_change: bool,
    /// Caller-scoped permission: can I edit my own avatar? `false` for
    /// OIDC users whose avatar comes from the IdP. Only meaningful when
    /// caller == subject; nonsense on any other DTO.
    pub can_edit_image: bool,
    /// Caller-scoped: would `POST /api/auth/upgrade-to-internal`
    /// succeed for me right now?
    ///
    /// `is_external && not IdP-managed && registration enabled && my
    /// email domain is allowed` — every condition the endpoint itself
    /// enforces, so the SPA can hide the "Get your own storage" banner
    /// instead of offering a button that answers 403. The conjunction
    /// lives in
    /// [`crate::application::services::registration_policy::upgrade_offer_allowed`].
    ///
    /// Exists because the client cannot derive it. Registration being
    /// open is on `/api/config`, but the DOMAIN allowlist deliberately
    /// is not: publishing it to anonymous callers would leak operator
    /// policy and help someone enumerate which domains a deployment
    /// accepts. This field answers the question for ONE authenticated
    /// user — which they would learn anyway by clicking — without
    /// disclosing the rule.
    ///
    /// A required constructor argument for the same reason `is_online`
    /// is: a defaulted `false` would silently hide the upgrade path on
    /// every emitter that forgot to set it, and a defaulted `true`
    /// would promise an upgrade the server refuses.
    pub is_upgradable: bool,
}

impl PublicUserDto {
    /// Construct a `PublicUserDto` from a `User` entity + an explicit
    /// `is_online` signal.
    ///
    /// **Why not `From<User>`?** The `User` entity models a row in
    /// `auth.users`; `is_online` is a cross-table lookup on
    /// `auth.sessions` (see the EXISTS subquery in
    /// `list_users_with_derived_flags` and `get_user_with_derived_flags`
    /// on the user repo). A `From<User>` impl couldn't compute it
    /// honestly — it would have to ship a `false` default that lies to
    /// the FE presence dot on every emitter that didn't remember to
    /// override. Making presence a required constructor argument
    /// removes that footgun: every callsite has to declare its intent.
    ///
    /// Two shapes at the callsite:
    ///
    /// - Presence matters (single-user `/api/users/{id}`, list
    ///   projections, self-view): pair with
    ///   `user_storage.get_user_with_derived_flags(id)` and pass
    ///   `flags.is_online`.
    /// - Presence is out of scope (register / update-profile response,
    ///   post-mutation echo where the FE ignores the field): pass
    ///   `false` with a short comment explaining why. The receiver's
    ///   presence read is a no-op — no dot lights up on the stale
    ///   value.
    pub fn new(user: User, is_online: bool) -> Self {
        let role = UserRoleDto::from(user.role());
        let p = user.into_parts();
        Self {
            id: p.id.to_string(),
            username: p.username,
            email: p.email,
            role,
            image: p.image,
            is_external: p.is_external,
            given_name: p.given_name,
            family_name: p.family_name,
            is_online,
        }
    }
}

impl FullUserDto {
    /// Construct a `FullUserDto` from a `User` entity plus the DB-derived
    /// flags the entity doesn't carry (`has_password`, OPAQUE flags,
    /// `is_online`). Both are typically produced together by the users
    /// list repo projection.
    ///
    /// Not a `From` impl because it takes two arguments; not a `From
    /// <(User, UserDerivedFlags)>` because that reads awkwardly at
    /// callsites — `FullUserDto::build(user, flags)` is clearer.
    pub fn build(
        user: User,
        flags: crate::domain::repositories::user_repository::UserDerivedFlags,
    ) -> Self {
        let role = UserRoleDto::from(user.role());
        let p = user.into_parts();
        Self {
            user: PublicUserDto {
                id: p.id.to_string(),
                username: p.username,
                email: p.email,
                role,
                image: p.image,
                is_external: p.is_external,
                given_name: p.given_name,
                family_name: p.family_name,
                is_online: flags.is_online,
            },
            federation_kind: p.federation_kind.map(FederationKindDto::from),
            federation_issuer: p.federation_issuer,
            preferred_locale: p.preferred_locale,
            email_verified_at: p.email_verified_at,
            created_at: p.created_at,
            updated_at: p.updated_at,
            last_login_at: p.last_login_at,
            last_seen_at: flags.last_seen_at,
            // Unresolved here; the handler fills the country in one pass per
            // response, so a page of users costs one lookup per DISTINCT
            // address rather than one per row.
            last_seen_ip: flags
                .last_seen_ip
                .clone()
                .map(crate::application::dtos::ip_geoloc_dto::IpGeoLocDto::unresolved),
            active: p.active,
            storage_quota_bytes: p.storage_quota_bytes,
            storage_used_bytes: p.storage_used_bytes,
            has_password: flags.has_password,
            sso_pending: flags.sso_pending,
            opaque_registered: flags.opaque_registered,
            opaque_migrated: flags.opaque_migrated,
        }
    }
}

impl SelfUserDto {
    /// Assemble the `/me` response from a `FullUserDto` plus the two
    /// session-scoped booleans that can't be derived from `User` alone:
    /// the caller's DPoP-binding state (from the JWT `cnf.jkt` claim)
    /// and the admin-set force-password-change flag (from the auth
    /// service's cache).
    ///
    /// The other self-only fields (`ui_preferences`, `notify_on_share`,
    /// `can_edit_image`) come from `User` and are read off the entity
    /// before it's moved into the FullUserDto; this method takes those
    /// as explicit parameters so the caller can decide when to read
    /// them (typically at the same point they read the DPoP-binding
    /// state).
    pub fn build(
        full: FullUserDto,
        ui_preferences: serde_json::Value,
        notify_on_share: bool,
        is_dpop_bound: bool,
        force_password_change: bool,
        can_edit_image: bool,
        is_upgradable: bool,
    ) -> Self {
        Self {
            full,
            ui_preferences,
            notify_on_share,
            is_dpop_bound,
            force_password_change,
            can_edit_image,
            is_upgradable,
        }
    }
}

// ────────────────────────────────────────────────────────────────────────
// End of three-layer user DTO family.
// ────────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct LoginDto {
    /// Identifier the user typed. Accepts BOTH a username (no `@`) and
    /// an email address (`@` present). The server dispatches on
    /// `@`-in-input: with `@` it looks up by email; without, by
    /// username. The two namespaces are provably disjoint (PR 16
    /// forbids `@` in usernames), so a single field handles both
    /// without ambiguity. The frontend submits whatever the user
    /// typed in the "Username or email" field as-is.
    pub username: String,
    pub password: String,
    /// DPoP JWK thumbprint the client generated at page load. When
    /// present, binds the new session to a browser-held keypair so
    /// stealing the cookie without the private key is useless (RFC
    /// 9449). Absent → session is created unbound (fail-open per the
    /// `docs/plan/dpop.md` threat model). Malformed → 400.
    #[serde(default, rename = "dpop_jkt", alias = "dpopJkt")]
    pub dpop_jkt: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct RegisterDto {
    /// Optional handle (2-64 chars, no `@`). When omitted, the user can
    /// claim one later via the profile-edit endpoint. Users without a
    /// username cannot use NextCloud clients or create app passwords
    /// (Basic-Auth resolves users by username); web UI / native API
    /// works fine without one.
    #[serde(default)]
    pub username: Option<String>,
    pub email: String,
    /// Optional password (≥8 chars when present). When omitted, a
    /// welcome magic-link is mailed to `email` for first-session
    /// bootstrap. The user can later set a password via the
    /// change-password endpoint to switch to classic username/email +
    /// password login.
    #[serde(default)]
    pub password: Option<String>,
}

/// DTO for the one-time initial admin setup endpoint (`/api/setup`).
/// Available only when the system is not yet initialized (no admin exists).
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct SetupAdminDto {
    pub username: String,
    pub email: String,
    pub password: String,
}

/// Partial-update body for `PATCH /api/auth/me/profile` (PR 24).
///
/// Each field is **optional**:
/// - **absent** → no change to that field.
/// - **present** → set / claim.
///
/// **Username is claim-once, immutable.** This endpoint accepts
/// `username` only when the caller currently has none — passing it
/// when one is already claimed is rejected with `409 UsernameImmutable`.
/// The immutability avoids the NextCloud / DAV client breakage that
/// would otherwise come from renaming (paths under
/// `/remote.php/dav/files/{user}/…` and the `verify_url_user` check
/// both bake the username in as a stable identifier). If a user really
/// typoed their handle and needs to fix it, an admin override is the
/// escape hatch.
///
/// **Given / family name** are freely settable. Any non-empty value
/// replaces the current one. Clearing back to `None` is out of scope
/// for v1.
///
/// **OIDC-linked users are rejected wholesale with 403** — their
/// profile fields are managed at the IdP. The IdP is the source of
/// truth; mirroring writes here would just create a divergence.
#[derive(Debug, Serialize, Deserialize, Clone, ToSchema, Default)]
pub struct UpdateProfileDto {
    /// Handle to claim (2-64 chars, `[A-Za-z0-9._-]+`, no `@`).
    /// Accepted only when the caller currently has no username. Once
    /// claimed the handle is permanent for the lifetime of the
    /// account; subsequent attempts to set or change it via this
    /// endpoint are rejected with 409. Admin override (via the
    /// admin-create-user / admin-update-user surface, future PR) is
    /// the escape hatch for genuine typos.
    #[serde(default)]
    pub username: Option<String>,
    /// New first/given name. Any non-empty value sets/replaces the
    /// current value. Absent → no change.
    #[serde(default)]
    pub given_name: Option<String>,
    /// New last/family name. Same semantics as `given_name`.
    #[serde(default)]
    pub family_name: Option<String>,
    /// New preferred locale (BCP-47 shape, e.g. `"fr"`, `"zh-TW"`).
    /// Must resolve against the server's `LocaleRegistry` — unknown
    /// codes are rejected with 400. Pass an empty string to clear the
    /// preference back to the server default (the application layer
    /// normalises `""` → `None`).
    #[serde(default)]
    pub preferred_locale: Option<String>,
    /// Whether to receive an email when someone shares a resource with
    /// the user. Absent → no change (existing setting preserved). Pass
    /// `true` to opt in, `false` to opt out. Honored only on the
    /// plain-notification path; magic-link first-invitations to externals
    /// always send.
    #[serde(default)]
    pub notify_on_share: Option<bool>,
    /// Partial patch into the opaque UI preferences bag. **Must be a
    /// JSON object.** Applied via a SHALLOW merge on the server:
    /// keys present here overwrite existing top-level keys; keys not
    /// present survive. A key value of `null` REMOVES that key from
    /// the bag (implemented via `jsonb_strip_nulls` after the merge).
    ///
    /// Example: current bag `{"a":1,"b":2}`, patch `{"b":3,"c":4}`
    /// → merged `{"a":1,"b":3,"c":4}`. Patch `{"a":null}` → `{"b":2}`.
    ///
    /// Absent → no change to the bag. This is a UI-only surface;
    /// server never inspects the keys.
    ///
    /// `#[schema(value_type = Option<Object>)]`: see
    /// `drive_dto.rs::policies` for the full rationale — tightens the
    /// emitted schema from "any JSON value" to "an object with
    /// unknown keys", so inbound-DTO TS SDK consumers get an optional
    /// `{ [key: string]: unknown }` instead of an optional `unknown`.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub ui_preferences: Option<serde_json::Value>,
}

impl UpdateProfileDto {
    /// True when the patch touches at least one field whose source of
    /// truth is an external identity provider — currently `given_name`
    /// and `family_name`. For OIDC-managed users the auth service
    /// refuses the whole patch when this returns true (IdP pushes those
    /// fields on every login; editing them here would be silently
    /// overwritten). Local-only fields — `ui_preferences`,
    /// `notify_on_share`, `preferred_locale`, the claim-once `username`
    /// (never re-synced from the IdP) — return `false` so an OIDC user
    /// can still change their view mode, share-mail opt-in, locale,
    /// etc. Add future IdP-authoritative fields (e.g. `email`, `image`)
    /// here if they land in this DTO.
    pub fn touches_idp_managed_fields(&self) -> bool {
        self.given_name.is_some() || self.family_name.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuthResponseDto {
    /// Full self view — identical shape to `/api/auth/me`. Every
    /// login / refresh / OIDC-callback / magic-link redemption ships
    /// this so the SPA's post-auth state matches its post-`/me` state
    /// (no UI race between `AuthResponseDto` and the first `/me`
    /// fetch). See `docs/plan/userdto-refactor.md` § Endpoint mapping.
    pub user: SelfUserDto,
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: i64,
    /// When `true`, the caller must be routed to the change-password
    /// flow before any other action. Set on the login response for
    /// users whose `auth.users.force_password_change_at_next_login`
    /// column is TRUE — the admin password-reset flow flips that
    /// column atomically alongside `clear_registration` so admin-set
    /// passwords remain temporary until the user picks their own.
    /// Cleared by a successful `POST /api/auth/change-password`.
    ///
    /// SPA policy: if this is `true`, redirect to `/settings/password`
    /// (or the equivalent) immediately after the login handler settles.
    /// Backend does not gate any endpoints on this flag — it's a
    /// soft-enforcement signal; a client that ignores it keeps its
    /// session, but the responsibility falls on the SPA to route
    /// correctly. Backend enforcement (session scope claim) is a
    /// possible follow-up if the soft path proves insufficient.
    #[serde(default)]
    pub force_password_change: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ChangePasswordDto {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RefreshTokenDto {
    pub refresh_token: String,
}

/// Body for `POST /api/auth/upgrade-to-internal`. Converts an
/// authenticated external user into an internal user with their own
/// personal drive.
///
/// `password` is optional — semantics decided per deployment:
///   * If `magic_link` is in `OXICLOUD_AUTH_METHODS` (and OIDC isn't
///     enabled) → password can be omitted; user remains magic-link-only
///     for login after upgrade.
///   * Otherwise → password is required; refusal returns 400
///     `error_type = "PasswordRequired"`. Without it the upgraded user
///     would have no login path.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpgradeToInternalDto {
    #[serde(default)]
    pub password: Option<String>,
}

/// Authenticated current user data (for use in application services)
///
/// Built once per authenticated request in the auth middlewares.
/// `username`/`email` are `Arc<str>` (refcount-bump clones from the cached
/// `TokenClaims` / Basic-auth cache — JSON shape unchanged) and `caller` is
/// a `Copy` enum one byte wide, so the per-request build allocates nothing.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct CurrentCaller {
    pub id: Uuid,
    #[schema(value_type = String)]
    pub username: Arc<str>,
    #[schema(value_type = String)]
    pub email: Arc<str>,
    /// WHO this caller is — one value, replacing the `role` +
    /// `is_external` pair. The pair could express three states that cannot
    /// exist, one of which the schema already forbids; see [`CallerKind`].
    ///
    /// There is no "public" value because a caller with no credential has
    /// no `CurrentCaller` at all, so the absence of this extension IS
    /// "public".
    ///
    /// `#[serde(skip)]` like the fields below. Safe to drop from the wire
    /// shape: `CurrentCaller` is in no OpenAPI path and is serialized
    /// nowhere — its `Serialize` / `ToSchema` derives are vestigial.
    #[serde(skip)]
    pub kind: crate::domain::entities::user::CallerKind,

    #[serde(skip)]
    pub dpop_jkt: Option<String>,

    /// What the credential said about itself: the JWT `sid` and `iat`.
    ///
    /// Here rather than only in request extensions because a `Gate` is
    /// handed `&CurrentCaller` and nothing else (`docs/plan/scope-gates.md`
    /// — `require(gate, caller: &CurrentCaller)`), so `Gate::Elevated`
    /// cannot reach extensions to find the session it must check
    /// `auth.sessions.elevated_at` on. Carrying the pair on the caller is
    /// the single channel both a gate and a handler can read.
    ///
    /// The whole [`PresentedToken`] rather than a bare `sid`: both claims
    /// come from the same credential, `resolve_live_role` needs them
    /// together, and a second encoding of the same fact is how the two
    /// drift apart.
    ///
    /// `PresentedToken::default()` for a credential that is not a JWT —
    /// an app password over Basic auth, a NextCloud login-v2 session —
    /// which carries neither claim. That default is a declared blind spot,
    /// not a clean bill of health.
    ///
    /// `#[serde(skip)]` for the same reason as `dpop_jkt`: this type is a
    /// serialized DTO with an OpenAPI schema, and internal request state
    /// must not change the wire shape.
    #[serde(skip)]
    pub token: crate::domain::entities::presented_token::PresentedToken,
    /// The credential's frozen scope set — what this caller may reach on
    /// the SCOPE axis, independent of who they are.
    ///
    /// Four sources, and they do not share a mechanism, which is why this
    /// field exists rather than each check deriving it:
    ///
    /// * a Bearer or cookie JWT → the `scope` claim, or EVERY scope when
    ///   the claim is absent (§ Rollout: tokens predating the claim must
    ///   keep working, and a session's ceiling is everything anyway);
    /// * Basic auth with an app password → the `auth.app_passwords.scopes`
    ///   row, which has no claim to carry;
    /// * a public-share ring → [`ScopeSet::ring`], exactly `files:ro`;
    /// * a device-flow token → the `scope` claim, narrowed at mint.
    ///
    /// No `Default`, deliberately: an empty set fails closed, so a
    /// construction site that forgot to think about scopes would refuse
    /// everything rather than compile. Making it a required field turns
    /// that into a compile error at the site instead.
    #[schema(value_type = String)]
    pub scopes: crate::application::ports::scope_ports::ScopeSet,
}

impl CurrentCaller {
    /// Typed view of the `role` string.
    ///
    /// An unrecognised value resolves to `Anonymous` — the *least*
    /// privileged answer. This deliberately inverts the older
    /// `_ => UserRole::User` habit found at every other parse site, which
    /// is fail-open: a corrupt, truncated or future role silently became a
    /// real user. Here it becomes the principal that can reach almost
    /// nothing.
    pub fn role_enum(&self) -> crate::domain::entities::user::UserRole {
        self.kind.role()
    }

    /// True for a principal with no `auth.users` row behind it — today,
    /// a public-share visitor.
    pub fn is_anonymous(&self) -> bool {
        self.role_enum().is_anonymous()
    }
}

// ============================================================================
// App Password DTOs
// ============================================================================

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateAppPasswordDto {
    pub label: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AppPasswordCreatedDto {
    pub id: String,
    pub label: String,
    pub password: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AppPasswordDto {
    pub id: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

// ============================================================================
// OIDC DTOs
// ============================================================================

/// Response with the OIDC authorization URL for client redirect
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct OidcAuthorizeResponseDto {
    pub authorize_url: String,
    pub state: String,
}

/// Query parameters received on the OIDC callback
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct OidcCallbackQueryDto {
    /// Empty when the IdP refused: it then sends `error` instead (RFC 6749 §4.1.2.1).
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub state: String,
    pub error: Option<String>,
}

/// Request body for the OIDC one-time code exchange endpoint
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct OidcExchangeDto {
    pub code: String,
}

/// Claims extracted from the validated OIDC ID token
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcUserInfoDto {
    pub sub: String,
    pub preferred_username: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub groups: Vec<String>,
}

#[cfg(test)]
mod three_layer_quarantine {
    use super::*;
    use serde_json::Value;

    /// Structural-quarantine guard for `SelfUserDto`. The self-only
    /// bag (`ui_preferences`, `notify_on_share`, `is_dpop_bound`,
    /// `force_password_change`, `can_edit_image`) MUST live at the
    /// top level, NOT nested inside `.full` or `.full.user`. If a
    /// future refactor accidentally moves one of them down, the
    /// wire shape leaks it through every `PublicUserDto` /
    /// `FullUserDto` emitter (share responses, group members,
    /// `/api/admin/users`, magic-link invitees) — exactly what the
    /// three-layer split exists to prevent. Fails loudly here.
    #[test]
    fn self_only_fields_stay_at_top_level_of_self_user_dto() {
        let self_dto = SelfUserDto {
            full: FullUserDto {
                user: PublicUserDto {
                    id: "00000000-0000-0000-0000-000000000001".into(),
                    username: None,
                    email: "self@example.invalid".into(),
                    role: UserRoleDto::User,
                    image: None,
                    is_external: false,
                    given_name: None,
                    family_name: None,
                    is_online: false,
                },
                federation_kind: None,
                federation_issuer: None,
                preferred_locale: None,
                email_verified_at: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                last_login_at: None,
                last_seen_at: None,
                last_seen_ip: None,
                active: true,
                storage_quota_bytes: 0,
                storage_used_bytes: 0,
                has_password: true,
                sso_pending: false,
                opaque_registered: false,
                opaque_migrated: false,
            },
            ui_preferences: serde_json::json!({}),
            notify_on_share: true,
            is_dpop_bound: false,
            force_password_change: false,
            can_edit_image: true,
            is_upgradable: false,
        };
        let json: Value = serde_json::to_value(&self_dto).expect("SelfUserDto serialises");
        assert!(
            json.get("ui_preferences").is_some(),
            "top-level ui_preferences"
        );
        assert!(
            json.get("full")
                .expect("full block")
                .get("ui_preferences")
                .is_none(),
            "ui_preferences must NOT appear inside `.full`"
        );
        assert!(
            json.pointer("/full/user/ui_preferences").is_none(),
            "ui_preferences must NOT appear inside `.full.user`"
        );
        // Same guard for the other self-only fields.
        for k in [
            "notify_on_share",
            "is_dpop_bound",
            "force_password_change",
            "can_edit_image",
            // Caller-scoped like the rest: it answers "can *I* upgrade",
            // so leaking it into `.full` would attach one user's answer
            // to every other user's row.
            "is_upgradable",
        ] {
            assert!(json.get(k).is_some(), "{k} at top level");
            assert!(
                json.pointer(&format!("/full/{k}")).is_none(),
                "{k} must NOT nest in .full"
            );
            assert!(
                json.pointer(&format!("/full/user/{k}")).is_none(),
                "{k} must NOT nest in .full.user"
            );
        }
    }

    /// Structural-quarantine guard for `FullUserDto`. Admin-visible
    /// extras (`has_password`, OPAQUE flags, `federation_*`,
    /// `last_login_at`, `active`, quotas, `preferred_locale`,
    /// `email_verified_at`) MUST live at the top level of
    /// `FullUserDto`, NOT inside `.user`. If a future refactor
    /// accidentally lifts one of them onto `PublicUserDto` (the
    /// embedded `user` field), it leaks through `/api/users/{id}`
    /// and every other public directory endpoint.
    #[test]
    fn admin_only_fields_stay_at_top_level_of_full_user_dto() {
        let full = FullUserDto {
            user: PublicUserDto {
                id: "00000000-0000-0000-0000-000000000002".into(),
                username: Some("bob".into()),
                email: "bob@example.invalid".into(),
                role: UserRoleDto::User,
                image: None,
                is_external: false,
                given_name: None,
                family_name: None,
                is_online: false,
            },
            federation_kind: None,
            federation_issuer: None,
            preferred_locale: None,
            email_verified_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_login_at: None,
            last_seen_at: None,
            last_seen_ip: None,
            active: true,
            storage_quota_bytes: 10_737_418_240,
            storage_used_bytes: 0,
            has_password: true,
            sso_pending: false,
            opaque_registered: false,
            opaque_migrated: false,
        };
        let json: Value = serde_json::to_value(&full).expect("FullUserDto serialises");
        for k in [
            "sso_pending",
            "has_password",
            "opaque_registered",
            "opaque_migrated",
            "last_login_at",
            "active",
            "storage_quota_bytes",
            "storage_used_bytes",
        ] {
            assert!(json.get(k).is_some(), "{k} at top level of FullUserDto");
            assert!(
                json.pointer(&format!("/user/{k}")).is_none(),
                "{k} must NOT nest in .user"
            );
        }
    }
}

#[cfg(test)]
mod wire_shape_tests {
    //! Byte-level snapshot of the FullUserDto JSON wire shape — the
    //! ISO-8601 timestamp pivot companion for `/api/admin/users` and
    //! `/api/auth/me`. Required timestamps serialize as RFC 3339;
    //! `Option<DateTime<Utc>>` fields with `skip_serializing_if` either
    //! omit the key (None) or emit the RFC 3339 string (Some).

    use super::*;
    use crate::application::dtos::timestamp_helpers::epoch_to_datetime;

    fn fixture_user() -> PublicUserDto {
        PublicUserDto {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            username: Some("alice".to_string()),
            email: "alice@example.com".to_string(),
            role: UserRoleDto::User,
            image: None,
            is_external: false,
            given_name: None,
            family_name: None,
            is_online: false,
        }
    }

    fn fixture_full() -> FullUserDto {
        FullUserDto {
            user: fixture_user(),
            federation_kind: None,
            federation_issuer: None,
            preferred_locale: None,
            email_verified_at: Some(epoch_to_datetime(1_700_000_000)),
            created_at: epoch_to_datetime(1_700_000_000),
            updated_at: epoch_to_datetime(1_700_086_400),
            last_login_at: Some(epoch_to_datetime(1_700_000_300)),
            last_seen_at: Some(epoch_to_datetime(1_700_086_000)),
            // Resolved, so the serialisation test covers the populated
            // shape: an admin list is the one surface where this is a
            // nested object rather than a bare string.
            last_seen_ip: Some(crate::application::dtos::ip_geoloc_dto::IpGeoLocDto {
                ip: "198.51.100.7".into(),
                country: Some("FR".into()),
            }),
            active: true,
            storage_quota_bytes: 0,
            storage_used_bytes: 0,
            has_password: true,
            sso_pending: false,
            opaque_registered: false,
            opaque_migrated: false,
        }
    }

    #[test]
    fn timestamps_serialize_as_rfc3339_utc_strings() {
        let json = serde_json::to_value(fixture_full()).unwrap();
        assert_eq!(json["created_at"], "2023-11-14T22:13:20Z");
        assert_eq!(json["updated_at"], "2023-11-15T22:13:20Z");
        assert_eq!(json["email_verified_at"], "2023-11-14T22:13:20Z");
        assert_eq!(json["last_login_at"], "2023-11-14T22:18:20Z");
    }

    #[test]
    fn optional_timestamps_omit_when_none() {
        let mut dto = fixture_full();
        dto.email_verified_at = None;
        let json = serde_json::to_value(&dto).unwrap();
        // `email_verified_at` is `skip_serializing_if = "Option::is_none"`
        // → absent from the wire shape. `last_login_at` has no
        // `skip_serializing_if` so it stays present as `null` when None.
        assert!(json.get("email_verified_at").is_none(), "wire: {json}");
        dto.last_login_at = None;
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["last_login_at"], serde_json::Value::Null);
    }
}

/// What a pending flow is, for a caller mid-login.
///
/// `kind` is a stable wire name the SPA keys a CLOSED destination map on —
/// deliberately not a URL, so nothing in this response can aim a browser.
#[derive(Debug, Serialize, ToSchema)]
pub struct PendingFlowDto {
    /// e.g. `"nextcloud_pairing"`.
    pub kind: String,
    /// Seconds before the flow expires. Shown to the user, because the
    /// email path can easily outlive it and an expired flow cannot be
    /// recovered in the browser.
    pub expires_in_secs: u64,
}

/// One drive a pairing may be scoped to.
#[derive(Debug, Serialize, ToSchema)]
pub struct PendingFlowDriveDto {
    pub id: String,
    pub name: String,
    /// The user's own home drive. Pre-selected, and listed first.
    pub is_home: bool,
}

/// What the grant step needs to render.
///
/// Authenticated: the drives are the caller's, so this cannot be the public
/// `pending-flow` lookup.
#[derive(Debug, Serialize, ToSchema)]
pub struct PendingFlowOptionsDto {
    /// Drives the caller may scope the credential to, home first.
    pub drives: Vec<PendingFlowDriveDto>,
    /// Scopes to PRESELECT, derived from the client's user agent captured
    /// on the backchannel at initiate. A client we do not recognise gets
    /// the full app-password ceiling, never a narrower guess.
    pub suggested_scopes: String,
    /// The recognised client name, when the agent was recognisable — shown
    /// so the user can tell whether this is the client they just started.
    pub client_name: Option<String>,
    /// Raw user agent the client sent, for the case the name is `None`.
    pub client_user_agent: Option<String>,
    /// `false` when this browser is NOT the one that opened the login URL.
    ///
    /// **The grant then requires an explicit confirmation.** In Login Flow
    /// v2 whoever holds the token can be granted, so a link sent to an
    /// already-signed-in victim would otherwise be a one-click credential
    /// handover. A lost cookie produces the same answer, which is why this
    /// gates a confirmation rather than a refusal.
    pub browser_matches: bool,
    /// Seconds before the flow expires.
    pub expires_in_secs: u64,
}

/// Complete a pending pairing.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PendingFlowGrantDto {
    /// Drive to scope the credential to. Omit for the only drive.
    pub drive_id: Option<String>,
    /// Scopes the user confirmed. Narrowed by the app-password ceiling, so
    /// this cannot grant more than a pairing may hold.
    pub scopes: Option<String>,
    /// Set when `browser_matches` was false and the user confirmed anyway.
    ///
    /// Required in that case: the server refuses otherwise, so a crafted
    /// link cannot complete a pairing without the user having been told
    /// the request came from somewhere else.
    #[serde(default)]
    pub confirmed_other_browser: bool,
}

/// Outcome of completing a pairing.
///
/// Carries no secret: the client receives the app password through its own
/// poll, server to server. Putting it here too would duplicate a
/// show-once value into a response the browser keeps in memory, for a
/// client that never reads it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PendingFlowGrantedDto {
    /// Basic-auth username the client will use — composite (`user~drive`)
    /// when a drive was chosen.
    pub login_name: String,
    /// Scopes actually granted, after the ceiling applied. Echoed because
    /// a narrowed request must not leave the UI claiming the wider set.
    pub scopes: String,
}
