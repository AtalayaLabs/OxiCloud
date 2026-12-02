use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Redirect, Response},
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

use crate::common::di::AppState;

// Home identification is via `position_of_user_home_root_folder` from
// `domain::repositories::drive_repository` — a generic helper that
// keys off `drives.default_for_user == user_id` rather than folder
// name, so user renames of the home folder don't silently break the
// picker UX.

pub async fn handle_login_initiate(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let nextcloud = match state.nextcloud.as_ref() {
        Some(nextcloud) => nextcloud,
        None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let base_url = state.core.config.base_url();
    // **The only request in this flow that comes from the CLIENT.** Every
    // later one comes from the browser it launches, so this is the sole
    // chance to learn what is actually pairing — `mirall`,
    // `Nextcloud-android`, `DAVx5`. Scope preselection and the credential
    // label both depend on it.
    let client_ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok());

    // Observability for the one assumption this feature rests on: that the
    // client sends its own agent on THIS request. Its DAV requests
    // certainly carry `mirall/…`, and this is the same HTTP stack, but
    // "same stack" is an inference — so the first real pairing answers it
    // instead of us guessing.
    //
    // Being wrong costs nothing either way: an unrecognised agent falls
    // back to the full app-password ceiling, which is the behaviour before
    // this feature existed. It would make the preselection a no-op, not a
    // bug — which is exactly why it needs to be visible rather than
    // silent.
    tracing::debug!(
        target: "oxicloud::nextcloud",
        event = "nc_login_flow.client_identified",
        user_agent = client_ua.unwrap_or("<none>"),
        recognised = crate::application::services::nextcloud_client_profile::profile_for(client_ua)
            .is_some(),
        "Login Flow v2 initiate — client identification"
    );

    let flow = match nextcloud.login_flow.initiate(&base_url, client_ua) {
        Ok(flow) => flow,
        Err(_) => {
            tracing::warn!("Login Flow v2: too many pending flows, rejecting");
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
    };

    tracing::info!(
        base_url = %base_url,
        login_url = %flow.login_url,
        poll_endpoint = %flow.poll_endpoint,
        "Login Flow v2 initiated"
    );

    Json(json!({
        "poll": {
            "token": flow.poll_token,
            "endpoint": flow.poll_endpoint,
        },
        "login": flow.login_url,
    }))
    .into_response()
}

pub async fn handle_login_poll(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: String,
) -> Response {
    let nextcloud = match state.nextcloud.as_ref() {
        Some(nextcloud) => nextcloud,
        None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("(none)");

    tracing::debug!(
        body = %body,
        content_type = %content_type,
        query_has_token = query.contains_key("token"),
        "Login Flow v2 poll request"
    );

    // Try to extract token from multiple sources:
    // 1. Form-encoded body (token=xxx)
    // 2. JSON body ({"token": "xxx"})
    // 3. Query parameter (?token=xxx)
    let token = parse_form_value(&body, "token")
        .or_else(|| {
            serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("token")?.as_str().map(String::from))
        })
        .or_else(|| query.get("token").cloned());

    let token = match token {
        Some(token) => token,
        None => {
            tracing::warn!(
                body = %body,
                content_type = %content_type,
                "Login Flow v2 poll: could not extract token from body, JSON, or query"
            );
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    match nextcloud.login_flow.poll(&token) {
        Some(result) => {
            tracing::info!(
                login_name = %result.login_name,
                server = %result.server,
                "Login Flow v2 poll: returning completed credentials"
            );
            Json(json!({
                "server": result.server,
                "loginName": result.login_name,
                "appPassword": result.app_password,
            }))
            .into_response()
        }
        None => {
            tracing::debug!("Login Flow v2 poll: not yet completed");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

pub async fn handle_login_page(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Response {
    let nextcloud = match state.nextcloud.as_ref() {
        Some(nextcloud) => nextcloud,
        None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    if !nextcloud.login_flow.flow_exists(&token) {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Into the ONE login the SPA has, carrying the flow as a
    // continuation. There is no NextCloud-specific login form any more:
    // whatever methods the operator enabled — password, OPAQUE, email
    // link, OIDC — now serve a pairing, and the policies `/login`
    // enforces apply to it because it is the same page.
    //
    // `flow`, not `token`: the parameter is generic, and the SPA maps the
    // flow's KIND to a destination through a closed table. Nothing in the
    // URL names a path, so this cannot aim the browser.
    Redirect::to(&format!(
        "{}/login?flow={token}",
        crate::common::config::server_base_path()
    ))
    .into_response()
}

/// Mint an app password, complete the flow, and emit the `nc://` deep
/// link. Shared by the single-drive path (called from
/// `handle_login_submit`) and the post-picker path (called from
/// `handle_drive_pick`).
///
/// `drive_id` is `None` for the single-drive shortcut and for the
/// home-drive choice on the picker; `Some(uuid)` for any other drive,
/// in which case the NC login name carries the `~{uuid}` marker.
/// Mint the credential and complete the flow. The core both the legacy
/// redirect path and the SPA grant endpoint share.
///
/// Returns the login name the client will use, or `None` when the flow was
/// already consumed — which is a real race (two tabs, a double submit) and
/// not an error worth surfacing differently.
///
/// `scopes` is what the user CONFIRMED on the consent step. `None` means
/// the caller offered no choice, and the mint applies the credential kind's
/// default — never a narrower guess.
/// Can this account hold a credential that will actually authenticate?
///
/// `users.username` is optional — an email-only registration leaves it
/// NULL, and the JWT claim is built with `unwrap_or("")`. Basic auth
/// resolves an identifier with `get_user_by_username` and nothing else, so
/// a credential minted for such an account authenticates nowhere: the
/// pairing completes, the client collects a password, and every request
/// answers 401.
///
/// One predicate rather than two emptiness tests: the mint enforces it so
/// every door is covered, and the HTTP layer consults it first so it can
/// answer with an `error_type` a client can act on instead of a generic
/// failure.
pub fn can_pair(username: &str) -> bool {
    !username.trim().is_empty()
}

pub struct MintRequest<'a> {
    pub token: &'a str,
    pub username: &'a str,
    pub user_id: uuid::Uuid,
    /// `None` for the single-drive shortcut and for the home drive;
    /// `Some(uuid)` for any other, which puts the `~{uuid}` chroot marker
    /// in the login name.
    pub drive_id: Option<&'a str>,
    /// Persisted verbatim as `auth.app_passwords.label`.
    pub label: &'a str,
    /// What the user CONFIRMED on a consent step, or `None` when none was
    /// offered — in which case the credential kind's default applies.
    pub scopes: Option<&'a str>,
}

pub async fn mint_for_flow(
    state: &Arc<AppState>,
    login_flow: &crate::application::services::nextcloud_login_flow_service::NextcloudLoginFlowService,
    req: MintRequest<'_>,
) -> Result<Option<MintedPairing>, crate::common::errors::DomainError> {
    let MintRequest {
        token,
        username,
        user_id,
        drive_id,
        label,
        scopes,
    } = req;

    // **An account with no username cannot use the credential this would
    // mint, so refuse instead of handing one over.**
    //
    // `username` is `Option<String>` on the entity and the JWT claim is
    // built with `unwrap_or("")`, so an email-only registration arrives
    // here as an empty string. Basic auth resolves the identifier with
    // `get_user_by_username` and nothing else, so the minted credential
    // authenticates nowhere: the pairing completes, the client collects a
    // password, and every request answers 401.
    //
    // That is the same shape as the `all` scope bug — a credential that
    // looks healthy in the list and works nowhere — which is why this
    // refuses at the mint rather than trusting a caller to check. The real
    // fix is for Basic auth to accept an email the way `LoginDto` already
    // documents (dispatch on `@`, namespaces provably disjoint); until
    // then an honest refusal beats a silent dead end.
    if !can_pair(username) {
        tracing::info!(
            target: "audit",
            event = "nc_login_flow.mint_refused",
            reason = "account_has_no_username",
            user_id = %user_id,
            "👮🏻‍♂️ Pairing refused: the account has no username, so Basic auth could never resolve it"
        );
        return Err(crate::common::errors::DomainError::new(
            crate::common::errors::ErrorKind::InvalidInput,
            "Nextcloud",
            "This account has no username, so it cannot connect a NextCloud client. \
             Set a username first.",
        ));
    }
    let nextcloud = state.nextcloud.as_ref().ok_or_else(|| {
        crate::common::errors::DomainError::internal_error(
            "Nextcloud",
            "NextCloud compatibility is not enabled",
        )
    })?;

    let (_id, app_password) = nextcloud
        .app_passwords
        .create_nc(user_id, label, scopes)
        .await?;

    // The composite form the drive picker produces: the Basic-auth
    // middleware splits on `~` to chroot the credential to one drive.
    let login_name = match drive_id {
        Some(uuid) => format!("{username}~{uuid}"),
        None => username.to_string(),
    };

    let base_url = state.core.config.base_url();
    if !login_flow.complete(token, &login_name, &base_url, &app_password) {
        return Ok(None);
    }

    Ok(Some(MintedPairing {
        login_name,
        app_password,
        base_url,
    }))
}

/// What a completed pairing produced.
pub struct MintedPairing {
    pub login_name: String,
    pub app_password: String,
    pub base_url: String,
}

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = urlencoding::decode(key).ok()?.to_string();
            let value = urlencoding::decode(value).ok()?.to_string();
            Some((key, value))
        })
        .collect()
}

fn parse_form_value(body: &str, key: &str) -> Option<String> {
    parse_form(body).remove(key)
}
