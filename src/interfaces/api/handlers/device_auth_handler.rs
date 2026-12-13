//! HTTP handlers for OAuth 2.0 Device Authorization Grant (RFC 8628).
//!
//! Endpoints:
//!   POST /api/auth/device/authorize — Client starts the device flow (public)
//!   GET  /api/auth/device/verify    — Check user_code validity (authenticated)
//!   POST /api/auth/device/verify    — User approves/denies (authenticated)
//!   POST /api/auth/device/token     — Client polls for tokens (public)
//!   GET  /api/auth/device/devices   — List user's authorized devices (authenticated)
//!   DELETE /api/auth/device/devices/{id} — Revoke a device (authenticated)

use axum::{
    extract::{ConnectInfo, Json, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::device_auth_dto::*;
use crate::application::ports::scope_ports::{Condition, Scope};
use crate::application::services::device_auth_service::{DeviceAuthService, DeviceInfoDto};

use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, delete, get, post};

/// Public AND scopeless. The two travel together: no credential exists
/// yet to carry a scope on a login or pre-auth flow, and the compile step
/// refuses `public` combined with an area in any case. Declaring both
/// states the scope axis rather than leaving it `Undefined`, which spec
/// generation refuses.
const PUBLIC_SCOPELESS: [Condition; 2] = [Condition::public(), Condition::scopeless()];
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;
use crate::interfaces::middleware::trusted_proxy::client_ip_from_parts;

/// The caller's OWN credentials. The app-password and device ceilings
/// grant no `security`, which is the whole mechanism by which a
/// non-interactive credential cannot mint or alter another one — not
/// anything noticing what kind it is.
const SECURITY: [Condition; 1] = [Condition::scope_by_verb(Scope::Security)];

/// Create the device auth router.
///
/// Public endpoints (no auth middleware): authorize, token
/// Protected endpoints (behind auth middleware): verify (GET+POST), devices
pub fn device_auth_public_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        // Client-facing endpoints: no credential exists yet — acquiring
        // one is what they are for.
        .route(
            "/authorize",
            post(device_authorize).policy(PUBLIC_SCOPELESS),
        )
        .route("/token", post(device_token).policy(PUBLIC_SCOPELESS))
}

pub fn device_auth_protected_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        // Per route, for the reason in `app_password_handler`: this
        // router is nested at `/auth/device`, which it shares with the
        // PUBLIC `authorize` and `token` endpoints.
        // User-facing endpoints (require valid session)
        .route("/verify", get(device_verify_info).policy(SECURITY))
        .route("/verify", post(device_verify_action).policy(SECURITY))
        .route("/devices", get(list_devices).policy(SECURITY))
        .route("/devices/{id}", delete(revoke_device).policy(SECURITY))
}

// ============================================================================
// POST /api/auth/device/authorize — Client initiates the device flow
// ============================================================================

/// Client sends: `{ "client_name": "rclone", "scope": "webdav" }`
/// Server returns: device_code, user_code, verification_uri, etc.
#[utoipa::path(
    post,
    path = "/api/auth/device/authorize",
    request_body = DeviceAuthorizeRequestDto,
    responses(
        (status = 200, description = "Device flow initiated — hand `user_code` to the end user", body = DeviceAuthorizeResponseDto),
    ),
    // Public by design — RFC 8628 step 1. The device has no user and no
    // token yet; it asks for a code here, then polls `/token` until someone
    // approves it in a browser. An EMPTY `security` publishes that fact
    // instead of leaving it unspecified: the `security-defined` rule in
    // `checks/openapi/redocly.yaml` requires every operation to state one
    // way or the other, so a new endpoint can't silently omit auth.
    tag = "device-auth"
)]
pub async fn device_authorize(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DeviceAuthorizeRequestDto>,
) -> Result<impl IntoResponse, AppError> {
    let device_service = get_device_service(&state)?;

    let response = device_service.initiate(body).await.map_err(|e| {
        tracing::error!("Device authorize failed: {}", e);
        AppError::from(e)
    })?;

    Ok((StatusCode::OK, Json(response)))
}

// ============================================================================
// POST /api/auth/device/token — Client polls for tokens
// ============================================================================

/// Client sends: `{ "device_code": "...", "grant_type": "urn:ietf:params:oauth:grant-type:device_code" }`
/// Returns tokens on success, or RFC 8628 error codes while pending.
#[utoipa::path(
    post,
    path = "/api/auth/device/token",
    request_body = DeviceTokenRequestDto,
    responses(
        (status = 200, description = "Authorization granted — tokens issued", body = DeviceTokenSuccessDto),
        (status = 400, description = "RFC 8628 error — `authorization_pending`, `slow_down`, `access_denied`, `expired_token`, …", body = DeviceTokenPendingDto),
    ),
    // Public by design — RFC 8628 step 2, the poll loop. Authenticating
    // this would defeat the flow: the token it returns IS the credential.
    tag = "device-auth"
)]
pub async fn device_token(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DeviceTokenRequestDto>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    let device_service = match get_device_service(&state) {
        Ok(svc) => svc,
        Err(e) => return Err(e.into_response()),
    };

    // Validate grant_type if provided (RFC compliance)
    if !body.grant_type.is_empty()
        && body.grant_type != "urn:ietf:params:oauth:grant-type:device_code"
    {
        let error_body = serde_json::json!({
            "error": "unsupported_grant_type",
            "error_description": "grant_type must be urn:ietf:params:oauth:grant-type:device_code"
        });
        return Err((StatusCode::BAD_REQUEST, Json(error_body)).into_response());
    }

    match device_service.poll(&body.device_code).await {
        Ok(tokens) => Ok((StatusCode::OK, Json(tokens)).into_response()),
        Err(poll_err) => {
            let status =
                StatusCode::from_u16(poll_err.http_status()).unwrap_or(StatusCode::BAD_REQUEST);
            let error_body = serde_json::json!({
                "error": poll_err.error_code(),
                "error_description": poll_err.description()
            });
            Err((status, Json(error_body)).into_response())
        }
    }
}

// ============================================================================
// GET /api/auth/device/verify?code=ABCD-1234 — Check if user_code is valid
// ============================================================================

#[derive(serde::Deserialize)]
pub struct VerifyQuery {
    #[serde(default)]
    pub code: String,
}

#[utoipa::path(
    get,
    path = "/api/auth/device/verify",
    params(
        ("code" = String, Query, description = "The user_code the client is displaying (hyphen-separated, e.g. `ABCD-1234`)")
    ),
    responses(
        (status = 200, description = "Info about the pending authorization — `valid: false` means the code is unknown or expired", body = DeviceVerifyInfoDto),
        (status = 401, description = "Caller is not signed in — the user must authenticate before approving a device", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "device-auth"
)]
pub async fn device_verify_info(
    State(state): State<Arc<AppState>>,
    _auth_user: AuthUser,
    Query(query): Query<VerifyQuery>,
) -> Result<impl IntoResponse, AppError> {
    let device_service = get_device_service(&state)?;

    let info = device_service
        .verify_user_code(&query.code)
        .await
        .map_err(|e| {
            tracing::warn!("Device verify lookup failed: {}", e);
            AppError::from(e)
        })?;

    Ok((StatusCode::OK, Json(info)))
}

// ============================================================================
// POST /api/auth/device/verify — User approves or denies
// ============================================================================

#[utoipa::path(
    post,
    path = "/api/auth/device/verify",
    request_body = DeviceVerifyRequestDto,
    responses(
        (status = 200, description = "Decision recorded — `status` echoes `approved` or `denied`", body = DeviceVerifyActionResponseDto),
        (status = 400, description = "`action` was not one of `approve`/`deny`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Caller is not signed in", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "device-auth"
)]
pub async fn device_verify_action(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<DeviceVerifyRequestDto>,
) -> Result<impl IntoResponse, AppError> {
    let device_service = get_device_service(&state)?;

    match body.action.to_lowercase().as_str() {
        "approve" | "allow" | "accept" => {
            // Approver's IP is stamped on the new `auth.sessions` row so
            // the admin "IP" column has a value consistent with login /
            // magic-link / OIDC origins. The `trusted_proxy` helper honours
            // X-Forwarded-For when the hop is a configured trusted proxy
            // and falls back to the socket peer otherwise.
            let client_ip = client_ip_from_parts(&headers, Some(peer), false);
            device_service
                .approve(&body.user_code, auth_user.id, Some(client_ip))
                .await
                .map_err(|e| {
                    tracing::error!("Device approve failed: {}", e);
                    AppError::from(e)
                })?;
            Ok((
                StatusCode::OK,
                Json(DeviceVerifyActionResponseDto {
                    status: "approved".to_string(),
                }),
            ))
        }
        "deny" | "reject" | "cancel" => {
            device_service.deny(&body.user_code).await.map_err(|e| {
                tracing::error!("Device deny failed: {}", e);
                AppError::from(e)
            })?;
            Ok((
                StatusCode::OK,
                Json(DeviceVerifyActionResponseDto {
                    status: "denied".to_string(),
                }),
            ))
        }
        _ => Err(AppError::bad_request("action must be 'approve' or 'deny'")),
    }
}

// ============================================================================
// GET /api/auth/device/devices — List user's authorized devices
// ============================================================================

#[utoipa::path(
    get,
    path = "/api/auth/device/devices",
    responses(
        (status = 200, description = "The caller's authorized devices", body = Vec<DeviceInfoDto>),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "device-auth"
)]
pub async fn list_devices(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let device_service = get_device_service(&state)?;

    let mut devices = device_service
        .list_user_devices(auth_user.id)
        .await
        .map_err(|e| {
            tracing::error!("List devices failed: {}", e);
            AppError::from(e)
        })?;

    // The fifth surface carrying an address. Same one-pass dedupe: a
    // device list is short, but a CLI and a TV in one household share one
    // egress address.
    crate::application::ports::geolocation_ports::resolve_countries(
        state.ip_geolocation.as_deref().map(|g| g as _),
        devices
            .iter_mut()
            .flat_map(|d| [d.created_ip.as_mut(), d.last_seen_ip.as_mut()])
            .flatten(),
    );

    Ok((StatusCode::OK, Json(devices)))
}

// ============================================================================
// DELETE /api/auth/device/devices/{id} — Revoke a device authorization
// ============================================================================

#[utoipa::path(
    delete,
    path = "/api/auth/device/devices/{id}",
    params(
        ("id" = String, Path, description = "The device-code row id (`device_codes.id`, UUID)")
    ),
    responses(
        (status = 204, description = "Revoked"),
        (status = 400, description = "Invalid device id", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Not authenticated", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "device-auth"
)]
pub async fn revoke_device(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(device_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let device_service = get_device_service(&state)?;

    let device_id =
        Uuid::parse_str(&device_id).map_err(|_| AppError::bad_request("Invalid device ID"))?;

    device_service
        .revoke_device(device_id, auth_user.id)
        .await
        .map_err(|e| {
            tracing::error!("Revoke device failed: {}", e);
            AppError::from(e)
        })?;

    Ok(StatusCode::NO_CONTENT)
}

// ============================================================================
// Helper
// ============================================================================

fn get_device_service(state: &AppState) -> Result<&Arc<DeviceAuthService>, AppError> {
    state
        .device_auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Device authorization service not configured"))
}
