//! HTTP handlers for App Password management.
//!
//! All endpoints require JWT authentication (the user must be logged in to
//! create/list/revoke their app passwords).

use crate::application::dtos::app_password_dto::CreateAppPasswordRequestDto;
use crate::application::ports::scope_ports::{Condition, Scope};
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, delete, get, patch, post};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;
use axum::Json;
use axum::extract::State;
use std::sync::Arc;
use uuid::Uuid;

/// The caller's OWN credentials. The app-password and device ceilings
/// grant no `security`, which is the whole mechanism by which a
/// non-interactive credential cannot mint or alter another one — not
/// anything noticing what kind it is.
const SECURITY: [Condition; 1] = [Condition::scope_by_verb(Scope::Security)];

/// Protected routes — require JWT auth middleware.
/// Returns the `GatedRouter`: everything under `/api` is nested into one,
/// so a bare `Router` here would not compose.
pub fn app_password_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        // Per ROUTE, not on the router. This router is nested at
        // `/auth`, so a router-level `.policy()` would declare the
        // `/api/auth` PREFIX and impose `security` on every sibling
        // mounted there — login, logout, `me`, the OIDC flows. It did,
        // and 19 operations failed to compile until this moved.
        //
        // The router-level form is only safe when the router owns its
        // whole mount prefix, as `/api/i18n` does.
        .route("/app-passwords", post(create_app_password).policy(SECURITY))
        .route("/app-passwords", get(list_app_passwords).policy(SECURITY))
        .route(
            "/app-passwords/{id}",
            delete(delete_app_password).policy(SECURITY),
        )
        .route(
            "/app-passwords/{id}",
            patch(update_app_password).policy(SECURITY),
        )
        // A separate verb rather than a `PATCH` field: it is the one
        // operation whose response contains a secret, and it is not
        // idempotent.
        .route(
            "/app-passwords/{id}/rotate",
            post(rotate_app_password).policy(SECURITY),
        )
}

/// POST /api/auth/app-passwords — Create a new app password.
///
/// Returns the plain-text password ONCE. The user must copy it immediately.
///
/// External users are rejected with 403: app passwords are persistent
/// credentials, and the magic-link-eligibility rule (`magic_link_eligibility`)
/// is built on the assumption that externals have NO other credential
/// configured. Letting an external mint an app password would break that
/// invariant — and the Basic-Auth surface (`/remote.php/*`, `/ocs/*`)
/// has no semantic meaning for them anyway. See the
/// [magic-link auth architecture page] for the full visibility model.
///
/// [magic-link auth architecture page]: ../../../../docs/architecture/magic-link-auth.md
#[utoipa::path(
    post,
    path = "/api/auth/app-passwords",
    request_body = CreateAppPasswordRequestDto,
    responses(
        (status = 200, description = "App password created — `password` is plain-text and shown exactly ONCE", body = crate::application::dtos::app_password_dto::AppPasswordCreatedResponseDto),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "External users cannot mint app passwords", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Caller has no claimed username — app password is unusable without one", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "app-passwords"
)]
pub async fn create_app_password(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Json(request): Json<CreateAppPasswordRequestDto>,
) -> Result<Json<crate::application::dtos::app_password_dto::AppPasswordCreatedResponseDto>, AppError>
{
    // Gate externals BEFORE we touch the app_password_service. The
    // service treats every authenticated caller equally; the policy
    // that externals can't hold persistent credentials lives here.
    //
    // The error_type `ExternalUserAppPassword` is more specific than the
    // generic `Forbidden` that `require_internal_user` emits — the SPA's
    // profile card branches on it to render the right CTA ("you're a
    // magic-link user, there's nothing to show here") rather than a
    // generic "no permission" toast. See `profile.test.ts` Pin 3.
    //
    // The `no user row` arm of `require_internal_user` still returns the
    // generic `Forbidden` — that path is reachable only via session
    // tokens whose user vanished (admin deleted the account mid-session)
    // and the specific-copy branch wouldn't apply.
    if let Some(auth_svc) = state.auth_service.as_ref() {
        match auth_svc
            .auth_application_service
            .get_user_flags(user.id)
            .await
        {
            Ok(flags) if flags.is_external => {
                tracing::info!(
                    target: "audit",
                    event = "auth.app_password_create_rejected",
                    reason = "external_user",
                    caller_id = %user.id,
                    "👮🏻‍♂️ External user blocked from creating an app password"
                );
                return Err(AppError::new(
                    axum::http::StatusCode::FORBIDDEN,
                    "External users cannot mint app passwords.",
                    "ExternalUserAppPassword",
                ));
            }
            // Fall through for internals and for transient flag-fetch
            // failures — the behaviour matches `require_internal_user`
            // (restriction gate, not auth), so a DB blip must not lock
            // every internal user out of app-password creation.
            _ => {}
        }
    }

    // Require a claimed username. NextCloud Basic Auth resolves users by
    // username; an app password is unusable without one. PublicUserDto carries
    // an empty string when the underlying `users.username` is NULL — the
    // entity rejects empty strings on construction, so empty here is an
    // unambiguous signal that the column is NULL.
    if let Some(auth_svc) = state.auth_service.as_ref() {
        let user_dto = auth_svc
            .auth_application_service
            .get_user_by_id(user.id)
            .await
            .map_err(AppError::from)?;
        if user_dto.username.is_none() {
            tracing::info!(
                target: "audit",
                event = "auth.app_password_create_rejected",
                reason = "no_username",
                caller_id = %user.id,
                "App-password creation requires a claimed username"
            );
            return Err(AppError::new(
                axum::http::StatusCode::CONFLICT,
                "Claim a username on your profile before creating an app password.",
                "UsernameRequired",
            ));
        }
    }

    let service = state
        .app_password_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("App password service not configured"))?;

    let response = service
        .create(user.id, request)
        .await
        .map_err(AppError::from)?;

    Ok(Json(response))
}

/// GET /api/auth/app-passwords — List all app passwords for the current user.
///
/// Never returns plain-text passwords (only prefix + metadata).
#[utoipa::path(
    get,
    path = "/api/auth/app-passwords",
    responses(
        (status = 200, description = "The caller's app passwords (metadata only, no plain text)", body = crate::application::dtos::app_password_dto::AppPasswordListResponseDto),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "app-passwords"
)]
pub async fn list_app_passwords(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
) -> Result<Json<crate::application::dtos::app_password_dto::AppPasswordListResponseDto>, AppError>
{
    let service = state
        .app_password_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("App password service not configured"))?;

    let mut response = service.list(user.id).await.map_err(AppError::from)?;

    // The third surface carrying an address. Same helper, same one-pass
    // dedupe: a user's clients often share one home connection.
    crate::application::ports::geolocation_ports::resolve_countries(
        state.ip_geolocation.as_deref().map(|g| g as _),
        response
            .app_passwords
            .iter_mut()
            .filter_map(|p| p.last_used_ip.as_mut()),
    );

    Ok(Json(response))
}

/// DELETE /api/auth/app-passwords/:id — permanently delete an app password.
///
/// **This used to be a soft revoke** that set `active = FALSE`. It is now a
/// hard delete, because `active` became the user-facing enable/disable
/// toggle (`PATCH … {"enabled": false}`) and one column cannot mean both
/// "the user paused this" and "this is gone".
///
/// The visible consequence: it is no longer idempotent. A second DELETE
/// answers 404 where the soft revoke answered 200 indefinitely.
#[utoipa::path(
    delete,
    path = "/api/auth/app-passwords/{id}",
    params(
        ("id" = String, Path, description = "App-password UUID returned by the create endpoint")
    ),
    responses(
        (status = 200, description = "App password deleted — subsequent Basic-Auth with it returns 401", body = crate::application::dtos::app_password_dto::AppPasswordRevokeResponseDto),
        (status = 400, description = "`id` is not a valid UUID", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No app password with this id for the caller — including one already deleted", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "app-passwords"
)]
pub async fn delete_app_password(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<crate::application::dtos::app_password_dto::AppPasswordRevokeResponseDto>, AppError>
{
    let service = state
        .app_password_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("App password service not configured"))?;

    let id = Uuid::parse_str(&id).map_err(|_| AppError::bad_request("Invalid UUID"))?;

    let response = service.delete(user.id, id).await.map_err(AppError::from)?;

    Ok(Json(response))
}

/// PATCH /api/auth/app-passwords/:id — change what a credential may do.
///
/// Enable or disable it, replace its scopes, or set/clear its deadline.
/// Only the fields present in the body are applied, so a client toggling
/// `enabled` need not restate scopes it is not changing.
///
/// Scopes are narrowed by the app-password ceiling exactly as at mint, so
/// this cannot widen a credential into `admin` or `security`; the response
/// reports what was actually granted.
#[utoipa::path(
    patch,
    path = "/api/auth/app-passwords/{id}",
    request_body = crate::application::dtos::app_password_dto::UpdateAppPasswordRequestDto,
    params(
        ("id" = String, Path, description = "App-password UUID")
    ),
    responses(
        (status = 200, description = "Updated — `scopes` is what was actually granted after the ceiling applied", body = crate::application::dtos::app_password_dto::AppPasswordSummaryDto),
        (status = 400, description = "`id` is not a valid UUID, or a scope is unknown/reserved/malformed", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No app password with this id for the caller", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "app-passwords"
)]
pub async fn update_app_password(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(request): Json<crate::application::dtos::app_password_dto::UpdateAppPasswordRequestDto>,
) -> Result<Json<crate::application::dtos::app_password_dto::AppPasswordSummaryDto>, AppError> {
    let service = state
        .app_password_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("App password service not configured"))?;

    let id = Uuid::parse_str(&id).map_err(|_| AppError::bad_request("Invalid UUID"))?;

    let summary = service
        .update(user.id, id, request)
        .await
        .map_err(AppError::from)?;

    Ok(Json(summary))
}

/// POST /api/auth/app-passwords/:id/rotate — issue a new secret.
///
/// The credential keeps its id, label, scopes, creation time and place in
/// the list; only the secret changes. The old one stops working
/// immediately, not within the auth-cache TTL — a rotate is the response to
/// a leak and cannot leave a window in which the compromised secret still
/// authenticates.
///
/// The plain-text secret is returned **once**. The client must be re-paired
/// with it; that is the difference from `PATCH … {"enabled": …}`, which
/// keeps the existing secret working.
#[utoipa::path(
    post,
    path = "/api/auth/app-passwords/{id}/rotate",
    params(
        ("id" = String, Path, description = "App-password UUID")
    ),
    responses(
        (status = 200, description = "Rotated — `password` is plain-text and shown exactly ONCE", body = crate::application::dtos::app_password_dto::AppPasswordCreatedResponseDto),
        (status = 400, description = "`id` is not a valid UUID", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No app password with this id for the caller", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "app-passwords"
)]
pub async fn rotate_app_password(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<crate::application::dtos::app_password_dto::AppPasswordCreatedResponseDto>, AppError>
{
    let service = state
        .app_password_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("App password service not configured"))?;

    let id = Uuid::parse_str(&id).map_err(|_| AppError::bad_request("Invalid UUID"))?;

    let response = service.rotate(user.id, id).await.map_err(AppError::from)?;

    Ok(Json(response))
}
