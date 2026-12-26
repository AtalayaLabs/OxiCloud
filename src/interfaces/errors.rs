//! HTTP/API Error types for the interfaces layer.
//!
//! This module contains error types specific to the HTTP/API layer.
//! These errors handle the conversion from domain errors to HTTP responses.

use std::borrow::Cow;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::domain::errors::{DomainError, ErrorKind};

/// Error type for HTTP/API responses.
///
/// This struct represents errors that will be returned to HTTP clients.
/// It contains the HTTP status code, a user-friendly message, and an error
/// type identifier. `error_type` is a `Cow`: every built-in constructor and
/// the `DomainError` conversion use a `&'static str` from a closed set, so
/// the common 4xx path allocates nothing for it (benches/ROUND11.md §9).
#[derive(Debug)]
pub struct AppError {
    pub status_code: StatusCode,
    pub message: String,
    pub error_type: Cow<'static, str>,
}

/// JSON response structure for errors, borrowing from the `AppError` it
/// renders — `error` and `message` intentionally serialize the SAME string
/// for backwards compatibility (legacy handlers returned `{"error": …}`,
/// AppError returned `{"message": …}`); serializing one buffer twice
/// replaces the old per-response deep clone.
#[derive(Serialize)]
pub struct ErrorResponse<'a> {
    pub status: &'a str,
    pub error: &'a str,
    pub message: &'a str,
    pub error_type: &'a str,
}

/// OpenAPI-visible owned mirror of [`ErrorResponse`] — same wire shape,
/// no borrowed lifetime (utoipa's `ToSchema` needs an owned type).
/// Published in `components.schemas` so the generated SDK and third-party
/// clients have a typed body to deserialize 4xx/5xx responses against
/// instead of treating them as untyped `unknown`. The SPA's hand-written
/// `apiErrorFromSdkError` helper can lean on this shape once individual
/// `#[utoipa::path]` response blocks reference it (a follow-up sweep —
/// introducing the schema here is the enabling step, not the full
/// migration).
///
/// `error_type` is a free-form `String` by design (not a closed enum):
/// the server emits both `ErrorKind::wire_name()` values (e.g.
/// `AccessDenied`, `NotFound`) and handler-specific PascalCase literals
/// (e.g. `AccountDeactivated`, `PasswordLoginDisabled`, `EmailNotVerified`,
/// `RegistrationDomainNotAllowed`). Enumerating every value in the
/// schema would force a schema bump + client regeneration on every new
/// error branch; keeping it string + documenting known values preserves
/// the stable wire contract without that tax. Known values below should
/// be updated when new branches land but aren't load-bearing on the
/// schema's validity.
///
/// Examples seen on the wire (not exhaustive):
///   * `ErrorKind::wire_name()` values: `AccessDenied`, `NotFound`,
///     `InvalidInput`, `AlreadyExists`, `Conflict`, `QuotaExceeded`,
///     `InternalError`, `TransientBackend`, `Timeout`,
///     `PreconditionFailed`, `AccountDeactivated`.
///   * Handler-emitted literals: `PasswordLoginDisabled`,
///     `EmailNotVerified`, `RegistrationDisabled`,
///     `RegistrationDomainNotAllowed`, `OpaqueLoginRequired`,
///     `PasswordChangeRequired`, `PasswordUnchanged`, `AccountLocked`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ApiErrorBody {
    /// Numeric HTTP status rendered as a string (e.g. `"403"`, `"404"`).
    #[schema(example = "403")]
    pub status: String,
    /// Human-readable message. Duplicates `error` for backwards compat
    /// with pre-AppError handlers that returned `{"error": "…"}`.
    #[schema(example = "Account deactivated")]
    pub message: String,
    /// Same string as `message`; preserved for legacy clients that key
    /// on `error` instead of `message`.
    #[schema(example = "Account deactivated")]
    pub error: String,
    /// Machine-readable PascalCase discriminator the SPA switches on.
    /// See the struct doc for the current enumeration of known values.
    #[schema(example = "AccountDeactivated")]
    pub error_type: String,
}

/// RFC 6749 § 5.2 / RFC 7009 § 2.2.1 OAuth 2.0 error response body.
///
/// This is the SPEC-REQUIRED shape for OAuth-flavoured endpoints that
/// federated identity providers call directly — our OIDC Back-Channel
/// Logout receiver at `/api/auth/oidc/backchannel-logout`, and any
/// future endpoint we expose for a federated IdP to probe. Its shape
/// is NOT ours to redesign: compliant IdPs parse exactly these two
/// fields, and some reject responses that carry sibling fields they
/// don't recognise.
///
/// `error` here is a **lowercase_snake OAuth error code** (e.g.
/// `invalid_request`, `invalid_token`, `unsupported_token_type`), NOT
/// the OxiCloud machine `error_type` discriminator used elsewhere.
/// Specifically distinct from `ApiErrorBody.error_type`: an IdP sees
/// `invalid_request` and knows it must retry/resign; our SPA sees
/// `error_type: InvalidInput` and shows a localised message. Different
/// audiences, different vocabularies — keeping two shapes keeps either
/// one honest.
///
/// Used by:
///   * `oidc_backchannel_logout` — 400 on validation failure,
///     503 when OIDC isn't configured.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OAuthErrorResponse {
    /// Lowercase_snake OAuth 2.0 / OIDC error code. RFC 6749 § 5.2 lists
    /// the common vocabulary (`invalid_request`, `invalid_client`,
    /// `invalid_grant`, `unauthorized_client`, `unsupported_grant_type`,
    /// `invalid_scope`); extensions add more (`invalid_token` from RFC
    /// 7009, `authentication_not_configured` is our own).
    #[schema(example = "invalid_request")]
    pub error: String,
    /// Human-readable context — optional on the wire per the specs, but
    /// we always send one because operators tailing the IdP's logs
    /// benefit from the extra breadcrumb when the signed token itself
    /// is opaque to them.
    #[schema(example = "logout_token validation failed")]
    pub error_description: String,
}

/// `error_type` of [`AppError::invalid_sync_token`]; `into_response`
/// renders it as a DAV precondition body instead of JSON.
pub const INVALID_SYNC_TOKEN: &str = "InvalidSyncToken";

/// Same for [`AppError::unsupported_report`].
pub const UNSUPPORTED_REPORT: &str = "UnsupportedReport";

impl AppError {
    /// Create a new AppError with custom status code, message and error type.
    pub fn new(
        status_code: StatusCode,
        message: impl Into<String>,
        error_type: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            status_code,
            message: message.into(),
            error_type: error_type.into(),
        }
    }

    /// Create a 400 Bad Request error.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message, "BadRequest")
    }

    /// Create a 401 Unauthorized error.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message, "Unauthorized")
    }

    /// Create a 403 Forbidden error.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message, "Forbidden")
    }

    /// Create a 404 Not Found error.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message, "NotFound")
    }

    /// Create a 500 Internal Server Error.
    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message, "InternalError")
    }

    /// Create a 405 Method Not Allowed error.
    pub fn method_not_allowed(message: impl Into<String>) -> Self {
        Self::new(StatusCode::METHOD_NOT_ALLOWED, message, "MethodNotAllowed")
    }

    /// Create a 409 Conflict error.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message, "Conflict")
    }

    /// Create a 423 Locked error (WebDAV).
    pub fn locked(message: impl Into<String>) -> Self {
        Self::new(StatusCode::LOCKED, message, "Locked")
    }

    /// Create a 415 Unsupported Media Type error.
    pub fn unsupported_media_type(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message,
            "UnsupportedMediaType",
        )
    }

    /// Create a 412 Precondition Failed error.
    pub fn precondition_failed(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PRECONDITION_FAILED,
            message,
            "PreconditionFailed",
        )
    }

    /// Create a 413 Payload Too Large error.
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, message, "PayloadTooLarge")
    }

    /// Create a 501 Not Implemented error.
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, message, "NotImplemented")
    }

    /// The one response for every sync-token the server will not answer:
    /// malformed, issued for another collection, expired, or ahead of the
    /// change log. RFC 6578 §3.2's `DAV:valid-sync-token` precondition,
    /// rendered as 403 with that `DAV:error` body (see `into_response`).
    ///
    /// Deliberately uniform: the body and message never say WHICH check
    /// failed, so a client cannot probe whether a token's collection
    /// exists or how far the log reaches. The cause goes to the audit log
    /// (`event = "sync.token_rejected"`). Every client checked (Thunderbird
    /// CalDAV and CardDAV, Evolution, python-caldav) treats this response
    /// as "discard state and resync" — unlike the 507 it replaced, which
    /// left Thunderbird retrying the dead token forever.
    pub fn invalid_sync_token() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "Invalid sync-token",
            INVALID_SYNC_TOKEN,
        )
    }

    /// The resource does not support the requested REPORT: RFC 3253 §3.6's
    /// `DAV:supported-report` precondition. 403, as a retry cannot succeed.
    pub fn unsupported_report() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "This report is not supported here",
            UNSUPPORTED_REPORT,
        )
    }

    /// Create a 503 Service Unavailable error.
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            message,
            "ServiceUnavailable",
        )
    }
}

/// HTTP status for a domain error kind.
///
/// Split out of `From<DomainError> for AppError` so callers that hold a
/// `kind` without a `DomainError` can reach the same decision — the batch
/// endpoints need it to report a wholly-failed batch with the status its
/// single cause deserves (a quota failure is 507, not 400) instead of
/// inventing a second mapping that could drift from this one.
pub fn status_for_kind(kind: ErrorKind) -> StatusCode {
    match kind {
        ErrorKind::NotFound => StatusCode::NOT_FOUND,
        ErrorKind::AlreadyExists => StatusCode::CONFLICT,
        ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        ErrorKind::AccessDenied => StatusCode::FORBIDDEN,
        ErrorKind::Timeout => StatusCode::REQUEST_TIMEOUT,
        ErrorKind::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorKind::NotImplemented => StatusCode::NOT_IMPLEMENTED,
        ErrorKind::UnsupportedOperation => StatusCode::METHOD_NOT_ALLOWED,
        ErrorKind::DatabaseError => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorKind::QuotaExceeded => StatusCode::INSUFFICIENT_STORAGE,
        ErrorKind::Conflict => StatusCode::CONFLICT,
        ErrorKind::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
        // 503, not 500: the request was fine and the same request
        // may well succeed shortly. That is what a caller needs to
        // decide whether to retry, and it is what a reverse proxy
        // keys off to avoid caching the failure.
        ErrorKind::TransientBackend => StatusCode::SERVICE_UNAVAILABLE,
        // 403, not 401: the credentials were correct — the account
        // is just no longer permitted. See `login()` for the
        // ordering that makes this distinguishable only AFTER a
        // successful credential check.
        ErrorKind::AccountDeactivated => StatusCode::FORBIDDEN,
        // `DAV:valid-sync-token` precondition — see
        // `AppError::invalid_sync_token`.
        ErrorKind::SyncTokenExpired => StatusCode::FORBIDDEN,
    }
}

impl From<DomainError> for AppError {
    fn from(err: DomainError) -> Self {
        // Drop the domain message: it names the rejection reason, which
        // is for the audit log only.
        if err.kind == ErrorKind::SyncTokenExpired {
            return Self::invalid_sync_token();
        }
        let status_code = status_for_kind(err.kind);

        Self {
            status_code,
            message: err.message,
            // Machine-readable PascalCase for the SPA's error_type
            // switch — see `ErrorKind::wire_name` for the stability
            // contract and why this is distinct from `as_str`.
            error_type: Cow::Borrowed(err.kind.wire_name()),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status_code;

        let precondition = match self.error_type.as_ref() {
            INVALID_SYNC_TOKEN => Some("valid-sync-token"),
            UNSUPPORTED_REPORT => Some("supported-report"),
            _ => None,
        };
        if let Some(name) = precondition {
            return (
                status,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "application/xml; charset=utf-8",
                )],
                format!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
                     <D:error xmlns:D=\"DAV:\"><D:{name}/></D:error>\n"
                ),
            )
                .into_response();
        }

        // Sanitize 500 Internal Server Error to prevent information leakage.
        // Log the full error server-side for debugging, return a generic
        // message to the client. Other status codes (including 5xx like
        // 501, 503, 507) keep their intentionally user-facing messages.
        let client_message: &str = if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(
                error_type = %self.error_type,
                "Internal server error: {}",
                self.message
            );
            "An internal error occurred. Please try again later."
        } else {
            &self.message
        };

        let status_line = status.to_string();
        let error_response = ErrorResponse {
            status: &status_line,
            error: client_message,
            message: client_message,
            error_type: &self.error_type,
        };

        let body = Json(&error_response);
        (status, body).into_response()
    }
}
