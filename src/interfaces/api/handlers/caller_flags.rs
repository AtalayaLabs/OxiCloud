//! Shared enrichment helpers that populate the `is_favorite` and
//! `is_shared` wire-contract flags on `FileDto` / `FolderDto` before
//! Json emission.
//!
//! The two functions live here so single-item handlers across
//! `folder_handler`, `file_handler`, `delta_upload_handler`,
//! `photos_handler`, etc. all go through the same path — one place
//! to change if the enrichment strategy ever moves (e.g. batch
//! lookups, background prefetch).
//!
//! Every handler that returns a `FileDto` or `FolderDto` to the SPA
//! MUST call one of these helpers. Handlers that emit only to
//! WebDAV / NextCloud DAV surfaces (which drop these fields via the
//! XML property serializer) can skip enrichment — the default `false`
//! is never observable on those wires.

use std::collections::HashMap;
use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::folder_dto::FolderDto;
use crate::common::di::AppState as GlobalAppState;
use crate::domain::services::authorization::Subject;

/// Both flags are caller-relative, and a public-share visitor is not a
/// caller either of them can describe.
///
/// `is_favorite` is per-user state a visitor has none of. `is_shared` is
/// worse: it is a **subject-less** EXISTS over `storage.shares`, so it would
/// answer "is this separately shared with anyone at all" — telling a visitor
/// which items inside the share the owner has also published elsewhere. That
/// is the disclosure `docs/plan/rationalize-publicshare.md` §Phase 2 names.
///
/// Taking a `Subject` rather than a `Uuid` is what makes this unforgettable:
/// a token caller has no `user_id`, so every present and future callsite gets
/// the `false` default without having to remember the rule. Passing
/// `Subject::User(id)` at a callsite that genuinely has a user is a no-op.
fn caller_user_for_flags(caller: Subject) -> Option<Uuid> {
    caller.user_id()
}

/// `(is_favorite, is_shared)` per id. Empty, so that the DTOs keep their
/// default `false`, when the favorites service isn't wired (feature-off),
/// when the caller is not a user (see [`caller_user_for_flags`]), or when the
/// lookup fails — the DTO stays valid on the wire and the misleading-`false`
/// window closes as soon as the next listing refetch runs.
async fn flags_for<'a>(
    state: &GlobalAppState,
    caller: Subject,
    resource_type: &str,
    ids: impl Iterator<Item = &'a str>,
) -> HashMap<Uuid, (bool, bool)> {
    let (Some(caller_id), Some(favs)) = (
        caller_user_for_flags(caller),
        state.favorites_service.as_ref(),
    ) else {
        return HashMap::new();
    };
    let ids: Vec<Uuid> = ids.filter_map(|id| Uuid::parse_str(id).ok()).collect();
    if ids.is_empty() {
        return HashMap::new();
    }
    favs.caller_flags(caller_id, resource_type, &ids)
        .await
        .unwrap_or_default()
}

/// Populate the `is_favorite` + `is_shared` flags on a `FolderDto`.
pub async fn enrich_folder_flags(
    state: &Arc<GlobalAppState>,
    dto: &mut FolderDto,
    caller: Subject,
) {
    enrich_folder_flags_batch(state, std::slice::from_mut(dto), caller).await;
}

/// File counterpart of [`enrich_folder_flags`].
pub async fn enrich_file_flags(state: &Arc<GlobalAppState>, dto: &mut FileDto, caller: Subject) {
    enrich_file_flags_batch(state, std::slice::from_mut(dto), caller).await;
}

/// Enrich a page of `FileDto`s in one round trip. Lists MUST use this rather
/// than [`enrich_file_flags`] in a loop (#921).
pub async fn enrich_file_flags_batch(
    state: &Arc<GlobalAppState>,
    dtos: &mut [FileDto],
    caller: Subject,
) {
    let flags = flags_for(state, caller, "file", dtos.iter().map(|d| d.id.as_str())).await;
    for dto in dtos {
        if let Some(&(fav, shr)) = Uuid::parse_str(&dto.id).ok().and_then(|id| flags.get(&id)) {
            dto.is_favorite = fav;
            dto.is_shared = shr;
        }
    }
}

/// Batch variant for folders — mirror of [`enrich_file_flags_batch`].
pub async fn enrich_folder_flags_batch(
    state: &Arc<GlobalAppState>,
    dtos: &mut [FolderDto],
    caller: Subject,
) {
    let flags = flags_for(state, caller, "folder", dtos.iter().map(|d| d.id.as_str())).await;
    for dto in dtos {
        if let Some(&(fav, shr)) = Uuid::parse_str(&dto.id).ok().and_then(|id| flags.get(&id)) {
            dto.is_favorite = fav;
            dto.is_shared = shr;
        }
    }
}
