use axum::{
    extract::{ConnectInfo, Json, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use std::net::SocketAddr;
use std::sync::Arc;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::application::dtos::session_dto::SessionsPageDto;
use crate::application::dtos::user_dto::{
    AuthResponseDto, ChangePasswordDto, LoginDto, OidcCallbackQueryDto, OidcExchangeDto,
    PublicUserDto, RefreshTokenDto, RegisterDto, SelfUserDto, SetupAdminDto, UpgradeToInternalDto,
};
use crate::application::ports::scope_ports::{Condition, Scope};
use crate::application::services::auth_application_service::{OidcCallbackResult, RegisterResult};
use crate::application::services::registration_policy::domain_allowed;
use crate::common::di::AppState;
use crate::interfaces::api::cookie_auth;
use crate::interfaces::api::policy_router::{GatedRouter, delete, get, patch, post, put};

/// Public AND scopeless. The two travel together: no credential exists
/// yet to carry a scope on a login or pre-auth flow, and the compile step
/// refuses `public` combined with an area in any case. Declaring both
/// states the scope axis rather than leaving it `Undefined`, which spec
/// generation refuses.
const PUBLIC_SCOPELESS: [Condition; 2] = [Condition::public(), Condition::scopeless()];

/// The caller's OWN profile and preferences.
const ACCOUNT: [Condition; 1] = [Condition::scope_by_verb(Scope::Account)];
/// The caller's OWN credentials and identities — passwords, sessions,
/// linked IdPs, the internal-account upgrade. Withheld from every
/// non-interactive ceiling, which is the whole mechanism by which an app
/// password cannot mint another one.
const SECURITY: [Condition; 1] = [Condition::scope_by_verb(Scope::Security)];
/// No scope required, declared. `logout` ends the caller's own session
/// and `dpop/bind` binds a key to it — § Deliberately scopeless argues
/// that any credential should be able to do both.
const SCOPELESS: [Condition; 1] = [Condition::scopeless()];
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::{AuthUser, CurrentUserId};
use crate::interfaces::middleware::trusted_proxy::client_ip_from_parts;
use crate::interfaces::middleware::trusted_proxy::request_origin;
use serde::Deserialize;

/// Public auth routes, no authentication required.
/// Returns the router AND its declarations.
///
/// Every route here is PUBLIC — reachable with no credential — and says so
/// per verb. Without that, the default policy is an authenticated user, so
/// the spec would claim a bearer these need, and `just openapi` reports
/// each one.
pub fn auth_public_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        // /status endpoint retired. The one unique signal it carried
        // (`initialized`) moved to `/api/config.initialized`; the
        // other three fields (admin_count, registration_allowed,
        // faces_enabled) were already duplicates or privacy leaks.
        // OIDC endpoints (all public). Provider-discovery used to live
        // at `/oidc/providers`; it was retired on feat/registration —
        // the same payload (plus `password`/`magic_link`/`registration`
        // sibling blocks) is now carried by `GET /api/config.auth.oidc`.
        // Resolve a pending flow so the SPA knows where to continue after
        // login, and how long it has. PUBLIC by necessity: the caller is
        // mid-login and holds no credential yet.
        .route(
            "/pending-flow/{token}",
            get(describe_pending_flow).policy(PUBLIC_SCOPELESS),
        )
        .route(
            "/oidc/authorize",
            get(oidc_authorize).policy(PUBLIC_SCOPELESS),
        )
        .route(
            "/oidc/callback",
            get(oidc_callback).policy(PUBLIC_SCOPELESS),
        )
        .route(
            "/oidc/exchange",
            post(oidc_exchange).policy(PUBLIC_SCOPELESS),
        )
        // OIDC Back-Channel Logout 1.0 — public (server-to-server call
        // from the IdP with a signed logout_token; no cookies, no CSRF).
        .route(
            "/oidc/backchannel-logout",
            post(oidc_backchannel_logout).policy(PUBLIC_SCOPELESS),
        )
        // Login-via-email — sends a magic-link to the user's email so
        // accounts with no other login credential can sign in.
        .route(
            "/magic-link/send",
            post(send_magic_link).policy(PUBLIC_SCOPELESS),
        )
}

/// Protected auth routes, require authentication (auth + CSRF middleware
/// must be applied by the caller in main.rs).
pub fn auth_protected_routes() -> GatedRouter<Arc<AppState>> {
    // A `GatedRouter` even though it declares nothing yet: these
    // operations are `account` (`/me*`) and `security`
    // (`change-password`, `upgrade-to-internal`) in § Areas, not
    // protocols, so PR 2 declares scopes here. Returning a bare `Router`
    // would mean no route in it could declare per verb.
    GatedRouter::new()
        // The grant step of a pending flow. `security` because completing
        // one MINTS A CREDENTIAL — the same reason `/app-passwords`
        // carries it, and the reason a pairing cannot grant itself
        // another: an app password never holds `security`.
        .route(
            "/pending-flow/{token}/options",
            get(pending_flow_options).policy(SECURITY),
        )
        .route(
            "/pending-flow/{token}/grant",
            post(grant_pending_flow).policy(SECURITY),
        )
        // Refusing is the other half of consenting. Same policy as the
        // grant: it mutates the same object, and a caller allowed to
        // complete a pairing is allowed to refuse it.
        .route(
            "/pending-flow/{token}/deny",
            post(deny_pending_flow).policy(SECURITY),
        )
        .route("/me", get(get_current_user).policy(ACCOUNT))
        .route("/me/image", put(update_user_image).policy(ACCOUNT))
        .route("/me/profile", patch(update_profile).policy(ACCOUNT))
        .route("/change-password", put(change_password).policy(SECURITY))
        .route(
            "/upgrade-to-internal",
            post(upgrade_to_internal).policy(SECURITY),
        )
        .route("/logout", post(logout).policy(SCOPELESS))
        // Self-service session management — the user-scoped mirror of
        // /api/admin/sessions. Protected, so the caller is already
        // authenticated and the scope is their own id by construction.
        .route("/sessions", get(list_own_sessions).policy(SECURITY))
        .route(
            "/sessions/{id}",
            // OUR `delete`, not axum's: `.policy()` needs the verb, and
            // revoking a session is credential management.
            delete(revoke_own_session).policy(SECURITY),
        )
        // Self-service OIDC identity linking — see
        // docs/plan/oidc-account-linking.md.
        .route("/oidc/link/start", post(oidc_link_start).policy(SECURITY))
        .route("/oidc/unlink", post(oidc_unlink).policy(SECURITY))
        .route("/dpop/bind", post(dpop_bind).policy(SCOPELESS))
}

/// Rate-limited auth routes, split out so main.rs can apply per-endpoint
/// rate limiting middleware independently.
pub fn login_route() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/login", post(login).policy(PUBLIC_SCOPELESS))
}

pub fn register_route() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/register", post(register).policy(PUBLIC_SCOPELESS))
}

pub fn refresh_route() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/refresh", post(refresh_token).policy(PUBLIC_SCOPELESS))
}

/// Public setup route, only active before the first admin is created.
pub fn setup_route() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/setup", post(setup_admin).policy(PUBLIC_SCOPELESS))
}

/// `OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS` gate, shared by the two
/// ways an account becomes internal on this deployment WITHOUT an admin:
/// `POST /api/auth/register` and `POST /api/auth/upgrade-to-internal`.
///
/// One function on purpose. The two were copies, and copies drift: a
/// subdomain rule or a normalisation fix applied to registration but not
/// to self-promotion would reopen the hole the upgrade gate exists to
/// close — an invitation becoming a way around the operator's policy.
/// Whatever this accepts for signup, it accepts for promotion.
///
/// The matching rule itself lives in
/// [`crate::application::services::registration_policy::domain_allowed`]
/// — this is only the audit + HTTP wrapper around it. The same
/// predicate answers `SelfUserDto::is_upgradable`, so what the server
/// accepts and what the SPA offers cannot disagree.
///
/// `audit_event` differs per caller because operators filter on it —
/// `auth.register_rejected` vs `user.upgrade_rejected` — and `user_id`
/// is `None` at registration, where no account exists yet.
fn require_registration_domain_allowed(
    allow_list: &[String],
    email: &str,
    audit_event: &'static str,
    user_id: Option<Uuid>,
) -> Result<(), AppError> {
    if domain_allowed(allow_list, email) {
        return Ok(());
    }
    let domain = email
        .split('@')
        .nth(1)
        .map(|d| d.trim().to_ascii_lowercase())
        .unwrap_or_default();
    // Audited at the `audit` target so operators can spot enumeration /
    // probe attempts — same shape as the magic-link domain rejection in
    // `magic_link_invite_service.rs`.
    tracing::info!(
        target: "audit",
        event = audit_event,
        reason = "domain_not_allowed",
        user_id = user_id.map(|id| id.to_string()).unwrap_or_default(),
        domain = %domain,
        "👮🏻‍♂️ refused: email domain not in \
         OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS",
    );
    Err(AppError::new(
        StatusCode::FORBIDDEN,
        "Registration is not open to this email domain.",
        "RegistrationDomainNotAllowed",
    ))
}

/// Register a new user account.
///
/// **Response shape depends on SMTP availability**:
///
/// - **SMTP configured** (`magic_link_invite_service` is wired): the
///   endpoint returns a **uniform 200** for both success and collision
///   (anti-enumeration). The "Registration request received" message
///   covers both branches honestly because successful email-only
///   signups receive a welcome magic-link. Real outcome recorded in
///   the `audit` channel as `auth.register` with `reason` one of
///   `created`, `email_taken`, `username_taken`.
/// - **SMTP not configured**: there is no welcome-mail cover story, so
///   the classic `201 + PublicUserDto` on success and `409` on collision
///   apply. Anti-enumeration would just be misleading UX (telling the
///   user to check an email that will never arrive). Email-only
///   signup is **503** in this mode because the user would otherwise
///   be stranded with an account they can't log into.
///
/// **Instance-wide policy stays visible** in both modes: when
/// registration is disabled by the admin or password registration is
/// disabled in OIDC-only mode, the endpoint returns **403** with a
/// clear message. These are instance-wide settings, not per-user
/// oracles — legitimate users deserve an actionable error.
#[utoipa::path(
    post,
    path = "/api/auth/register",
    request_body = RegisterDto,
    responses(
        (status = 200, body = Object, description = "Uniform registration response (SMTP configured, anti-enumeration mode)"),
        (status = 201, description = "User registered successfully (SMTP not configured)", body = PublicUserDto),
        (status = 400, description = "Validation error (malformed request body)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Registration disabled (admin setting or OIDC-only mode)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Username or email already taken (SMTP not configured)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 503, description = "Email-only signup requires SMTP to be configured", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — account creation precedes any credential to present.
    tag = "auth"
)]
pub async fn register(
    State(state): State<Arc<AppState>>,
    Json(dto): Json<RegisterDto>,
) -> Result<axum::response::Response, AppError> {
    // Uniform 200 response used in anti-enumeration mode (SMTP wired).
    let uniform_ok = || {
        let payload = serde_json::json!({
            "message": "Registration request received.",
        });
        (StatusCode::OK, Json(payload)).into_response()
    };

    // Verify auth service exists
    let auth_service = match state.auth_service.as_ref() {
        Some(service) => service,
        None => {
            tracing::error!("Auth service not configured");
            return Err(AppError::internal_error(
                "Authentication service not configured",
            ));
        }
    };

    // Block password registration when the policy forbids password
    // logins (OIDC-only mode OR `OXICLOUD_AUTH_METHODS` allowlist
    // without `password`). Email-only signup still works — the user
    // authenticates via magic-link or SSO on their first visit.
    if dto.password.is_some()
        && !auth_service
            .auth_application_service
            .is_password_login_allowed()
    {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Password registration is disabled by policy.",
            "PasswordRegistrationDisabled",
        ));
    }

    // Symmetric guard: when magic-link is off, an email-only signup has
    // no path to a session (there's no token to click). Refuse rather
    // than silently succeed and leave the user with an unusable account.
    if dto.password.is_none()
        && !auth_service
            .auth_application_service
            .is_magic_link_login_allowed()
    {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Email-only registration requires magic-link login, which is disabled.",
            "MagicLinkLoginDisabled",
        ));
    }

    // Admin disabled public registration globally — surface 403.
    if let Some(admin_svc) = state.admin_settings_service.as_ref()
        && !admin_svc.get_registration_enabled().await
    {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Public registration has been disabled by the administrator.",
            "RegistrationDisabled",
        ));
    }

    require_registration_domain_allowed(
        &state.core.config.auth.registration_allowed_email_domains,
        &dto.email,
        "auth.register_rejected",
        None,
    )?;

    // Email-only signup requires SMTP. Without it the welcome mail
    // can't be dispatched and the user is stranded with no way to log
    // in. 503 is the right response: instance-wide policy, no per-user
    // oracle leaked.
    let smtp_enabled = state.magic_link_invite_service.is_some();
    if dto.password.is_none() && !smtp_enabled {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "This server cannot send sign-in emails. Submit a password to create the account.",
            "SmtpRequired",
        ));
    }

    let was_passwordless = dto.password.is_none();
    let email = dto.email.clone();

    let result = match auth_service.auth_application_service.register(dto).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("Registration failed: {}", err);
            return Err(err.into());
        }
    };

    match result {
        RegisterResult::Created(user) => {
            // Email-only signup: dispatch the welcome magic-link with
            // a fresh browser-binding challenge (PR 22). Best-effort —
            // SMTP failures don't roll back the user.
            let challenge = cookie_auth::generate_magic_request_challenge();
            let login_ttl_secs = (state.core.config.magic_link.login_ttl_minutes * 60) as i64;
            if was_passwordless
                && let Some(invite) = state.magic_link_invite_service.as_ref()
                && let Err(e) = invite.send_login_link(&email, &challenge, None).await
            {
                tracing::warn!(
                    target: "audit",
                    event = "auth.register_welcome_mail_failed",
                    user_id = %user.id,
                    email = %email,
                    error = %e,
                    "register: welcome magic-link send failed (user created)",
                );
            }
            if smtp_enabled {
                // Anti-enumeration mode: hide success-vs-collision behind
                // the uniform "check your email" cover story. Attach the
                // browser-binding challenge cookie on every email-only
                // path — preserves the "did a mail go out" anti-enum
                // property at the cookie level too.
                let mut resp = uniform_ok();
                if was_passwordless {
                    cookie_auth::append_magic_request_cookie(
                        resp.headers_mut(),
                        &challenge,
                        login_ttl_secs,
                    );
                }
                Ok(resp)
            } else {
                // Classic mode: clear 201 + PublicUserDto so the frontend can
                // log the user in directly with the password they just
                // submitted. Unbox the DTO for the JSON serialisation.
                Ok((StatusCode::CREATED, Json(*user)).into_response())
            }
        }
        RegisterResult::UsernameTaken => {
            if smtp_enabled {
                Ok(uniform_ok())
            } else {
                Err(AppError::new(
                    StatusCode::CONFLICT,
                    "Username is already taken",
                    "UsernameTaken",
                ))
            }
        }
        RegisterResult::EmailTaken => {
            if smtp_enabled {
                Ok(uniform_ok())
            } else {
                Err(AppError::new(
                    StatusCode::CONFLICT,
                    "Email is already registered",
                    "EmailTaken",
                ))
            }
        }
    }
}

/// Authenticate with username and password.
///
/// On success, sets `oxicloud_access`, `oxicloud_refresh`, and `oxicloud_csrf`
/// HttpOnly cookies in addition to returning the tokens in the JSON body.
#[utoipa::path(
    post,
    path = "/api/auth/login",
    request_body = LoginDto,
    responses(
        (status = 200, description = "Login successful — tokens in body and cookies", body = AuthResponseDto),
        (status = 401, description = "Invalid credentials or password login disabled", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Account disabled", body = crate::interfaces::errors::ApiErrorBody),
        (status = 429, description = "Account temporarily locked (too many failed attempts)", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — this endpoint is what issues the bearer token.
    tag = "auth"
)]
pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(dto): Json<LoginDto>,
) -> Result<Response, AppError> {
    // Add detailed logging for debugging
    tracing::info!("Login attempt for user: {}", dto.username);

    // Verify auth service exists
    let auth_service = match state.auth_service.as_ref() {
        Some(service) => {
            tracing::info!("Auth service found, proceeding with login");
            service
        }
        None => {
            tracing::error!("Auth service not configured");
            return Err(AppError::internal_error(
                "Authentication service not configured",
            ));
        }
    };

    // ── Account lockout check ──────────────────────────────────────────
    // Reject immediately if (this account, this IP) has too many consecutive
    // failures. The IP is part of the key so an attacker flooding bad
    // passwords from one address cannot lock a legitimate user out of the
    // same account from a different address (issue #323). The check runs
    // BEFORE Argon2 to save CPU under brute-force attacks.
    let client_ip = client_ip_from_parts(&headers, Some(peer), false);
    if let Err(lockout_secs) = auth_service.login_lockout.check(&dto.username, &client_ip) {
        tracing::warn!(
            target: "audit",
            event = "auth.login",
            reason = "account_ip_locked",
            username = %dto.username,
            ip = %client_ip,
            lockout_secs = lockout_secs,
            "Login rejected: account temporarily locked for this IP"
        );
        return Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Account temporarily locked due to too many failed attempts. Try again in {} seconds.",
                lockout_secs
            ),
            "AccountLocked",
        ));
    }

    // Check if password login is allowed (composes the legacy OIDC-only
    // flag with the newer `OXICLOUD_AUTH_METHODS` allowlist). When
    // disabled, return `PasswordLoginDisabled` so the SPA can hide the
    // password field and surface the available fallback (magic-link or
    // SSO) instead of showing a generic "invalid credentials".
    if !auth_service
        .auth_application_service
        .is_password_login_allowed()
    {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Password login is disabled by policy.",
            "PasswordLoginDisabled",
        ));
    }

    // Extract the User-Agent once — the audit lines already carry
    // `client_ip` on the request-scope span; passing both to the
    // service lets `create_session` capture them on the row so the
    // admin panel can show *who logged in from where*.
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Try the normal login process
    match auth_service
        .auth_application_service
        .login(dto.clone(), Some(client_ip.clone()), user_agent.clone())
        .await
    {
        Ok(auth_response) => {
            // ── Successful login, reset lockout counter ──
            auth_service
                .login_lockout
                .record_success(&dto.username, &client_ip);

            tracing::info!("Login successful for user: {}", dto.username);
            // Log the response structure for debugging
            tracing::debug!("Auth response: {:?}", &auth_response);

            // Ensure the response has the expected fields
            if auth_response.access_token.is_empty() || auth_response.refresh_token.is_empty() {
                tracing::error!(
                    "Login response contains empty tokens for user: {}",
                    dto.username
                );
                return Err(AppError::internal_error(
                    "Error generating authentication tokens",
                ));
            }

            // ── Set HttpOnly cookies so the browser never stores tokens in JS ──
            let mut response = (StatusCode::OK, Json(&auth_response)).into_response();
            cookie_auth::append_auth_cookies(
                response.headers_mut(),
                &auth_response.access_token,
                &auth_response.refresh_token,
                auth_response.expires_in,
                state.core.config.auth.refresh_token_expiry_secs,
            );
            cookie_auth::append_csrf_cookie(response.headers_mut(), auth_response.expires_in);
            // Seed the SPA's DPoP-nonce cache so the first bound request
            // after login doesn't eat a `use_dpop_nonce` challenge → retry.
            // No-op when `dpop_mode = off`.
            cookie_auth::maybe_append_dpop_nonce_cookie(
                response.headers_mut(),
                &state.dpop_nonce_service,
                state.core.config.auth.dpop_mode,
            );

            // Diagnostic: warn when Secure cookies are set but the request
            // arrived over plain HTTP, the browser will reject them (#241).
            if cookie_auth::is_cookie_secure() {
                let is_tls = headers
                    .get("x-forwarded-proto")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|p| p.eq_ignore_ascii_case("https"));
                if !is_tls {
                    tracing::warn!(
                        "Login for '{}': Secure cookies are enabled but the request \
                         does not appear to be over HTTPS (no X-Forwarded-Proto: https). \
                         The browser may reject the cookies. Set OXICLOUD_COOKIE_SECURE=false \
                         in .env if you access OxiCloud via plain HTTP.",
                        dto.username,
                    );
                }
            }

            Ok(response)
        }
        Err(err) => {
            // ── Record failed attempt for lockout tracking ──
            auth_service
                .login_lockout
                .record_failure(&dto.username, &client_ip);
            tracing::error!("Login failed for user {}: {}", dto.username, err);
            // Remap the `require_verified_email` refusal (message
            // string comes from AuthApplicationService::login) into a
            // distinguished error_type and, critically, PIGGYBACK a
            // verification link on the successful-password proof: the
            // caller just showed they know the password, so we can
            // safely mint a verification magic-link for their address
            // without going through the anti-enum-fronted
            // `magic-link/send` (which would refuse `has_password`).
            //
            // This branch is reached ONLY when the password validated
            // successfully — the service checks `require_verified_email`
            // AFTER the password check specifically so an attacker
            // without the password can't discover an account's
            // verification state from the response shape.
            // Phase 4: the service refuses legacy login for
            // OPAQUE-migrated users with this exact message. Remap to a
            // stable `error_type` the SPA can branch on — a legit
            // caller reaching this branch would already have taken the
            // OPAQUE path (the SPA's login form calls
            // `/api/auth/opaque/login/lookup` first), so this response
            // primarily serves legacy clients and downgrade-attack
            // detection. 403 keeps the shape consistent with the other
            // policy refusals (PasswordLoginDisabled, EmailNotVerified).
            if err.kind == crate::domain::errors::ErrorKind::AccountDeactivated {
                // Gap 3: credentials matched but the account is
                // deactivated. Distinct error_type → SPA shows the real
                // reason ("Account deactivated — contact your
                // administrator") instead of the generic "Invalid
                // credentials" we return for bad passwords. 403 matches
                // the other post-credential-match policy refusals
                // above. See `auth_application_service::check_user_is_active`
                // for the ordering that keeps a wrong-password attempt
                // on a deactivated account indistinguishable from a
                // wrong-password attempt on an active one.
                return Err(AppError::new(
                    StatusCode::FORBIDDEN,
                    "Your account has been deactivated. Contact your administrator.",
                    "AccountDeactivated",
                ));
            }
            if err.message == "Password login refused: this account has migrated to OPAQUE" {
                return Err(AppError::new(
                    StatusCode::FORBIDDEN,
                    "Password login is no longer available for this account. Please sign in via the OPAQUE flow.",
                    "OpaqueLoginRequired",
                ));
            }
            if err.message == "Email not verified" {
                // Best-effort auto-send. We swallow any error and still
                // return the same EmailNotVerified response — the
                // frontend hint ("check your inbox") doubles as the
                // resend affordance if delivery didn't land.
                if let Some(invite_svc) = state.magic_link_invite_service.as_ref() {
                    // Re-look up the user by identifier (mirrors the
                    // service's login dispatch) to get the User entity
                    // that the verification helper needs. On any
                    // lookup failure we skip the send — attacker never
                    // sees the difference.
                    let lookup = if dto.username.contains('@') {
                        auth_service
                            .auth_application_service
                            .find_user_by_email(&dto.username)
                            .await
                    } else {
                        auth_service
                            .auth_application_service
                            .find_user_by_username(&dto.username)
                            .await
                    };
                    if let Ok(user) = lookup {
                        let challenge = cookie_auth::generate_magic_request_challenge();
                        let _ = invite_svc
                            .send_verification_link_authenticated(&user, &challenge)
                            .await;
                    }
                }
                return Err(AppError::new(
                    StatusCode::FORBIDDEN,
                    "Your email is not verified. We sent a verification link to your inbox.",
                    "EmailNotVerified",
                ));
            }
            Err(err.into())
        }
    }
}

/// Refresh an access token.
///
/// Accepts the refresh token from **either**:
/// 1. JSON body `{ "refresh_token": "..." }` (API clients / backward compat)
/// 2. HttpOnly `oxicloud_refresh` cookie (browsers)
///
/// Issues new access + refresh tokens and rotates all three auth cookies.
#[utoipa::path(
    post,
    path = "/api/auth/refresh",
    request_body(content = inline(RefreshTokenDto),
        description = "Optional — omit when using the HttpOnly cookie"),
    responses(
        (status = 200, description = "New tokens issued", body = AuthResponseDto),
        (status = 401, description = "Refresh token missing, expired, or revoked", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // No `bearerAuth` — the caller authenticates with the refresh token
    // (HttpOnly cookie or request body), which is a different credential
    // from the access token and deliberately usable once the access token
    // has expired. Empty rather than a scheme, because the spec declares
    // only `bearerAuth`.
    tag = "auth"
)]
pub async fn refresh_token(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    tracing::info!("Token refresh requested");

    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Try JSON body first (backward compat), then fall back to HttpOnly cookie
    let refresh_tok = serde_json::from_slice::<RefreshTokenDto>(&body)
        .ok()
        .map(|dto| dto.refresh_token)
        .or_else(|| cookie_auth::extract_cookie_value(&headers, cookie_auth::REFRESH_COOKIE))
        .ok_or_else(|| AppError::unauthorized("Refresh token required (JSON body or cookie)"))?;

    let dto = RefreshTokenDto {
        refresh_token: refresh_tok,
    };

    // Refresh rotates the session row — capture current IP + UA so the
    // NEW row's `created_ip`/`user_agent` reflect the latest observed
    // client (see `sessions.rotate_session`). Old row keeps its own
    // capture from creation time.
    let client_ip = client_ip_from_parts(&headers, Some(peer), false);
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let auth_response = auth_service
        .auth_application_service
        .refresh_token(dto, Some(client_ip), user_agent)
        .await?;

    tracing::info!("Token refresh successful, new token issued");

    let mut response = (StatusCode::OK, Json(&auth_response)).into_response();
    cookie_auth::append_auth_cookies(
        response.headers_mut(),
        &auth_response.access_token,
        &auth_response.refresh_token,
        auth_response.expires_in,
        state.core.config.auth.refresh_token_expiry_secs,
    );
    cookie_auth::append_csrf_cookie(response.headers_mut(), auth_response.expires_in);
    // Seed the SPA's DPoP-nonce cache — see the login handler above.
    cookie_auth::maybe_append_dpop_nonce_cookie(
        response.headers_mut(),
        &state.dpop_nonce_service,
        state.core.config.auth.dpop_mode,
    );
    Ok(response)
}

/// Return the authenticated user's profile, including cached storage usage.
#[utoipa::path(
    get,
    path = "/api/auth/me",
    responses(
        (status = 200, description = "Current user profile", body = SelfUserDto),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn get_current_user(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let user_id = auth_user.id;
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Storage usage is served from the cached `storage_used_bytes` column —
    // it is NOT recomputed here. Recomputing on this hot endpoint meant an
    // O(N) `SUM(size)` plus an `UPDATE` of `auth.users` on every single call
    // (one of the most frequent endpoints). The cached value is kept current
    // by the per-upload update and a periodic background reconciliation sweep
    // (see `StorageUsageService::start_reconciliation_job`).
    //
    // Semantics (`docs/plan/drive.md` §7): `storage_used_bytes` is the SUM
    // of `used_bytes` across the user's personal drives only. Shared drives
    // never count against this envelope — collaborating in a team drive
    // costs no personal bytes.
    //
    // Delegate to the shared `build_self_user_dto_for_id` — same code
    // path `PATCH /me/profile` and `POST /upgrade-to-internal` use so
    // all three self endpoints ship byte-for-byte identical shapes.
    // The DPoP-bound signal comes from the JWT `cnf.jkt` claim
    // (surfaced by the auth middleware into `AuthUser.dpop_jkt`);
    // when present the session that minted this JWT is bound and
    // the SPA can skip a redundant `/dpop/bind` call.
    let self_dto = auth_service
        .auth_application_service
        .build_self_user_dto_for_id(user_id, auth_user.dpop_jkt.is_some())
        .await?;

    Ok((StatusCode::OK, Json(self_dto)))
}

/// DTO for updating the user's profile image.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateUserImageDto {
    /// Image URL (https/http) or data URI (data:image/png|webp|jpeg;base64,…). Null to clear.
    pub image: Option<String>,
}

/// Change the current user's password.
#[utoipa::path(
    put,
    path = "/api/auth/change-password",
    request_body = ChangePasswordDto,
    responses(
        (status = 200, body = Object, description = "Password changed successfully"),
        (status = 400, description = "New password does not meet requirements", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated or current password incorrect", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    CurrentUserId(user_id): CurrentUserId,
    Json(dto): Json<ChangePasswordDto>,
) -> Result<impl IntoResponse, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Resolve the CURRENT session id from the refresh-token cookie so
    // the service layer can revoke every OTHER session (classic
    // password-change security posture) while keeping THIS session
    // alive — the SPA needs to hit `/api/auth/opaque/register/*`
    // immediately after this response to re-mint the OPAQUE envelope
    // under the new password. If we revoked the current session too
    // (the old behaviour), the follow-up register requests would 401
    // silently and the envelope would stay bound to the OLD password.
    //
    // Best-effort: an unauthenticated or cookie-less caller (a CLI
    // hitting this endpoint with just a bearer, no refresh cookie)
    // falls back to `None` → the service revokes ALL sessions, same
    // as the pre-refactor behaviour. That's the safer default when we
    // can't identify "this" session.
    let keep_session_id: Option<Uuid> = {
        let refresh_tok = cookie_auth::extract_cookie_value(&headers, cookie_auth::REFRESH_COOKIE);
        match refresh_tok {
            Some(tok) => auth_service
                .auth_application_service
                .get_session_id_by_refresh_token(&tok)
                .await
                .ok()
                .flatten(),
            None => None,
        }
    };

    match auth_service
        .auth_application_service
        .change_password(user_id, dto, keep_session_id)
        .await
    {
        Ok(()) => {
            // Drop cached Basic-auth verifications.
            //
            // The app passwords themselves SURVIVE a password change —
            // they are independent credentials with their own secrets, and
            // the cache key is `blake3(username:app_password)`, so the
            // account password never enters it. So this is not closing a
            // hole; it is making a password change mean what a user thinks
            // it means, and it costs one Argon2id per live Basic client.
            //
            // If app passwords should be REVOKED on a password change —
            // defensible, since a change is often the response to a
            // compromise — that is a policy decision and belongs in
            // `change_password` beside the session revocation, not here.
            // The eviction is then already in place for it.
            if let Some(ap_svc) = state.app_password_service.as_ref() {
                ap_svc.invalidate_auth_cache_for_user(user_id);
            }

            // Fire-and-forget security notification: password changed
            // at [now] from [client_ip]. Reaches the user out-of-band
            // so a compromised-account victim can notice and alert
            // their admin. SMTP delivery failures don't affect the
            // 200 response (the change already succeeded); the
            // service's own audit log tracks send outcomes.
            //
            // Runs on a background task so a slow SMTP handshake
            // (30-60 s under a marginal mail server) can't stall the
            // response to the SPA. Cloning the `Arc<MagicLinkInviteService>`
            // is a refcount bump; the User entity is re-fetched inside
            // the task from the same user_id we just verified.
            if let Some(invite_svc) = state.magic_link_invite_service.as_ref() {
                let client_ip = crate::interfaces::middleware::trusted_proxy::client_ip_from_parts(
                    &headers,
                    Some(peer),
                    false,
                )
                .to_string();
                let invite = invite_svc.clone();
                let auth = auth_service.auth_application_service.clone();
                tokio::spawn(async move {
                    // Refetch the user entity fresh — the change we
                    // just made rewrote the row (password_hash), and
                    // the notification method reads `is_active` +
                    // `is_oidc_user` + `email` off the entity to
                    // decide whether to send and where.
                    match auth.get_user_entity(user_id).await {
                        Ok(u) => {
                            let _ = invite
                                .send_password_changed_notification(&u, &client_ip)
                                .await;
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "audit",
                                event = "auth.password_changed_notification_lookup_failed",
                                user_id = %user_id,
                                error = %e.message,
                                "🔔 skipped notification: could not re-fetch user after change_password"
                            );
                        }
                    }
                });
            }
            Ok(StatusCode::OK)
        }
        Err(err) => {
            // Remap the same-as-current guard into a stable error_type
            // the SPA can surface as "pick a different one" without
            // needing to fall back to the generic 400 message. The
            // service returns InvalidInput; keep the 400 status but
            // swap the shape.
            if err.message == "New password must differ from the current password" {
                return Err(AppError::new(
                    StatusCode::BAD_REQUEST,
                    "New password must differ from the current password",
                    "PasswordUnchanged",
                ));
            }
            Err(err.into())
        }
    }
}

/// Convert the authenticated external user into a full internal
/// account. The caller must currently be `is_external = true`; on
/// success, `is_external` is flipped to `false`, a personal drive is
/// provisioned (atomic CTE via `PersonalDriveLifecycleHook`), and the
/// user's flags cache is invalidated so subsequent per-request guards
/// see the new state within cache-round-trip time.
///
/// Password policy:
///   * If the deployment offers magic-link login
///     (`OXICLOUD_AUTH_METHODS` includes `magic_link` AND OIDC is not
///     enabled AND SMTP is wired), the body's `password` field is
///     optional — an upgraded user without a password stays magic-
///     link-only for login.
///   * Otherwise, `password` is required — refused with 400
///     `error_type = "PasswordRequired"`.
///
/// Domain gate: the caller's email domain MUST be in
/// `OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS` (when non-empty).
/// Otherwise invitations would become a bypass of the operator's
/// self-registration policy. Refused with 403
/// `error_type = "RegistrationDomainNotAllowed"`.
///
/// Response: the updated `SelfUserDto` (same shape as `GET /me`) so the SPA
/// absorbs the post-upgrade state — new `storage_quota_bytes`,
/// `is_external = false`, updated OPAQUE / auth capability flags — in one
/// round trip without a follow-up `/me` fetch.
#[utoipa::path(
    post,
    path = "/api/auth/upgrade-to-internal",
    request_body = UpgradeToInternalDto,
    responses(
        (status = 200, description = "Upgrade succeeded — returns SelfUserDto (same shape as GET /me)", body = SelfUserDto),
        (status = 400, description = "Password missing / too short", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "OIDC user, or domain not in allowlist", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Already internal", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn upgrade_to_internal(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(dto): Json<UpgradeToInternalDto>,
) -> Result<impl IntoResponse, AppError> {
    let user_id = auth_user.id;
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Registration switch. SELF-promotion is self-registration by
    // another name: it turns an invited guest into a full internal
    // account with its own drive and quota, which is exactly what
    // `OXICLOUD_DISABLE_REGISTRATION` / the dashboard toggle exist to
    // stop. Without this the two controls diverged — an operator who
    // closed registration still had every outstanding invitation as an
    // open door, and with no domain allowlist configured there was no
    // barrier left on this path at all.
    //
    // Scope is the SELF path only. `admin_promote_external_to_internal`
    // deliberately has no such gate: an admin promoting someone is not
    // self-registration, and closing registration must not take an
    // administrative capability away.
    if let Some(admin_svc) = state.admin_settings_service.as_ref()
        && !admin_svc.get_registration_enabled().await
    {
        tracing::info!(
            target: "audit",
            event = "user.upgrade_rejected",
            reason = "registration_disabled",
            user_id = %user_id,
            "👮🏻‍♂️ upgrade refused: public registration is disabled on this deployment",
        );
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Public registration has been disabled by the administrator.",
            "RegistrationDisabled",
        ));
    }

    // Domain gate — the SAME check `register` applies, by construction:
    // an invitation must not become a way around the operator's
    // self-registration policy. A user whose domain is refused stays
    // external; they can still act on shared resources, but never own a
    // drive on this deployment.
    let allow_list = &state.core.config.auth.registration_allowed_email_domains;
    if !allow_list.is_empty() {
        // Only pay for the lookup when there is an allowlist to check
        // against. The service re-fetches the user inside
        // `upgrade_to_internal`; this extra id-lookup just extracts the
        // email.
        let email = auth_service
            .auth_application_service
            .get_user_by_id(user_id)
            .await
            .map(|dto| dto.email)?;
        require_registration_domain_allowed(
            allow_list,
            &email,
            "user.upgrade_rejected",
            Some(user_id),
        )?;
    }

    // Apply the upgrade. Service returns the updated `PublicUserDto`;
    // we discard it and rebuild the full self view via the shared
    // `build_self_user_dto_for_id` helper so the wire shape matches
    // `GET /me` and `PATCH /me/profile` byte-for-byte.
    let _ = auth_service
        .auth_application_service
        .upgrade_to_internal(user_id, dto)
        .await
        .map_err(|err| match err.message.as_str() {
            "Account is already internal" => {
                AppError::new(StatusCode::CONFLICT, err.message.clone(), "AlreadyInternal")
            }
            "SSO/OIDC accounts are managed by your identity provider" => {
                AppError::new(StatusCode::FORBIDDEN, err.message.clone(), "ManagedByIdP")
            }
            m if m.starts_with("Password is required") => AppError::new(
                StatusCode::BAD_REQUEST,
                err.message.clone(),
                "PasswordRequired",
            ),
            _ => AppError::from(err),
        })?;

    let self_dto = auth_service
        .auth_application_service
        .build_self_user_dto_for_id(user_id, auth_user.dpop_jkt.is_some())
        .await?;
    Ok((StatusCode::OK, Json(self_dto)))
}

/// Update the caller's profile (PR 24).
///
/// Fields are individually optional — absent = no change. Username is
/// **claim-once, immutable**: passing `username` when the caller
/// already has one is rejected with 409 (the DAV / NextCloud path
/// surface bakes username in as a stable identifier; renaming would
/// break clients). Given / family name are freely settable.
///
/// OIDC-linked users are rejected wholesale with 403 — their profile
/// is owned by the IdP.
#[utoipa::path(
    patch,
    path = "/api/auth/me/profile",
    request_body = crate::application::dtos::user_dto::UpdateProfileDto,
    responses(
        (status = 200, description = "Updated profile (SelfUserDto) — same shape as GET /me so the SPA sees the just-written state without a follow-up fetch", body = SelfUserDto),
        (status = 400, description = "Validation error (e.g. invalid handle format, empty given_name)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "OIDC-managed profile — edit at the IdP", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Username already claimed (immutable) or taken by another user", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn update_profile(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(dto): Json<crate::application::dtos::user_dto::UpdateProfileDto>,
) -> Result<impl IntoResponse, AppError> {
    let user_id = auth_user.id;
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Apply the patch. The service returns the updated `PublicUserDto`
    // internally; we discard it and re-fetch the full self view below
    // so the response matches `GET /me`'s `SelfUserDto` shape.
    //
    // Why SelfUserDto instead of PublicUserDto: a self-write endpoint
    // whose response mirrors GET /me lets the SPA update its session
    // store in one round trip. Returning a slim PublicUserDto would
    // force the SPA to follow up with GET /me anyway to observe the
    // just-written `ui_preferences` / `notify_on_share` / etc — those
    // fields live on SelfUserDto only, not on the public identity
    // slice. Same shape for both endpoints avoids "quiet lie" reads
    // where a client PATCHes and then reads a stale local value.
    let _ = auth_service
        .auth_application_service
        .update_profile_with_perms(user_id, dto, &state.locale_registry)
        .await?;

    // Rebuild via the shared helper so the wire shape matches
    // `GET /me` and `POST /upgrade-to-internal` byte-for-byte.
    let self_dto = auth_service
        .auth_application_service
        .build_self_user_dto_for_id(user_id, auth_user.dpop_jkt.is_some())
        .await?;
    Ok((StatusCode::OK, Json(self_dto)))
}

/// Set or clear the current user's profile image.
///
/// Body carries an image reference as either an HTTPS URL or a
/// data: URI (`data:image/png;base64,…`); `null` clears the stored
/// value and the SPA falls back to the initials-avatar renderer.
/// Validation (size cap, MIME allowlist, URL scheme) is enforced in
/// `AuthApplicationService::update_user_image`.
///
/// Response is an empty 200 — the SPA re-fetches `GET /me` on the
/// next session.load tick to pick up the new avatar reference.
#[utoipa::path(
    put,
    path = "/api/auth/me/image",
    request_body = UpdateUserImageDto,
    responses(
        (status = 200, description = "Image updated (or cleared when `image` was null)"),
        (status = 400, description = "Validation error (invalid data URI / unsupported MIME / oversized / malformed URL)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn update_user_image(
    State(state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Json(dto): Json<UpdateUserImageDto>,
) -> impl IntoResponse {
    let auth_service = match state.auth_service.as_ref() {
        Some(svc) => svc,
        None => {
            return AppError::internal_error("Authentication service not configured")
                .into_response();
        }
    };

    match auth_service
        .auth_application_service
        .update_user_image(user_id, dto.image)
        .await
    {
        Ok(_) => StatusCode::OK.into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/auth/sessions — the caller's own sessions.
///
/// The self-service half of `GET /api/admin/sessions`, and the same rows
/// through the same DTO — `SessionSummaryDto` already withholds what a
/// user must not see (`dto_never_leaks_oidc_sid` pins that the IdP
/// correlation handle stays out of the wire shape, not even a prefix), so
/// no second projection is needed and none is introduced.
#[utoipa::path(
    get,
    path = "/api/auth/sessions",
    // The handler reads all three off `ListOwnSessionsQueryDto` and always
    // has; they were simply never declared, so the generated TypeScript
    // typed this operation's query as `never` and no caller could page or
    // ask for revoked rows without bypassing the SDK. There is deliberately
    // no `user_id` here, unlike the admin twin: asking for someone else's
    // sessions is not a parameter this endpoint has.
    params(
        ("include_revoked" = Option<bool>, Query, description = "Include revoked / expired rows (default false)"),
        ("limit" = Option<i64>, Query, description = "Max rows to return (default 100, max 500)"),
        ("offset" = Option<i64>, Query, description = "Pagination offset")
    ),
    responses(
        (status = 200, body = SessionsPageDto, description = "The caller's sessions"),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn list_own_sessions(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(query): Query<crate::application::dtos::settings_dto::ListOwnSessionsQueryDto>,
) -> Result<impl IntoResponse, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    let limit = query.limit.unwrap_or(100).min(500);
    let offset = query.offset.unwrap_or(0);
    let include_revoked = query.include_revoked.unwrap_or(false);

    // The thumbprint is what lets the DTO flag `is_current` — "this is
    // the browser you are reading this in". More load-bearing here than
    // on the admin surface: a user revoking their own sessions needs to
    // know which row logs them out.
    let caller = crate::application::dtos::session_dto::SessionCaller {
        id: auth_user.id,
        dpop_jkt: auth_user.dpop_jkt.as_deref(),
        session_id: auth_user.token.session_id,
    };

    let mut sessions = auth
        .auth_application_service
        .list_own_sessions(caller, include_revoked, limit, offset)
        .await
        .map_err(AppError::from)?;

    // Fill in the country for every address in one pass, each distinct
    // address resolved once — a session list routinely repeats one.
    crate::application::ports::geolocation_ports::resolve_countries(
        state.ip_geolocation.as_deref().map(|g| g as _),
        sessions
            .iter_mut()
            .flat_map(|s| [s.created_ip.as_mut(), s.last_seen_ip.as_mut()])
            .flatten(),
    );

    Ok(Json(SessionsPageDto {
        sessions,
        limit,
        offset,
    }))
}

/// DELETE /api/auth/sessions/{id} — revoke one of the caller's own
/// sessions.
///
/// 404 both when the session does not exist and when it belongs to
/// someone else: see `revoke_own_session`, which decides that and audits
/// the real reason.
#[utoipa::path(
    delete,
    path = "/api/auth/sessions/{id}",
    params(("id" = String, Path, description = "Session UUID")),
    responses(
        (status = 200, body = Object, description = "Session revoked"),
        (status = 400, description = "Invalid UUID", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such session for this caller", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn revoke_own_session(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let session_id = Uuid::parse_str(&id).map_err(|_| AppError::bad_request("Invalid UUID"))?;
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    let caller = crate::application::dtos::session_dto::SessionCaller {
        id: auth_user.id,
        dpop_jkt: auth_user.dpop_jkt.as_deref(),
        session_id: auth_user.token.session_id,
    };
    auth.auth_application_service
        .revoke_own_session(caller, session_id)
        .await
        .map_err(AppError::from)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({ "message": "Session revoked" })),
    ))
}

/// Revoke the current session and clear auth cookies.
///
/// Accepts the refresh token from **either** a JSON body
/// `{ "refresh_token": "..." }` (API clients) or the `oxicloud_refresh`
/// HttpOnly cookie (browsers).
#[utoipa::path(
    post,
    path = "/api/auth/logout",
    request_body(content = inline(RefreshTokenDto),
        description = "Optional — omit when using the HttpOnly cookie"),
    responses(
        (status = 200, body = Object, description = "Logged out, auth cookies cleared"),
        (status = 401, description = "Not authenticated or refresh token missing", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn logout(
    State(state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // Extract the REFRESH token (not the access token) so the service can
    // look up and revoke the correct session.
    // Strategy: try JSON body first (API clients), then HttpOnly cookie (browsers).
    let refresh_token = serde_json::from_slice::<RefreshTokenDto>(&body)
        .ok()
        .map(|dto| dto.refresh_token)
        .or_else(|| cookie_auth::extract_cookie_value(&headers, cookie_auth::REFRESH_COOKIE))
        .ok_or_else(|| {
            AppError::unauthorized("Refresh token required for logout (JSON body or cookie)")
        })?;

    // Post-logout redirect URI = OxiCloud's `/login`. Must be registered on
    // the OIDC client (Keycloak: "Valid post logout redirect URIs"), else
    // the IdP will refuse the redirect and strand the user on its error page.
    // #117: a non-primary origin lands back on its own frontend; the primary
    // keeps base_url exactly (no change for single-origin deployments).
    let post_logout_redirect_uri = match auth_service
        .auth_application_service
        .oidc_config()
        .map(|c| c.redirect_for_origin(request_origin(&headers).as_deref()))
    {
        Some(r) if !r.is_primary => format!("{}/login", r.frontend_url),
        _ => format!("{}/login", state.core.config.base_url()),
    };

    let post_logout_url = auth_service
        .auth_application_service
        .logout(user_id, &refresh_token, &post_logout_redirect_uri)
        .await?;

    // Clear HttpOnly + CSRF cookies so the browser forgets the session
    // regardless of whether we also redirect to the IdP.
    let body = post_logout_url
        .map(|url| serde_json::json!({ "post_logout_url": url }))
        .unwrap_or_else(|| serde_json::json!({}));
    let mut response = (StatusCode::OK, axum::Json(body)).into_response();
    cookie_auth::append_clear_cookies(response.headers_mut());
    cookie_auth::append_clear_csrf_cookie(response.headers_mut());
    Ok(response)
}

/// Post-redirect DPoP bind DTO — only field is the JWK thumbprint.
#[derive(Debug, serde::Deserialize, ToSchema)]
pub struct DpopBindDto {
    /// Base64url SHA-256 of the canonical public-key JWK (RFC 7638) —
    /// exactly 43 characters, `[A-Za-z0-9_-]`.
    #[serde(rename = "dpop_jkt", alias = "dpopJkt")]
    pub dpop_jkt: String,
}

/// One-shot bind a DPoP JWK thumbprint to the caller's current session.
///
/// Purpose: post-redirect flows (OIDC callback, magic-link redemption)
/// create the session before the SPA has a chance to send its DPoP
/// keypair thumbprint. The SPA calls this endpoint immediately after
/// the redirect lands, so the session graduates from unbound to bound
/// before the first authenticated `/api/*` request.
///
/// Contract:
///   * 200 on success — session now carries the thumbprint.
///   * 400 if the thumbprint is malformed (wrong length / non-base64url).
///   * 409 if the session already carries a thumbprint (anti-downgrade
///         invariant per `docs/plan/dpop.md` — a bound session cannot be
///         re-bound to a different key).
///   * 401 if no session (auth middleware layer emits this).
#[utoipa::path(
    post,
    path = "/api/auth/dpop/bind",
    request_body = DpopBindDto,
    responses(
        (status = 200, body = Object, description = "Thumbprint bound"),
        (status = 400, description = "Malformed thumbprint", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Session already bound", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn dpop_bind(
    State(state): State<Arc<AppState>>,
    CurrentUserId(_user_id): CurrentUserId,
    headers: HeaderMap,
    Json(dto): Json<DpopBindDto>,
) -> Result<StatusCode, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // The auth middleware validates the access token but doesn't
    // expose the session id. Look it up via the refresh cookie —
    // same shape logout uses. Refresh cookie is HttpOnly + SameSite,
    // so an attacker who has the access token but not the refresh
    // cookie (theft window: seconds between token mint and refresh
    // cookie install) simply gets 400.
    let refresh_token = cookie_auth::extract_cookie_value(&headers, cookie_auth::REFRESH_COOKIE)
        .ok_or_else(|| AppError::unauthorized("Refresh cookie required to identify session"))?;
    let session_id = auth
        .auth_application_service
        .get_session_id_by_refresh_token(&refresh_token)
        .await?
        .ok_or_else(|| AppError::unauthorized("Session not found"))?;

    auth.auth_application_service
        .bind_dpop_jkt_to_session(session_id, &dto.dpop_jkt)
        .await?;

    Ok(StatusCode::OK)
}

/// OIDC Back-Channel Logout 1.0 receiver.
///
/// The IdP POSTs a signed `logout_token` JWT here when a user's SSO
/// session ends (they logged out elsewhere, admin revoked the session,
/// account was disabled). Body is `application/x-www-form-urlencoded`
/// per spec §2.5 with a single `logout_token` field.
///
/// Response codes are constrained by the spec (§2.8):
/// - 200 on successful processing (including a validated token that
///   matched no OxiCloud sessions — the notification is still "handled").
/// - 400 on any validation failure (bad signature, expired, missing
///   required claims, replay). We do NOT return 200 with an error body.
///
/// This endpoint is public: no auth middleware, no CSRF, no cookie.
/// The `logout_token` signature IS the authentication — an unsigned or
/// wrongly-signed token gets rejected by the OIDC service validator.
#[utoipa::path(
    post,
    path = "/api/auth/oidc/backchannel-logout",
    request_body(
        content_type = "application/x-www-form-urlencoded",
        description = "Form-encoded body with a single `logout_token` field (the signed JWT from the IdP)",
    ),
    responses(
        (status = 200, body = Object, description = "Logout notification accepted (0 or more sessions revoked)"),
        (status = 400, description = "logout_token missing, malformed, or failed validation — RFC 6749 §5.2 OAuth error body", body = crate::interfaces::errors::OAuthErrorResponse),
        (status = 503, description = "OIDC not configured on this deployment — RFC 6749 §5.2 OAuth error body", body = crate::interfaces::errors::OAuthErrorResponse),
    ),
    // Public — called by the IdP, not a user. Trust comes from the signed
    // `logout_token` JWT in the body, not from a session.
    tag = "auth"
)]
pub async fn oidc_backchannel_logout(
    State(state): State<Arc<AppState>>,
    axum::Form(form): axum::Form<BackchannelLogoutForm>,
) -> Response {
    let auth_service = match state.auth_service.as_ref() {
        Some(s) => s,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "error": "authentication_not_configured",
                    "error_description": "OIDC is not enabled on this deployment"
                })),
            )
                .into_response();
        }
    };

    match auth_service
        .auth_application_service
        .backchannel_logout(&form.logout_token)
        .await
    {
        Ok(revoked) => {
            tracing::info!(
                target: "audit",
                event = "oidc.backchannel_logout_accepted",
                revoked_count = revoked,
                "👮🏻‍♂️ OIDC backchannel-logout accepted"
            );
            // Spec §2.8: response body has no defined content. Empty JSON
            // object keeps content-type coherent and is cheap for the IdP
            // to skip.
            (StatusCode::OK, axum::Json(serde_json::json!({}))).into_response()
        }
        Err(e) => {
            // Log the real reason for operators; return a spec-compliant
            // 400 with a minimal error payload (spec §2.8 recommends
            // `application/json` with `error` + `error_description` per
            // OAuth 2.0 error style).
            tracing::warn!(
                target: "audit",
                event = "oidc.backchannel_logout_rejected",
                reason = %e,
                "👮🏻‍♂️ OIDC backchannel-logout rejected"
            );
            (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": "logout_token validation failed"
                })),
            )
                .into_response()
        }
    }
}

/// Form body carried by OIDC Back-Channel Logout notifications.
#[derive(Debug, serde::Deserialize)]
pub struct BackchannelLogoutForm {
    pub logout_token: String,
}

fn setup_already_initialized(username: &str) -> AppError {
    tracing::info!(
        target: "audit",
        event = "setup.rejected",
        reason = "already_initialized",
        attempted_username = %username,
        "👮🏻‍♂️ setup rejected: system already initialized",
    );
    AppError::new(
        StatusCode::FORBIDDEN,
        "System is already initialized. Use the admin panel to manage users.",
        "SystemAlreadyInitialized",
    )
}

/// One-time endpoint to create the first admin user.
///
/// Available only when the system is not yet initialized (no admin exists)
/// and password login is allowed.
/// Once the admin is created the endpoint permanently returns 403.
/// Uses an atomic "claim" operation so concurrent requests cannot both succeed.
#[utoipa::path(
    post,
    path = "/api/setup",
    request_body = SetupAdminDto,
    responses(
        (status = 201, description = "First admin created and system initialized", body = PublicUserDto),
        (status = 400, description = "Invalid username, email or password", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "System already initialized, or password login disabled (SSO-only installs bootstrap via OIDC)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Username or email already exists", body = crate::interfaces::errors::ApiErrorBody),
        (status = 500, description = "Auth service not configured or database error", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — first-run bootstrap. There is no admin yet to authenticate
    // as; the 403 arm is what closes it once one exists.
    tag = "auth"
)]
pub async fn setup_admin(
    State(state): State<Arc<AppState>>,
    Json(dto): Json<SetupAdminDto>,
) -> Result<impl IntoResponse, AppError> {
    tracing::info!("Setup admin request received for user: {}", dto.username);

    // 1. Verify auth service exists
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Authentication service not configured"))?;

    // 2. Verify admin settings service exists
    let admin_svc = state
        .admin_settings_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Admin settings service not configured"))?;

    // 3. Quick pre-check: if the system is already initialized, reject early
    //    (avoids Argon2 work on obviously-late requests). Also closed once
    //    an admin was bootstrapped via OIDC or the CLI (#112).
    if state.is_system_initialized().await? {
        return Err(setup_already_initialized(&dto.username));
    }

    // 3b. Refuse before claiming when policy forbids a password admin, so a
    //     rejected request never touches the claim (#112).
    auth_service
        .auth_application_service
        .ensure_setup_allowed(&dto.username)?;

    // 4. ATOMIC: claim initialization, only one concurrent request can win.
    //    We use Uuid::nil() as a placeholder because the admin user
    //    doesn't exist yet. It will be updated to the real id below.
    let claimed = admin_svc
        .try_claim_initialization(Uuid::nil())
        .await
        .map_err(|e| {
            tracing::error!("Failed to claim system initialization: {}", e);
            AppError::internal_error("Failed to claim system initialization")
        })?;

    if !claimed {
        return Err(setup_already_initialized(&dto.username));
    }

    // 5. Create the first admin user (we hold the exclusive claim).
    //    If creation fails (e.g. password < 8 chars, invalid username),
    //    release the claim so the operator can retry without dropping
    //    the DB. Without this rollback the placeholder claim persists
    //    with `updated_by = Uuid::nil()` and every retry bounces with
    //    "System is already initialized". AtalayaLabs/OxiCloud#677.
    let user = match auth_service
        .auth_application_service
        .setup_create_admin(dto.username.clone(), dto.email, dto.password)
        .await
    {
        Ok(u) => u,
        Err(e) => {
            tracing::error!("Setup admin creation failed: {}", e);
            // Best-effort release. If it fails we log and still return
            // the original error — the operator sees a clear message
            // and the log points at the follow-up cleanup.
            if let Err(release_err) = admin_svc.release_initialization_claim().await {
                tracing::error!(
                    target: "audit",
                    event = "setup.claim_release_failed",
                    reason = %release_err,
                    "🚨 setup admin failed AND claim rollback failed — manual DB cleanup required (DELETE FROM auth.admin_settings WHERE key='system_initialized')"
                );
            } else {
                tracing::info!(
                    target: "audit",
                    event = "setup.claim_released",
                    reason = %e,
                    "🔄 setup admin failed; released initialization claim so retries can proceed"
                );
            }
            return Err(AppError::from(e));
        }
    };

    // 5. Update the initialization record with the real admin user_id
    let real_user_id = Uuid::parse_str(&user.id).unwrap_or_default();
    if let Err(e) = admin_svc.mark_system_initialized(real_user_id).await {
        // Not fatal, the claim already prevents concurrent re-initialization,
        // and the "pending" marker is still "true" so the system stays locked.
        tracing::error!(
            "Created admin but failed to update initialized_by with real user id: {}",
            e
        );
    }

    tracing::info!(
        "System initialized: first admin '{}' created successfully",
        dto.username
    );

    Ok((StatusCode::CREATED, Json(user)))
}

// ============================================================================
// ============================================================================
// OIDC Handlers
// ============================================================================

/// Initiate OIDC authorization — redirects to the configured identity provider.
///
/// Generates PKCE, CSRF state, and nonce then issues a 302 redirect to the
/// provider's authorization endpoint.
#[utoipa::path(
    get,
    path = "/api/auth/oidc/authorize",
    params((
        "flow" = Option<String>,
        Query,
        description = "A pending flow to resume after the IdP round trip"
    )),
    responses(
        (status = 302, description = "Redirect to OIDC provider authorization URL"),
        (status = 404, description = "OIDC not enabled", body = crate::interfaces::errors::ApiErrorBody),
        (status = 503, description = "Auth service not configured", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — the entry point of the OIDC redirect dance, reached by a
    // browser that has no token yet.
    tag = "auth"
)]
pub async fn oidc_authorize(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    // A pairing that started before the user chose SSO. Without it an OIDC
    // login silently loses the continuation and the user lands on /files
    // with the client still waiting — the gap that appeared the moment the
    // NextCloud-specific `/login/v2/flow/{token}/oidc` route went away,
    // because that route was where the association used to be made.
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<impl IntoResponse, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    let auth_app = &auth_service.auth_application_service;

    if !auth_app.oidc_enabled() {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "OIDC is not enabled",
            "OidcDisabled",
        ));
    }

    // Prepare OIDC authorization flow (generates CSRF state, PKCE pair, nonce)
    let authorize_url = auth_app
        .prepare_oidc_authorize(
            params.get("flow").map(String::as_str),
            request_origin(&headers).as_deref(),
        )
        .await?;

    tracing::info!("OIDC authorize redirect generated");

    Ok(Redirect::temporary(&authorize_url))
}

/// Start a self-service OIDC linking flow for the currently-authenticated
/// user. Returns the authorize URL for the SPA to `window.location`
/// navigate to. Callback lands on the standard `/api/auth/oidc/callback`
/// which dispatches to the link branch based on the state cache's
/// `intent` field. See docs/plan/oidc-account-linking.md.
#[utoipa::path(
    post,
    path = "/api/auth/oidc/link/start",
    responses(
        // `Object`, not `serde_json::Value`, which emits an EMPTY schema.
        (status = 200, description = "Authorize URL to navigate the user to", body = Object),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "OIDC not enabled", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "User is already linked — unlink first", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn oidc_link_start(
    State(state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: HeaderMap,
) -> Result<impl IntoResponse, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let auth_app = &auth_service.auth_application_service;

    if !auth_app.oidc_enabled() {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "OIDC is not enabled",
            "OidcDisabled",
        ));
    }

    let authorize_url = auth_app
        .prepare_oidc_link(user_id, request_origin(&headers).as_deref())
        .await?;

    Ok(Json(serde_json::json!({
        "authorize_url": authorize_url,
    })))
}

/// Unlink the current user's OIDC identity. Refuses when the user has
/// no other credential (password / OPAQUE) — see plan doc for the
/// no-alternative-auth guard rationale.
#[utoipa::path(
    post,
    path = "/api/auth/oidc/unlink",
    responses(
        (status = 200, body = Object, description = "OIDC identity unlinked (or was already unlinked)"),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Refused — user has no other credential and would be locked out", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn oidc_unlink(
    State(state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
) -> Result<impl IntoResponse, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    // Translate the app-service's generic AccessDenied refusal into a
    // stable machine-readable `error_type` the SPA can switch on to
    // render the "set a password first" affordance. The app service
    // already emits the audit line with reason=no_alternative_auth;
    // this hop maps the domain error to a wire contract.
    match auth_service
        .auth_application_service
        .unlink_oidc(user_id)
        .await
    {
        Ok(()) => Ok(StatusCode::OK),
        Err(e) if e.kind == crate::domain::errors::ErrorKind::AccessDenied => Err(AppError::new(
            StatusCode::FORBIDDEN,
            e.message.clone(),
            "NoAlternativeAuth",
        )),
        Err(e) => Err(e.into()),
    }
}

/// Handle the OIDC provider callback.
///
/// Validates the `state` / PKCE / nonce, exchanges the code for tokens, then
/// redirects the browser to the frontend login route with a short-lived
/// exchange code (`/login?oidc_code=…`), which the SPA swaps for a session.
#[utoipa::path(
    get,
    path = "/api/auth/oidc/callback",
    params(
        ("code" = Option<String>, Query, description = "Authorization code from the OIDC provider"),
        ("state" = Option<String>, Query, description = "CSRF state value echoed by the provider"),
        ("error" = Option<String>, Query, description = "Sent instead of `code` when the provider refused the sign-in"),
    ),
    responses(
        (status = 302, description = "Redirect to frontend with one-time exchange code"),
        (status = 401, description = "OIDC validation failed (bad state, nonce, or code)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "OIDC not enabled", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — the IdP redirects the browser here. Trust comes from the
    // `state` / `nonce` validation, not from a bearer token.
    tag = "auth"
)]
pub async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<OidcCallbackQueryDto>,
) -> Result<impl IntoResponse, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    let auth_app = &auth_service.auth_application_service;

    if !auth_app.oidc_enabled() {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "OIDC is not enabled",
            "OidcDisabled",
        ));
    }

    // #117: the IdP redirected the browser to whichever listed redirect_uri the
    // flow used, so the callback's own request origin picks that entry's
    // frontend base. Unlisted/absent origin falls back to the primary. Computed
    // once here, reused by every redirect arm below.
    let frontend_url = auth_app
        .oidc_config()
        .unwrap()
        .redirect_for_origin(request_origin(&headers).as_deref())
        .frontend_url;

    if query.code.is_empty() {
        tracing::info!(
            target: "audit",
            event = "oidc.callback_rejected",
            reason = if query.error.is_some() { "idp_error" } else { "missing_code" },
            // Attacker-controllable: escaped by Debug, and bounded.
            idp_error = ?query.error.as_deref().map(|e| e.chars().take(64).collect::<String>()),
            "👮🏻‍♂️ OIDC callback without a code",
        );
        // The key is ours, never the IdP's text.
        return Ok(
            Redirect::temporary(&format!("{frontend_url}/login?login_error=sso_refused"))
                .into_response(),
        );
    }
    tracing::info!("OIDC callback received with code");

    // Capture IP + UA so the OIDC-minted session row lands populated
    // (admin panel would otherwise show "—" for SSO logins). Callback
    // is a browser-initiated GET after the IdP redirect, so peer is
    // the browser and User-Agent is the browser's.
    let client_ip = client_ip_from_parts(&headers, Some(peer), false);
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Exchange code, validate state/nonce/PKCE, authenticate user.
    // Any Err path (expired state on refresh, consumed code on replay,
    // anti-takeover email refusal, etc.) is caught below and turned
    // into a redirect to /login?login_error=<key> — a JSON 4xx here
    // would render as raw JSON in the browser since the caller is
    // mid-navigation from the IdP, not the SPA. The SPA login page
    // renders localized copy per key.
    let result = match auth_app
        .oidc_callback(
            &query.code,
            &query.state,
            &state.locale_registry,
            Some(client_ip),
            user_agent,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("OIDC callback failed: {}", e);
            // AccessDenied covers a refused token exchange, a bad ID token,
            // an account that may not sign in and disabled provisioning.
            // They share one neutral key so the page does not tell whether
            // an account exists; the audit line has the reason (#675).
            let reason = match e.kind {
                crate::domain::errors::ErrorKind::AccessDenied
                | crate::domain::errors::ErrorKind::AccountDeactivated => "sso_refused",
                _ => "callback_failed",
            };
            let redirect_url = format!("{}/login?login_error={}", frontend_url, reason);
            return Ok(Redirect::temporary(&redirect_url).into_response());
        }
    };

    match result {
        OidcCallbackResult::WebLogin {
            exchange_code,
            pending_flow,
        } => {
            // One redirect for every OIDC login, pairing or not. A pairing
            // rides back as `&flow=`, which the SPA resolves to a
            // destination through its own closed map — the token is a
            // handle, so nothing here aims the browser.
            //
            // The pairing arm this replaced completed the flow server-side
            // on a GET: no session, no consent, nothing binding it to the
            // browser that asked. A live IdP session therefore reached a
            // credential with no prompt at all. Now SSO lands on the same
            // grant step as every other login method.
            let mut redirect_url = format!("{frontend_url}/login?oidc_code={exchange_code}");
            if let Some(flow) = pending_flow.as_deref() {
                redirect_url.push_str(&format!("&flow={}", urlencoding::encode(flow)));
            }
            tracing::info!(
                has_pending_flow = pending_flow.is_some(),
                "OIDC login successful, redirecting with exchange code"
            );
            Ok(Redirect::temporary(&redirect_url).into_response())
        }
        // Self-service link flow completion — redirect the user back
        // to their profile with a query-param signal the SPA reads on
        // mount to render a toast + strip the param via history.
        // See docs/plan/oidc-account-linking.md § UX flow — link.
        OidcCallbackResult::LinkCompleted { user_id } => {
            let redirect_url = format!("{}/profile?linked=1", frontend_url);
            tracing::info!(
                user_id = %user_id,
                "OIDC link completed, redirecting to /profile?linked=1"
            );
            Ok(Redirect::temporary(&redirect_url).into_response())
        }
        OidcCallbackResult::LinkRefused { reason } => {
            let redirect_url = format!("{}/profile?link_error={}", frontend_url, reason);
            tracing::info!(
                reason = reason,
                "OIDC link refused, redirecting to /profile?link_error"
            );
            Ok(Redirect::temporary(&redirect_url).into_response())
        }
        // Redirect the browser back to the login page with a
        // machine-readable reason on the query string, mirroring the
        // LinkRefused → `/profile?link_error=<reason>` pattern above.
        // The browser is mid-redirect from the IdP; returning a 409
        // JSON body would leave the user staring at raw JSON. The SPA
        // login page reads `?login_error=<reason>` on mount, renders a
        // localized notice, and strips the param via history.replaceState.
        //
        // Reasons currently emitted (see auth_application_service.rs
        // auto-link decision tree): auto_link_disabled,
        // auto_link_email_not_verified, already_linked_elsewhere,
        // email_ambiguous.
        OidcCallbackResult::AutoLinkRefused { reason } => {
            let redirect_url = format!("{}/login?login_error={}", frontend_url, reason);
            tracing::info!(
                reason = reason,
                "OIDC auto-link refused, redirecting to /login?login_error"
            );
            Ok(Redirect::temporary(&redirect_url).into_response())
        }
        // Rejected-by-policy (e.g. `email_verified=false` while
        // `OXICLOUD_REQUIRE_VERIFIED_EMAIL=true`). Map each stable reason
        // to its own `login_error` key so the SPA can render targeted
        // copy — "verify your email at the IdP" instead of a misleading
        // generic "sign-in link expired" toast. See app service's OIDC
        // callback email-verification block for the reason enumeration.
        OidcCallbackResult::Rejected { reason } => {
            let key = match reason {
                "idp_asserts_unverified" => "email_not_verified_at_idp",
                "claim_absent_and_required" => "email_verification_required",
                // The only case the "link expired or already used" copy fits.
                "invalid_or_expired_state" => "callback_denied",
                // Future-proof fallback — a new backend reason without an
                // explicit map here lands on the generic bucket rather
                // than silently 200'ing the user through.
                _ => "sso_refused",
            };
            let redirect_url = format!("{}/login?login_error={}", frontend_url, key);
            tracing::info!(
                reason = reason,
                login_error = key,
                "OIDC callback rejected by policy, redirecting to /login?login_error"
            );
            Ok(Redirect::temporary(&redirect_url).into_response())
        }
    }
}

/// Exchange a one-time OIDC code for access + refresh tokens.
///
/// The frontend calls this after being redirected back with `?oidc_code=…`.
/// The exchange code is valid for a single use and expires in 60 s.
#[utoipa::path(
    post,
    path = "/api/auth/oidc/exchange",
    request_body = OidcExchangeDto,
    responses(
        (status = 200, description = "Tokens issued, auth cookies set", body = AuthResponseDto),
        (status = 401, description = "Exchange code invalid or expired", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — trades the one-time code minted by the OIDC callback for
    // tokens, so it necessarily runs before the caller holds one.
    tag = "auth"
)]
pub async fn oidc_exchange(
    State(state): State<Arc<AppState>>,
    Json(body): Json<OidcExchangeDto>,
) -> Result<Response, AppError> {
    let auth_service = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;

    let auth_response = auth_service
        .auth_application_service
        .exchange_oidc_token(&body.code)
        .map_err(|e| {
            tracing::warn!("OIDC token exchange failed: {}", e);
            AppError::from(e)
        })?;

    tracing::info!(
        "OIDC token exchange successful for user: {}",
        auth_response
            .user
            .full
            .user
            .username
            .as_deref()
            .unwrap_or(&auth_response.user.full.user.email)
    );

    // Set HttpOnly cookies for the browser
    let mut response = (StatusCode::OK, Json(&auth_response)).into_response();
    cookie_auth::append_auth_cookies(
        response.headers_mut(),
        &auth_response.access_token,
        &auth_response.refresh_token,
        auth_response.expires_in,
        state.core.config.auth.refresh_token_expiry_secs,
    );
    cookie_auth::append_csrf_cookie(response.headers_mut(), auth_response.expires_in);
    // Seed the SPA's DPoP-nonce cache — see the login handler above.
    cookie_auth::maybe_append_dpop_nonce_cookie(
        response.headers_mut(),
        &state.dpop_nonce_service,
        state.core.config.auth.dpop_mode,
    );
    Ok(response)
}

/// Request body for `POST /api/auth/magic-link/send`.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct SendMagicLinkDto {
    pub email: String,
    /// A pending flow to resume after the link is redeemed.
    ///
    /// Present when the sign-in started from `/login?flow=<token>` — a
    /// NextCloud pairing today. Without it the email path loses the
    /// continuation entirely: the user clicks the link, gets a session,
    /// lands on their files, and the client goes on polling a pairing
    /// nobody will ever complete.
    #[serde(default)]
    pub flow: Option<String>,
}

/// POST /api/auth/magic-link/send — request a sign-in link by email.
///
/// Always returns 200 with a uniform message regardless of outcome, so
/// the response shape doesn't leak account existence. The real outcome
/// (sent / no-account / has-credential / account-deactivated /
/// malformed-email) is recorded in the `audit` channel via
/// `MagicLinkInviteService::send_login_link`.
///
/// 503 only when the magic-link feature isn't configured at all
/// (SMTP env missing) — operators need to know about misconfiguration;
/// it's not a state an anonymous caller can probe via timing because
/// the absence of the entire feature is visible from any other
/// endpoint touching `/api/auth/magic-link/*`.
///
/// PR 12 rate limits:
/// - **Per-source-IP**, 200/hour — bounds the cost of one attacker
///   spreading low per-email volumes over many target addresses.
/// - **Per-target-email**, 5/hour, keyed on the normalised email —
///   stops the endpoint from being an email-bombing primitive against
///   a single known recipient.
/// Both caps return the uniform 200 (never 429 to anonymous callers,
/// otherwise the status itself becomes an enumeration oracle); the
/// real reason is recorded in the audit channel.
/// Authenticated callers (Authorization header or access cookie
/// present) bypass both limits.
#[utoipa::path(
    post,
    path = "/api/auth/magic-link/send",
    request_body = SendMagicLinkDto,
    responses(
        (status = 200, body = Object, description = "Uniform 'if an account exists, a link will be sent' response"),
        (status = 503, description = "Magic-link / SMTP is not configured on this server", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public — the caller is by definition not signed in; the whole point
    // is to mail them a way in.
    tag = "auth",
)]
pub async fn send_magic_link(
    State(state): State<Arc<AppState>>,
    req: axum::http::Request<axum::body::Body>,
) -> Result<Response, AppError> {
    let Some(invite_svc) = state.magic_link_invite_service.as_ref() else {
        return Err(AppError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Magic-link sign-in is not configured on this server",
            "ServiceUnavailable",
        ));
    };

    // Policy: `OXICLOUD_AUTH_METHODS` may forbid magic-link login even
    // when SMTP is wired (an operator might want the invite path — used
    // by admins to seed accounts — without offering it as a login
    // fallback). Refuse with the same anti-enum shape as any other
    // policy-gated endpoint.
    if let Some(auth) = state.auth_service.as_ref()
        && !auth.auth_application_service.is_magic_link_login_allowed()
    {
        return Err(AppError::new(
            StatusCode::FORBIDDEN,
            "Magic-link login is disabled by policy.",
            "MagicLinkLoginDisabled",
        ));
    }

    // Authentication signal — presence (not validity) of Bearer header
    // OR access cookie. We deliberately don't decode the JWT here: a
    // stale-cookie holder gets a 401 from any other endpoint they
    // touch, and the worst-case bypass of these anti-flood caps is a
    // narrow window where an attacker keeps a single expired cookie
    // alive. False-negatives (a logged-in user being rate-limited
    // resending to themselves) are the real cost we're avoiding.
    let headers = req.headers().clone();
    let is_authenticated = headers.contains_key(axum::http::header::AUTHORIZATION)
        || crate::interfaces::api::cookie_auth::extract_cookie_value(
            &headers,
            crate::interfaces::api::cookie_auth::ACCESS_COOKIE,
        )
        .is_some();

    let client_ip = crate::interfaces::middleware::rate_limit::extract_client_ip(&req);

    // Body parsing — manual because Request<Body> already consumed
    // any chance of a Json extractor. 4 KiB is generous for
    // `{ "email": "..." }`.
    let body_bytes = axum::body::to_bytes(req.into_body(), 4 * 1024)
        .await
        .map_err(|_| {
            AppError::new(
                StatusCode::BAD_REQUEST,
                "Request body too large or unreadable",
                "InvalidInput",
            )
        })?;
    let body: SendMagicLinkDto = serde_json::from_slice(&body_bytes).map_err(|e| {
        AppError::new(
            StatusCode::BAD_REQUEST,
            format!("Invalid JSON body: {e}"),
            "InvalidInput",
        )
    })?;

    // Login-identifier resolution. The DTO field is named `email` for
    // backwards-compat, but the value may be either an email address or
    // a username — dispatch matches the `POST /api/auth/login`
    // convention (`@` present → email, else → username). Username
    // lookups happen BEFORE rate-limiting so `alice` and
    // `alice@example.com` bucket on the same key; without this,
    // alternating shapes would double the effective per-email budget.
    //
    // Anti-enum: username misses fall through to `body.email` unchanged
    // and land in the malformed_email / no_account branches downstream,
    // both of which return the uniform 200 with an audit line.
    let resolved_email = if let Some(auth) = state.auth_service.as_ref() {
        auth.auth_application_service
            .resolve_login_identifier_to_email(&body.email)
            .await
            .unwrap_or_else(|| body.email.clone())
    } else {
        body.email.clone()
    };

    // Per-request browser-binding challenge (PR 22). Generated for
    // every request and set as a cookie on every 200 response —
    // including the silent-rate-limit paths — so the cookie's
    // presence is uniform and can't be used as an enumeration oracle.
    // The corresponding token row only carries the challenge when a
    // token is actually minted; cookie-without-token simply fails to
    // match on the eventual redemption.
    let challenge = cookie_auth::generate_magic_request_challenge();
    let login_ttl_secs = (state.core.config.magic_link.login_ttl_minutes * 60) as i64;
    let challenge_for_closure = challenge.clone();

    let uniform_ok = || {
        let payload = serde_json::json!({
            "message": "If an account exists for that email, a sign-in link will be sent.",
        });
        let mut resp = (StatusCode::OK, Json(payload)).into_response();
        cookie_auth::append_magic_request_cookie(
            resp.headers_mut(),
            &challenge_for_closure,
            login_ttl_secs,
        );
        resp
    };

    if !is_authenticated {
        // Per-IP backstop fires first — covers the case where an
        // attacker iterates many distinct emails to spread the
        // per-email budget thin.
        if state
            .magic_link_send_per_ip_rate_limiter
            .check_and_increment(&client_ip)
            .is_err()
        {
            tracing::warn!(
                target: "audit",
                event = "auth.magic_link_send",
                reason = "rate_limited_ip",
                ip = %client_ip,
                "Per-IP rate limit exceeded on /api/auth/magic-link/send"
            );
            return Ok(uniform_ok());
        }

        // Per-target-email cap, keyed on the normalised form so
        // casing/IDN-host tricks don't multiply the budget. Malformed
        // addresses skip this check and fall through to the service,
        // which records its own audit entry under reason="malformed_email".
        // Buckets on the RESOLVED email (post-username lookup) so
        // username and email inputs for the same account share one
        // budget — see resolve_login_identifier_to_email() above.
        if let Ok(normalised) =
            crate::domain::services::email_normalize::normalize_email(&resolved_email)
            && state
                .magic_link_send_per_email_rate_limiter
                .check_and_increment(&normalised)
                .is_err()
        {
            tracing::warn!(
                target: "audit",
                event = "auth.magic_link_send",
                reason = "rate_limited_email",
                ip = %client_ip,
                "Per-target-email rate limit exceeded on /api/auth/magic-link/send"
            );
            return Ok(uniform_ok());
        }
    }

    // The service swallows every operational outcome and logs the truth
    // via the audit channel; we surface only an internal error (DB down,
    // etc.). Anti-enumeration means we always return the same body.
    // We pass the resolved email — if the caller sent a username, the
    // service sees the corresponding address; if the caller sent a
    // bare unknown identifier, the service still audits it as
    // malformed_email / no_account.
    invite_svc
        // The pairing the user was in the middle of, if any. Stored on the
        // token row rather than put in the emailed URL, so a crafted
        // redemption cannot aim at someone else's flow.
        .send_login_link(&resolved_email, &challenge, body.flow.as_deref())
        .await
        .map_err(AppError::from)?;

    Ok(uniform_ok())
}

#[cfg(test)]
mod oidc_callback_error_tests {
    use super::*;
    use crate::common::config::AppConfig;
    use crate::common::di::{AppServiceFactory, Bootstrap};
    use axum::{Router, extract::connect_info::MockConnectInfo, routing};
    use tower::ServiceExt;

    /// An IdP that refuses every token request, as on a wrong client secret.
    async fn refusing_idp() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/auth"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
        });
        let idp = Router::new()
            .route(
                "/.well-known/openid-configuration",
                routing::get(move || async move { Json(discovery) }),
            )
            .route(
                "/token",
                routing::post(|| async { (StatusCode::BAD_REQUEST, "invalid_client") }),
            );
        tokio::spawn(async move { axum::serve(listener, idp).await });
        issuer
    }

    async fn app_state(issuer_url: String, dir: &std::path::Path) -> Arc<AppState> {
        let mut config = AppConfig {
            storage_path: dir.to_path_buf(),
            ..AppConfig::default()
        };
        config.oidc.enabled = true;
        config.oidc.issuer_url = issuer_url;
        config.oidc.frontend_url = "http://app.test".into();
        let lazy = || {
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(200))
                .connect_lazy("postgres://none@127.0.0.1:1/none")
                .expect("lazy pool")
        };
        Arc::new(
            AppServiceFactory::with_config(
                config.storage_path.clone(),
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("frontend/static/locales"),
                config,
            )
            .build_app_state(
                Some(crate::infrastructure::db::DbPools {
                    primary: lazy(),
                    maintenance: lazy(),
                }),
                Bootstrap::SpecOnly,
            )
            .await
            .expect("service graph builds without a database"),
        )
    }

    /// Where the browser ends up, or the status when it is not redirected.
    async fn landing(state: &Arc<AppState>, query: &str) -> String {
        let response = Router::new()
            .route("/cb", routing::get(oidc_callback))
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))))
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::get(format!("/cb?{query}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        match response.headers().get("location") {
            Some(location) => location.to_str().unwrap().to_string(),
            None => response.status().to_string(),
        }
    }

    /// #675: a refusal by the IdP left the browser on a raw 400, because the
    /// query has no `code`.
    #[tokio::test]
    async fn an_idp_refusal_lands_on_the_login_page() {
        let dir = tempfile::tempdir().unwrap();
        let state = app_state("http://127.0.0.1:1".into(), dir.path()).await;
        for query in [
            "error=access_denied&state=x",
            "error=%3Cscript%3E&error_description=secret",
            "",
        ] {
            assert_eq!(
                landing(&state, query).await,
                "http://app.test/login?login_error=sso_refused",
                "query: {query}"
            );
        }
    }

    /// #675: a refused token exchange (wrong client secret, redirect URI
    /// mismatch) was shown as "link expired or already used".
    #[tokio::test]
    async fn a_refused_token_exchange_is_not_reported_as_an_expired_link() {
        let dir = tempfile::tempdir().unwrap();
        let state = app_state(refusing_idp().await, dir.path()).await;
        let auth = &state
            .auth_service
            .as_ref()
            .unwrap()
            .auth_application_service;
        let authorize_url = auth.prepare_oidc_authorize(None, None).await.unwrap();
        let oidc_state = authorize_url
            .split('&')
            .find_map(|p| p.strip_prefix("state="))
            .unwrap();
        let query = format!("code=any&state={oidc_state}");

        assert_eq!(
            landing(&state, &query).await,
            "http://app.test/login?login_error=sso_refused"
        );
        // The state is consumed now: here the expired-link copy is right.
        assert_eq!(
            landing(&state, &query).await,
            "http://app.test/login?login_error=callback_denied"
        );
    }
}

#[cfg(test)]
mod registration_domain_gate_tests {
    //! The HTTP wrapper only. The matching rule itself is pinned in
    //! `application::services::registration_policy` — duplicating those
    //! cases here would recreate, in tests, the very split this
    //! refactor removed from the production code.
    use super::require_registration_domain_allowed;
    use uuid::Uuid;

    const EVENT: &str = "test.rejected";

    #[test]
    fn an_allowed_domain_passes_through() {
        let list = vec!["example.com".to_string()];
        assert!(require_registration_domain_allowed(&list, "bob@example.com", EVENT, None).is_ok());
    }

    #[test]
    fn the_rejection_is_a_403_with_a_stable_error_type() {
        // The SPA switches on `error_type`, not on the message, and both
        // callers must produce the same one so a client can treat
        // "refused signup" and "refused promotion" alike.
        let list = vec!["example.com".to_string()];
        let err = require_registration_domain_allowed(
            &list,
            "mallory@evil.test",
            EVENT,
            Some(Uuid::nil()),
        )
        .expect_err("off-allowlist domain must be refused");
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(err.error_type, "RegistrationDomainNotAllowed");
    }
}

/// GET /api/auth/pending-flow/{token} — what a pending flow is, and its deadline.
///
/// The SPA calls this when it sees `?flow=<token>` on the login page, and
/// uses `kind` to pick a destination from a CLOSED map in its own code.
/// That is the security property: the caller controls which flow, never
/// where the browser lands. Returning a URL here instead would put a
/// server-supplied navigation target in the response, which is safe today
/// and one refactor away from not being.
///
/// `expires_in_secs` is what the deadline copy needs. An expired or unknown
/// flow is a 404, and the SPA must present that as "start again from your
/// client" rather than offering a retry — the client polls the OLD token
/// and cannot be told about a new one, because this flow has no
/// front-channel back to it.
///
/// **Deliberately says nothing about who started the flow**, since the
/// caller is unauthenticated. It reveals only that a pairing is pending and
/// how long it has, which the holder of the token already knows.
#[utoipa::path(
    get,
    path = "/api/auth/pending-flow/{token}",
    params(("token" = String, Path, description = "Pending-flow token from the client")),
    responses(
        (status = 200, description = "The flow's kind and remaining lifetime", body = crate::application::dtos::user_dto::PendingFlowDto),
        (status = 404, description = "No such flow, or it expired — start again from the client", body = crate::interfaces::errors::ApiErrorBody),
        (status = 503, description = "NextCloud compatibility is disabled", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn describe_pending_flow(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Result<Json<crate::application::dtos::user_dto::PendingFlowDto>, AppError> {
    let nextcloud = state.nextcloud.as_ref().ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NextCloud compatibility is not enabled.",
            "NextcloudDisabled",
        )
    })?;

    let info = nextcloud.login_flow.describe(&token).ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::NOT_FOUND,
            "This request has expired. Start again from your client.",
            "PendingFlowNotFound",
        )
    })?;

    Ok(Json(crate::application::dtos::user_dto::PendingFlowDto {
        kind: info.kind.as_str().to_string(),
        expires_in_secs: info.expires_in_secs,
    }))
}

/// GET /api/auth/pending-flow/{token}/options — what the grant step renders.
///
/// Authenticated, unlike the public `pending-flow` lookup, because the
/// drives are the caller's.
#[utoipa::path(
    get,
    path = "/api/auth/pending-flow/{token}/options",
    params(("token" = String, Path, description = "Pending-flow token")),
    responses(
        (status = 200, description = "Drives, suggested scopes, and whether this browser opened the flow", body = crate::application::dtos::user_dto::PendingFlowOptionsDto),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such flow, or it expired", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn pending_flow_options(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(token): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, AppError> {
    // The trait that carries `list_folders_with_perms`.
    use crate::application::services::nextcloud_login_flow_service::BrowserClaim;

    let nextcloud = state.nextcloud.as_ref().ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NextCloud compatibility is not enabled.",
            "NextcloudDisabled",
        )
    })?;

    let info = nextcloud.login_flow.describe(&token).ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::NOT_FOUND,
            "This request has expired. Start again from your client.",
            "PendingFlowNotFound",
        )
    })?;

    // The agent captured on the BACKCHANNEL at initiate — the client's own
    // request. Everything since has been this browser, so reading the
    // request's own agent here would describe the browser instead.
    let client_ua = nextcloud.login_flow.client_user_agent(&token);
    let profile =
        crate::application::services::nextcloud_client_profile::profile_for(client_ua.as_deref());

    let presented = flow_browser_nonce(&headers, &token);
    let claim = nextcloud
        .login_flow
        .claim_browser(&token, presented.as_deref());
    let browser_matches = matches!(claim, BrowserClaim::Claimed { .. } | BrowserClaim::Matches);
    let set_cookie = match &claim {
        BrowserClaim::Claimed { nonce } => Some(flow_cookie(&token, nonce)),
        _ => None,
    };

    let (drives, home_idx) = drives_and_home(&state, user.id).await?;

    let mut out: Vec<crate::application::dtos::user_dto::PendingFlowDriveDto> = drives
        .iter()
        .enumerate()
        .map(
            |(i, d)| crate::application::dtos::user_dto::PendingFlowDriveDto {
                id: d.id.clone(),
                name: d.name.clone(),
                is_home: home_idx == Some(i),
            },
        )
        .collect();
    // Home first, matching the convention the old picker encoded through
    // `loop.first`.
    if let Some(idx) = home_idx
        && idx != 0
        && idx < out.len()
    {
        let home = out.remove(idx);
        out.insert(0, home);
    }

    let body = Json(crate::application::dtos::user_dto::PendingFlowOptionsDto {
        drives: out,
        suggested_scopes: crate::application::services::nextcloud_client_profile::suggested_scopes(
            client_ua.as_deref(),
        )
        .to_wire(),
        client_name: profile.map(|p| p.label),
        client_user_agent: client_ua,
        browser_matches,
        expires_in_secs: info.expires_in_secs,
    });

    // Claiming is what BINDS the flow to a browser, so the nonce has to
    // come back as a cookie — otherwise the server remembers a binding the
    // browser can never present, and every later request looks like a
    // different browser.
    let mut response = axum::response::IntoResponse::into_response(body);
    if let Some(cookie) = set_cookie
        && let Ok(value) = axum::http::HeaderValue::from_str(&cookie)
    {
        response
            .headers_mut()
            .append(axum::http::header::SET_COOKIE, value);
    }
    Ok(response)
}

/// POST /api/auth/pending-flow/{token}/deny — refuse a pairing.
///
/// **Not cosmetic.** Walking away from the consent step leaves the token
/// live for the rest of its TTL, completable by anyone still holding it.
/// Refusing drops it immediately.
///
/// Answers 200 whether or not a flow was there. The caller refused; that
/// the token had already expired is not their problem to resolve, and
/// distinguishing the two would tell an unauthenticated prober which
/// tokens are live — the one thing this endpoint must not do.
#[utoipa::path(
    post,
    path = "/api/auth/pending-flow/{token}/deny",
    params(("token" = String, Path, description = "Pending-flow token")),
    responses(
        (status = 200, description = "Refused; the token can no longer be completed"),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn deny_pending_flow(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Result<StatusCode, AppError> {
    let nextcloud = state.nextcloud.as_ref().ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NextCloud compatibility is not enabled.",
            "NextcloudDisabled",
        )
    })?;

    let removed = nextcloud.login_flow.deny(&token);
    tracing::info!(
        target: "audit",
        event = "nc_login_flow.denied",
        reason = if removed { "refused_by_user" } else { "already_gone" },
        caller_id = %user.id,
        "👮🏻‍♂️ Pairing refused at the consent step"
    );

    Ok(StatusCode::NO_CONTENT)
}

/// The binding cookie for one flow.
///
/// `HttpOnly` and `SameSite=Lax`: the nonce is never read by script, and
/// Lax still arrives on the top-level navigation that brings a user back
/// from an IdP or an email link — which is exactly when the binding has to
/// be presented.
///
/// Scoped to the flow endpoints so it is not sent anywhere else, and capped
/// near the flow's own lifetime: a binding that outlived its flow would be a
/// cookie with nothing left to protect.
fn flow_cookie(token: &str, nonce: &str) -> String {
    let name = format!("oxicloud_flow_{}", &token[..token.len().min(16)]);
    format!("{name}={nonce}; Path=/api/auth/pending-flow; HttpOnly; SameSite=Lax; Max-Age=900")
}

/// The caller's default drive, and the drives they can reach.
///
/// One home answer shared by the two pairing endpoints: the options
/// listing marks `is_home` with it, and the grant NORMALISES against it.
/// Two copies would be two chances for them to disagree about which drive
/// needs a chroot marker, and disagreeing is what produces a credential
/// that authenticates and is then refused on every request.
async fn drives_and_home(
    state: &Arc<AppState>,
    user_id: uuid::Uuid,
) -> Result<
    (
        Vec<crate::application::dtos::folder_dto::FolderDto>,
        Option<usize>,
    ),
    AppError,
> {
    use crate::application::ports::folder_ports::FolderUseCase;

    let drives = state
        .applications
        .folder_service
        .list_folders_with_perms(None, user_id)
        .await
        .map_err(AppError::from)?;

    let home_idx =
        crate::domain::repositories::drive_repository::position_of_user_home_root_folder(
            state.drive_repo.as_ref(),
            user_id,
            &drives,
            |f| uuid::Uuid::parse_str(&f.id).ok(),
        )
        .await;

    Ok((drives, home_idx))
}

/// Read this flow's browser nonce from the cookie jar.
///
/// Named per flow so two concurrent pairings in one browser cannot
/// overwrite each other's binding.
fn flow_browser_nonce(headers: &axum::http::HeaderMap, token: &str) -> Option<String> {
    let name = format!("oxicloud_flow_{}", &token[..token.len().min(16)]);
    headers
        .get(axum::http::header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// POST /api/auth/pending-flow/{token}/grant — complete a pairing.
///
/// **POST, never GET.** A GET that mints a credential is prefetchable and
/// embeddable, which is most of what makes a one-click grant dangerous.
///
/// Refuses when this browser is not the one that opened the login URL
/// unless `confirmed_other_browser` is set. In Login Flow v2 whoever holds
/// the token can be granted, so a link sent to an already-signed-in victim
/// would otherwise hand a credential over on one click — already
/// exploitable today on the OIDC path, where a live IdP session reaches the
/// grant step with no prompt. The confirmation does not make that
/// impossible, but it stops it being silent, and it is the same posture
/// `redeem_magic_link` takes with `cross_browser_confirmed`.
#[utoipa::path(
    post,
    path = "/api/auth/pending-flow/{token}/grant",
    params(("token" = String, Path, description = "Pending-flow token")),
    request_body = crate::application::dtos::user_dto::PendingFlowGrantDto,
    responses(
        (status = 200, description = "Paired — the client's poll now succeeds", body = crate::application::dtos::user_dto::PendingFlowGrantedDto),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Another browser opened this request and it was not confirmed", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such flow, or it expired", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "auth"
)]
pub async fn grant_pending_flow(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(token): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    Json(request): Json<crate::application::dtos::user_dto::PendingFlowGrantDto>,
) -> Result<Json<crate::application::dtos::user_dto::PendingFlowGrantedDto>, AppError> {
    use crate::application::services::nextcloud_login_flow_service::BrowserClaim;

    let nextcloud = state.nextcloud.as_ref().ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NextCloud compatibility is not enabled.",
            "NextcloudDisabled",
        )
    })?;

    if nextcloud.login_flow.describe(&token).is_none() {
        return Err(AppError::new(
            axum::http::StatusCode::NOT_FOUND,
            "This request has expired. Start again from your client.",
            "PendingFlowNotFound",
        ));
    }

    let presented = flow_browser_nonce(&headers, &token);
    let claim = nextcloud
        .login_flow
        .claim_browser(&token, presented.as_deref());
    if matches!(claim, BrowserClaim::Mismatch) && !request.confirmed_other_browser {
        tracing::info!(
            target: "audit",
            event = "nc_login_flow.grant_rejected",
            reason = "other_browser_unconfirmed",
            caller_id = %user.id,
            "👮🏻‍♂️ Pairing grant refused: a different browser opened this request"
        );
        return Err(AppError::new(
            axum::http::StatusCode::CONFLICT,
            "This request was started in another browser. Confirm to continue.",
            "PendingFlowOtherBrowser",
        ));
    }

    // **The default drive gets NO chroot marker**, whether or not the
    // caller asked for one.
    //
    // A drive id puts `~{uuid}` in the Basic-auth login name, and
    // `SharedNcSession` then requires the DAV path's user segment to equal
    // that whole composite. A client never sends it: it asks for
    // `/remote.php/dav/files/<user>/` with the plain name, is told
    // `user@drivename` by OCS, and an already-configured account keeps the
    // name it was set up with. So marking the default drive mints a
    // credential that authenticates, resolves its chroot, and is then
    // refused 403 on every request.
    //
    // Normalised HERE rather than trusted from the caller because that is
    // the mistake that already happened: the server-side picker passed
    // `None` for the home choice, the replacement grant page sent the id
    // unconditionally, and nothing in between could notice. A caller that
    // sends the home drive now gets the same credential as one that sends
    // nothing.
    let drive_id = match request.drive_id.as_deref() {
        Some(requested) => {
            let (drives, home_idx) = drives_and_home(&state, user.id).await?;
            let is_home = home_idx
                .and_then(|i| drives.get(i))
                .is_some_and(|home| home.id == requested);
            if is_home { None } else { Some(requested) }
        }
        None => None,
    };

    // Refuse early with a NAMED error_type, so the UI can say what to do
    // about it. `mint_for_flow` enforces the same rule via `can_pair` —
    // that guard covers every door — but a `DomainError` arrives here as a
    // generic `InvalidInput`, and the SPA renders a localised message by
    // switching on `error_type` (see `interfaces/errors.rs`). Without a
    // name of its own, "this account cannot connect a client until it has
    // a username" collapses into "could not complete the request".
    if !crate::interfaces::nextcloud::login_v2_handler::can_pair(&user.username) {
        tracing::info!(
            target: "audit",
            event = "nc_login_flow.grant_rejected",
            reason = "account_has_no_username",
            caller_id = %user.id,
            "👮🏻‍♂️ Pairing refused: the account has no username, so Basic auth could never resolve it"
        );
        return Err(AppError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "This account has no username, so it cannot connect a NextCloud client.",
            "AccountHasNoUsername",
        ));
    }

    // The label comes from the client's agent, captured on the
    // backchannel; `"Nextcloud"` is the provenance fallback for a client
    // we do not recognise.
    let client_ua = nextcloud.login_flow.client_user_agent(&token);
    let label = crate::application::services::nextcloud_client_profile::label_for(
        client_ua.as_deref(),
        "Nextcloud",
    );

    let minted = crate::interfaces::nextcloud::login_v2_handler::mint_for_flow(
        &state,
        &nextcloud.login_flow,
        crate::interfaces::nextcloud::login_v2_handler::MintRequest {
            token: &token,
            username: &user.username,
            user_id: user.id,
            drive_id,
            label: &label,
            scopes: request.scopes.as_deref(),
        },
    )
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| {
        // Already consumed — two tabs, or a double submit. The client has
        // its credential either way, so this is not an error state for the
        // user to act on.
        AppError::new(
            axum::http::StatusCode::CONFLICT,
            "This request was already completed.",
            "PendingFlowAlreadyCompleted",
        )
    })?;

    let granted_scopes = crate::application::ports::scope_ports::CredentialKind::AppPassword
        .effective(request.scopes.as_deref())
        .map(|s| s.to_wire())
        .unwrap_or_default();

    tracing::info!(
        target: "audit",
        event = "nc_login_flow.granted",
        caller_id = %user.id,
        confirmed_other_browser = request.confirmed_other_browser,
        scopes = %granted_scopes,
        "👮🏻‍♂️ Pairing completed"
    );

    Ok(Json(
        crate::application::dtos::user_dto::PendingFlowGrantedDto {
            login_name: minted.login_name,
            scopes: granted_scopes,
        },
    ))
}
