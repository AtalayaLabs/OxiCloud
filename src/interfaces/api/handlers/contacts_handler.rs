use crate::interfaces::errors::AppError;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::error;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::application::dtos::address_book_dto::{CreateAddressBookDto, UpdateAddressBookDto};
use crate::application::dtos::contact_dto::{
    AddressDto, ContactDto, ContactGroupDto, CreateContactDto, CreateContactGroupDto, EmailDto,
    GroupMembershipDto, PhoneDto, UpdateContactDto, UpdateContactGroupDto,
};
use crate::application::dtos::user_dto::PublicUserDto;
use crate::application::ports::carddav_ports::{AddressBookUseCase, ContactUseCase};
use crate::application::services::auth_application_service::AuthApplicationService;
use crate::application::services::contact_service::ContactService;
use crate::interfaces::middleware::auth::AuthUser;

const SYSTEM_BOOK_ID: &str = "system";

/// Combined state for the contacts REST API.
#[derive(Clone)]
pub struct ContactsApiState {
    pub contact_service: Arc<ContactService>,
    pub auth_service: Option<Arc<AuthApplicationService>>,
    /// When false, the virtual "system" address book (OxiCloud users) is hidden.
    pub expose_system_users: bool,
}

/// Address book entry with `is_readonly` and `is_system` flags.
#[derive(Debug, Serialize, ToSchema)]
pub struct AddressBookResponse {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    pub description: Option<String>,
    pub color: Option<String>,
    pub is_readonly: bool,
    pub is_system: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Request body for creating an address book.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateAddressBookRequest {
    pub name: String,
    pub description: Option<String>,
    pub color: Option<String>,
}

/// Request body for updating an address book.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateAddressBookRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
}

/// Request body for creating a contact.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateContactRequest {
    pub full_name: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub nickname: Option<String>,
    #[serde(default)]
    pub email: Vec<EmailDto>,
    #[serde(default)]
    pub phone: Vec<PhoneDto>,
    #[serde(default)]
    pub address: Vec<AddressDto>,
    pub organization: Option<String>,
    pub title: Option<String>,
    pub notes: Option<String>,
    pub photo_url: Option<String>,
    pub birthday: Option<NaiveDate>,
    pub anniversary: Option<NaiveDate>,
}

/// Request body for updating a contact (all fields optional).
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateContactRequest {
    pub full_name: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub nickname: Option<String>,
    pub email: Option<Vec<EmailDto>>,
    pub phone: Option<Vec<PhoneDto>>,
    pub address: Option<Vec<AddressDto>>,
    pub organization: Option<String>,
    pub title: Option<String>,
    pub notes: Option<String>,
    pub photo_url: Option<String>,
    #[serde(default, deserialize_with = "clearable_date")]
    #[schema(value_type = Option<NaiveDate>)]
    pub birthday: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "clearable_date")]
    #[schema(value_type = Option<NaiveDate>)]
    pub anniversary: Option<Option<NaiveDate>>,
}

/// Same contract as the text fields: absent or `null` keeps the stored date, `""` clears it.
fn clearable_date<'de, D>(deserializer: D) -> Result<Option<Option<NaiveDate>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(deserializer)? {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(Some(None)),
        Some(s) => s
            .parse()
            .map(|date| Some(Some(date)))
            .map_err(serde::de::Error::custom),
    }
}

/// Request body for creating or renaming a group.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ContactGroupNameRequest {
    pub name: String,
}

/// Request body for adding a contact to a group.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AddContactToGroupRequest {
    pub contact_id: String,
}

/// Query parameters for paginated listing / search.
///
/// `limit` and `offset` are optional: when both are omitted, regular address
/// books return the full contact list (the share-modal frontend relies on
/// this), while the system book falls back to its own defaults (limit 100,
/// offset 0). Supplying either field switches to the bounded path.
///
/// `search` runs a trigram-indexed substring match inside the selected book
/// (or the system user directory). Search results are bounded even when
/// `limit` is omitted, so a typo cannot scan a whole address book.
#[derive(Deserialize)]
pub struct ListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    /// Case-insensitive substring search over name, nickname, organisation,
    /// e-mail and phone. Empty/whitespace is treated as "no search".
    search: Option<String>,
    /// System address book only — when `true`, includes the calling user
    /// in the returned contacts. Default `false` matches the share-modal
    /// "you can't share with yourself" semantics; the admin drive-owner
    /// surface flips it on so an admin can add themselves as Owner.
    /// Ignored for non-system books.
    #[serde(default)]
    include_self: bool,
}

/// Default and maximum page size for search results. Search is bounded by
/// construction: the trigram GIN indexes narrow the rows, and `LIMIT` stops a
/// broad term from materialising every match in the book.
const DEFAULT_SEARCH_LIMIT: i64 = 100;
const MAX_SEARCH_LIMIT: i64 = 500;

fn search_limit(requested: Option<i64>) -> i64 {
    requested
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn domain_err_to_response(err: crate::domain::errors::DomainError) -> Response {
    AppError::from(err).into_response()
}

fn system_book_unavailable() -> Response {
    AppError::not_found("System address book not available").into_response()
}

fn system_book_readonly() -> Response {
    AppError::method_not_allowed("System address book is read-only").into_response()
}

/// Attach a quoted `ETag` header to an existing response.
fn with_etag(mut response: Response, etag: &str) -> Response {
    if let Ok(val) = HeaderValue::from_str(&format!("\"{}\"", etag)) {
        response.headers_mut().insert(header::ETAG, val);
    }
    response
}

/// Return `false` when the stored etag does not satisfy the `If-Match` value.
/// Handles the `*` wildcard and quoted strings per RFC 7232.
fn if_match_passes(if_match: Option<&str>, stored_etag: &str) -> bool {
    match if_match {
        None | Some("*") => true,
        Some(value) => value.trim_matches('"') == stored_etag,
    }
}

/// Map a `PublicUserDto` to a `ContactDto` so OxiCloud users appear as contacts
/// inside the virtual system address book.
///
/// `given_name`/`family_name` come from OIDC standard claims at JIT
/// provisioning (or NULL for password-only or pre-OIDC users). When
/// they're present, prefer a "First Last" full name; otherwise fall
/// back to the username (which is always present).
fn user_to_contact(user: PublicUserDto) -> ContactDto {
    // Display fallback chain: given+family name → username → email.
    // Username is `Option<String>` post PR 16; externals start with None.
    let full_name = match (user.given_name.as_deref(), user.family_name.as_deref()) {
        (Some(g), Some(f)) => format!("{g} {f}"),
        (Some(g), None) => g.to_string(),
        (None, Some(f)) => f.to_string(),
        (None, None) => user.username.clone().unwrap_or_else(|| user.email.clone()),
    };
    ContactDto {
        id: user.id.clone(),
        address_book_id: SYSTEM_BOOK_ID.to_string(),
        uid: format!("{}@oxicloud", user.id),
        full_name: Some(full_name),
        first_name: user.given_name.clone(),
        last_name: user.family_name.clone(),
        // The username, in the vCard slot for it. It used to be dropped here,
        // which is why a lookup by username found nobody in the share dialog:
        // the system book is that dialog's directory, and the one field most
        // people know their colleagues by was not in the projection. CardDAV
        // clients get it too — NICKNAME is where they look for a handle.
        nickname: user.username.clone(),
        email: vec![EmailDto {
            email: user.email,
            r#type: "work".to_string(),
            is_primary: true,
        }],
        phone: vec![],
        address: vec![],
        organization: Some("OxiCloud".to_string()),
        title: None,
        notes: None,
        photo_url: user.image.clone(),
        birthday: None,
        anniversary: None,
        // System-book contacts are VIRTUAL projections of the user
        // directory — they have no independent creation history. Stamp
        // both timestamps with `Utc::now()` so the ContactDto shape is
        // satisfied; CardDAV clients ETag on the vCard content (see
        // `etag` below, keyed on the stable user id), not on these
        // wrapper timestamps.
        //
        // Previously read `user.created_at` / `user.updated_at` from the
        // fat `UserDto`; those fields moved to `FullUserDto` under the
        // three-layer refactor (docs/plan/userdto-refactor.md) and are
        // not exposed on the slim `PublicUserDto` this function receives.
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        etag: user.id,
    }
}

// ── Address books ─────────────────────────────────────────────────────────────

/// List all address books accessible to the current user (owned + shared),
/// plus the virtual read-only system book listing all OxiCloud users.
#[utoipa::path(
    get,
    path = "/api/address-books",
    responses(
        (status = 200, body = Vec<AddressBookResponse>, description = "List of address books"),
        (status = 500, description = "Internal server error", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn list_address_books(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
) -> impl IntoResponse {
    match state
        .contact_service
        .list_user_address_books(auth_user.id)
        .await
    {
        Ok(books) => {
            let user_id_str = auth_user.id.to_string();
            let mut response: Vec<AddressBookResponse> = books
                .into_iter()
                .map(|b| {
                    let is_readonly = b.owner_id != user_id_str;
                    AddressBookResponse {
                        id: b.id,
                        name: b.name,
                        owner_id: b.owner_id,
                        description: b.description,
                        color: b.color,
                        is_readonly,
                        is_system: false,
                        created_at: b.created_at,
                        updated_at: b.updated_at,
                    }
                })
                .collect();
            // The service returns books from a HashMap, so order is otherwise
            // arbitrary. Stable alphabetical order keeps the picker from
            // reshuffling between reloads; the system book is appended last.
            response.sort_by(|a, b| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            });

            // Skip the system address book for external callers so they
            // don't see an internal-user directory entry (let alone its
            // contents). The system book is only useful to internal
            // users picking sharees out of the directory.
            let hide_system_for_external = match state.auth_service.as_ref() {
                Some(svc) => {
                    crate::interfaces::middleware::user::require_internal_user(svc, auth_user.id)
                        .await
                        .is_err()
                }
                None => false,
            };
            if state.expose_system_users
                && state.auth_service.is_some()
                && !hide_system_for_external
            {
                let now = Utc::now();
                response.push(AddressBookResponse {
                    id: SYSTEM_BOOK_ID.to_string(),
                    name: "OxiCloud Users".to_string(),
                    owner_id: "system".to_string(),
                    description: Some("All users registered on this OxiCloud instance".to_string()),
                    color: None,
                    is_readonly: true,
                    is_system: true,
                    created_at: now,
                    updated_at: now,
                });
            }

            (StatusCode::OK, Json(response)).into_response()
        }
        Err(err) => {
            error!(
                "Error listing address books for user {}: {}",
                auth_user.id, err
            );
            domain_err_to_response(err)
        }
    }
}

/// Create a new personal address book.
#[utoipa::path(
    post,
    path = "/api/address-books",
    responses(
        (status = 201, description = "Address book created", body = AddressBookResponse),
        (status = 400, description = "Invalid input", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn create_address_book(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Json(body): Json<CreateAddressBookRequest>,
) -> impl IntoResponse {
    let dto = CreateAddressBookDto {
        name: body.name,
        owner_id: auth_user.id.to_string(),
        description: body.description,
        color: body.color,
    };
    match state.contact_service.create_address_book(dto).await {
        Ok(book) => {
            let response = AddressBookResponse {
                id: book.id,
                name: book.name,
                owner_id: book.owner_id,
                description: book.description,
                color: book.color,
                is_readonly: false,
                is_system: false,
                created_at: book.created_at,
                updated_at: book.updated_at,
            };
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(err) => {
            error!("Error creating address book: {}", err);
            domain_err_to_response(err)
        }
    }
}

/// Update an address book's name, description, or color.
#[utoipa::path(
    put,
    path = "/api/address-books/{book_id}",
    params(("book_id" = String, Path, description = "Address book UUID")),
    responses(
        (status = 200, description = "Address book updated", body = AddressBookResponse),
        (status = 403, description = "Only the owner can update", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn update_address_book(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
    Json(body): Json<UpdateAddressBookRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = UpdateAddressBookDto {
        name: body.name,
        description: body.description,
        color: body.color,
        user_id: auth_user.id.to_string(),
    };
    match state
        .contact_service
        .update_address_book(&book_id, dto)
        .await
    {
        Ok(book) => {
            let response = AddressBookResponse {
                id: book.id,
                name: book.name,
                owner_id: book.owner_id.clone(),
                description: book.description,
                color: book.color,
                is_readonly: book.owner_id != auth_user.id.to_string(),
                is_system: false,
                created_at: book.created_at,
                updated_at: book.updated_at,
            };
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(err) => {
            error!("Error updating address book {}: {}", book_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Delete an address book and all its contacts. Only the owner can do this.
#[utoipa::path(
    delete,
    path = "/api/address-books/{book_id}",
    params(("book_id" = String, Path, description = "Address book UUID")),
    responses(
        (status = 204, description = "Address book deleted"),
        (status = 403, description = "Only the owner can delete", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn delete_address_book(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    match state
        .contact_service
        .delete_address_book(&book_id, auth_user.id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            error!("Error deleting address book {}: {}", book_id, err);
            domain_err_to_response(err)
        }
    }
}

// ── Contacts ──────────────────────────────────────────────────────────────────

/// List contacts in an address book.
/// `book_id = "system"` returns all OxiCloud users (excluding the caller).
#[utoipa::path(
    get,
    path = "/api/address-books/{book_id}/contacts",
    params(
        ("book_id" = String, Path, description = "Address book UUID or \"system\""),
        ("limit"   = Option<i64>, Query, description = "Max results (omit for the full book; system book defaults to 100; search defaults to 100, capped at 500)"),
        ("offset"  = Option<i64>, Query, description = "Pagination offset (omit for none; system book defaults to 0; ignored for system-book search)"),
        ("search"  = Option<String>, Query, description = "Case-insensitive substring search over name, nickname, organisation, e-mail and phone. Backed by the trigram indexes; empty/whitespace means no search"),
        ("include_self" = Option<bool>, Query, description = "System address book only — include the calling user in the results. Default false (the share-modal \"can't share with yourself\" rule); the admin drive-owner surface sets it true. Ignored for non-system books"),
    ),
    responses(
        (status = 200, body = Vec<ContactDto>, description = "List of contacts"),
        (status = 403, description = "Access denied", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn list_contacts(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
    Query(params): Query<ListQuery>,
) -> impl IntoResponse {
    let search = params
        .search
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());

    if book_id == SYSTEM_BOOK_ID {
        if !state.expose_system_users {
            return system_book_unavailable();
        }
        let Some(auth_service) = &state.auth_service else {
            return system_book_unavailable();
        };
        // External callers must not enumerate the internal-user
        // directory through the system address book.
        if let Err(e) =
            crate::interfaces::middleware::user::require_internal_user(auth_service, auth_user.id)
                .await
        {
            return e.into_response();
        }
        let caller_id = auth_user.id.to_string();
        // `search_users` is the bounded, trigram-indexed query; `list_users`
        // is the offset-paginated browse path. Offset has no meaning for the
        // search variant, so it is ignored there.
        let result = match search {
            Some(query) => {
                auth_service
                    .search_users(query, search_limit(params.limit))
                    .await
            }
            None => {
                auth_service
                    .list_users(params.limit.unwrap_or(100), params.offset.unwrap_or(0))
                    .await
            }
        };
        match result {
            Ok(users) => {
                let include_self = params.include_self;
                let contacts: Vec<ContactDto> = users
                    .into_iter()
                    .filter(|u| include_self || u.id != caller_id)
                    .map(user_to_contact)
                    .collect();
                (StatusCode::OK, Json(contacts)).into_response()
            }
            Err(err) => {
                error!("Error listing OxiCloud users: {}", err);
                domain_err_to_response(err)
            }
        }
    } else if let Some(query) = search {
        match state
            .contact_service
            .search_contacts(
                &book_id,
                query,
                search_limit(params.limit),
                params.offset.unwrap_or(0).max(0),
                auth_user.id,
            )
            .await
        {
            Ok(contacts) => (StatusCode::OK, Json(contacts)).into_response(),
            Err(err) => {
                error!("Error searching contacts in book {}: {}", book_id, err);
                domain_err_to_response(err)
            }
        }
    } else {
        match state
            .contact_service
            .list_contacts(&book_id, params.limit, params.offset, auth_user.id)
            .await
        {
            Ok(contacts) => (StatusCode::OK, Json(contacts)).into_response(),
            Err(err) => {
                error!("Error listing contacts in book {}: {}", book_id, err);
                domain_err_to_response(err)
            }
        }
    }
}

/// Create a new contact in an address book.
#[utoipa::path(
    post,
    path = "/api/address-books/{book_id}/contacts",
    params(("book_id" = String, Path, description = "Address book UUID")),
    responses(
        (status = 201, body = ContactDto, description = "Contact created"),
        (status = 400, description = "Invalid input", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn create_contact(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
    Json(body): Json<CreateContactRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = CreateContactDto {
        address_book_id: book_id.clone(),
        full_name: body.full_name,
        first_name: body.first_name,
        last_name: body.last_name,
        nickname: body.nickname,
        email: body.email,
        phone: body.phone,
        address: body.address,
        organization: body.organization,
        title: body.title,
        notes: body.notes,
        photo_url: body.photo_url,
        birthday: body.birthday,
        anniversary: body.anniversary,
        user_id: auth_user.id.to_string(),
    };
    match state.contact_service.create_contact(dto).await {
        Ok(contact) => {
            let etag = contact.etag.clone();
            with_etag((StatusCode::CREATED, Json(contact)).into_response(), &etag)
        }
        Err(err) => {
            error!("Error creating contact in book {}: {}", book_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Get a single contact. Returns an `ETag` header for optimistic concurrency.
/// `book_id = "system"` looks up an OxiCloud user by UUID.
#[utoipa::path(
    get,
    path = "/api/address-books/{book_id}/contacts/{contact_id}",
    params(
        ("book_id"    = String, Path, description = "Address book UUID or \"system\""),
        ("contact_id" = String, Path, description = "Contact UUID"),
    ),
    responses(
        (status = 200, body = ContactDto, description = "Contact details"),
        (status = 403, description = "Access denied", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Contact not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn get_contact(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, contact_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        if !state.expose_system_users {
            return system_book_unavailable();
        }
        let Some(auth_service) = &state.auth_service else {
            return system_book_unavailable();
        };
        if let Err(e) =
            crate::interfaces::middleware::user::require_internal_user(auth_service, auth_user.id)
                .await
        {
            return e.into_response();
        }
        let Ok(uuid) = Uuid::parse_str(&contact_id) else {
            return AppError::bad_request("Invalid user ID format").into_response();
        };
        match auth_service.get_user_by_id(uuid).await {
            Ok(user) => {
                let contact = user_to_contact(user);
                let etag = contact.etag.clone();
                with_etag((StatusCode::OK, Json(contact)).into_response(), &etag)
            }
            Err(err) => {
                error!("Error fetching OxiCloud user {}: {}", contact_id, err);
                domain_err_to_response(err)
            }
        }
    } else {
        match state
            .contact_service
            .get_contact(&contact_id, auth_user.id)
            .await
        {
            Ok(contact) => {
                let etag = contact.etag.clone();
                with_etag((StatusCode::OK, Json(contact)).into_response(), &etag)
            }
            Err(err) => {
                error!("Error fetching contact {}: {}", contact_id, err);
                domain_err_to_response(err)
            }
        }
    }
}

/// Update a contact. Honours `If-Match` for optimistic concurrency — returns
/// `412 Precondition Failed` when the stored ETag does not match.
#[utoipa::path(
    put,
    path = "/api/address-books/{book_id}/contacts/{contact_id}",
    params(
        ("book_id"    = String, Path, description = "Address book UUID"),
        ("contact_id" = String, Path, description = "Contact UUID"),
    ),
    responses(
        (status = 200, body = ContactDto, description = "Contact updated"),
        (status = 400, description = "Invalid input", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Contact not found", body = crate::interfaces::errors::ApiErrorBody),
        (status = 412, description = "ETag mismatch — contact was modified", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn update_contact(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    headers: HeaderMap,
    Path((book_id, contact_id)): Path<(String, String)>,
    Json(body): Json<UpdateContactRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }

    // ETag check: fetch current contact first, compare against If-Match.
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok());

    if if_match.is_some() {
        match state
            .contact_service
            .get_contact(&contact_id, auth_user.id)
            .await
        {
            Ok(current) => {
                if !if_match_passes(if_match, &current.etag) {
                    return AppError::precondition_failed(
                        "Contact was modified — fetch the latest version and retry",
                    )
                    .into_response();
                }
            }
            Err(err) => return domain_err_to_response(err),
        }
    }

    let dto = UpdateContactDto {
        full_name: body.full_name,
        first_name: body.first_name,
        last_name: body.last_name,
        nickname: body.nickname,
        email: body.email,
        phone: body.phone,
        address: body.address,
        organization: body.organization,
        title: body.title,
        notes: body.notes,
        photo_url: body.photo_url,
        birthday: body.birthday,
        anniversary: body.anniversary,
        user_id: auth_user.id.to_string(),
    };

    match state.contact_service.update_contact(&contact_id, dto).await {
        Ok(contact) => {
            let etag = contact.etag.clone();
            with_etag((StatusCode::OK, Json(contact)).into_response(), &etag)
        }
        Err(err) => {
            error!("Error updating contact {}: {}", contact_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Delete a contact. Optionally honours `If-Match`.
#[utoipa::path(
    delete,
    path = "/api/address-books/{book_id}/contacts/{contact_id}",
    params(
        ("book_id"    = String, Path, description = "Address book UUID"),
        ("contact_id" = String, Path, description = "Contact UUID"),
    ),
    responses(
        (status = 204, description = "Contact deleted"),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Contact not found", body = crate::interfaces::errors::ApiErrorBody),
        (status = 412, description = "ETag mismatch", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn delete_contact(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    headers: HeaderMap,
    Path((book_id, contact_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }

    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok());

    if if_match.is_some() {
        match state
            .contact_service
            .get_contact(&contact_id, auth_user.id)
            .await
        {
            Ok(current) => {
                if !if_match_passes(if_match, &current.etag) {
                    return AppError::precondition_failed(
                        "Contact was modified — fetch the latest version and retry",
                    )
                    .into_response();
                }
            }
            Err(err) => return domain_err_to_response(err),
        }
    }

    match state
        .contact_service
        .delete_contact(&contact_id, auth_user.id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            error!("Error deleting contact {}: {}", contact_id, err);
            domain_err_to_response(err)
        }
    }
}

// ── Groups ────────────────────────────────────────────────────────────────────

/// List contact groups in an address book. The system book has no groups.
#[utoipa::path(
    get,
    path = "/api/address-books/{book_id}/groups",
    params(("book_id" = String, Path, description = "Address book UUID or \"system\"")),
    responses(
        (status = 200, body = Vec<ContactGroupDto>, description = "List of contact groups"),
        (status = 403, description = "Access denied", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn list_groups(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return (StatusCode::OK, Json(Vec::<ContactGroupDto>::new())).into_response();
    }
    match state
        .contact_service
        .list_groups(&book_id, auth_user.id)
        .await
    {
        Ok(groups) => (StatusCode::OK, Json(groups)).into_response(),
        Err(err) => {
            error!("Error listing groups in book {}: {}", book_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Create a contact group in an address book.
#[utoipa::path(
    post,
    path = "/api/address-books/{book_id}/groups",
    params(("book_id" = String, Path, description = "Address book UUID")),
    responses(
        (status = 201, body = ContactGroupDto, description = "Group created"),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Address book not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn create_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path(book_id): Path<String>,
    Json(body): Json<ContactGroupNameRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = CreateContactGroupDto {
        address_book_id: book_id.clone(),
        name: body.name,
        user_id: auth_user.id.to_string(),
    };
    match state.contact_service.create_group(dto).await {
        Ok(group) => (StatusCode::CREATED, Json(group)).into_response(),
        Err(err) => {
            error!("Error creating group in book {}: {}", book_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Get a single contact group by ID.
#[utoipa::path(
    get,
    path = "/api/address-books/{book_id}/groups/{group_id}",
    params(
        ("book_id"  = String, Path, description = "Address book UUID"),
        ("group_id" = String, Path, description = "Group UUID"),
    ),
    responses(
        (status = 200, body = ContactGroupDto, description = "Group details"),
        (status = 403, description = "Access denied", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn get_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return AppError::not_found("System address book has no groups").into_response();
    }
    match state
        .contact_service
        .get_group(&group_id, auth_user.id)
        .await
    {
        Ok(group) => (StatusCode::OK, Json(group)).into_response(),
        Err(err) => {
            error!("Error fetching group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Rename a contact group.
#[utoipa::path(
    put,
    path = "/api/address-books/{book_id}/groups/{group_id}",
    params(
        ("book_id"  = String, Path, description = "Address book UUID"),
        ("group_id" = String, Path, description = "Group UUID"),
    ),
    responses(
        (status = 200, body = ContactGroupDto, description = "Group updated"),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn update_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id)): Path<(String, String)>,
    Json(body): Json<ContactGroupNameRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = UpdateContactGroupDto {
        name: body.name,
        user_id: auth_user.id.to_string(),
    };
    match state.contact_service.update_group(&group_id, dto).await {
        Ok(group) => (StatusCode::OK, Json(group)).into_response(),
        Err(err) => {
            error!("Error updating group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Delete a contact group.
#[utoipa::path(
    delete,
    path = "/api/address-books/{book_id}/groups/{group_id}",
    params(
        ("book_id"  = String, Path, description = "Address book UUID"),
        ("group_id" = String, Path, description = "Group UUID"),
    ),
    responses(
        (status = 204, description = "Group deleted"),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn delete_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    match state
        .contact_service
        .delete_group(&group_id, auth_user.id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            error!("Error deleting group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

// ── Group membership ──────────────────────────────────────────────────────────

/// List contacts that belong to a group.
#[utoipa::path(
    get,
    path = "/api/address-books/{book_id}/groups/{group_id}/contacts",
    params(
        ("book_id"  = String, Path, description = "Address book UUID"),
        ("group_id" = String, Path, description = "Group UUID"),
    ),
    responses(
        (status = 200, body = Vec<ContactDto>, description = "Contacts in the group"),
        (status = 403, description = "Access denied", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn list_contacts_in_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return AppError::not_found("System address book has no groups").into_response();
    }
    match state
        .contact_service
        .list_contacts_in_group(&group_id, auth_user.id)
        .await
    {
        Ok(contacts) => (StatusCode::OK, Json(contacts)).into_response(),
        Err(err) => {
            error!("Error listing contacts in group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Add a contact to a group.
#[utoipa::path(
    post,
    path = "/api/address-books/{book_id}/groups/{group_id}/contacts",
    params(
        ("book_id"  = String, Path, description = "Address book UUID"),
        ("group_id" = String, Path, description = "Group UUID"),
    ),
    responses(
        (status = 204, description = "Contact added to group"),
        (status = 400, description = "Invalid contact ID", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group or contact not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn add_contact_to_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id)): Path<(String, String)>,
    Json(body): Json<AddContactToGroupRequest>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = GroupMembershipDto {
        group_id: group_id.clone(),
        contact_id: body.contact_id,
    };
    match state
        .contact_service
        .add_contact_to_group(dto, auth_user.id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            error!("Error adding contact to group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

/// Remove a contact from a group.
#[utoipa::path(
    delete,
    path = "/api/address-books/{book_id}/groups/{group_id}/contacts/{contact_id}",
    params(
        ("book_id"    = String, Path, description = "Address book UUID"),
        ("group_id"   = String, Path, description = "Group UUID"),
        ("contact_id" = String, Path, description = "Contact UUID"),
    ),
    responses(
        (status = 204, description = "Contact removed from group"),
        (status = 403, description = "Access denied or read-only book", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Group or contact not found", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "contacts"
)]
pub async fn remove_contact_from_group(
    State(state): State<ContactsApiState>,
    auth_user: AuthUser,
    Path((book_id, group_id, contact_id)): Path<(String, String, String)>,
) -> impl IntoResponse {
    if book_id == SYSTEM_BOOK_ID {
        return system_book_readonly();
    }
    let dto = GroupMembershipDto {
        group_id: group_id.clone(),
        contact_id,
    };
    match state
        .contact_service
        .remove_contact_from_group(dto, auth_user.id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            error!("Error removing contact from group {}: {}", group_id, err);
            domain_err_to_response(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_dates_distinguish_absent_null_and_clear() {
        // Regression pin (#964): `""` was a 422 and `null` keeps the value, so
        // no request body could remove a date.
        let birthday =
            |json: &str| serde_json::from_str::<UpdateContactRequest>(json).map(|r| r.birthday);
        assert_eq!(birthday("{}").unwrap(), None);
        assert_eq!(birthday(r#"{"birthday":null}"#).unwrap(), None);
        assert_eq!(birthday(r#"{"birthday":""}"#).unwrap(), Some(None));
        assert_eq!(
            birthday(r#"{"birthday":"1990-05-15"}"#).unwrap(),
            Some(NaiveDate::from_ymd_opt(1990, 5, 15))
        );
        assert!(birthday(r#"{"birthday":"1990-13-01"}"#).is_err());
    }
}
