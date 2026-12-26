//! Text of a collaborative session that could not go into its file, because the
//! file had been changed elsewhere. The editor stores it as a copy and confirms.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::application::services::collab_session_service::CollabSessionService;
use crate::common::di::AppState;
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UnsavedTextDto {
    /// Names the text when confirming it.
    pub hash: String,
    pub text: String,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ConfirmUnsavedTextQuery {
    /// `hash` of the text that has been stored.
    pub hash: String,
}

fn service_and_file<'a>(
    state: &'a AppState,
    file_id: &str,
) -> Result<(&'a CollabSessionService, Uuid), AppError> {
    let service = state
        .collab_session_service
        .as_deref()
        .ok_or_else(|| AppError::service_unavailable("Collaborative editing is disabled"))?;
    let file_id = Uuid::parse_str(file_id).map_err(|_| AppError::not_found("File not found"))?;
    Ok((service, file_id))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/unsaved-text",
    params(("id" = String, Path, description = "File ID")),
    responses(
        (status = 200, description = "The oldest text that never reached the file; stays until confirmed", body = UnsavedTextDto),
        (status = 204, description = "Nothing unsaved"),
        (status = 401, description = "Unauthenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "The caller may not write to the file", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "File not found or not accessible", body = crate::interfaces::errors::ApiErrorBody),
        (status = 503, description = "Collaborative editing is disabled", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn get_unsaved_text(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(file_id): Path<String>,
) -> Result<Response, AppError> {
    let (service, file_id) = service_and_file(&state, &file_id)?;
    let unsaved = service
        .unsaved_text_with_perms(auth_user.id, file_id)
        .await?;
    Ok(match unsaved {
        Some((hash, text)) => Json(UnsavedTextDto { hash, text }).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}/unsaved-text",
    params(("id" = String, Path, description = "File ID"), ConfirmUnsavedTextQuery),
    responses(
        (status = 204, description = "Confirmed: exactly this text is stored elsewhere and is dropped here"),
        (status = 401, description = "Unauthenticated", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "The caller may not write to the file", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "File not found, or no unsaved text with this hash", body = crate::interfaces::errors::ApiErrorBody),
        (status = 503, description = "Collaborative editing is disabled", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn confirm_unsaved_text(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(file_id): Path<String>,
    Query(query): Query<ConfirmUnsavedTextQuery>,
) -> Result<StatusCode, AppError> {
    let (service, file_id) = service_and_file(&state, &file_id)?;
    if service
        .confirm_unsaved_text_with_perms(auth_user.id, file_id, &query.hash)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found("No unsaved text with this hash"))
    }
}
