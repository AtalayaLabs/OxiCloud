//! `GET /api/config` — public server-configuration discovery.
//!
//! Advertises the subset of `AppState` a client needs to know at boot:
//! feature flags (which optional systems are enabled), server version,
//! and the current server-status snapshot (matches whatever the
//! `X-Server-Status` header carries live). Everything auth-related
//! stays under `GET /api/auth/oidc/providers` — the two endpoints are
//! sibling capability advertisements, not one canonical thing.
//!
//! # Scope
//!
//! Only fields with **no privacy implications**:
//!
//! - `features.*` — boolean matrix of enabled subsystems (message bus,
//!   trash, search, sharing, quotas, plugins, WOPI). Same information
//!   any logged-in caller could infer from probing endpoints; giving
//!   it up front is a UX win.
//! - `version` — same string the `/api/version` endpoint returns
//!   (`OXICLOUD_VERSION` from `build.rs`). Public build metadata.
//! - `server_status` — a snapshot of the mutable server-status state
//!   (maintenance mode, degraded mode, etc.). Same shape the
//!   `X-Server-Status` header stamps on every response; this endpoint
//!   just lets the FE hydrate the store at boot without waiting for
//!   the first authenticated response.
//!
//! Anything requiring auth (per-user preferences, admin-visible
//! deployment secrets, session state) does NOT go here — those live
//! on `/api/auth/me` or `/api/admin/*`.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde::Serialize;

use crate::application::dtos::scope_dto::CredentialScopesDto;
use crate::common::di::AppState;

/// Server-configuration DTO. Additive over time — clients ignore
/// unknown fields, and no field is ever repurposed (same discipline
/// as JSON-RPC error codes on the message bus).
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ServerConfigDto {
    /// Server version — `OXICLOUD_VERSION` derived by `build.rs` from
    /// the git tag / `GITHUB_REF_NAME` / `git describe`. Matches what
    /// `GET /api/version` returns. Cargo.toml stays pinned at `0.0.0`;
    /// this string is the canonical build identity.
    pub version: &'static str,

    /// Feature flags — which subsystems the server has enabled.
    /// Clients gate optional UI on these (e.g. hide the notification
    /// bell if `features.message_bus` is false, since the bell would
    /// have no delivery channel).
    pub features: FeaturesDto,

    /// Auth-related tunables the SPA needs to gate submit locally.
    /// Composes with `/api/auth/oidc/providers` — that endpoint lists
    /// federation options; this one carries the numeric thresholds
    /// (password length today, more later) that the form has to check
    /// before firing the request.
    pub auth: AuthDto,

    /// `true` once the deployment has completed first-run setup
    /// (admin exists OR the admin-settings DB flag is set). FE
    /// login page gates: `false` → render the admin-setup wizard;
    /// `true` → render the login form. Replaces the dedicated
    /// `/api/auth/status` endpoint, which was retired on the same
    /// branch as this field (the other three fields it carried
    /// were already redundant with `/api/config` and `/api/admin/*`).
    pub initialized: bool,
    // `server_status` is deliberately NOT on `/api/config`. The
    // whole runtime-status surface — readonly, migration, rotation,
    // holder, banners — lives on authenticated `GET /api/status`
    // + the `X-Server-Status` response header, so no runtime state
    // (and no operator-authored banner text) leaks to anonymous
    // callers. If the server is in maintenance mode, login
    // attempts are rejected with a maintenance reason by the auth
    // handler — that's the signal path, not a pre-auth banner.
}

/// Auth block within [`ServerConfigDto`]. Non-privacy-implicating
/// tunables the SPA needs at boot so form validation matches server
/// enforcement, and the complete per-method enablement matrix the
/// login page uses to pick which forms + buttons to render.
///
/// Sub-objects per auth concern (one of `registration` /
/// `password` / `magic_link` / `oidc`) rather than flat booleans so
/// each method's future knobs land as siblings inside its own
/// sub-object without widening `AuthDto` itself. The ONLY flat
/// fields at the top are cross-cutting policies (`require_verified_email`
/// gates both registration AND login) and operator-tuned scalars
/// the SPA forms gate submit on (`min_password_length`, `opaque_mode`).
///
/// Replaces the pre-consolidation surface where `/api/auth/oidc/providers`
/// returned the same four auth-method flags under flat names
/// (`password_login_enabled`, `magic_link_login_enabled`,
/// `require_verified_email`, `auto_redirect_to_oidc`). That endpoint
/// was retired in favour of this one.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AuthDto {
    /// Minimum password length (UTF-8 bytes). Mirrors
    /// `AuthConfig::min_password_length`, which every server-side
    /// password-bearing endpoint uses. The SPA gates submit on the
    /// same value so users see the failure instantly instead of
    /// after a round-trip. See AtalayaLabs/OxiCloud#677.
    pub min_password_length: u8,

    /// OPAQUE deployment mode — one of `"off"`, `"migrate"`,
    /// `"opaque_only"`. Mirrors `AuthConfig::opaque.mode` (env
    /// `OXICLOUD_AUTH_OPAQUE_MODE`). Login already discovers this
    /// per-user via `POST /api/auth/opaque/login/lookup`; exposing
    /// the server-wide mode here is for future consumers (admin
    /// panel status indicators, OPAQUE-native setup / register
    /// flows). Login callers should NOT branch on this value —
    /// keep using the per-user lookup so mixed populations during
    /// migration stay honest.
    pub opaque_mode: &'static str,

    /// `true` iff `OXICLOUD_REQUIRE_VERIFIED_EMAIL` is set.
    /// Cross-cutting policy — gates both registration (new users
    /// must verify) and login (existing users without a verified
    /// address are refused). Lives at top level because it isn't
    /// owned by any single sub-object. The FE uses this hint to
    /// explain the `EmailNotVerified` login response and to nudge
    /// new users toward the magic-link verification path straight
    /// after signup.
    pub require_verified_email: bool,

    /// Public self-registration flow. See [`RegistrationDto`].
    pub registration: RegistrationDto,

    /// Password-login method. See [`PasswordAuthDto`].
    pub password: PasswordAuthDto,

    /// Magic-link login + welcome flows. See [`MagicLinkAuthDto`].
    pub magic_link: MagicLinkAuthDto,

    /// OIDC / SSO federation. See [`OidcAuthDto`].
    pub oidc: OidcAuthDto,

    /// What a non-interactive credential may be granted here.
    ///
    /// Published so a scope picker cannot offer what the mint will drop:
    /// the mint and every edit intersect the request with the credential
    /// kind's ceiling, so an area offered above it would be silently
    /// removed and the user told they granted something they did not.
    ///
    /// Derived from the live ceilings rather than restated, so this list
    /// and the enforced one cannot disagree. See [`CredentialScopesDto`].
    pub credential_scopes: CredentialScopesDto,
}

/// Public-registration block within [`AuthDto`]. Reflects the
/// precedence rule of
/// `AdminSettingsService::get_registration_enabled` (env
/// `OXICLOUD_DISABLE_REGISTRATION` > DB
/// `admin_settings.registration_enabled` > default-true), but through
/// the `AppState::registration_enabled` atomic — seeded at boot,
/// flipped at admin-write time, so `/api/config` never disagrees with
/// the enforcement in `POST /api/auth/register`. The FE login page
/// gates the "Create one" button on this; subsequent admin toggles
/// propagate because `ServerStatusChanged`'s version hash covers this
/// field (see `compute_server_status_version`).
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RegistrationDto {
    /// `true` when `POST /api/auth/register` is accepting requests.
    /// `false` when disabled by env var or admin UI.
    pub enabled: bool,
}

/// Password-login block within [`AuthDto`]. Mirrors the policy
/// `AuthApplicationService::is_password_login_allowed()` — composes
/// `OXICLOUD_AUTH_METHODS` with the AuthZ cross-check (an OIDC-master
/// deployment turns password login off even when the env list carries
/// `password`). FE login page uses this to decide whether to render
/// the password form at all.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PasswordAuthDto {
    /// `true` when the server accepts password-based login.
    pub enabled: bool,
}

/// Magic-link login block within [`AuthDto`]. Mirrors
/// `AuthApplicationService::is_magic_link_login_allowed()`, which
/// composes `OXICLOUD_AUTH_METHODS` membership + SMTP wiring + the
/// "OIDC-master → no magic-link login" hard rule. FE login page
/// shows the magic-link form iff this is true.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MagicLinkAuthDto {
    /// `true` when the server accepts magic-link login requests.
    pub enabled: bool,
}

/// OIDC / SSO block within [`AuthDto`]. Carries the enablement
/// flag plus a list of configured providers. Today OxiCloud
/// supports one OIDC provider per deployment, so `providers` is
/// either a one-element list or empty — but the array shape is
/// future-proof for the planned multi-provider work (one deployment
/// federating multiple IdPs) and lets the FE loop over providers
/// without an array-vs-scalar refactor later.
///
/// Deployment-wide policies (`enabled`, `auto_redirect`) stay on
/// the sub-object top; per-provider identity (`issuer`,
/// `provider_name`, `authorize_endpoint`) lives inside each
/// [`OidcProviderDto`].
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OidcAuthDto {
    /// `true` when OIDC federation is configured + enabled.
    /// When `false`, `providers` is empty and the FE hides every
    /// SSO affordance.
    pub enabled: bool,

    /// `true` iff the effective allowlist is `[Oidc]` AND the
    /// `auto_redirect_if_standalone_oidc` policy is set. FE uses
    /// this to decide whether to auto-redirect to the authorize
    /// endpoint on login-page mount (true) or show a
    /// click-to-continue button (false). Default `false` — the
    /// safe posture that avoids redirect loops when the IdP is
    /// degraded.
    pub auto_redirect: bool,

    /// Configured providers. Length is 0 (OIDC off) or 1 (single
    /// provider, today's reality); FE treats >1 as a future
    /// multi-provider deployment and renders one button per entry.
    pub providers: Vec<OidcProviderDto>,
}

/// A single OIDC provider inside [`OidcAuthDto::providers`]. All
/// fields are per-provider; deployment-wide flags stay on the
/// parent sub-object.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OidcProviderDto {
    /// Authoritative issuer URL for this provider — same value
    /// that lands on `auth.users.federation_issuer` for users
    /// JIT-provisioned via it. The FE compares a user's
    /// `federation_issuer` against this to decide whether to
    /// render the human-friendly `provider_name` instead of the
    /// raw issuer URL. Doubles as the stable key when iterating
    /// providers client-side (unique per deployment).
    pub issuer: String,

    /// Human-readable name (e.g. "Google", "Keycloak — Main Realm").
    pub provider_name: String,

    /// Browser-facing navigation target for the sign-in button —
    /// the SPA sets `window.location` to this verbatim. Carries
    /// the deployment base path (`OXICLOUD_BASE_PATH`-prefixed).
    pub authorize_endpoint: String,
}

/// Feature-flag block within [`ServerConfigDto`]. One boolean per
/// optional subsystem. Adding a new feature: append a field with a
/// default that matches the server-side default; NEVER remove a field
/// (client code may depend on the absence of a `false` value to mean
/// "unknown").
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FeaturesDto {
    /// Message bus over WebSocket. When `false`, `/api/rt/ws` and
    /// `/api/rt/ticket` are not registered — clients skip WS setup
    /// entirely. See `FeaturesConfig::enable_message_bus`.
    pub message_bus: bool,
    /// Recycle bin / soft-delete flow. When `false`, deletes are
    /// permanent — no `/api/trash` endpoint. See
    /// `FeaturesConfig::enable_trash`.
    pub trash: bool,
    /// Full-text and metadata search (`/api/search/*`). See
    /// `FeaturesConfig::enable_search`.
    pub search: bool,
    /// File sharing (public share links + user-to-user grants). See
    /// `FeaturesConfig::enable_file_sharing`.
    pub sharing: bool,
    // NOTE: no `quotas` field. The former `enable_user_storage_quotas`
    // flag was removed (dead config with zero consumers). Actual
    // per-user quotas are set via the admin panel and resolved by
    // `StorageUsageService` unconditionally.
    /// Music player + playlists. See `FeaturesConfig::enable_music`.
    pub music: bool,
    /// Photo library (`/api/photos`, `/photos` SPA route). The SPA hides
    /// the top-nav "Photos" entry when this is false; sub-flags
    /// `places` + `faces` are then moot. See
    /// `FeaturesConfig::enable_photos`.
    pub photos: bool,
    /// Recent changes — "who changed what lately"
    /// (`GET /api/files/recent-changes`, the SPA's `/changes` route). The SPA
    /// hides the sidebar entry when this is false, and the API prefix is not
    /// mounted at all, so a non-SPA client gets a 404 rather than a surface
    /// the SPA merely hides. Note that content touches are RECORDED either
    /// way — "off" means not exposed, not not collected. See
    /// `FeaturesConfig::enable_recent_changes`.
    pub recent_changes: bool,
    /// Photo-map ("Places") tab. See `FeaturesConfig::enable_places`.
    pub places: bool,
    /// Face detection + identity clustering ("People"). Biometric —
    /// OFF by default. See `FeaturesConfig::enable_faces`.
    pub faces: bool,
    /// Server-side video-thumbnail generation via ffmpeg. See
    /// `FeaturesConfig::enable_video_thumbnails`.
    pub video_thumbnails: bool,
    /// Admin-configured external filesystem mounts. See
    /// `FeaturesConfig::enable_external_mounts`.
    pub external_mounts: bool,
    /// WebDAV protocol surface (`/webdav/*`). When off the router is
    /// not mounted; the SPA admin dashboard reflects the state.
    /// See `FeaturesConfig::enable_webdav`.
    pub webdav: bool,
    /// CalDAV protocol surface (`/caldav/*` + well-known discovery).
    /// See `FeaturesConfig::enable_caldav`.
    pub caldav: bool,
    /// CardDAV protocol surface (`/carddav/*` + well-known discovery).
    /// See `FeaturesConfig::enable_carddav`.
    pub carddav: bool,
    /// Calendars browse surface — `/api/calendars` plus the SPA's
    /// `/calendars` page, whose nav entry is hidden when this is false.
    /// Deliberately separate from `caldav`: that is the sync protocol,
    /// this is the browse UI, and a deployment may want either without
    /// the other. See `FeaturesConfig::enable_calendars`.
    pub calendars: bool,
    /// Contacts browse surface — `/api/contacts` plus the SPA's
    /// `/contacts` page, whose nav entry is hidden when this is false.
    /// Deliberately separate from `carddav`: that is the sync protocol,
    /// this is the browse UI, and a deployment may want either without
    /// the other. See `FeaturesConfig::enable_contacts`.
    pub contacts: bool,
    /// NextCloud compatibility surface (`/index.php`, `/remote.php`,
    /// `/ocs/`, `/status.php`, NC login flow v2, NC trashbin). OFF by
    /// default — opt-in per deployment. See
    /// `FeaturesConfig::enable_nextcloud`.
    pub nextcloud: bool,
    /// Collaborative `.md` editing over the message-bus WebSocket
    /// (Yjs CRDT). When `false`, the FE hides the "New markdown"
    /// menu entry and falls back to the plain `.md` viewer when
    /// opening one. See `FeaturesConfig::enable_markdown_collab`.
    pub markdown_collab: bool,
    /// Shared-worker-backed message bus — one `/api/rt/ws`
    /// connection per BROWSER rather than per tab. Server-side wire
    /// shape is identical; the flag gates FE behaviour only.
    /// Default `true` (opt-out). See
    /// `FeaturesConfig::enable_shared_worker_bus` and
    /// `docs/plan/message-bus-via-shared-worker.md` for the rollout
    /// story and fallback matrix.
    pub shared_worker_bus: bool,
    /// Office documents open in the editor's read-only view and switch to
    /// editing on request, rather than straight into an editing session.
    /// Default `false`. See `WopiConfig::view_first`.
    pub wopi_view_first: bool,
    /// What the loaded IP→country database calls itself, or absent when no
    /// database is configured.
    ///
    /// Published for ATTRIBUTION, not for behaviour. DB-IP's CC BY 4.0
    /// obliges crediting them when their data is in use — and crediting
    /// them when the operator loaded MaxMind's would be a false statement,
    /// so the About dialog needs to know which it is. Absent means no data
    /// is in use and nothing is owed.
    ///
    /// Never branch on this value for anything else: the reader is
    /// deliberately vendor-neutral, and `docs/plan/ip-geolocation.md`
    /// § Nothing in the reader may be provider-specific is why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geoip_database: Option<String>,
}

/// `GET /api/config` — return the public server-configuration
/// snapshot. Unauthenticated. No cache header — values change on
/// server-restart / feature-toggle / status flip, and the endpoint
/// is called at most once per SPA boot per client. Adding a short
/// `Cache-Control` TTL later is safe if load ever becomes a concern.
#[utoipa::path(
    get,
    path = "/api/config",
    tag = "config",
    responses(
        (status = 200, description = "Public server configuration", body = ServerConfigDto),
    ),
    // Public — read by the SPA before login to learn which auth methods
    // and features this deployment enables (see the doc comment above).
)]
pub async fn get_config(State(state): State<Arc<AppState>>) -> Json<ServerConfigDto> {
    let f = &state.core.config.features;

    // `/api/config.auth.{password,magic_link,oidc}.enabled` mirrors
    // `OXICLOUD_AUTH_METHODS` membership DIRECTLY — operators own the
    // strategy end to end. Cross-rules that used to compose silently
    // here (OIDC-master-disables-magic-link, SMTP-missing-disables-
    // magic-link) moved to boot-time panics in `main.rs` for the
    // deployment-wide invariants, and to per-user eligibility checks
    // in `AuthApplicationService::user_eligible_for_method` for the
    // runtime enforcement. See docs/architecture/auth.md for the full
    // decision table. The upshot: what AUTH_METHODS says, /api/config
    // says — no silent mutation.
    let auth_app = state
        .auth_service
        .as_ref()
        .map(|s| s.auth_application_service.clone());
    let allowed = &state.core.config.auth.allowed_auth_methods;
    let password_login_enabled = allowed.contains(&crate::common::config::AuthMethod::Password);
    let magic_link_login_enabled = allowed.contains(&crate::common::config::AuthMethod::MagicLink);
    // Live provider state, not the boot allowlist: OIDC switched on in the
    // admin panel is served, so it must be offered too (#251).
    let oidc_method_enabled = auth_app.as_ref().is_some_and(|a| a.oidc_enabled());

    // First-run initialization probe; the FE login page gates the setup
    // wizard on it. Same rule `/api/setup` enforces.
    let initialized = state.is_system_initialized().await.unwrap_or_else(|e| {
        tracing::error!("setup status probe failed: {e}");
        // Fail closed: a read error is not proof that no admin exists.
        true
    });
    let require_verified_email = auth_app
        .as_ref()
        .map(|a| a.require_verified_email())
        .unwrap_or(false);
    let auto_redirect_to_oidc = auth_app
        .as_ref()
        .map(|a| a.auto_redirect_to_oidc())
        .unwrap_or(false);

    // OIDC provider list — a one-element array today (single-provider
    // reality), an empty one when OIDC isn't in AUTH_METHODS,
    // forward-compatible with the planned multi-provider work. Prefer
    // the DISCOVERY document's cached issuer over the operator-typed
    // `issuer_url` (same reasoning as the retired
    // `/api/auth/oidc/providers` handler had: discovery publishes the
    // canonical value, config only points at where discovery lives).
    // Cache-only lookup to keep this unauthenticated endpoint from
    // becoming a DoS amplifier against the IdP.
    //
    let oidc_providers: Vec<OidcProviderDto> =
        if oidc_method_enabled && let Some(auth_app) = auth_app.as_ref() {
            let config = auth_app.oidc_config();
            let provider_name = config
                .as_ref()
                .map(|c| c.provider_name.clone())
                .unwrap_or_default();
            let issuer = auth_app
                .oidc_service()
                .and_then(|svc| svc.cached_issuer())
                .or_else(|| config.map(|c| c.issuer_url))
                .unwrap_or_default();
            let authorize_endpoint = state.core.config.prefixed_path("/api/auth/oidc/authorize");
            vec![OidcProviderDto {
                issuer,
                provider_name,
                authorize_endpoint,
            }]
        } else {
            Vec::new()
        };

    Json(ServerConfigDto {
        version: env!("OXICLOUD_VERSION"),
        initialized,
        features: FeaturesDto {
            message_bus: f.enable_message_bus,
            trash: f.enable_trash,
            search: f.enable_search,
            sharing: f.enable_file_sharing,
            music: f.enable_music,
            photos: f.enable_photos,
            recent_changes: f.enable_recent_changes,
            places: f.enable_places,
            faces: f.enable_faces,
            video_thumbnails: f.enable_video_thumbnails,
            external_mounts: f.enable_external_mounts,
            webdav: f.enable_webdav,
            caldav: f.enable_caldav,
            carddav: f.enable_carddav,
            calendars: f.enable_calendars,
            contacts: f.enable_contacts,
            nextcloud: f.enable_nextcloud,
            markdown_collab: f.enable_markdown_collab,
            shared_worker_bus: f.enable_shared_worker_bus,
            wopi_view_first: state.core.config.wopi.view_first,
            // Named so the About dialog credits the vendor whose data is
            // ACTUALLY loaded, rather than the one we happen to document.
            geoip_database: state.ip_geolocation.as_ref().map(|g| g.database_type()),
        },
        auth: AuthDto {
            min_password_length: state.core.config.auth.min_password_length,
            // OpaqueConfig lives at `config.opaque`, not `config.auth.opaque`
            // — top-level sibling of `auth`. Grouping the mode under
            // `auth` on the wire is a UX choice for FE consumers who
            // expect all identity-related tunables side-by-side.
            opaque_mode: state.core.config.opaque.mode.as_str(),
            require_verified_email,
            registration: RegistrationDto {
                enabled: state
                    .registration_enabled
                    .load(std::sync::atomic::Ordering::Relaxed),
            },
            password: PasswordAuthDto {
                enabled: password_login_enabled,
            },
            magic_link: MagicLinkAuthDto {
                enabled: magic_link_login_enabled,
            },
            oidc: OidcAuthDto {
                enabled: oidc_method_enabled,
                auto_redirect: auto_redirect_to_oidc,
                providers: oidc_providers,
            },
            // Read from the live ceilings, not restated here: a second
            // copy of this list would be the drift the type exists to
            // prevent.
            credential_scopes: CredentialScopesDto::from_ceilings(),
        },
    })
}
