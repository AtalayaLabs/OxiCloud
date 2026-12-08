//! HTTP application assembly shared by standalone and embedded hosts.
use crate::interfaces::middleware::trace_span::{ClientIpMakeSpan, UuidRequestId};
use crate::{access_log, common, infrastructure, interfaces};
use axum::{Router, extract::DefaultBodyLimit};
use common::di::AppServiceFactory;
use infrastructure::db::create_database_pools;
use interfaces::{
    create_health_routes,
    web::{StaticSource, create_web_routes, resolve_static_source},
};
use std::{sync::Arc, time::Duration};
use tower_http::{
    limit::RequestBodyLimitLayer,
    request_id::{PropagateRequestIdLayer, SetRequestIdLayer},
    trace::TraceLayer,
};

/// How long boot will wait for storage that is merely not up YET.
///
/// The previous behaviour was a 700 ms total budget — `RetryBlobBackend`'s
/// 100/200/400 ms — and then a panic. That cannot distinguish a misconfigured
/// bucket from a network stack that has not finished coming up, and the second is
/// the case that actually happens: service ordering at boot, a container starting
/// before its overlay network, a DNS resolver not yet answering.
const BOOT_STORAGE_RETRY_BUDGET: Duration = Duration::from_secs(60);

/// Build `AppState`, retrying while the failure is TRANSIENT.
///
/// Fail-fast on unreachable storage is right, and this keeps it — the argument is
/// only about which failures deserve a wait. A transient error means the backend
/// said "not now" (timeout, DNS, connection refused); a permanent one means it
/// said "no" (bad credentials, missing bucket, unwritable volume). The first can
/// fix itself within seconds of boot and the second never will, so they get
/// opposite treatment and, more importantly, opposite MESSAGES.
///
/// The old single message advised checking "that the storage volume is writable
/// by the oxicloud user (UID 1001)" for every failure — which for a DNS failure
/// sends the operator to entirely the wrong place, and is the part of this that
/// actually costs time at 3am.
async fn build_app_state_with_boot_retry(
    factory: &AppServiceFactory,
    db_pools: Option<infrastructure::db::DbPools>,
) -> crate::common::di::AppState {
    let deadline = std::time::Instant::now() + BOOT_STORAGE_RETRY_BUDGET;
    let mut delay = Duration::from_secs(1);
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        // `DbPools` is not `Clone`, but `PgPool` is (it is Arc-backed), so each
        // attempt gets its own handle pair over the same underlying pools.
        let pools = db_pools.as_ref().map(|p| infrastructure::db::DbPools {
            primary: p.primary.clone(),
            maintenance: p.maintenance.clone(),
        });

        match factory
            .build_app_state(pools, crate::common::di::Bootstrap::Serving)
            .await
        {
            Ok(state) => {
                if attempt > 1 {
                    tracing::info!(attempt, "storage backend reachable — continuing boot");
                }
                return state;
            }
            Err(e) if e.is_transient() && std::time::Instant::now() < deadline => {
                // Every attempt is logged. A silent wait looks identical to a
                // hang, and an operator watching a container start needs to see
                // that it is retrying rather than stuck.
                tracing::warn!(
                    attempt,
                    retry_in_secs = delay.as_secs(),
                    error = %e,
                    "storage backend not reachable yet — retrying (waiting up to {}s total)",
                    BOOT_STORAGE_RETRY_BUDGET.as_secs(),
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(8));
            }
            Err(e) if e.is_transient() => {
                panic!(
                    "FATAL: storage backend still unreachable after {}s ({attempt} attempts): {e}\n\
                     \n\
                     The error is transient, so this is a connectivity problem rather than a \
                     configuration one: check that the backend host resolves and is routable \
                     from this container, that any S3/Azure endpoint is correct and reachable, \
                     and that a dependent service (network, VPN, object store) finishes starting \
                     before OxiCloud. If storage genuinely starts slower than this, raise the \
                     boot budget rather than restarting in a loop.",
                    BOOT_STORAGE_RETRY_BUDGET.as_secs(),
                );
            }
            Err(e) => {
                // Not transient: waiting cannot help, so do not pretend it might.
                panic!(
                    "FATAL: failed to build application state: {e}\n\
                     \n\
                     The error is NOT transient, so this is a configuration or permission \
                     problem and retrying would not fix it. If running in Docker, ensure the \
                     storage volume is writable by the oxicloud user (UID 1001); otherwise \
                     check backend credentials, the bucket or container name, and the \
                     encryption key material."
                );
            }
        }
    }
}

/// without affecting subsequent boots.
fn resolve_locales_path(source: &StaticSource) -> std::path::PathBuf {
    match source {
        StaticSource::Filesystem(path) => {
            let served = path.join("locales");
            if served.is_dir() {
                served
            } else {
                std::path::PathBuf::from("frontend/static/locales")
            }
        }
        #[cfg(feature = "bundled-assets")]
        StaticSource::Embedded => extract_embedded_locales(),
    }
}

/// Extract the embedded `locales/*.json` corpus to a boot-time tempdir
/// so the existing filesystem-based locale loader can consume it
/// unchanged. Called once at boot in the embedded-assets path.
///
/// Cost: ~50 ms for 16 JSON files totalling ~2.2 MB. The tempdir lives
/// under `std::env::temp_dir()` (respects `$TMPDIR`); no cleanup is
/// registered because `LocaleRegistry::discover` reads every file into
/// memory at boot, so the extracted copy is dead weight once boot
/// completes. On a graceful shutdown the tempdir persists until the
/// OS's tmpfs / cron reaper collects it; on abrupt kill likewise. Safe:
/// no secrets touch these files.
#[cfg(feature = "bundled-assets")]
fn extract_embedded_locales() -> std::path::PathBuf {
    use interfaces::web::embedded::EmbeddedAssets;
    let dir = std::env::temp_dir().join(format!("oxicloud-locales-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        panic!(
            "FATAL: failed to create embedded-locales staging dir at {}: {e}",
            dir.display()
        );
    }
    let mut count = 0usize;
    for path in EmbeddedAssets::iter() {
        let s: &str = path.as_ref();
        // Root-level `locales/*.json` only. SvelteKit copies
        // `frontend/static/locales/*.json` here at build time.
        if !s.starts_with("locales/") || !s.ends_with(".json") {
            continue;
        }
        let name = &s["locales/".len()..];
        if name.contains('/') {
            continue; // no nested subdirs today
        }
        let Some(file) = EmbeddedAssets::get(s) else {
            continue;
        };
        let out = dir.join(name);
        if let Err(e) = std::fs::write(&out, file.data.as_ref()) {
            panic!(
                "FATAL: failed to stage embedded locale {} at {}: {e}",
                s,
                out.display()
            );
        }
        count += 1;
    }
    tracing::info!(
        staging_dir = %dir.display(),
        count,
        "static-assets: staged {count} embedded locale file(s) for the boot-time \
         LocaleRegistry scan (bundled-assets feature)."
    );
    dir
}

/// An initialized router and canonical state. The caller owns sockets and shutdown.
/// Background tasks run on the caller's Tokio runtime; drop is not a task shutdown API.
pub struct Application {
    router: Router,
    state: Arc<common::di::AppState>,
}
impl Application {
    pub async fn build(
        config: common::config::AppConfig,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        // SECURITY: fail-closed on incoherent auth-method configuration.
        //
        // `/api/config.auth.{password,magic_link,oidc}.enabled` now mirrors
        // `OXICLOUD_AUTH_METHODS` directly (feat/registration: operators
        // own the strategy end to end — no silent cross-rules). The two
        // panics here are the invariants that must hold for the resulting
        // deployment to actually serve the methods it advertises:
        //
        //   1. `magic_link` in AUTH_METHODS requires SMTP wired. Without
        //      it, every magic-link submit would 503 — a deployment that
        //      advertises a method but can't service it is strictly worse
        //      than one that doesn't advertise it at all. The SMTP-mock
        //      (`OXICLOUD_SMTP_MOCK=true` in `tests/common/server.env`)
        //      sets `OXICLOUD_SMTP_HOST=localhost`, so `is_enabled()`
        //      returns true and the Hurl harness satisfies this gate
        //      without a real mail server.
        //
        //   2. `oidc` in AUTH_METHODS requires an effective OIDC config
        //      (issuer + client id + client secret, from env OR hot-
        //      reloaded from admin-settings DB). Checked POST-DI below
        //      because the DB-side reload happens inside `AppServiceFactory::build`.
        if config
            .auth
            .allowed_auth_methods
            .contains(&common::config::AuthMethod::MagicLink)
            && !config.smtp.is_enabled()
        {
            panic!(
                "FATAL: OXICLOUD_AUTH_METHODS includes `magic_link` but no SMTP \
             transport is configured. Magic-link login cannot mint tokens \
             without SMTP, so advertising the method on `/api/config` while \
             submits would 503 is incoherent. Set OXICLOUD_SMTP_HOST (and \
             matching OXICLOUD_SMTP_* settings), or drop `magic_link` from \
             OXICLOUD_AUTH_METHODS. Refusing to start."
            );
        }

        // Surface the upload-size limits at startup. Operators (and the
        // CI runner) need to see what's actually in effect — a silent
        // fallback to the 100 MB default when `OXICLOUD_CHUNK_MAX_BYTES`
        // is mistyped or missing is the exact failure mode that's
        // hardest to spot from chunked-upload tests.
        tracing::info!(
            max_upload_size_mb = config.storage.max_upload_size / (1024 * 1024),
            direct_put_max_bytes_mb = config.storage.direct_put_max_bytes / (1024 * 1024),
            chunk_max_bytes_mb = config.storage.chunk_max_bytes / (1024 * 1024),
            "Upload limits loaded from config"
        );

        // Ensure storage and locales directories exist
        let storage_path = config.storage_path.clone();
        if !storage_path.exists() {
            std::fs::create_dir_all(&storage_path).expect("Failed to create storage directory");
        }
        // Initialize database pools — authentication is unconditional
        // since feat/remove-useless-auth-flag retired OXICLOUD_ENABLE_AUTH.
        // `db_pools` is kept wrapped in `Some(...)` because downstream
        // call-sites (DI factory, migration runner, OIDC bootstrap) still
        // read it as `Option<DbPools>`; a follow-up may flatten the type
        // once every consumer stops matching on `None`.
        let db_pools = match create_database_pools(&config).await {
            Ok(pools) => {
                tracing::info!("PostgreSQL database pools initialized successfully");
                Some(pools)
            }
            Err(e) => {
                // SECURITY: fail-closed. The database is required; refuse
                // to start without it.
                panic!(
                    "FATAL: database connection failed: {}. \
                 Refusing to start without a reachable database.",
                    e
                );
            }
        };

        // Locales directory for i18n. Resolved from wherever the SPA is actually
        // served (the Vite `static-dist/` build, or the configured static path in
        // the container) so deployments find their locale files correctly. A source
        // checkout without a built SPA still has the canonical locales under the
        // frontend static assets, so fall back to those for `just dev`.
        //
        // Read-only at runtime: locales ship as static assets (Vite copies
        // `frontend/static/locales` into the build, the Dockerfile copies that into
        // /app/static). Fail-fast if the path is missing rather than silently
        // creating an empty directory and limping along with a "translation missing"
        // error on every request later.
        // Resolve the static-assets source ONCE at boot — the resolution
        // logs a single line describing which path was chosen. Reused
        // downstream for both the locale loader (below) and the web router
        // (`create_web_routes`), so neither has to re-parse env or re-log.
        let static_source = resolve_static_source(&config);

        // Prepare the SPA shell once: the deployment prefix goes into its
        // `<base href>`, which is the only place the frontend build leaves
        // open. Errors here mean a frontend too old to carry the placeholder.
        let app_shell =
            crate::interfaces::web::AppShell::prepare(&static_source, &config.base_path)?
                .map(std::sync::Arc::new);

        let locales_path = resolve_locales_path(&static_source);
        if !locales_path.is_dir() {
            panic!(
                "FATAL: locales directory not found at {}. \
             Check OXICLOUD_STATIC_PATH (currently {}) and ensure the \
             static asset bundle includes a `locales/` subdirectory.",
                locales_path.display(),
                config.static_path.display()
            );
        }

        // Build all services via the factory
        let factory = AppServiceFactory::with_config(storage_path, locales_path, config.clone());

        let app_state = build_app_state_with_boot_retry(&factory, db_pools).await;

        // Wrap in Arc so that Axum clones a single refcount per request
        // instead of deep-copying ~42 Arc fields + 16 String/PathBuf allocations.
        let app_state = Arc::new(app_state);

        // Build application router
        // Route, layer and policy are written in ONE place in `routes.rs`, and
        // a `Router` cannot be asked what it holds — so the declarations come
        // back alongside it, already rebased and merged with the operations
        // that have no route. `generate-openapi` calls the same function, so
        // the published spec cannot be marked from a different table than the
        // one the gate enforces.
        crate::interfaces::middleware::policy::install_registry(
            crate::interfaces::api::routes::app_policies(&app_state),
        );

        // Install the compiled policy declarations.
        //
        // `create_api_routes` declares paths RELATIVE to itself (`/admin`,
        // `/files/{id}`), because a router does not know where it will be
        // mounted — so they are rebased under the `/api` prefix this router is
        // nested at. The surface-level table is absorbed on top: it holds the
        // operations that have no route to declare against (the DAV ops) plus
        // the per-METHOD gates, which `.policy()` cannot express because a
        // `MethodRouter` does not expose its methods.
        let health_routes = create_health_routes(&app_state);
        let web_routes = create_web_routes(app_state.clone(), static_source, app_shell);

        let mut app;

        // Build CalDAV / CardDAV / WebDAV protocol routers (merged at top-level, not under /api)
        use crate::interfaces::api::handlers::caldav_handler;
        use crate::interfaces::api::handlers::carddav_handler;
        use crate::interfaces::api::handlers::webdav_handler;
        let caldav_router = caldav_handler::caldav_routes();
        // RFC 6764 discovery routers kept split per-protocol so an operator
        // who disables CalDAV but keeps CardDAV (or vice versa) doesn't
        // advertise discovery for a protocol that returns 404. See the
        // feature-flag merges below.
        let well_known_caldav = caldav_handler::well_known_routes();
        let well_known_carddav = carddav_handler::well_known_routes();
        let carddav_router = carddav_handler::carddav_routes();
        let webdav_router = webdav_handler::webdav_routes();

        // CalDAV/CardDAV only carry XML payloads — cap at 1 MB at the transport
        // level so `body::to_bytes()` cannot be abused to OOM the server.
        // WebDAV is excluded: its streaming PUT handler enforces its own per-upload
        // limit from StorageConfig::max_upload_size.
        let caldav_router = caldav_router.layer(RequestBodyLimitLayer::new(1_048_576));
        let carddav_router = carddav_router.layer(RequestBodyLimitLayer::new(1_048_576));

        // Build WOPI routes if enabled
        use crate::interfaces::api::handlers::wopi_handler;
        let wopi_routes = if config.wopi.enabled {
            if let (Some(token_svc), Some(lock_svc), Some(discovery_svc)) = (
                &app_state.wopi_token_service,
                &app_state.wopi_lock_service,
                &app_state.wopi_discovery_service,
            ) {
                // WOPI_BASE_URL: the URL OnlyOffice/Collabora uses to call back into OxiCloud
                // WOPI_PUBLIC_BASE_URL: the URL the browser uses to reach OxiCloud
                // Both must be set for Docker/multi-host deployments. WOPI_BASE_URL takes
                // precedence if both are set (supports the legacy single-URL pattern).
                let wopi_base_url = config
                    .wopi
                    .base_url
                    .clone()
                    .or_else(|| config.wopi.public_base_url.clone())
                    .unwrap_or_else(|| config.base_url());

                let public_base_url = config
                    .wopi
                    .public_base_url
                    .clone()
                    .or_else(|| config.wopi.base_url.clone())
                    .unwrap_or_else(|| config.base_url());

                // The single-URL fallback above means an OXICLOUD_WOPI_BASE_URL
                // set to an internal callback address (docker/cluster/loopback)
                // silently becomes the BROWSER-facing host-page URL too. That
                // is the documented legacy pattern when the value is public,
                // and a broken editor when it is not — surface the resolution
                // so the misconfiguration is one log line instead of a blank
                // editor iframe.
                if wopi_base_url == public_base_url {
                    tracing::info!(
                        url = %wopi_base_url,
                        "WOPI URLs resolved (editor callback and browser host page share one URL)"
                    );
                } else {
                    tracing::info!(
                        callback = %wopi_base_url,
                        public = %public_base_url,
                        "WOPI URLs resolved"
                    );
                }
                if config.wopi.public_base_url.is_none() && config.wopi.base_url.is_some() {
                    tracing::warn!(
                        "OXICLOUD_WOPI_BASE_URL is set without OXICLOUD_WOPI_PUBLIC_BASE_URL — \
                     the browser will open the WOPI host page on the callback URL ({wopi_base_url}). \
                     If that address is internal, set OXICLOUD_WOPI_PUBLIC_BASE_URL to OxiCloud's \
                     public URL."
                    );
                }

                let wopi_state = wopi_handler::WopiState {
                    token_service: token_svc.clone(),
                    lock_service: lock_svc.clone(),
                    discovery_service: discovery_svc.clone(),
                    app_state: app_state.clone(),
                    public_base_url,
                    wopi_base_url,
                };

                let (protocol, api) = wopi_handler::wopi_routes(wopi_state);
                Some((protocol, api))
            } else {
                None
            }
        } else {
            None
        };

        // Build Nextcloud routes if enabled
        let nextcloud_router = if config.nextcloud.enabled {
            use crate::interfaces::nextcloud::routes::nextcloud_routes_with_state;
            Some(nextcloud_routes_with_state(app_state.clone()))
        } else {
            None
        };

        // SECURITY: auth is unconditional since
        // feat/remove-useless-auth-flag — assert the service is present so
        // a future refactor cannot silently degrade.
        assert!(
            app_state.auth_service.is_some(),
            "FATAL: auth_service is None after init. \
         This should have been caught during initialization."
        );

        // SECURITY: fail-closed on `AUTH_METHODS=oidc` + no effective OIDC
        // provider. Checked POST-DI so hot-reload-from-DB
        // (`AdminSettingsService::load_effective_oidc_config`) has had a
        // chance to supply the config; the predicate is the service's
        // own `oidc_enabled()`, which composes env + DB.
        //
        // Companion of the SMTP + magic_link check above — same shape,
        // same rationale: `/api/config.auth.oidc.enabled` mirrors
        // AUTH_METHODS directly now, so a deployment that advertises OIDC
        // on `/api/config` without a serving IdP is incoherent.
        //
        // Unconditional, like the assert above: it used to sit inside
        // `if config.features.enable_auth`, and with that flag retired the
        // guard must still run — gating a fail-closed check on a flag that
        // no longer exists would silently retire the check too.
        if config
            .auth
            .allowed_auth_methods
            .contains(&common::config::AuthMethod::Oidc)
        {
            let oidc_live = app_state
                .auth_service
                .as_ref()
                .map(|s| s.auth_application_service.oidc_enabled())
                .unwrap_or(false);
            if !oidc_live {
                panic!(
                    "FATAL: OXICLOUD_AUTH_METHODS includes `oidc` but no \
                 OIDC provider is configured. Set OXICLOUD_OIDC_ENABLED=true \
                 plus OXICLOUD_OIDC_ISSUER_URL / _CLIENT_ID / _CLIENT_SECRET \
                 (or configure them in the admin-settings DB), or drop \
                 `oidc` from OXICLOUD_AUTH_METHODS. Refusing to start."
                );
            }
        }

        {
            // No route constructor is imported here any more: every one of
            // them is called in `ApiSubRouters::new`. That is what makes the
            // generator and the server read the same declarations rather than
            // two lists kept in agreement.
            use crate::interfaces::middleware::auth::auth_middleware;
            use crate::interfaces::middleware::csrf::csrf_middleware;
            use crate::interfaces::middleware::rate_limit::{
                RateLimiter, rate_limit_login, rate_limit_refresh, rate_limit_register,
            };

            // ── Rate limiters (IP-based, in-memory via moka) ────────────────
            let rl = &config.auth.rate_limit;
            let login_limiter = Arc::new(RateLimiter::new(
                rl.login_max_requests,
                rl.login_window_secs,
                100_000,
            ));
            let register_limiter = Arc::new(RateLimiter::new(
                rl.register_max_requests,
                rl.register_window_secs,
                100_000,
            ));
            let refresh_limiter = Arc::new(RateLimiter::new(
                rl.refresh_max_requests,
                rl.refresh_window_secs,
                100_000,
            ));
            tracing::info!(
                "Rate limiting enabled — login: {}/{} s, register: {}/{} s, refresh: {}/{} s",
                rl.login_max_requests,
                rl.login_window_secs,
                rl.register_max_requests,
                rl.register_window_secs,
                rl.refresh_max_requests,
                rl.refresh_window_secs,
            );

            // Auth routes split by rate-limit policy
            // Every `/api` sub-router comes from ONE constructor list
            // (`ApiSubRouters::new`) and is mounted at ONE set of prefixes
            // (`main_api_router`), both in `routes.rs`. `main.rs` only
            // DECORATES them, because the middleware here needs what only
            // `main.rs` has: the per-route rate limiters and config.
            //
            // The access-log target moves onto the decoration rather than the
            // mount, so each sub-router keeps the target it had — the mounts
            // are no longer `main.rs`'s to label.
            let mut api_subs = crate::interfaces::api::routes::ApiSubRouters::new(&app_state);
            api_subs.login = api_subs
                .login
                .layer(axum::middleware::from_fn_with_state(
                    login_limiter.clone(),
                    rate_limit_login,
                ))
                .layer(access_log!("http::api::auth"));
            api_subs.register = api_subs
                .register
                .layer(axum::middleware::from_fn_with_state(
                    register_limiter.clone(),
                    rate_limit_register,
                ))
                .layer(access_log!("http::api::auth"));
            // DPoP possession gate on refresh. A refresh token is a bearer
            // secret in a cookie; until this layer existed nothing checked that
            // whoever presents it also holds the browser key its session was
            // bound to, even though the SPA has always sent a proof here. Layers
            // run outermost-last, so this sits INSIDE the rate limiter (a flood
            // is still throttled first) and before the handler — which means a
            // caller who fails proof-of-possession never reaches the replay
            // decision and so cannot revoke the real user's token family.
            // `docs/plan/refresh-token-grace.md` Gate 4.
            api_subs.refresh = api_subs
                .refresh
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::dpop::require_dpop_on_refresh_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    refresh_limiter.clone(),
                    rate_limit_refresh,
                ))
                .layer(access_log!("http::api::auth"));
            // Public auth routes (status, OIDC)
            // Declarations are owned by `api_router_and_policies`, so the
            // registry is identical for the server and for spec generation.
            // Here we only need the router.
            api_subs.auth_public = api_subs.auth_public.layer(access_log!("http::api::auth"));
            // Protected auth routes (/me, /change-password, /logout) — require auth + CSRF
            api_subs.auth_protected = api_subs
                .auth_protected
                // The gate, as on `app_passwords` above.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                .layer(axum::middleware::from_fn(csrf_middleware))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ))
                .layer(access_log!("http::api::auth"));
            // App password management routes — require auth + CSRF
            api_subs.app_passwords = api_subs
                .app_passwords
                // The gate, so the policy this subtree PUBLISHES is the one
                // ENFORCED. It was attached to `protected` alone, which left
                // every declaration on the auth family inert: published in
                // the spec, backed by no router check — the exact failure the
                // engine exists to remove, and the one the WOPI note below
                // names in the same words.
                //
                // The three `Scope::Security` declarations here are why it
                // matters. Without the gate a `files:rw` app password could
                // LIST and MINT app passwords, so the ceiling that withholds
                // `security` was one API call from irrelevant — a credential
                // minted for DAVx5 could mint itself a wider one. Found by
                // `credential_scopes.hurl` step 4, which asserted 403 and got
                // 200.
                //
                // `route_layer`, and FIRST in the chain so it is INNERMOST
                // and therefore runs AFTER `auth_middleware`: the gate needs
                // the caller that middleware inserts, and it reads
                // `MatchedPath`, so an unmatched path must stay a 404 rather
                // than become a 403.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                .layer(axum::middleware::from_fn(csrf_middleware))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ))
                .layer(access_log!("http::api::auth"));
            // OPAQUE aPAKE routes — nested under DISTINCT sub-prefixes
            // so axum doesn't cross-apply middleware between the two
            // branches (`.nest("/api/auth", A).nest("/api/auth", B)`
            // composes their layers on shared prefixes; distinct
            // prefixes avoid that entirely).
            //
            // Handlers return 503 `OpaqueDisabled` when the substrate
            // isn't wired (mode=off / password auth disabled); the mode
            // gate lives in the DI factory, so mounting unconditionally
            // is safe.
            api_subs.opaque_register = api_subs
                .opaque_register
                // The gate, as on `app_passwords` above.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                .layer(axum::middleware::from_fn(csrf_middleware))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ))
                .layer(access_log!("http::api::auth"));
            api_subs.opaque_login = api_subs
                .opaque_login
                .layer(axum::middleware::from_fn_with_state(
                    login_limiter.clone(),
                    rate_limit_login,
                ))
                .layer(access_log!("http::api::auth"));
            // OPAQUE aPAKE — public params (KSF + ciphersuite) — GET,
            // no rate limit, SPA fetches once at page load. Distinct
            // mount so no login limiter attaches to a non-login read.
            api_subs.opaque_params = api_subs.opaque_params.layer(access_log!("http::api::auth"));
            // One-time setup route — public, rate-limited like register
            api_subs.setup = api_subs
                .setup
                .layer(axum::middleware::from_fn_with_state(
                    register_limiter.clone(),
                    rate_limit_register,
                ))
                .layer(access_log!("http::api"));

            // Device Authorization Grant (RFC 8628)
            // Public endpoints: /api/auth/device/authorize + /api/auth/device/token
            api_subs.device_public = api_subs.device_public.layer(access_log!("http::api::auth"));
            // Protected endpoints: /api/auth/device/verify, /api/auth/device/devices
            api_subs.device_protected = api_subs
                .device_protected
                // The gate, as on `app_passwords` above.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                .layer(axum::middleware::from_fn(csrf_middleware))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ))
                .layer(access_log!("http::api::auth"));

            // Protected API routes — require valid JWT token
            api_subs.protected = api_subs
                .protected
                // The compiled policy is the ONLY thing confining a
                // public-share visitor now: `visitor_allowed()` is declared
                // on the seven reachable GETs at their routes, and the safe
                // default refuses one everywhere else.
                //
                // Safe to apply to the whole protected subtree because the
                // default policy is `principal = User`, which `auth_middleware`
                // (outermost) already enforces: it 401s a request with no
                // credential before this runs. So the only principal this can
                // newly refuse is a VISITOR, and the allowlist already refuses
                // one off its seven routes.
                //
                // The public routers are untouched: they are nested
                // separately at `/api`, and a layer on one nested router does
                // not reach a sibling — pinned by
                // `policy::nest_layer_semantics`.
                //
                // `route_layer` for the same reason as the allowlist: it needs
                // `MatchedPath`, and it must not turn a 404 into a 403.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                .layer(axum::middleware::from_fn(csrf_middleware))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ));

            // CalDAV/CardDAV/WebDAV with auth + the compiled policy gate
            // (merged, not nested). External users have no calendar, no
            // address book, and no home folder — locking them out of these
            // protocol subtrees avoids leaking the protocol surface to a
            // principal kind that can do nothing with it.
            //
            // That gate was `require_internal_user_layer` until PR 1 step
            // 4-vii; it is now `[Condition::role(MinRole::Internal)]` on the
            // six DAV operations, declared in `policy_declarations` because a
            // DAV surface has one `any` handler and so no route to declare
            // against. The policy ALSO refuses a visitor, which the layer's
            // `!is_internal()` did and its older `is_external` bool could
            // not express.
            //
            // The gate runs AFTER auth (tower order: later .layer() =
            // outermost = runs first), which `policy::tests` pins — it reads
            // the `CurrentCaller` auth inserts.
            //
            // `require_no_password_change_pending_layer` is layered on
            // every authenticated /api/* subtree so an admin-set temp
            // password cannot be used against files / WebDAV / CalDAV /
            // admin from any non-SPA client. The layer allowlists /me,
            // change-password, and logout internally so the SPA can
            // complete the reset flow — see the middleware doc for the
            // allowlist and its rationale.
            use crate::interfaces::middleware::dpop::require_dpop_layer;
            use crate::interfaces::middleware::user::require_no_password_change_pending_layer;
            let caldav_protected = caldav_router
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                // The compiled policy is now the ONLY internal-user gate on
                // this surface: `require_internal_user_layer` is gone, folded
                // into `[Condition::role(MinRole::Internal)]` on the six DAV
                // operations (§ Fold in). `route_layer` rather than `layer` so
                // an unmatched path stays a 404 instead of becoming a 401.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ));
            let carddav_protected = carddav_router
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                // The compiled policy is now the ONLY internal-user gate on
                // this surface: `require_internal_user_layer` is gone, folded
                // into `[Condition::role(MinRole::Internal)]` on the six DAV
                // operations (§ Fold in). `route_layer` rather than `layer` so
                // an unmatched path stays a 404 instead of becoming a 401.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ));
            let webdav_protected = webdav_router
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_no_password_change_pending_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    require_dpop_layer,
                ))
                // The compiled policy is now the ONLY internal-user gate on
                // this surface: `require_internal_user_layer` is gone, folded
                // into `[Condition::role(MinRole::Internal)]` on the six DAV
                // operations (§ Fold in). `route_layer` rather than `layer` so
                // an unmatched path stays a 404 instead of becoming a 401.
                .route_layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    crate::interfaces::middleware::policy::policy_gate_layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    app_state.clone(),
                    auth_middleware,
                ));

            // Magic-link redemption — public, no CSRF, no rate limit (the token IS
            // the credential and `mark_used` is single-use). PR 12 will add a
            // per-IP limiter on top.
            let magic_link_router =
                interfaces::api::handlers::magic_link_handler::magic_link_routes()
                    .with_state(app_state.clone());

            // Access-log targets are declared per-mount via `access_log!(…)`
            // — see `interfaces/middleware/trace_span.rs` for the catalogue.
            app = Router::new()
                // Health / readiness probes — no auth, mounted at root
                .merge(health_routes.layer(access_log!("http::probe")))
                // Magic-link redemption — top-level, no `/api/` prefix
                .merge(magic_link_router.layer(access_log!("http::web")))
                // EVERYTHING under `/api`, through ONE gated router.
                //
                // Two `/api` surfaces are still mounted separately, and both
                // are feature-gated: `/api/rt/ws` (the realtime WebSocket) and
                // `/api/wopi`. NEITHER is in `openapi.json`, which is why the
                // engine is silent about them — see § Between PR 1 and PR 2 in
                // `docs/plan/scope-gates.md`. Do not add a third: a new `/api`
                // path belongs in `main_api_router`.
                //
                // Before this, `main.rs` nested fourteen routers at twelve
                // prefixes and
                // `routes.rs` re-declared those prefixes so the generator
                // could see them — which drifted three times. Now the prefixes
                // live in `main_api_router` alone, and both callers read them
                // from there.
                //
                // `with_state` once at the top instead of on each of the
                // fourteen: axum propagates state down a nested tree, so this
                // is the same wiring with thirteen fewer clones.
                .nest(
                    "/api",
                    crate::interfaces::api::routes::main_api_router(api_subs)
                        .into_router()
                        .with_state(app_state.clone()),
                );

            // CalDAV / CardDAV / WebDAV protocols — mounted at top-level for
            // client compatibility, each gated on its feature flag. When off
            // the router is not merged and non-SPA clients see 404. The
            // RFC 6764 `.well-known/{caldav,carddav}` discovery routers are
            // gated with their protocol — advertising discovery for a 404'd
            // surface would be misleading.
            if config.features.enable_caldav {
                app = app
                    .merge(well_known_caldav.clone().layer(access_log!("http::dav")))
                    .merge(caldav_protected.layer(access_log!("http::dav")));
            }
            if config.features.enable_carddav {
                app = app
                    .merge(well_known_carddav.clone().layer(access_log!("http::dav")))
                    .merge(carddav_protected.layer(access_log!("http::dav")));
            }
            if config.features.enable_webdav {
                app = app.merge(webdav_protected.layer(access_log!("http::dav")));
            }

            app = app
                // Web (HTML pages) — also the ServeDir fallback root, so
                // static asset hits land here. We keep them on the `web`
                // target for simplicity; switch to `http::static` when
                // the static surface is split into its own router.
                .merge(web_routes.layer(access_log!("http::web")));

            // Message-bus WebSocket. Registered OUTSIDE `protected_api`
            // because a browser cannot attach a `DPoP:` header to
            // `new WebSocket()` (RFC 6455 only lets us set
            // `Sec-WebSocket-Protocol`), so the standard auth + DPoP
            // stack would 401 every DPoP-bound session. The handler
            // self-authenticates from either a ticket subprotocol
            // (minted by `POST /api/rt/ticket` under the full chain)
            // or a bearer token (`rt-hurl-helper` test path).
            // See `handlers/rt_ws.rs` module doc and
            // `docs/architecture/message-bus-and-notifications.md § F`.
            //
            // Guarded by `enable_message_bus`: when false, the route is
            // NOT registered → Axum returns 404 for `/api/rt/ws` and the
            // ticket endpoint (already gated inside `create_api_routes`).
            // Clients discover this via `/api/config` and skip WS setup.
            if app_state.core.config.features.enable_message_bus {
                app = app.route(
                    "/api/rt/ws",
                    axum::routing::get(crate::interfaces::api::handlers::rt_ws::rt_ws_handler)
                        .with_state(app_state.clone())
                        .layer(access_log!("http::api")),
                );

                // Shared-worker bus — ON by default since the observation
                // window closed; `OXICLOUD_ENABLE_SHARED_WORKER_BUS=false`
                // opts out. The flag gates FE behaviour only; routes are
                // unchanged either way.
                //
                // The log condition is INVERTED along with the default, which
                // keeps the original rule: report only the state that diverges
                // from the default, so a default-configured instance stays
                // quiet and an operator who made a choice sees it reflected.
                // The opt-out is also the more useful of the two in a boot
                // log — it is the first thing to suspect when someone reports
                // `U × T` WebSocket sessions where they expected `U`.
                //
                // NESTED inside this arm deliberately: with the bus off there
                // is no WebSocket to share, so "one per tab" describes nothing
                // and the line would be noise in precisely the logs that
                // already say `message_bus disabled` below. Nesting makes that
                // dependency structural instead of a second condition for a
                // future edit to forget.
                if !app_state.core.config.features.enable_shared_worker_bus {
                    tracing::info!(
                        target: "audit",
                        event = "config.feature_disabled",
                        feature = "shared_worker_bus",
                        "shared-worker bus disabled (OXICLOUD_ENABLE_SHARED_WORKER_BUS=false) — \
                         clients will open one WebSocket per TAB, not per browser",
                    );
                }
            } else {
                tracing::info!(
                    target: "audit",
                    event = "config.feature_disabled",
                    feature = "message_bus",
                    "message bus disabled — /api/rt/ws and /api/rt/ticket not registered (404)",
                );
            }

            // Mount Nextcloud routes (uses its own Basic Auth middleware).
            // **Merged BEFORE the trace + request-id layers** so NC requests
            // get the same `request_id` / `user_id` / `client_ip` span
            // fields as every other surface — see
            // `interfaces/middleware/trace_span.rs::ClientIpMakeSpan`.
            if let Some(nc_router) = nextcloud_router {
                app = app.merge(
                    nc_router
                        .with_state(app_state.clone())
                        .layer(access_log!("http::nextcloud")),
                );
            }

            // Mount WOPI routes (protocol routes use own token auth, API routes behind auth middleware).
            // Same reasoning as NC above: merge before the trace layer so
            // WOPI requests appear in the structured log channel.
            if let Some((wopi_protocol, wopi_api)) = wopi_routes {
                // The gate, so the policy the spec PUBLISHES for
                // `/api/wopi/editor-url` is the one enforced. Without it the
                // operation would carry `security: bearerAuth` in the spec
                // while only the handler's `AuthUser` extractor stood behind
                // it — a claim no router check backed.
                //
                // `route_layer`, as on the protected `/api` subtree: it reads
                // `MatchedPath`, and an unmatched `/api/wopi/*` must stay a
                // 404 rather than become a 401.
                let wopi_api_protected = wopi_api
                    .route_layer(axum::middleware::from_fn_with_state(
                        app_state.clone(),
                        crate::interfaces::middleware::policy::policy_gate_layer,
                    ))
                    .layer(axum::middleware::from_fn(csrf_middleware))
                    .layer(axum::middleware::from_fn_with_state(
                        app_state.clone(),
                        auth_middleware,
                    ))
                    .into_router();
                app = app
                    .nest("/wopi", wopi_protocol.layer(access_log!("http::wopi")))
                    .nest(
                        "/api/wopi",
                        wopi_api_protected.layer(access_log!("http::api")),
                    );
            }

            // ── Trace + request-id layers applied LAST so every route
            //    merged above (including the conditional NC and WOPI
            //    surfaces) is wrapped. New protocol routers added later
            //    only have to be merged before this point to get tracing
            //    for free — no second site to remember to update.
            app = app
                .layer(TraceLayer::new_for_http().make_span_with(ClientIpMakeSpan))
                .layer(PropagateRequestIdLayer::x_request_id())
                .layer(SetRequestIdLayer::x_request_id(UuidRequestId));
        }

        // Increase the default body limit to allow large file uploads.
        // Uses architecture-appropriate limit: 10 GB on 64-bit, 1 GB on 32-bit.
        // Without this Axum caps Multipart bodies at 2 MB.
        #[cfg(target_pointer_width = "64")]
        const BODY_LIMIT: usize = 10 * 1024 * 1024 * 1024; // 10 GB
        #[cfg(target_pointer_width = "32")]
        const BODY_LIMIT: usize = 1024 * 1024 * 1024; // 1 GB
        app = app.layer(DefaultBodyLimit::max(BODY_LIMIT));

        // ── HTTP compression (gzip + Brotli) ─────────────────────────────────
        // Negotiates the best encoding via Accept-Encoding. Policy: compress
        // everything by default so no shrinkable response is ever missed (text,
        // JSON, JS/CSS, XML, SVG, fonts ttf/otf, WASM…), and skip ONLY content
        // that is already compressed — where a second pass burns CPU and adds
        // latency for ~0 bytes saved.
        //
        // We deliberately do NOT blanket-exclude `image/*`: `image/svg+xml` is
        // plain text and compresses ~70%, so the genuinely-compressed raster
        // formats are listed individually instead, leaving SVG compressible.
        //
        // This is the single, global compression layer (the `/api` router used to
        // add its own predicate-less one, which silently compressed media). It is
        // reverse-proxy friendly: a proxy that sees `Content-Encoding` passes
        // the response through untouched.
        {
            use tower_http::compression::CompressionLayer;
            use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};

            // Never compress file-body responses (downloads, inline previews, ZIP
            // exports). They carry `Content-Disposition` and advertise
            // `Accept-Ranges: bytes` + `Content-Length`; compressing them on the fly
            // would (a) re-encode multi-GB payloads on the CPU on every request with
            // no cached result, and (b) strip `Content-Length` and invalidate byte
            // ranges — breaking video/audio seek and download resume. API JSON and
            // static assets never set `Content-Disposition`, so they stay compressed.
            #[derive(Clone, Copy)]
            struct NotForDownloads;
            impl Predicate for NotForDownloads {
                fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
                where
                    B: http_body::Body,
                {
                    !response
                        .headers()
                        .contains_key(axum::http::header::CONTENT_DISPOSITION)
                }
            }

            let predicate = SizeAbove::new(256)
                .and(interfaces::middleware::has_representation_body)
                .and(NotForContentType::GRPC)
                .and(NotForContentType::SSE)
                // ── already-compressed raster images (SVG intentionally absent) ──
                .and(NotForContentType::const_new("image/jpeg"))
                .and(NotForContentType::const_new("image/png"))
                .and(NotForContentType::const_new("image/gif"))
                .and(NotForContentType::const_new("image/webp"))
                .and(NotForContentType::const_new("image/avif"))
                .and(NotForContentType::const_new("image/heic"))
                .and(NotForContentType::const_new("image/heif"))
                .and(NotForContentType::const_new("image/jp2"))
                .and(NotForContentType::const_new("image/x-icon"))
                .and(NotForContentType::const_new("image/vnd.microsoft.icon"))
                // ── audio / video families (already compressed) ──
                .and(NotForContentType::const_new("video/"))
                .and(NotForContentType::const_new("audio/"))
                // ── already-compressed web fonts; ttf/otf left compressible ──
                .and(NotForContentType::const_new("font/woff"))
                .and(NotForContentType::const_new("application/font-woff"))
                // ── archives & compressed containers ──
                .and(NotForContentType::const_new("application/zip"))
                .and(NotForContentType::const_new("application/gzip"))
                .and(NotForContentType::const_new("application/x-gzip"))
                .and(NotForContentType::const_new("application/x-tar"))
                .and(NotForContentType::const_new("application/x-7z-compressed"))
                .and(NotForContentType::const_new("application/x-rar-compressed"))
                .and(NotForContentType::const_new("application/x-bzip2"))
                .and(NotForContentType::const_new("application/zstd"))
                .and(NotForContentType::const_new("application/x-xz"))
                // ── zip-based document / app bundles (docx/xlsx/pptx, odf, epub…) ──
                .and(NotForContentType::const_new(
                    "application/vnd.openxmlformats-officedocument",
                ))
                .and(NotForContentType::const_new(
                    "application/vnd.oasis.opendocument",
                ))
                .and(NotForContentType::const_new("application/epub+zip"))
                .and(NotForContentType::const_new("application/java-archive"))
                .and(NotForContentType::const_new(
                    "application/vnd.android.package-archive",
                ))
                // ── PDF: streams are usually already deflated; often large ──
                .and(NotForContentType::const_new("application/pdf"))
                // ── opaque binary we couldn't identify ──
                .and(NotForContentType::const_new("application/octet-stream"))
                // ── file-body downloads carry Content-Disposition (see above) ──
                .and(NotForDownloads);

            // Explicit quality: the layer's default maps to Brotli QUALITY 11
            // (async-compression Level::Default → BrotliEncoderParams::default(),
            // brotli-8.0.2 encode.rs:323) — a deploy-grade setting that cost
            // ~90 ms of CPU per 64 KiB JSON response. Level 4 emits ~15 % more
            // bytes at ~1 % of the CPU (0.9 ms) — measured in
            // benches/STATIC-PRECOMPRESSED.md. Applies to gzip too (level 4,
            // the classic dynamic-content setting).
            app = app.layer(
                CompressionLayer::new()
                    .quality(tower_http::CompressionLevel::Precise(4))
                    .compress_when(predicate),
            );
        }

        // ── Security headers ─────────────────────────────────────────────────
        // Applied globally so every response (API, static, DAV, file bodies)
        // carries them. The policy decisions — and why the CSP differs for a
        // user-uploaded body, the SPA shell and everything else — live in
        // `interfaces::middleware::security_headers`, where they are also
        // unit-tested.
        app = app.layer(axum::middleware::from_fn(
            crate::interfaces::middleware::security_headers::security_headers_layer,
        ));

        // Warn once at startup if auth cookies are not Secure.
        // HttpOnly + SameSite protection is nullified over plain HTTP because tokens
        // travel in cleartext and can be intercepted by a network observer.
        if !crate::interfaces::api::cookie_auth::is_cookie_secure() {
            tracing::warn!(
                "⚠️  SECURITY: auth cookies are NOT marked Secure. \
             Tokens will be transmitted in plaintext over HTTP. \
             Set OXICLOUD_COOKIE_SECURE=true for any HTTPS deployment."
            );
        }

        // Provide the fully-built state to the router
        let app = app.with_state(app_state.clone());

        // Serve the entire surface under OXICLOUD_BASE_PATH when configured
        // (subpath deployments, e.g. https://host/oxicloud behind a reverse
        // proxy that forwards the prefix unstripped). A single `nest` here
        // prefixes every route merged above at once — API, DAV, WOPI,
        // Nextcloud, WebSocket and the SPA fallback included. Requests
        // outside the prefix 404 at this outer router, which is correct:
        // the origin root belongs to whatever else the proxy serves there.
        let app = if config.base_path.is_empty() {
            app
        } else {
            tracing::info!(
                base_path = %config.base_path,
                "serving the application under a URL base path"
            );
            // `nest` matches `{base}` and `{base}/…` but NOT the bare
            // `{base}/` (axum 0.8 treats the prefix-with-trailing-slash as
            // outside the nest), so register that one path explicitly as a
            // 308 to `{base}`, preserving any query string.
            let base = config.base_path.clone();
            let trailing_slash = format!("{base}/");
            let redirect_to_base = move |req: axum::extract::Request| {
                let base = base.clone();
                async move {
                    let target = match req.uri().query() {
                        Some(q) => format!("{base}?{q}"),
                        None => base,
                    };
                    axum::response::Redirect::permanent(&target)
                }
            };
            Router::new()
                .route(&trailing_slash, axum::routing::get(redirect_to_base))
                .nest(&config.base_path, app)
        };

        Ok(Self {
            router: app,
            state: app_state,
        })
    }
    pub fn router(&self) -> Router {
        self.router.clone()
    }
    pub fn state(&self) -> &Arc<common::di::AppState> {
        &self.state
    }
    /// Call after stopping acceptance and draining in-flight requests.
    pub async fn flush(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(tracker) = &self.state.last_seen_tracker {
            tracker.flush_now().await?;
        }
        Ok(())
    }
}
