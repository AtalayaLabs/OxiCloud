//! DTOs for App Password (application-specific passwords for DAV clients).

use crate::application::dtos::ip_geoloc_dto::IpGeoLocDto;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

// ============================================================================
// Request DTOs
// ============================================================================

/// POST /api/auth/app-passwords — create a new app password
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateAppPasswordRequestDto {
    /// Human-readable label (e.g. "DAVx5 on Pixel 8")
    pub label: String,
    /// Scopes, space- or comma-separated (e.g. `oxicloud:files:rw`).
    /// Omitted means the default set: files, calendar and contacts at
    /// `:rw`, plus `sharing:ro`.
    #[serde(default = "default_scopes")]
    pub scopes: String,
    /// Optional expiration in days (None = never expires)
    pub expires_in_days: Option<u32>,
}

/// The default scope set, matching the column default in
/// `20261127080000_credential_scopes_to_areas.sql`.
///
/// The two MUST agree: a request omitting `scope` falls back to this, and
/// a row inserted without the column falls back to the SQL default. If
/// they diverge, the same credential gets different scopes depending on
/// which path created it.
///
/// Area vocabulary, `oxicloud:`-prefixed — see § Wire format on why these
/// values live in the OAuth scope namespace and must not collide with
/// OIDC's reserved names.
///
/// No `account`: avatars are the only profile-shaped thing a sync client
/// fetches, and they are SCOPELESS — keyed by `{user}`, serving initials
/// for any name, so they enumerate nothing.
fn default_scopes() -> String {
    "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro".to_string()
}

// ============================================================================
// Response DTOs
// ============================================================================

/// Response when an app password is created — includes the plain-text password
/// that is shown ONCE to the user.
#[derive(Debug, Serialize, ToSchema)]
pub struct AppPasswordCreatedResponseDto {
    /// Unique identifier for this app password.
    pub id: String,
    /// The label chosen by the user.
    pub label: String,
    /// The plain-text app password — shown only ONCE.
    /// Format: `oxicloud-XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX`
    pub password: String,
    /// The username to use with HTTP Basic Auth.
    pub username: String,
    /// Active scopes.
    pub scopes: String,
    /// Expiration date or null for never.
    pub expires_at: Option<String>,
    /// Usage instructions for common clients.
    pub instructions: AppPasswordInstructions,
}

/// Usage instructions included in the creation response.
#[derive(Debug, Serialize, ToSchema)]
pub struct AppPasswordInstructions {
    pub davx5: String,
    pub thunderbird: String,
    pub rclone: String,
    pub curl_example: String,
}

/// What state a credential is in, as one total value.
///
/// Replaces the previous `active: bool`, which was DERIVED as
/// `ap.active && !ap.is_expired()` and so reported an expired-but-enabled
/// credential as "revoked" — a state the user never chose. Three named
/// states cannot express that, and cannot express the meaningless
/// combinations a second boolean would have allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppPasswordStatus {
    /// Usable right now.
    Active,
    /// The user turned it off. Nothing collects a credential for being in
    /// this state — see the janitor's rules.
    Disabled,
    /// Past an explicit deadline, or quiet for longer than the idle
    /// window. Either way it no longer authenticates.
    Expired,
}

/// How a credential came to exist, on the wire.
///
/// The frontend previously inferred this by matching the label against
/// `['Nextcloud', 'Nextcloud (OIDC)']`, which misfiled a user who chose
/// that name and made the label impossible to improve. It is a stored
/// column now; this is its serialisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppPasswordOriginDto {
    /// The owner asked for it over the REST API.
    User,
    /// A client paired through NextCloud Login Flow v2.
    Nextcloud,
    /// Written by a path that did not declare itself.
    Unknown,
}

impl From<crate::domain::entities::app_password::AppPasswordOrigin> for AppPasswordOriginDto {
    fn from(origin: crate::domain::entities::app_password::AppPasswordOrigin) -> Self {
        use crate::domain::entities::app_password::AppPasswordOrigin as Domain;
        match origin {
            Domain::User => Self::User,
            Domain::Nextcloud => Self::Nextcloud,
            Domain::Unknown => Self::Unknown,
        }
    }
}

/// Summary of an app password (list view — never includes the plain-text password).
#[derive(Debug, Serialize, ToSchema)]
pub struct AppPasswordSummaryDto {
    pub id: String,
    pub label: String,
    /// First 8 chars of the token for identification.
    ///
    /// Load-bearing in the UI, not decoration: every credential minted by
    /// a NextCloud pairing used to carry the identical label, so this plus
    /// the device fields are what let a user tell which of several rows is
    /// which before disabling or deleting one.
    pub prefix: String,
    pub scopes: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    /// Source address at the last uncached verification.
    ///
    /// A sample rather than a log — written only when the Basic-auth cache
    /// misses, so at most once per TTL per credential. Of limited use for
    /// identifying a device, since everything behind one NAT reports the
    /// same address.
    /// Omitted when absent rather than serialised as null, so the spec can
    /// declare this as the TYPE directly instead of a `oneOf` union with
    /// null — which OpenAPI 3.1 encodes correctly but which a diff tool can
    /// only describe as `any`, and an untyped field is worse for a client
    /// than an absent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = IpGeoLocDto)]
    pub last_used_ip: Option<IpGeoLocDto>,
    /// User agent at the last uncached verification.
    ///
    /// **Client-controlled, so untrusted text.** This is the field that
    /// actually distinguishes devices, because NextCloud clients send
    /// recognisable agents.
    pub last_used_ua: Option<String>,
    /// An explicit deadline the user asked for. Normally null: a credential
    /// dies by going quiet, not by a date.
    pub expires_at: Option<String>,
    pub status: AppPasswordStatus,
    pub origin: AppPasswordOriginDto,
}

/// PATCH /api/auth/app-passwords/{id} — change what a credential may do.
///
/// Every field is optional and only the present ones are applied, so a
/// client can toggle `enabled` without restating the scopes it does not
/// want to change. An empty body is a no-op rather than an error.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateAppPasswordRequestDto {
    /// Turn the credential on or off. Disabling is a deliberate pause and
    /// the janitor never collects a row for being disabled.
    pub enabled: Option<bool>,
    /// Replace the scope string. Narrowed by the app-password ceiling
    /// exactly as at mint, so this cannot widen a credential into `admin`
    /// or `security`, and a request asking for more is reported narrowed.
    pub scopes: Option<String>,
    /// Set (`Some`) or clear (`Some(None)`) the explicit deadline.
    ///
    /// Double option on purpose: omitting the field leaves the deadline
    /// alone, while sending `null` removes it. One level could not tell
    /// those apart, and "leave it" is the common case.
    #[serde(default, deserialize_with = "deserialize_present_option")]
    pub expires_at: Option<Option<String>>,
}

/// Distinguish "field absent" from "field present and null".
///
/// `#[serde(default)]` supplies the outer `None` when the key is missing;
/// this runs only when the key IS present, so it wraps whatever came in —
/// including `null` — into `Some`. Hand-rolled rather than pulling in
/// `serde_with` for one field.
fn deserialize_present_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Response for list endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct AppPasswordListResponseDto {
    pub app_passwords: Vec<AppPasswordSummaryDto>,
    pub total: usize,
}

/// Response for revoke endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct AppPasswordRevokeResponseDto {
    pub status: String,
    pub id: String,
}
