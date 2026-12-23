use crate::application::dtos::upload_preflight_dto::{MAX_PREFLIGHT_PATH_LEN, MAX_PREFLIGHT_PATHS};
use crate::application::ports::scope_ports::{Access, Condition, MinRole, Scope};
use crate::application::services::batch_operations::BatchOperationService;
use crate::application::services::scope_table::PolicyRegistry;
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, Policied, delete, get, patch, post, put};

/// The seven share-visitor-reachable GETs all carry this one condition.
/// Declared per VERB: three of their paths also serve a write, which no
/// visitor may reach.
const VISITOR: [Condition; 1] = [Condition::visitor_allowed()];

// ── Scope-axis declarations, one per AREA ────────────────────────────────
//
// Declared on the NEST, so one line covers a subtree and any route added
// to it later inherits rather than defaulting to `Undefined`. That
// inheritance is also why the nest is the right site rather than the
// route: `/api/version` and `/api/openapi.json` are not in the OpenAPI
// spec, so the generation check cannot see them — but the runtime gate
// still compiles a policy for them, and a prefix declaration is what
// stops that being unsatisfiable.
//
// `scope_by_verb` throughout: the access follows the method, so a GET
// under `/api/files` needs `files:ro` while a DELETE needs `files:rw`.
// The three places the verb lies declare their access explicitly — see
// the overrides further down, and § Access follows the VERB in the plan.

/// Anything that reads or writes stored bytes. Photos and playlists are
/// here too: they DISPLAY files rather than being areas of their own.
const FILES: [Condition; 1] = [Condition::scope_by_verb(Scope::Files)];
const CALENDAR: [Condition; 1] = [Condition::scope_by_verb(Scope::Calendar)];
const CONTACTS: [Condition; 1] = [Condition::scope_by_verb(Scope::Contacts)];
/// The biometric face index. Its own area because pixel analysis produces
/// data the file bytes do not contain.
const FACES: [Condition; 1] = [Condition::scope_by_verb(Scope::Faces)];
/// Grants to OTHER people — shares, drive members, playlist sharing, and
/// the recipient lookup that makes a share picker work.
const SHARING: [Condition; 1] = [Condition::scope_by_verb(Scope::Sharing)];
/// The caller's own profile and preferences.
const ACCOUNT: [Condition; 1] = [Condition::scope_by_verb(Scope::Account)];
/// No scope required, DECLARED — distinct from declaring nothing, which
/// leaves `ScopeReq::Undefined` and fails spec generation.
const SCOPELESS: [Condition; 1] = [Condition::scopeless()];
/// Public AND scopeless: the login and pre-auth flows, where no
/// credential exists yet to carry a scope.
const PUBLIC_SCOPELESS: [Condition; 2] = [Condition::public(), Condition::scopeless()];
use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Json as AxumJson, Response},
    routing::any,
};
use serde_json::json;
use std::sync::Arc;
use utoipa::OpenApi;

/// Body cap for every route that does not state its own. Extractors buffer
/// the whole body before the handler runs — on public routes before any
/// credential is checked — so this bounds what one request can allocate.
///
/// Handlers that stream a raw `Body` (WebDAV, NextCloud, WOPI and chunk PUTs)
/// are not covered by it and enforce their own limits.
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Multipart file uploads, which are streamed to storage and never buffered.
#[cfg(target_pointer_width = "64")]
const UPLOAD_BODY_LIMIT: usize = 10 * 1024 * 1024 * 1024;
#[cfg(target_pointer_width = "32")]
const UPLOAD_BODY_LIMIT: usize = 1024 * 1024 * 1024;

/// Delta chunk lists: ~85 bytes per chunk, and a 10 GB file in minimum-size
/// chunks at the service's 2x headroom is ~330k of them.
const DELTA_LIST_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// The preflight's own maximum: every path at full length, plus JSON quoting.
const PREFLIGHT_BODY_LIMIT: usize = MAX_PREFLIGHT_PATHS * (MAX_PREFLIGHT_PATH_LEN + 8);

/// Liveness probe — returns 200 if the process is running, no DB check.
async fn health() -> impl IntoResponse {
    (StatusCode::OK, AxumJson(json!({"status": "ok"})))
}

/// Readiness probe — returns 200 if the DB pool can serve queries, 503 otherwise.
async fn ready(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match &state.db_pool {
        Some(pool) => match sqlx::query("SELECT 1").execute(pool.as_ref()).await {
            Ok(_) => (
                StatusCode::OK,
                AxumJson(json!({"status": "ok", "db": "ok"})),
            ),
            Err(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                AxumJson(json!({"status": "error", "db": "error"})),
            ),
        },
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            AxumJson(json!({"status": "error", "db": "not configured"})),
        ),
    }
}

/// Returns the application version from Cargo.toml (compile-time constant)
async fn get_version() -> AxumJson<serde_json::Value> {
    AxumJson(json!({
        "name": "OxiCloud",
        "version": env!("OXICLOUD_VERSION")
    }))
}

/// Pre-serialized OpenAPI spec. `ApiDoc::openapi()` reconstructs the whole
/// 171 KiB paths/schemas tree and re-serializes it per request (2.8 ms /
/// 12 474 allocs); the spec is process-invariant, so serialize once and
/// hand back a `Bytes` refcount bump (~18 ns — benches/ROUND11.md).
static OPENAPI_BODY: std::sync::OnceLock<bytes::Bytes> = std::sync::OnceLock::new();

async fn get_openapi_spec() -> axum::response::Response {
    let body = OPENAPI_BODY.get_or_init(|| {
        bytes::Bytes::from(
            serde_json::to_vec(&super::ApiDoc::openapi()).expect("openapi spec serializes"),
        )
    });
    axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body.clone()))
        .expect("static openapi response")
}

use crate::interfaces::api::handlers::admin_handler;
use crate::interfaces::api::handlers::batch_handler::{self, BatchHandlerState};
// `chunked_upload_handler::*` are marked `#[deprecated]` (prefer
// `/api/files/delta/*`); the router still needs to reference them
// until clients migrate. See the `chunked_upload_router` block
// below for the local `#[allow(deprecated)]`.
#[allow(deprecated)]
use crate::interfaces::api::handlers::chunked_upload_handler::{
    cancel_upload, complete_upload, create_upload, get_upload_status, upload_chunk,
};
use crate::interfaces::api::handlers::delta_upload_handler::{
    delta_commit, delta_download_chunks, delta_file_manifest, delta_negotiate, delta_upload_chunks,
};
use crate::interfaces::api::handlers::file_handler::{
    create_file_by_hash, delete_file, download_file, get_file_metadata, get_thumbnail,
    list_files_query, move_file_simple, rename_file, replace_file_content,
    upload_file_with_thumbnails, upload_thumbnail,
};
use crate::interfaces::api::handlers::folder_handler::{
    create_folder, delete_folder_with_trash, download_folder_zip, get_folder, get_folder_ancestors,
    list_folder_resources, list_root_folders, move_folder, rename_folder, upload_preflight,
};
use crate::interfaces::api::handlers::i18n_handler::{
    get_locales, get_translations_by_locale, translate,
};
use crate::interfaces::api::handlers::search_handler::{search_resources, suggest_files};
use crate::interfaces::api::handlers::trash_handler;

/// Creates root-level health check routes — mounted directly at `/`, not under `/api/`.
/// (follow docker/kubernetes best practices)
///
/// - `GET /health` — liveness probe, no DB check, always 200 if process is up.
/// - `GET /ready`  — readiness probe, pings DB pool, returns 503 if unreachable.
pub fn create_health_routes(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", axum::routing::get(health))
        .route("/ready", axum::routing::get(ready))
        .with_state(app_state.clone())
}

/// Creates public API routes that should NOT require authentication.
/// Returns the router AND its declarations.
///
/// Every operation here is PUBLIC — reachable with no credential — and
/// says so with `.policy([Condition::public()])`. That is not decoration:
/// the default policy is an authenticated user, so without it the spec
/// claims a bearer these routes do not need, and `just openapi` reports
/// each one as a disagreement.
///
/// Declared per route rather than on the subtree, because this router is
/// nested at `/api` alongside the protected one — a prefix declaration
/// would cover both.
pub fn create_public_api_routes(app_state: &Arc<AppState>) -> GatedRouter<Arc<AppState>> {
    let share_service = app_state.share_service.clone();
    let i18n_service = Some(app_state.applications.i18n_service.clone());

    let mut router = GatedRouter::<Arc<AppState>>::new();

    // Public share access routes — no auth required
    if let Some(share_service) = share_service {
        use crate::interfaces::api::handlers::share_handler;

        use crate::interfaces::middleware::rate_limit::{RateLimiter, rate_limit_share_verify};

        // Share-password verification is budgeted from the login limits —
        // see `rate_limit_share_verify`. Built here rather than in `main.rs`
        // alongside the other three because this router is assembled here and
        // threading a limiter through `create_public_api_routes` would make
        // every caller of this function know about rate limiting.
        let rl = &app_state.core.config.auth.rate_limit;
        let verify_limiter = Arc::new(RateLimiter::new(
            rl.login_max_requests,
            rl.login_window_secs,
            100_000,
        ));

        let public_share_router = GatedRouter::new()
            .route(
                "/{token}",
                get(share_handler::access_shared_item).policy(PUBLIC_SCOPELESS),
            )
            .route(
                "/{token}/verify",
                // A rate limit is not a policy: the two coexist.
                post(share_handler::verify_shared_item_password)
                    .policy(PUBLIC_SCOPELESS)
                    .layer(axum::middleware::from_fn_with_state(
                        verify_limiter,
                        rate_limit_share_verify,
                    )),
            )
            .with_state(share_service);

        // `/s/{token}` and `/s/{token}/verify` are all that remain of the
        // public-share API. They are a LOGIN METHOD: they resolve the token,
        // enforce the password gate, and issue the `oxi_shares` ring cookie.
        // Everything a visitor does afterwards — browsing, thumbnails,
        // downloads, zips — goes through the ordinary `/api/folders/*` and
        // `/api/files/*` routes, authorized by the ReBAC grant the share
        // already owns.
        //
        // The six endpoints that used to live here (download, contents,
        // contents/{folder_id}, file/{file_id}, zip, zip/{folder_id}) were a
        // parallel implementation of that surface and are gone; see the
        // Phase 4 commit for what they were and why they could not stay.
        router = router.nest("/s", public_share_router.policy(SCOPELESS));
    }

    // i18n routes — no auth required (localization should be available before login)
    if let Some(i18n_service) = i18n_service {
        // One SUBTREE declaration rather than three identical per-route
        // ones. `.policy()` on a `GatedRouter` declares
        // `Site::RestPrefix("/")`, which `nest` rebases to `/api/i18n`.
        //
        // Sound here because every route in this router is a public GET.
        // Note what it costs: a prefix declaration covers every METHOD on
        // every path beneath it, so a write endpoint added here later
        // would inherit `PUBLIC` silently. Per-route declarations do not
        // have that property — see AGENTS.md § Declare the policy where
        // the route is.
        let i18n_router = GatedRouter::new()
            .policy(PUBLIC_SCOPELESS)
            .route("/locales", get(get_locales))
            .route("/translate", get(translate))
            .route("/locales/{locale_code}", get(get_translations_by_locale))
            .with_state(i18n_service);

        router = router.nest("/i18n", i18n_router);
    }

    // Version endpoint — public, no auth required
    router = router.route("/version", get(get_version).policy(PUBLIC_SCOPELESS));
    router = router.route(
        "/openapi.json",
        get(get_openapi_spec).policy(PUBLIC_SCOPELESS),
    );

    // Server-configuration discovery endpoint — public, unauthenticated.
    // Returns feature flags, version, and a snapshot of the server-status
    // header for one-shot boot hydration by the SPA. See
    // `handlers/config_handler.rs` for the DTO shape and rationale.
    router = router.route(
        "/config",
        get(crate::interfaces::api::handlers::config_handler::get_config)
            .policy(PUBLIC_SCOPELESS)
            .with_state(app_state.clone()),
    );

    router
}

/// The whole app's compiled policy declarations, keyed by operation.
///
/// Built from the SAME two functions the server builds its router from —
/// `ApiSubRouters::new` and `main_api_router` — so the table the spec is
/// marked from cannot differ from the table the gate enforces. It used to
/// re-declare `main.rs`'s prefixes by hand, and that drifted three times:
/// each time the generator marked nothing, because its registry was keyed
/// `/admin` where the server's was keyed `/api/admin`.
///
/// Undecorated on purpose. A layer cannot change a declaration —
/// `GatedRouter::layer` passes the registry through untouched — and the
/// generator has no rate limiters to decorate with.
pub fn app_policies(app_state: &Arc<AppState>) -> PolicyRegistry {
    let mut registry = main_api_router(ApiSubRouters::new(app_state))
        .into_policies()
        .rebased_under("/api");

    // Plus the operations with no route to declare against — the DAV
    // surfaces, whose one `any` handler covers a whole subtree.
    registry.absorb(crate::interfaces::api::policy_declarations::declarations());

    registry
}

/// Returns the router AND the policy declarations made against it.
///
/// Route, layer and policy are declared in ONE place — that is the point
/// of `.policy([...])` sitting on the nest or the handler rather than in a
/// central table. The declarations come back as a registry because a
/// `Router` cannot be asked what it holds, and the paths here are relative
/// to this router, so `main.rs` rebases them under `/api`.
pub fn create_api_routes(app_state: &Arc<AppState>) -> GatedRouter<Arc<AppState>> {
    // Extract services from the pre-built AppState
    let folder_service = app_state.applications.folder_service_concrete.clone();
    let file_retrieval_service = app_state.applications.file_retrieval_service.clone();
    let file_management_service = app_state.applications.file_management_service.clone();
    let trash_service = app_state.trash_service.clone();
    let search_service = app_state.applications.search_service.clone();
    let share_service = app_state.share_service.clone();
    let favorites_service = app_state.favorites_service.clone();
    let recent_service = app_state.recent_service.clone();
    let notification_service = app_state.notification_service.clone();
    // authorization is no longer extracted separately — the grants router now
    // uses app_state directly so handlers can access all services.

    // Initialize the batch operations service
    let mut batch_service_builder = BatchOperationService::default(
        file_retrieval_service.clone(),
        file_management_service.clone(),
        folder_service.clone(),
    );
    if let Some(ref ts) = trash_service {
        batch_service_builder = batch_service_builder.with_trash_service(ts.clone());
    }
    let batch_service = Arc::new(batch_service_builder);

    // Create state for the batch operations handler
    let batch_handler_state = BatchHandlerState {
        batch_service: batch_service.clone(),
    };

    // Basic folder listing (no caller-flag enrichment needed — flags
    // come from the per-row SQL EXISTS in the listing repo).
    let folders_basic_router = GatedRouter::new()
        .route("/", get(list_root_folders))
        // Reachable by a public-share VISITOR, per verb: the GET only.
        .route(
            "/{id}/resources",
            get(list_folder_resources).policy(VISITOR),
        )
        .with_state(folder_service.clone());

    // Single-item CRUD emits a FolderDto to the SPA and MUST carry
    // authoritative `is_favorite` / `is_shared` flags. The impls call
    // the `caller_flags` enrichment helper via
    // `state.favorites_service`, so the full `AppState` is required.
    let folders_crud_router = GatedRouter::new()
        .route("/", post(create_folder))
        .route("/{id}", get(get_folder).policy(VISITOR))
        // Ancestor chain for the shared breadcrumb component — one
        // round-trip vs the pre-2026-07-26 per-segment `getFolder` walk
        // on the /files client. Returns caller-visible parents (walk
        // stops at share/drive-membership boundary) + access_source.
        .route("/{id}/ancestors", get(get_folder_ancestors).policy(VISITOR))
        .route(
            "/{id}/upload-preflight",
            post(upload_preflight).layer(DefaultBodyLimit::max(PREFLIGHT_BODY_LIMIT)),
        )
        .route("/{id}/rename", put(rename_folder))
        .route("/{id}/move", put(move_folder))
        .with_state(app_state.clone());

    // Special route for ZIP download that requires AppState instead of just FolderService
    let folder_zip_router = GatedRouter::new()
        .route("/{id}/download", get(download_folder_zip).policy(VISITOR))
        .with_state(app_state.clone());

    // Create folder operations that use trash (requires full AppState)
    let folders_ops_router = GatedRouter::new().route("/{id}", delete(delete_folder_with_trash));

    // Merge the routers
    let folders_router = folders_basic_router
        .merge(folders_crud_router)
        .merge(folders_ops_router)
        .merge(folder_zip_router);

    // Create file routes for basic operations and trash-enabled delete
    let basic_file_router = GatedRouter::new()
        .route("/", get(list_files_query))
        .route(
            "/upload",
            post(upload_file_with_thumbnails).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route("/by-hash", post(create_file_by_hash))
        .route(
            "/delta/negotiate",
            post(delta_negotiate).layer(DefaultBodyLimit::max(DELTA_LIST_BODY_LIMIT)),
        )
        .route("/delta/chunks", put(delta_upload_chunks))
        .route(
            "/delta/commit",
            post(delta_commit).layer(DefaultBodyLimit::max(DELTA_LIST_BODY_LIMIT)),
        )
        .route(
            "/delta/download",
            post(delta_download_chunks).layer(DefaultBodyLimit::max(DELTA_LIST_BODY_LIMIT)),
        )
        .route("/{id}/manifest", get(delta_file_manifest))
        .route(
            "/{id}/content",
            put(replace_file_content).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        // Visitor-reachable, GET only — the DELETE on this same path
        // must NOT be, which is why the declaration names the verb.
        .route("/{id}", get(download_file).policy(VISITOR))
        // Split rather than chained (`get(..).put(..)`), so the GET can
        // be visitor-reachable while the PUT is not. Two `route()` calls
        // on one path with DIFFERENT verbs merge; axum panics only on a
        // duplicate SAME method.
        .route("/{id}/thumbnail/{size}", get(get_thumbnail).policy(VISITOR))
        .route("/{id}/thumbnail/{size}", put(upload_thumbnail))
        .route("/{id}/metadata", get(get_file_metadata).policy(VISITOR))
        .with_state(app_state.clone());

    // File operations with trash support
    let file_operations_router = GatedRouter::new()
        .route("/{id}", delete(delete_file))
        .route("/{id}/move", put(move_file_simple))
        .route("/{id}/rename", put(rename_file));

    // Merge the routers
    let mut files_router = basic_file_router.merge(file_operations_router);

    // `GET /api/files/recent-changes` — who changed what lately
    // (`docs/plan/recently-modified.md`).
    //
    // Mounted only when `enable_recent_changes` is on, so an operator who
    // declined the feature gets a 404 on the path rather than a surface the
    // SPA merely hides.
    //
    // `require_internal_user_layer` is a SCOPE question, not a grant: "may
    // this KIND of caller reach this surface at all", with no resource to
    // name, so it belongs here and not in a service. An external is a guest
    // invited to specific resources; a feed of colleagues' activity
    // aggregates more than that invitation implied, and they are already 403
    // on the system contacts listing and on every DAV surface.
    if app_state.core.config.features.enable_recent_changes {
        use crate::interfaces::api::handlers::recent_changes_handler;
        files_router = files_router.merge(
            GatedRouter::new()
                .route(
                    "/recent-changes",
                    // Internal users only: a feed of colleagues' activity
                    // aggregates more than a guest's invitation implied.
                    get(recent_changes_handler::list_recent_changes)
                        .policy([Condition::role(MinRole::Internal)]),
                )
                .with_state(app_state.clone()),
        );
    }

    // Create routes for batch operations
    let batch_router = GatedRouter::new()
        // File operations
        .route("/files/move", post(batch_handler::move_files_batch))
        .route("/files/copy", post(batch_handler::copy_files_batch))
        .route("/files/delete", post(batch_handler::delete_files_batch))
        .route(
            "/files/get",
            // A READ posted for its body: the id list does not fit a query
            // string. `scope_by_verb` would demand `files:rw` and lock a
            // read-only credential out of a read.
            post(batch_handler::get_files_batch)
                .policy([Condition::scope(Scope::Files, Access::ReadOnly)]),
        )
        // Folder operations
        .route("/folders/delete", post(batch_handler::delete_folders_batch))
        .route("/folders/create", post(batch_handler::create_folders_batch))
        .route(
            "/folders/get",
            post(batch_handler::get_folders_batch)
                .policy([Condition::scope(Scope::Files, Access::ReadOnly)]),
        )
        .route("/folders/copy", post(batch_handler::copy_folders_batch))
        .route("/folders/move", post(batch_handler::move_folders_batch))
        // Trash operations (soft delete)
        .route("/trash", post(batch_handler::trash_batch))
        // Download as ZIP
        .route(
            "/download",
            // A READ posted for its body — the id list does not fit a
            // query string. The GET twin below needs no override.
            post(batch_handler::download_batch_post)
                .policy([Condition::scope(Scope::Files, Access::ReadOnly)]),
        )
        // work arround for drag & drop (does not support POST requests)
        .route("/download", get(batch_handler::download_batch_querystring))
        .with_state(batch_handler_state);

    // Create search routes if the service is available
    let search_router = if search_service.is_some() {
        GatedRouter::new()
            // Simple search with query parameters
            // Cursor-paginated search with the `/*/resources` envelope
            // (items + next_cursor + meta). `POST /search/advanced` was
            // deleted alongside this normalization — every field it
            // accepted fits fine as a query param, and it shared 100%
            // of the service call with GET (no fast-vs-deep semantics).
            .route("/", get(search_resources))
            // Lightweight autocomplete suggestions
            .route("/suggest", get(suggest_files))
            // `DELETE /api/search/cache` used to live here as a per-user-
            // reachable endpoint. It's an operator-only debug lever
            // (moka `invalidate_all()` — nukes every tenant), so it
            // moved to `/api/admin/search/cache` where the URL declares
            // intent. AuthZ audit #14 (2026-07-16).
            .with_state(app_state.clone())
    } else {
        GatedRouter::new()
    };

    // Direct handler implementations for sharing, without depending on ShareHandler

    // Create routes for shared resources management (requires auth)
    let share_router = if let Some(share_service) = share_service.clone() {
        use crate::interfaces::api::handlers::share_handler;

        GatedRouter::new()
            .route("/", post(share_handler::create_shared_link))
            .route("/", get(share_handler::get_user_shares))
            .route("/{id}", get(share_handler::get_shared_link))
            .route("/{id}", put(share_handler::update_shared_link))
            .route("/{id}", delete(share_handler::delete_shared_link))
            .with_state(share_service.clone())
    } else {
        GatedRouter::new()
    };

    // Create routes for ReBAC grants (/api/grants).
    // State is Arc<AppState> so that the new list_shared_with_me handler can
    // access file/folder services. Existing handlers still extract
    // State<Arc<PgAclEngine>> via the FromRef impl in di.rs.
    let grants_router = {
        use crate::interfaces::api::handlers::grant_handler;
        GatedRouter::new()
            .route("/", post(grant_handler::create_grant))
            .route("/", get(grant_handler::list_on_resource))
            .route("/{id}", delete(grant_handler::revoke_grant))
            .route("/{id}/notify", post(grant_handler::notify_grant_recipient))
            .route("/role", put(grant_handler::set_role))
            .route("/incoming", get(grant_handler::list_incoming))
            .route(
                "/incoming/resources",
                get(grant_handler::list_shared_with_me),
            )
            .route("/outgoing", get(grant_handler::list_outgoing))
            .route("/outgoing/resources", get(grant_handler::list_my_shares))
            .with_state(app_state.clone())
    };

    // Create a router without the i18n routes
    // Create routes for favorites if the service is available
    let favorites_router = if let Some(favorites_service) = favorites_service.clone() {
        use crate::interfaces::api::handlers::favorites_handler::{self, list_favorites_resources};

        GatedRouter::new()
            .route("/resources", get(list_favorites_resources))
            .route("/batch", post(favorites_handler::batch_add_favorites))
            .route(
                "/{item_type}/{item_id}",
                post(favorites_handler::add_favorite),
            )
            .route(
                "/{item_type}/{item_id}",
                delete(favorites_handler::remove_favorite),
            )
            .with_state(favorites_service.clone())
    } else {
        GatedRouter::new()
    };

    // Create routes for recent items if the service is available
    let recent_router = if let Some(recent_service) = recent_service.clone() {
        use crate::interfaces::api::handlers::recent_handler;

        GatedRouter::new()
            .route("/resources", get(recent_handler::list_recent_resources))
            .route(
                "/{item_type}/{item_id}",
                post(recent_handler::record_item_access),
            )
            .route(
                "/{item_type}/{item_id}",
                delete(recent_handler::remove_from_recent),
            )
            .route("/clear", delete(recent_handler::clear_recent_items))
            .with_state(recent_service.clone())
    } else {
        GatedRouter::new()
    };

    // Notifications bell (Slice E). Mounted only when the service is
    // wired (i.e. auth is enabled — bell requires a caller). Non-
    // registration path: with the flag off, the routes 404 instead of
    // 5xx-ing on a NULL service — matches the OXICLOUD_MESSAGEBUS_ENABLE
    // approach for `/api/rt/*` and `OXICLOUD_ENABLE_EXTERNAL_MOUNTS`
    // for admin mounts.
    let notifications_router = if let Some(ref svc) = notification_service {
        use crate::interfaces::api::handlers::notifications_handler;
        GatedRouter::new()
            .route("/", get(notifications_handler::list_notifications))
            .route("/unread", get(notifications_handler::unread_count))
            .route("/read-all", post(notifications_handler::mark_all_read))
            .route("/{id}/read", post(notifications_handler::mark_read))
            .route("/{id}", delete(notifications_handler::delete_notification))
            .with_state(svc.clone())
    } else {
        GatedRouter::new()
    };

    // Create routes for chunked uploads (large files >10MB).
    // All five handlers are free functions — see chunked_upload_handler.rs for why
    // #[utoipa::path] cannot be applied to ChunkedUploadHandler impl methods directly.
    //
    // Each handler carries `#[deprecated]` so utoipa marks the OpenAPI paths
    // deprecated (Swagger UI shows the strikethrough + banner) and existing
    // callers get a compile-time nudge to migrate to `/api/files/delta/*`.
    // The route registration itself has to keep referencing them until the
    // clients migrate off, so we suppress the local `deprecated` lint here.
    #[allow(deprecated)]
    let chunked_upload_router = GatedRouter::new()
        .route("/", post(create_upload))
        .route("/{upload_id}", axum::routing::patch(upload_chunk))
        .route("/{upload_id}", axum::routing::head(get_upload_status))
        .route("/{upload_id}/complete", post(complete_upload))
        .route("/{upload_id}", delete(cancel_upload))
        .with_state(app_state.clone());

    // Create routes for deduplication endpoints.
    // All handlers are free functions — see dedup_handler.rs for why
    // #[utoipa::path] cannot be applied to DedupHandler impl methods directly.
    use super::handlers::dedup_handler::{check_hash, check_hashes_batch, get_blob};
    let dedup_router = GatedRouter::new()
        .route("/check/{hash}", get(check_hash))
        .route(
            "/check-batch",
            // Asks which hashes the server already has — a read, posted
            // because the hash list is a body.
            post(check_hashes_batch).policy([Condition::scope(Scope::Files, Access::ReadOnly)]),
        )
        .route("/blob/{hash}", get(get_blob))
        // NOTE: `remove_reference` is intentionally NOT exposed as a
        // public endpoint — ref_count management is an internal concern
        // handled automatically when files are deleted via the file API.
        //
        // `/stats` and `/recalculate` moved to `/api/admin/dedup/*`
        // (AuthZ audit #24/#25, 2026-07-17) so the middleware admin
        // gate covers them by construction. The `/check/{hash}` URL is
        // split — the user-scoped shape stays here (no `ref_count`,
        // 404 on no visible reference); the admin shape with the
        // global `ref_count` lives at `/api/admin/dedup/check/{hash}`.
        // See §9b of `docs/plan/photos-resources-migration.md`.
        .with_state(app_state.clone());

    let mut router = GatedRouter::<Arc<AppState>>::new()
        .nest("/folders", folders_router.policy(FILES))
        .nest("/files", files_router.policy(FILES))
        .nest("/uploads", chunked_upload_router.policy(FILES))
        .nest("/dedup", dedup_router.policy(FILES))
        .nest("/batch", batch_router.policy(FILES))
        .nest("/search", search_router.policy(SCOPELESS))
        .nest("/shares", share_router.policy(SHARING))
        .nest("/grants", grants_router.policy(SHARING))
        .nest("/favorites", favorites_router.policy(FILES))
        .nest("/recent", recent_router.policy(FILES))
        .nest("/notifications", notifications_router.policy(ACCOUNT));

    // Photos timeline endpoint — lists all image/video files sorted by capture date.
    // Top-level gate on `features.enable_photos`: when the operator sets
    // `OXICLOUD_ENABLE_PHOTOS=false` the whole `/api/photos` prefix stays
    // unmounted (same shape as the search gate), so non-SPA clients also
    // see a 404 rather than a surface the SPA merely hides. The inner
    // `places_service.is_some()` gate on `/geo` keeps the finer-grained
    // sub-feature control exactly as before.
    if app_state.core.config.features.enable_photos {
        use crate::interfaces::api::handlers::photos_handler;

        let mut photos_router =
            GatedRouter::new().route("/resources", get(photos_handler::list_photos_resources));
        if app_state.places_service.is_some() {
            photos_router = photos_router.route("/geo", get(photos_handler::list_photos_geo));
        }
        let photos_router = photos_router.with_state(app_state.clone());

        router = router.nest("/photos", photos_router.policy(FILES));
    }

    // Drives — every drive the caller can read. D0 ships the read-only
    // listing; D2 adds the membership API; D3 the create-shared-drive flow.
    {
        use crate::interfaces::api::handlers::drive_handler;

        let drives_router = GatedRouter::new()
            .route("/", get(drive_handler::list_drives))
            .route("/", post(drive_handler::create_drive))
            .route("/{id}", axum::routing::delete(drive_handler::delete_drive))
            .route(
                "/{id}/policies",
                patch(drive_handler::update_drive_policies),
            )
            .route("/{id}/quota", patch(drive_handler::update_drive_quota))
            .route(
                "/{id}/members",
                // Drive membership is a GRANT to another user, so `sharing`
                // rather than the `files` of its parent prefix — the split is
                // by OPERATION, not by collection.
                get(drive_handler::list_drive_members)
                    .policy([Condition::scope_by_verb(Scope::Sharing)]),
            )
            .route(
                "/{id}/members",
                post(drive_handler::add_drive_member)
                    .policy([Condition::scope_by_verb(Scope::Sharing)]),
            )
            .route(
                "/{id}/members/{kind}/{sid}",
                patch(drive_handler::update_drive_member),
            )
            .route(
                "/{id}/members/{kind}/{sid}",
                delete(drive_handler::remove_drive_member),
            )
            .with_state(app_state.clone());

        router = router.nest("/drives", drives_router.policy(FILES));
    }

    // People (faces) routes — mounted only when OXICLOUD_ENABLE_FACES is on.
    if app_state.people_service.is_some() {
        use crate::interfaces::api::handlers::people_handler;

        let people_router = GatedRouter::new()
            .route("/", get(people_handler::list_people))
            .route("/merge", post(people_handler::merge_people))
            .route("/recluster", post(people_handler::recluster))
            .route("/data", delete(people_handler::delete_all))
            .route("/faces/{file_id}", get(people_handler::faces_for_file))
            .route("/{id}", patch(people_handler::rename_person))
            .route("/{id}/photos", get(people_handler::person_photos))
            .with_state(app_state.clone());

        router = router.nest("/people", people_router.policy(FACES));
    }

    // Re-enable trash routes to make the trash view work
    if let Some(_trash_service_ref) = trash_service.clone() {
        tracing::info!("Setting up trash routes for trash view");

        let trash_router = GatedRouter::new()
            // Literal paths first — order matters for axum overlap handling
            // when a wildcard like /{id} could otherwise capture them.
            .route("/resources", get(trash_handler::get_trash_resources))
            .route("/empty", delete(trash_handler::empty_trash))
            // Per-drive empty (D2b stage 4 / per-drive UX). Scoped
            // empty of one drive's trash; refused 404 when the caller
            // lacks Delete on the named drive.
            .route(
                "/drive/{drive_id}",
                delete(trash_handler::empty_trash_for_drive),
            )
            .route("/files/{id}", delete(trash_handler::move_file_to_trash))
            .route("/folders/{id}", delete(trash_handler::move_folder_to_trash))
            .route("/{id}/restore", post(trash_handler::restore_from_trash))
            .route("/{id}", delete(trash_handler::delete_permanently))
            .with_state(app_state.clone());

        router = router.nest("/trash", trash_router.policy(FILES));
    } else {
        tracing::warn!("Trash service not available - trash view will not work");
    }

    // Music/Playlist routes
    if let Some(ref music_svc) = app_state.music_service {
        use crate::interfaces::api::handlers::music_handler;

        // Creating a playlist is internal-only, and ONLY the create
        // route is gated. Everything else in this nest stays reachable
        // for externals: a playlist can be shared with a guest
        // (`POST /{id}/share`), and the per-resource handlers already
        // demand a grant via `require_playlist_perm`. Blocking the whole
        // nest would take shared-playlist access away from exactly the
        // principal kind grants exist for.
        //
        // Why a layer here instead of a check in `create_playlist`:
        // `MusicService::create_playlist` has no pre-write gate (it
        // seeds the caller an Owner grant and returns), and the service
        // holds no handle that can resolve a user, so the router is
        // where this costs nothing. A service-layer gate is the better
        // home the day `MusicService` grows a user port.
        let music_router = GatedRouter::new()
            // Creating a playlist is internal-only: the service seeds the
            // caller an Owner grant and has no user port to gate on. The
            // LIST on this same path stays open, which is why the
            // declaration names the verb — and why `POST /` no longer
            // needs a router of its own just to carry a layer.
            .route(
                "/",
                post(music_handler::create_playlist).policy([Condition::role(MinRole::Internal)]),
            )
            .route("/", get(music_handler::list_playlists))
            .route("/{playlist_id}", get(music_handler::get_playlist))
            .route("/{playlist_id}", put(music_handler::update_playlist))
            .route(
                "/{playlist_id}",
                axum::routing::delete(music_handler::delete_playlist),
            )
            .route(
                "/{playlist_id}/tracks",
                get(music_handler::list_playlist_tracks),
            )
            .route("/{playlist_id}/tracks", post(music_handler::add_tracks))
            .route(
                "/{playlist_id}/tracks/{file_id}",
                axum::routing::delete(music_handler::remove_track),
            )
            .route("/{playlist_id}/reorder", put(music_handler::reorder_tracks))
            .route(
                "/{playlist_id}/share",
                // Sharing a playlist creates a GRANT to another user, so
                // `sharing` rather than the `files` of its prefix. Ed plans
                // album sharing too; it follows the same rule.
                post(music_handler::share_playlist)
                    .policy([Condition::scope_by_verb(Scope::Sharing)]),
            )
            .route(
                "/{playlist_id}/share/{user_id}",
                delete(music_handler::remove_share)
                    .policy([Condition::scope_by_verb(Scope::Sharing)]),
            )
            .route(
                "/{playlist_id}/shares",
                get(music_handler::get_playlist_shares)
                    .policy([Condition::scope_by_verb(Scope::Sharing)]),
            )
            .route(
                "/audio-metadata/{file_id}",
                get(music_handler::get_audio_metadata),
            )
            .with_state(music_svc.clone());

        router = router.nest("/playlists", music_router.policy(FILES));
        tracing::info!("Music routes initialized");
    }

    // REST browse API for CardDAV contacts, groups, and OxiCloud users.
    // Write operations and protocol sync remain on the /carddav endpoint.
    //
    // Gated on `features.enable_contacts` the same way `/api/photos` is
    // gated on `enable_photos`: with the flag off the whole `/api/contacts`
    // prefix stays unmounted, so a non-SPA client gets a 404 rather than a
    // surface the SPA merely hides. The flag is NOT `enable_carddav` —
    // that governs the sync protocol, this governs the browse UI, and
    // either can be wanted without the other.
    if app_state.core.config.features.enable_contacts
        && let Some(contact_service) = app_state.contact_use_case.clone()
    {
        use crate::interfaces::api::handlers::contacts_handler::{self, ContactsApiState};

        let auth_svc = app_state
            .auth_service
            .as_ref()
            .map(|s| s.auth_application_service.clone());

        let contacts_state = ContactsApiState {
            contact_service,
            auth_service: auth_svc,
            expose_system_users: app_state.core.config.features.expose_system_users,
        };

        // Creating an address book is internal-only — same reasoning as
        // the playlist create above, and the same narrow scope. The
        // CardDAV door to this service method (`MKCOL`) has been gated
        // all along by `require_internal_user_layer` on `/carddav`; REST
        // reached the identical `ContactService::create_address_book`
        // with no gate at all, which is the inconsistency this closes.
        //
        // Reads and in-book writes stay open: an address book can be
        // shared, `create_contact` / `create_group` already demand
        // `Permission::Create` on the book, and `list_address_books`
        // deliberately handles an external caller (it hides the system
        // "OxiCloud Users" book from them). Gating the nest would make
        // that branch dead code and cut guests off from books shared
        // with them.
        let contacts_router = GatedRouter::new()
            // Creating an address book is internal-only. LISTING stays
            // open: `list_address_books` deliberately handles an external
            // caller, hiding the system "OxiCloud Users" book from them,
            // and gating the path would make that branch dead code and
            // cut guests off from books shared with them.
            .route(
                "/",
                post(contacts_handler::create_address_book)
                    .policy([Condition::role(MinRole::Internal)]),
            )
            .route("/", get(contacts_handler::list_address_books))
            .route("/{book_id}", put(contacts_handler::update_address_book))
            .route("/{book_id}", delete(contacts_handler::delete_address_book))
            .route("/{book_id}/contacts", get(contacts_handler::list_contacts))
            .route(
                "/{book_id}/contacts",
                post(contacts_handler::create_contact),
            )
            .route(
                "/{book_id}/contacts/{contact_id}",
                get(contacts_handler::get_contact),
            )
            .route(
                "/{book_id}/contacts/{contact_id}",
                put(contacts_handler::update_contact),
            )
            .route(
                "/{book_id}/contacts/{contact_id}",
                delete(contacts_handler::delete_contact),
            )
            .route("/{book_id}/groups", get(contacts_handler::list_groups))
            .route("/{book_id}/groups", post(contacts_handler::create_group))
            .route(
                "/{book_id}/groups/{group_id}",
                get(contacts_handler::get_group),
            )
            .route(
                "/{book_id}/groups/{group_id}",
                put(contacts_handler::update_group),
            )
            .route(
                "/{book_id}/groups/{group_id}",
                delete(contacts_handler::delete_group),
            )
            .route(
                "/{book_id}/groups/{group_id}/contacts",
                get(contacts_handler::list_contacts_in_group),
            )
            .route(
                "/{book_id}/groups/{group_id}/contacts",
                post(contacts_handler::add_contact_to_group),
            )
            .route(
                "/{book_id}/groups/{group_id}/contacts/{contact_id}",
                delete(contacts_handler::remove_contact_from_group),
            )
            .with_state(contacts_state);

        router = router.nest("/address-books", contacts_router.policy(CONTACTS));
        tracing::info!("Contacts REST API routes initialized");
    }

    // JSON calendar API for the SPA. CalDAV stays the sync surface at
    // /caldav; this is the same CalendarService behind JWT auth so the
    // frontend does not have to parse XML and iCalendar in the browser.
    //
    // Gated on `features.enable_calendars` the same way `/api/contacts`
    // is gated on `enable_contacts`: with the flag off the whole
    // `/api/calendars` prefix stays unmounted, so a non-SPA client gets
    // a 404 rather than a surface the SPA merely hides. The flag is NOT
    // `enable_caldav` — that governs the sync protocol, this governs
    // the browse UI, and either can be wanted without the other.
    if app_state.core.config.features.enable_calendars
        && let Some(calendar_service) = app_state.calendar_use_case.clone()
    {
        use crate::interfaces::api::handlers::calendar_handler::{self, CalendarApiState};

        let calendar_router = GatedRouter::new()
            .route("/", get(calendar_handler::list_calendars))
            // Internal-only, like the address-book create above; the CalDAV
            // door to the same service method is gated by its area policy.
            // Listing stays open: a calendar can be shared with a guest.
            .route(
                "/",
                post(calendar_handler::create_calendar)
                    .policy([Condition::role(MinRole::Internal)]),
            )
            .route("/{calendar_id}", put(calendar_handler::update_calendar))
            .route("/{calendar_id}", delete(calendar_handler::delete_calendar))
            .route("/{calendar_id}/events", get(calendar_handler::list_events))
            .route(
                "/{calendar_id}/events",
                post(calendar_handler::create_event),
            )
            .route(
                "/{calendar_id}/events/{event_id}",
                put(calendar_handler::update_event),
            )
            .route(
                "/{calendar_id}/events/{event_id}",
                delete(calendar_handler::delete_event),
            )
            .with_state(CalendarApiState { calendar_service });

        router = router.nest("/calendars", calendar_router.policy(CALENDAR));
        tracing::info!("Calendar REST API routes initialized");
    }

    // NOTE: WebDAV routes are mounted at top-level (/webdav) in main.rs
    // for client compatibility, NOT under /api.

    // NOTE: CalDAV and CardDAV routes are mounted at top-level (/caldav, /carddav)
    // in main.rs for protocol compliance, NOT under /api.

    // Admin settings routes — the whole subtree is admin-only by
    // construction, declared once on the nest. Any route added to
    // `admin_handler::admin_routes()` inherits it, so an implementor
    // cannot forget a gate and silently expose a non-admin surface.
    //
    // The `require_admin` layer that used to sit here is GONE (PR 1 step
    // 4-xi): the declaration below is the gate, and the policy gate
    // evaluates it — applied once in `main.rs` to the whole protected
    // subtree, which `route_layer` carries into this nest.
    //
    // `/api/admin/transfer-ownership` tightens to Owner, which
    // `require_admin` could not express at all; that refusal lives in the
    // service until `admin_routes()` can declare per verb.
    let admin_router = admin_handler::admin_routes(app_state).with_state(app_state.clone());
    router = router.nest(
        "/admin",
        // Both axes in one slice: a repeated AXIS is the boot error, two
        // different axes are the normal case.
        //
        // The scope matters independently of the role. `MinRole::Admin`
        // reads the USER row, so an admin's app password carries the admin
        // role — without `Scope::Admin`, a credential created for DAVx⁵
        // could administer the instance, and no ceiling would stop it.
        admin_router.policy([
            Condition::role(MinRole::Admin),
            Condition::scope_by_verb(Scope::Admin),
        ]),
    );

    // ReBAC subject-group management. All mutating routes are admin-gated;
    // /api/groups/search is authenticated-only so the share dialog can list
    // groups as recipients.
    let group_router =
        crate::interfaces::api::handlers::subject_group_handler::subject_group_routes()
            .with_state(app_state.clone());
    router = router.nest(
        "/groups",
        // NO prefix declaration, deliberately. This subtree is MIXED:
        // the group CRUD is the `admin` control surface, but
        // `/api/groups/search` is recipient lookup for the share picker,
        // which an ordinary user does. Because a leaf APPENDS and can
        // never shed what a prefix imposed, declaring `admin` here would
        // make the share picker require admin scope — it did, and the
        // spec showed `search` as `["admin:ro","sharing:ro"]`.
        //
        // A mixed subtree declares per route. See
        // `docs/architecture/authorization-axes.md` § Scope APPENDS.
        group_router,
    );

    // Per-user profile lookup `/api/users/{id}` — authenticated only,
    // throttled by a per-caller limiter inside the handler. External
    // callers are 403'd in the service layer.
    let users_router = crate::interfaces::api::handlers::users_handler::user_routes()
        .with_state(app_state.clone());
    router = router.nest("/users", users_router.policy(SHARING));

    // Message bus — ticket issuance (`POST /api/rt/ticket`). Stays in
    // the protected router (auth + DPoP), so the caller proves session
    // + DPoP-key possession before a ticket is minted. See
    // `handlers/rt_ticket_handler.rs` and `docs/architecture/message-bus-and-notifications.md § F`.
    //
    // Gated by `enable_message_bus`: when disabled, the route is NOT
    // registered — Axum returns 404 (no 5xx alerts, no ambiguous 403).
    // The paired WS route in `main.rs` uses the same guard.
    if app_state.core.config.features.enable_message_bus {
        router = router.route(
            "/rt/ticket",
            // SCOPELESS, declared explicitly. Minting a ticket is not
            // itself an access to anything: the ticket carries the
            // caller's OWN scope set, and the socket it opens is bounded
            // by that set topic by topic. Requiring an area here would
            // mean a narrow credential could not open a socket at all,
            // rather than opening one that can reach less.
            //
            // It was undeclared until this landed, which made it
            // `ScopeReq::Undefined` — permissive today only because
            // `Undefined` and `None` still behave alike at runtime, and
            // invisible to the generation check because this route is
            // feature-gated out of the OpenAPI spec. Exactly the blind
            // spot `authz.scope_undeclared` exists to shout about.
            post(crate::interfaces::api::handlers::rt_ticket_handler::issue_rt_ticket)
                .with_state(app_state.clone())
                .policy([Condition::scopeless()]),
        );
    }

    // The WS upgrade (`GET /api/rt/ws`) is registered OUTSIDE the
    // protected-api middleware stack — a browser cannot attach a
    // `DPoP:` header to `new WebSocket()`, so the standard stack
    // 401s on every DPoP-bound session. See the `rt_ws` module doc
    // for the self-auth logic (ticket subprotocol or bearer token).
    // Registration happens in `main.rs` where the outer router owns
    // the middleware layering.

    // Authenticated runtime server-status snapshot. Shape = full
    // HeaderPayload (same as the X-Server-Status response header on
    // every authenticated response). Carries migration / rotation /
    // holder — the fields `/api/config.server_status` deliberately
    // omits because they'd leak infrastructure topology
    // (`migration.target` is a backend name, `holder.display` is an
    // operator-authored label) to anonymous callers. See
    // `handlers/server_status_handler.rs`.
    router = router.route(
        "/status",
        // Scopeless: an operational probe reports on the SERVER, not on
        // any data area of the caller's, so there is nothing for a scope
        // to withhold. Authenticated, though — § Deliberately scopeless
        // distinguishes "needs no area" from "needs no credential".
        get(crate::interfaces::api::handlers::server_status_handler::get_server_status)
            .policy(SCOPELESS)
            .with_state(app_state.clone()),
    );

    // Collector for any unknown `/api/*` path. Without this, an
    // unmatched API URL falls through Axum's matcher to the
    // ServeDir fallback and is logged under `http::web` — wrong
    // surface for operator triage. Adding the catch-all here
    // anchors the 404 on whichever access-log layer the parent
    // mount applies (i.e. `http::api`).
    //
    // The bare `/api/auth/*`, `/api/wopi/*`, and other more-
    // specific nests are registered at higher specificity and
    // still win over this catch-all — Axum's matcher prefers
    // them on every overlapping request.
    router = router.route("/{*rest}", any(api_not_found));

    // Server-status header. Stamps `X-Server-Status` on every
    // response so the frontend's fetch wrapper can update a
    // reactive store — banner shows/hides without polling.
    // Sub-nanosecond on the hot path (single atomic load), a few
    // µs on the cold path (only during a running migration). See
    // `middleware::server_status`.
    // No per-router layers beyond that: the global `TraceLayer` + request-id
    // stack in `main.rs` wraps the whole app (this `/api` router is nested
    // into it), so a second `TraceLayer` here just double-wrapped every
    // `/api` request in a redundant span + response-future poll
    // (benches/ROUND13.md §H1). Compression is likewise the global layer's
    // job — re-applying it here (no predicate) would compress media
    // downloads, burning CPU for ~0 gain and stripping `Content-Length`.
    router.layer(axum::middleware::from_fn_with_state(
        app_state.clone(),
        crate::interfaces::middleware::server_status::server_status_middleware,
    ))
}

/// Catch-all 404 for unknown `/api/*` paths. Pure log-anchoring
/// shim — see the comment in `create_api_routes`.
async fn api_not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap()
}

/// Every sub-router that lives under `/api`, straight from its
/// constructor and before any middleware.
///
/// It exists so the PREFIXES have exactly one home (`main_api_router`)
/// and the CONSTRUCTORS have exactly one home (here). Three separate
/// bugs came from a second place assembling the registry: the server and
/// the spec generator then saw different tables, and the generator marked
/// nothing. Both now call the same two functions, so they cannot drift —
/// the duplication is not policed, it is gone.
///
/// `main.rs` decorates these fields with the middleware stacks whose
/// construction needs things only it has — the per-route rate limiters,
/// and config. The spec generator decorates nothing, which is sound
/// because a layer cannot change a DECLARATION: `.layer()` on a
/// `GatedRouter` passes the registry through untouched.
pub struct ApiSubRouters {
    pub login: GatedRouter<Arc<AppState>>,
    pub register: GatedRouter<Arc<AppState>>,
    pub refresh: GatedRouter<Arc<AppState>>,
    pub auth_public: GatedRouter<Arc<AppState>>,
    pub auth_protected: GatedRouter<Arc<AppState>>,
    pub app_passwords: GatedRouter<Arc<AppState>>,
    pub opaque_register: GatedRouter<Arc<AppState>>,
    pub opaque_login: GatedRouter<Arc<AppState>>,
    pub opaque_params: GatedRouter<Arc<AppState>>,
    pub setup: GatedRouter<Arc<AppState>>,
    pub device_public: GatedRouter<Arc<AppState>>,
    pub device_protected: GatedRouter<Arc<AppState>>,
    pub public: GatedRouter<Arc<AppState>>,
    pub protected: GatedRouter<Arc<AppState>>,
}

impl ApiSubRouters {
    /// Undecorated — no middleware, as the spec generator wants them.
    pub fn new(app_state: &Arc<AppState>) -> Self {
        use crate::interfaces::api::handlers::{
            app_password_handler, auth_handler, device_auth_handler, opaque_auth_handler,
        };
        Self {
            login: auth_handler::login_route(),
            register: auth_handler::register_route(),
            refresh: auth_handler::refresh_route(),
            auth_public: auth_handler::auth_public_routes(),
            auth_protected: auth_handler::auth_protected_routes(),
            app_passwords: app_password_handler::app_password_routes(),
            opaque_register: opaque_auth_handler::opaque_register_routes(),
            opaque_login: opaque_auth_handler::opaque_login_routes(),
            opaque_params: opaque_auth_handler::opaque_params_routes(),
            setup: auth_handler::setup_route(),
            device_public: device_auth_handler::device_auth_public_routes(),
            device_protected: device_auth_handler::device_auth_protected_routes(),
            public: create_public_api_routes(app_state),
            protected: create_api_routes(app_state),
        }
    }
}

/// **The one place every `/api` path is written.** Paths are RELATIVE —
/// the caller mounts the result at `/api`, and `rebased_under("/api")`
/// shifts the declarations to match.
///
/// Nothing may nest a `/api/…` router anywhere else. A second mount point
/// is how the registry and the router drift apart: the server would gate
/// a path the generator never saw, which is a silent hole in the spec and
/// — before the type guard — could be a silent hole in the gate.
pub fn main_api_router(subs: ApiSubRouters) -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        // Rate-limited auth endpoints, then the rest of `/api/auth`.
        // Several routers nest at the SAME prefix on purpose: axum merges
        // nests that share a path, and keeping them separate is what lets
        // each carry its own middleware stack.
        .nest("/auth", subs.login)
        .nest("/auth", subs.register)
        .nest("/auth", subs.refresh)
        .nest("/auth", subs.auth_public)
        .nest("/auth", subs.auth_protected)
        .nest("/auth", subs.app_passwords)
        // OPAQUE aPAKE — three mounts because the register half needs a
        // session and the login half must not.
        .nest("/auth/opaque/register", subs.opaque_register)
        .nest("/auth/opaque/login", subs.opaque_login)
        .nest("/auth/opaque", subs.opaque_params)
        // Device Authorization Grant (RFC 8628): `authorize`/`token` are
        // public by design, `verify`/`devices` need the session.
        .nest("/auth/device", subs.device_public)
        .nest("/auth/device", subs.device_protected)
        // Mounted AT `/api`, so merged rather than nested.
        .merge(subs.setup)
        .merge(subs.public)
        .merge(subs.protected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::dtos::user_dto::CurrentCaller;
    use crate::application::ports::scope_ports::{Op, ScopeSet};
    use crate::common::di::{AppServiceFactory, Bootstrap};
    use crate::domain::entities::user::{CallerKind, UserRole};
    use crate::interfaces::middleware::policy::{gate, policy_gate_layer};
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::middleware::{Next, from_fn, from_fn_with_state};
    use tower::ServiceExt;

    /// The real service graph on a pool that cannot connect, as
    /// `generate-openapi` builds it.
    async fn app_state(base_path: &str) -> Arc<AppState> {
        let mut config = crate::common::config::AppConfig {
            base_path: base_path.to_string(),
            storage_path: std::env::temp_dir().join("oxicloud-routes-test"),
            ..Default::default()
        };
        config.features = crate::common::config::FeaturesConfig::all_enabled();
        let lazy = || {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(2))
                .connect_lazy("postgres://spec-only@127.0.0.1:1/oxicloud_spec_only")
                .expect("a parseable connection string")
        };
        let pools = crate::infrastructure::db::DbPools {
            primary: lazy(),
            maintenance: lazy(),
        };
        let locales =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("frontend/static/locales");
        AppServiceFactory::with_config(config.storage_path.clone(), locales, config)
            .build_app_state(Some(pools), Bootstrap::SpecOnly)
            .await
            .expect("service graph builds without a database")
            .into()
    }

    /// Signs every request in as `kind`, then mounts under `base` as
    /// `main.rs` does.
    fn mount(app: Router, base: &str, kind: CallerKind) -> Router {
        let app = app.layer(from_fn(
            move |mut request: Request, next: Next| async move {
                request.extensions_mut().insert(Arc::new(CurrentCaller {
                    scopes: ScopeSet::full(),
                    id: uuid::Uuid::new_v4(),
                    username: Arc::from("plain"),
                    email: Arc::from("plain@example.com"),
                    kind,
                    dpop_jkt: None,
                    token: Default::default(),
                }));
                next.run(request).await
            },
        ));
        if base.is_empty() {
            app
        } else {
            Router::new().nest(base, app)
        }
    }

    /// `/api` with the gate `main.rs` puts on it.
    async fn gated_api(base: &str, kind: CallerKind) -> Router {
        let state = app_state(base).await;
        let policies = Arc::new(app_policies(&state));
        let gate_state = state.clone();
        let mut subs = ApiSubRouters::new(&state);
        subs.protected = subs.protected.route_layer(from_fn(
            move |request: Request, next: Next| {
                let (policies, state) = (policies.clone(), gate_state.clone());
                async move { gate(&policies, &state.core.config.base_path, request, next).await }
            },
        ));
        let api = main_api_router(subs).into_router().with_state(state);
        mount(Router::new().nest("/api", api), base, kind)
    }

    async fn send(app: &Router, method: &str, uri: String, mime: &str, body: String) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", mime)
            .body(Body::from(body))
            .unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                9,
            ))));
        app.clone().oneshot(request).await.unwrap()
    }

    const USER: CallerKind = CallerKind::Internal(UserRole::User);

    /// Declarations are written without the base path but were looked up
    /// with it, so on `OXICLOUD_BASE_PATH=/oxi` none matched and any signed-in
    /// user passed the admin gate.
    #[tokio::test]
    async fn the_admin_gate_holds_under_a_base_path() {
        for base in ["", "/oxi"] {
            let app = gated_api(base, USER).await;
            for (method, path, expected) in [
                ("GET", "/api/admin/dashboard", StatusCode::FORBIDDEN),
                (
                    "PUT",
                    "/api/admin/settings/registration",
                    StatusCode::FORBIDDEN,
                ),
                ("GET", "/api/status", StatusCode::OK),
            ] {
                let uri = format!("{base}{path}");
                let response = send(&app, method, uri, "application/json", "{}".into()).await;
                assert_eq!(response.status(), expected, "{method} {base}{path}");
            }
        }
    }

    /// Same hole on the surfaces mounted beside `/api`, through the layer
    /// `main.rs` applies: a guest reached the DAV trees.
    #[tokio::test]
    async fn the_dav_gates_hold_under_a_base_path() {
        for base in ["", "/oxi"] {
            let state = app_state(base).await;
            for (kind, expected) in [
                (CallerKind::External, StatusCode::FORBIDDEN),
                (USER, StatusCode::OK),
            ] {
                let stubs = Router::new()
                    .route("/webdav/{*path}", axum::routing::any(|| async {}))
                    .route(
                        "/remote.php/dav/files/{user}",
                        axum::routing::any(|| async {}),
                    )
                    .route_layer(from_fn_with_state(state.clone(), policy_gate_layer));
                let app = mount(stubs, base, kind);
                for path in ["/webdav/a.txt", "/remote.php/dav/files/plain"] {
                    let uri = format!("{base}{path}");
                    let response = send(&app, "GET", uri, "text/plain", String::new()).await;
                    assert_eq!(response.status(), expected, "{kind:?} {base}{path}");
                }
            }
        }
    }

    /// REST calendar create had no declaration, so a guest could own
    /// calendars while MKCALENDAR refused them.
    #[tokio::test]
    async fn only_calendar_creation_is_internal_only() {
        let policies = app_policies(&app_state("").await);
        let role = |method| {
            policies
                .compile_one(Op::Rest(method, "/api/calendars"))
                .expect("compiles")
                .role
        };
        assert_eq!(role("POST"), Some(MinRole::Internal));
        assert_eq!(role("GET"), None, "guests still list shared calendars");
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Every route took 10 GB bodies, and `Json` buffers before the handler
    /// runs, so an anonymous request could exhaust memory.
    #[tokio::test]
    async fn bodies_are_small_by_default_and_large_only_on_upload_routes() {
        let app = gated_api("", USER)
            .await
            .layer(DefaultBodyLimit::max(DEFAULT_BODY_LIMIT));
        let big = "x".repeat(3 * 1024 * 1024);
        let id = uuid::Uuid::new_v4();
        let json = "application/json";

        for path in ["/api/auth/login", "/api/auth/device/authorize"] {
            let body = format!(r#"{{"username":"{big}","password":"x"}}"#);
            let response = send(&app, "POST", path.into(), json, body).await;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }

        // The body is read in full: the answer is about its last field.
        let form = format!(
            "--b\r\nContent-Disposition: form-data; name=\"junk\"\r\n\r\n{big}\r\n\
             --b\r\nContent-Disposition: form-data; name=\"source_modified_at\"\r\n\r\nnope\r\n--b--\r\n"
        );
        for (method, path) in [
            ("POST", "/api/files/upload".to_string()),
            ("PUT", format!("/api/files/{id}/content")),
        ] {
            let mime = "multipart/form-data; boundary=b";
            let response = send(&app, method, path.clone(), mime, form.clone()).await;
            let status = response.status();
            let body = text(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
            assert!(
                body.contains("source_modified_at must be an integer"),
                "{path}: {body}"
            );
        }

        // Wrong shape on purpose, so the extractor answers 422 once it has
        // read everything and no handler needs the database.
        for path in [
            "/api/files/delta/negotiate".to_string(),
            "/api/files/delta/commit".to_string(),
            "/api/files/delta/download".to_string(),
            format!("/api/folders/{id}/upload-preflight"),
        ] {
            let body = format!(r#"{{"unknown":"{big}"}}"#);
            let response = send(&app, "POST", path.clone(), json, body).await;
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}"
            );
        }
    }
}
