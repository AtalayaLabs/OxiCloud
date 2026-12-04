//! App Password entity.
//!
//! Represents an application-specific password that clients (like DAVx⁵, Thunderbird)
//! can use with HTTP Basic Auth to access WebDAV/CalDAV/CardDAV endpoints without
//! requiring interactive OAuth flows.

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Longest user agent recorded on a credential.
///
/// The column is `VARCHAR(256)` and the value is TRUNCATED to fit rather
/// than rejected: `touch_last_used` is fire-and-forget, so a write that
/// failed on an over-long header would silently record nothing at all.
pub const MAX_USER_AGENT_LEN: usize = 256;

/// How a credential came to exist.
///
/// Mirrors `auth.sessions.origin`, which already answers this question for
/// the sibling entity. Stored rather than derived: the previous mechanism
/// was an exact label match (`['Nextcloud', 'Nextcloud (OIDC)']`) living in
/// the frontend, which misfiled a user who picked that name, could not carry
/// policy, and was mutually exclusive with ever improving the label.
///
/// Not called `Kind`: [`CredentialKind`] already names a different axis — the
/// one that selects a scope ceiling.
///
/// [`CredentialKind`]: crate::application::ports::scope_ports::CredentialKind
/// No serde and no `ToSchema`: `domain/` stays framework-free, as
/// [`UserRole`] does. The wire representation lives in the DTO layer.
///
/// [`UserRole`]: crate::domain::entities::user::UserRole
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPasswordOrigin {
    /// The owner asked for it, over `POST /api/auth/app-passwords`.
    User,
    /// A client paired through NextCloud Login Flow v2.
    Nextcloud,
    /// Written by a path that did not declare itself.
    ///
    /// The column default, and deliberately not `User`: a writer that does
    /// not say must not have a provenance invented for it.
    Unknown,
}

impl AppPasswordOrigin {
    /// The stored representation, matching the column's `CHECK` constraint.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Nextcloud => "nextcloud",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a stored value.
    ///
    /// An unrecognised value resolves to [`Self::Unknown`] rather than
    /// failing: the `CHECK` constraint already prevents one being written,
    /// so reaching here means the constraint was widened without this match
    /// being updated, and a credential must not become unreadable for it.
    pub fn from_stored(raw: &str) -> Self {
        match raw {
            "user" => Self::User,
            "nextcloud" => Self::Nextcloud,
            _ => Self::Unknown,
        }
    }
}

/// An application password created by a user for a specific client.
#[derive(Debug, Clone)]
pub struct AppPassword {
    /// Unique identifier.
    pub id: Uuid,
    /// Owner user ID.
    pub user_id: Uuid,
    /// Human-readable label chosen by the user (e.g. "DAVx5 on Pixel 8").
    pub label: String,
    /// Argon2 hash of the generated password token.
    ///
    /// The plain text token is only returned once at creation time.
    pub password_hash: String,
    /// First 8 characters of the plain text token, stored for display purposes
    /// so the user can identify which token is which.
    pub prefix: String,
    /// Scopes, space- or comma-separated (e.g. `oxicloud:files:rw`).
    /// AREA vocabulary since `20261127080000_credential_scopes_to_areas`;
    /// the protocol names it replaced named the same permission twice.
    pub scopes: String,
    /// When this app password was created.
    pub created_at: DateTime<Utc>,
    /// When this app password was last used for authentication.
    ///
    /// Accurate only to the Basic-auth cache TTL, because it is written on a
    /// cache MISS. Against an idle window measured in months that is noise,
    /// but it is why such a window may never be configured near the TTL.
    pub last_used_at: Option<DateTime<Utc>>,
    /// Source address at the last uncached verification.
    ///
    /// A sample rather than a log — see [`Self::last_used_at`]. Of limited
    /// use for identifying a device, since everything behind one NAT reports
    /// the same address; [`Self::last_used_ua`] is what distinguishes them.
    pub last_used_ip: Option<String>,
    /// User agent at the last uncached verification, truncated to
    /// [`MAX_USER_AGENT_LEN`].
    ///
    /// Client-controlled, so untrusted text on display.
    pub last_used_ua: Option<String>,
    /// An explicit deadline the user asked for — `None` is the normal case.
    ///
    /// **This is not how credentials usually die.** Expiry is by IDLENESS:
    /// a credential that has not been used within the configured window is
    /// refused, which means a working client renews itself simply by being
    /// used, and a device that was thrown away stops working on its own.
    /// This field is for the case that genuinely wants a date — a script's
    /// credential, or a contractor's.
    pub expires_at: Option<DateTime<Utc>>,
    /// Whether the user has this credential enabled.
    ///
    /// A deliberate, user-facing pause. **Nothing may collect a row because
    /// of this flag** — that is why the old `delete_expired` was removed
    /// rather than wired up.
    pub active: bool,
    /// How this credential came to exist.
    pub origin: AppPasswordOrigin,
}

impl AppPassword {
    /// Create a new app password entity.
    ///
    /// The caller is responsible for hashing the raw token and passing
    /// the hash and prefix.
    pub fn new(
        user_id: Uuid,
        label: String,
        password_hash: String,
        prefix: String,
        scopes: String,
        expires_at: Option<DateTime<Utc>>,
        origin: AppPasswordOrigin,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            user_id,
            label,
            password_hash,
            prefix,
            scopes,
            created_at: Utc::now(),
            last_used_at: None,
            last_used_ip: None,
            last_used_ua: None,
            expires_at,
            active: true,
            origin,
        }
    }

    /// Check whether this app password has passed an explicit deadline.
    ///
    /// Only answers the `expires_at` question. **Idle expiry is not visible
    /// here** — it depends on configuration the domain layer does not hold,
    /// and it is enforced in the two Basic-auth queries so that a dormant
    /// credential is refused rather than merely collected later. A caller
    /// wanting "is this usable" must ask the repository, not this entity.
    pub fn is_expired(&self) -> bool {
        if let Some(exp) = self.expires_at {
            Utc::now() >= exp
        } else {
            false
        }
    }

    /// Truncate a user agent to what the column accepts, on a char boundary.
    ///
    /// Truncating by bytes would panic mid-codepoint on a multi-byte header,
    /// which a client controls — so this is a reachable panic, not a
    /// theoretical one.
    pub fn truncate_user_agent(raw: &str) -> String {
        if raw.len() <= MAX_USER_AGENT_LEN {
            return raw.to_string();
        }
        let mut end = MAX_USER_AGENT_LEN;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        raw[..end].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user agent is client-controlled input, so an over-long one must be
    /// truncated rather than rejected — the touch that writes it is
    /// fire-and-forget, so a rejected write records nothing at all.
    #[test]
    fn truncate_user_agent_bounds_to_column_width() {
        let long = "m".repeat(MAX_USER_AGENT_LEN + 50);
        assert_eq!(
            AppPassword::truncate_user_agent(&long).len(),
            MAX_USER_AGENT_LEN
        );
    }

    #[test]
    fn truncate_user_agent_leaves_short_input_alone() {
        let ua = "mirall/3.13.0 (Nextcloud, macos-23.5.0)";
        assert_eq!(AppPassword::truncate_user_agent(ua), ua);
    }

    /// Truncating by BYTES would panic mid-codepoint, and the user agent is
    /// a header the client chooses — so this is a reachable panic rather
    /// than a theoretical one. The boundary walk is what prevents it.
    #[test]
    fn truncate_user_agent_does_not_split_a_codepoint() {
        // 'é' is two bytes, so the naive cut lands inside the last one.
        let ua = "é".repeat(MAX_USER_AGENT_LEN);
        let out = AppPassword::truncate_user_agent(&ua);
        assert!(out.len() <= MAX_USER_AGENT_LEN);
        assert!(ua.starts_with(&out));
    }

    /// `unknown` is the column default, so an unrecognised stored value must
    /// not make a credential unreadable — it resolves to `Unknown`, and the
    /// `CHECK` constraint is what actually prevents one being written.
    #[test]
    fn origin_round_trips_and_degrades_to_unknown() {
        for origin in [
            AppPasswordOrigin::User,
            AppPasswordOrigin::Nextcloud,
            AppPasswordOrigin::Unknown,
        ] {
            assert_eq!(AppPasswordOrigin::from_stored(origin.as_str()), origin);
        }
        assert_eq!(
            AppPasswordOrigin::from_stored("something_new"),
            AppPasswordOrigin::Unknown
        );
    }
}
