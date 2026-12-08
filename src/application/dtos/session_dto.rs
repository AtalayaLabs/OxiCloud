//! DTOs for the admin sessions panel.
//!
//! [`SessionSummaryDto`] is the wire shape returned by
//! `GET /api/admin/sessions`. It's deliberately narrower than the
//! `Session` domain entity — the `refresh_token` and any OIDC
//! ID-token payload are **never** serialized; the raw DPoP thumbprint
//! is truncated to an 8-char prefix so an admin viewing another
//! user's sessions cannot exfiltrate the full binding fingerprint.
//!
//! Enrichment (username/email lookup for each `user_id`) is
//! intentionally deferred to the SPA — it already caches the admin
//! user list, and doing the JOIN server-side would either force a
//! per-request JOIN (extra work most operators don't need) or a
//! separate batch fetch (extra round-trip). Frontend cross-references
//! `user_id` against its cached user list.

use crate::application::dtos::ip_geoloc_dto::IpGeoLocDto;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::domain::entities::session::{Session, SessionOrigin};

/// The "recently seen" threshold that turns a session's
/// `last_seen_at` into a green-dot "Online" badge on the admin
/// sessions panel — AND the same window that drives the
/// `oxicloud_sessions_online[_users]` Prometheus gauges (see
/// `src/infrastructure/services/session_liveness_gauges.rs`).
/// The two MUST agree so the dashboard's per-row badge count
/// matches the gauge's aggregate — one source of truth here.
///
/// 5 min feels responsive without over-fluctuating with
/// tab-open-then-close blips. Deliberately hardcoded, not an
/// env var — see `docs/plan/sessions.md` §"Config surface" for
/// the reasoning.
pub const ONLINE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Authenticated-caller context — the caller's identity + session-
/// bound signals a service method might key off. Constructed at the
/// handler boundary from `AuthUser` and passed through unchanged;
/// keeps service signatures flat instead of accumulating parallel
/// `caller_id`, `caller_jkt`, `caller_ip` parameters. Every
/// caller-context field lives here, one place to extend.
///
/// Not admin-specific — any handler that needs caller context can
/// build one from `AuthUser`. Admin methods just happen to be the
/// first callers (sessions panel's `is_current` comparison and
/// audit lines).
#[derive(Debug, Clone)]
pub struct SessionCaller<'a> {
    /// AuthZ subject — used by `require_admin_caller` and audit lines.
    pub id: Uuid,
    /// Caller's own DPoP thumbprint from the JWT `cnf.jkt` claim.
    /// Enables the sessions panel's "you are here" highlight
    /// ([`SessionSummaryDto::is_current`]) — `None` when the caller
    /// logged in via an unbound path (legacy password without DPoP,
    /// pre-bind OIDC redirect, etc.).
    pub dpop_jkt: Option<&'a str>,
    /// The caller's OWN session id, from the JWT `sid` claim
    /// (`CurrentCaller::token`).
    ///
    /// The primary input to [`SessionSummaryDto::is_current`], with
    /// `dpop_jkt` as the fallback. Identity beats correlation: a session
    /// id names exactly one row, whereas a thumbprint identifies a KEY —
    /// and two sessions bound to the same key would both light up.
    ///
    /// Added because the thumbprint alone made the highlight unavailable
    /// to most callers: it needs BOTH sides bound, so every non-DPoP
    /// session (password login without WebCrypto, NextCloud clients,
    /// CLI tools, pre-bind OIDC redirects) saw no "this is you" row at
    /// all. Tolerable on the admin panel, where the stakes are an
    /// administrator's own branch; not tolerable on
    /// `GET /api/auth/sessions`, where the flag is what stands between a
    /// user and revoking the laptop they are holding.
    ///
    /// `None` for a credential that is not a JWT — an app password over
    /// Basic auth carries no `sid` — in which case the fallback applies
    /// and, failing that, no row highlights.
    pub session_id: Option<Uuid>,
}

/// Paged envelope for the two session listings.
///
/// ONE type for both `GET /api/admin/sessions` and
/// `GET /api/auth/sessions`, because they return the same rows: the
/// services behind them both yield `Vec<SessionSummaryDto>`, which was
/// already true and invisible — both handlers built the envelope with an
/// ad-hoc `json!` and both declared `body = Object`, so the generated
/// TypeScript typed the response `{[key: string]: unknown}` and the
/// frontend hand-wrote the shape to compensate.
///
/// A hand-written copy of a wire shape is the thing that drifts: it
/// compiles whatever the server does. Declaring it once means the SDK
/// carries it and a field added here reaches both callers.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SessionsPageDto {
    pub sessions: Vec<SessionSummaryDto>,
    /// Echoed back so a caller can tell a short page from the last one.
    pub limit: i64,
    pub offset: i64,
}

/// Wire shape for `GET /api/admin/sessions`. Contains everything the
/// admin table renders and **nothing the raw session entity would
/// leak** (refresh token, OIDC ID-token, full DPoP thumbprint).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SessionSummaryDto {
    pub id: Uuid,
    pub user_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Wall-clock time this session was last observed serving an
    /// authenticated request. Moved forward per request by the
    /// in-process [`LastSeenTracker`](crate::infrastructure::services::last_seen_tracker)
    /// via a batched UPDATE every 30 s — so this value trails the
    /// true "last seen" by at most one flush interval on a running
    /// server. On DB read it always converges after a graceful
    /// shutdown flush. Distinct from `created_at`: that only moves
    /// on session rotation (silent refresh), so its resolution is
    /// capped at the access-token TTL. The admin table renders a
    /// "last seen X ago" column off this field.
    pub last_seen_at: DateTime<Utc>,
    /// IP the session was CREATED from: the login IP, or for
    /// `origin = device` the approver's browser IP. Inherited across
    /// rotation, so it stays the family's authorisation point rather
    /// than drifting to "where it last refreshed".
    ///
    /// An `IpGeoLocDto` rather than a bare string since the geolocation
    /// work: the address and what it resolves to are one value, so a
    /// country without its address is not representable.
    /// Omitted when absent rather than serialised as null, so the spec can
    /// declare this as the TYPE directly instead of a `oneOf` union with
    /// null — which OpenAPI 3.1 encodes correctly but which a diff tool can
    /// only describe as `any`, and an untyped field is worse for a client
    /// than an absent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = IpGeoLocDto)]
    pub created_ip: Option<IpGeoLocDto>,
    /// IP the session was last USED from, to within the last-seen
    /// flush interval. `None` until it serves a request.
    ///
    /// Rendered beside `created_ip` because **the mismatch is the
    /// signal**: a session authorised from one address and now used
    /// from another is the shape of a stolen credential, which neither
    /// column shows alone.
    /// Omitted when absent rather than serialised as null, so the spec can
    /// declare this as the TYPE directly instead of a `oneOf` union with
    /// null — which OpenAPI 3.1 encodes correctly but which a diff tool can
    /// only describe as `any`, and an untyped field is worse for a client
    /// than an absent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = IpGeoLocDto)]
    pub last_seen_ip: Option<IpGeoLocDto>,
    pub user_agent: Option<String>,
    /// `true` iff the session is DPoP-bound. Rendered as a lock icon
    /// in the admin table. Complements the auth-badges surface.
    pub is_bound: bool,
    /// First 8 chars of the DPoP thumbprint when bound, `None` otherwise.
    /// Enough to distinguish two bindings of the same user across
    /// devices at a glance; not enough to leak the full jkt.
    pub dpop_jkt_prefix: Option<String>,
    /// `true` when the row is revoked. Present because the panel has an
    /// opt-in "include revoked" checkbox — active-only listings will
    /// always show `false` here, but forensics listings need the flag.
    pub is_revoked: bool,
    /// Whether this row is currently usable — `!revoked && expires_at > now()`.
    /// Kept server-side so the SPA doesn't drift if the browser clock is off.
    /// **Distinct from [`is_online`](Self::is_online)** — this is a
    /// *lifecycle* signal (row still has authority), that one is a
    /// *presence* signal (a request landed on it lately).
    pub is_active: bool,
    /// Whether the session was actually observed serving a request in the
    /// last [`ONLINE_WINDOW`] (5 min). Presence signal, orthogonal to
    /// [`is_active`](Self::is_active): a session may be active-and-online
    /// (green dot in the admin table), active-and-idle (no dot, "last
    /// seen 12 min ago"), or non-active-and-offline (expired / revoked
    /// rows are never online). Derived server-side against
    /// [`ONLINE_WINDOW`] so the row-level badge stays consistent with
    /// the `oxicloud_sessions_online[_users]` Prometheus aggregates.
    ///
    /// Guaranteed `false` for revoked / expired rows — those short-
    /// circuit before the recency check so a revoked row that happened
    /// to receive a request in its final second before revocation
    /// doesn't confusingly render "Online" post-revocation.
    pub is_online: bool,
    // NOTE: no `oidc_sid` / `oidc_sid_prefix` field. The IdP-emitted
    // sid identifies the row's upstream session and stays server-side
    // (used by Back-Channel Logout matching). Exposing even a prefix
    // earns no operator utility over what `id` / `created_at` /
    // `created_ip` / `user_agent` already give. `origin` below answers
    // "how did this session start?" cleanly.
    /// How the session was minted — see [`SessionOrigin`]. Set at
    /// INSERT time by the login handler and carried over on refresh
    /// (rotation doesn't change how the user first authenticated).
    /// Drives the admin panel's origin column + filter.
    pub origin: SessionOrigin,
    /// `true` when this row IS the caller's currently-active session —
    /// set by the service layer by comparing the row's `dpop_jkt` with
    /// the caller's own bound thumbprint. Lets the admin panel flag
    /// "revoking this cuts your own branch" so an admin doesn't
    /// accidentally log themselves out. `false` when either side is
    /// unbound (can't correlate) or when the jkts don't match.
    pub is_current: bool,
}

impl From<Session> for SessionSummaryDto {
    fn from(s: Session) -> Self {
        Self::from_session(s, None, None)
    }
}

impl SessionSummaryDto {
    /// Build the DTO with an optional `caller_jkt` used to compute
    /// `is_current`. Pass the admin caller's DPoP thumbprint to have
    /// the panel highlight the caller's own row; pass `None` when
    /// the caller is unbound (no jkt = no correlation) or from
    /// non-admin contexts.
    pub fn from_session(
        s: Session,
        caller_jkt: Option<&str>,
        caller_session_id: Option<Uuid>,
    ) -> Self {
        let is_revoked = s.is_revoked();
        let is_expired = s.is_expired();
        let is_active = !is_revoked && !is_expired;
        let jkt = s.dpop_jkt().map(|s| s.to_owned());
        let dpop_jkt_prefix = jkt.as_ref().map(|t| t.chars().take(8).collect::<String>());
        // Session id first, thumbprint second.
        //
        // The id is an identity match — it names exactly this row. The
        // thumbprint is a correlation: it identifies a KEY, so two
        // sessions bound to the same key would both claim to be current.
        // The fallback stays because a DPoP-bound caller whose token
        // predates `sid` still correlates, and losing the highlight for
        // them would be a regression.
        let is_current = match (caller_session_id, jkt.as_deref(), caller_jkt) {
            (Some(caller_sid), _, _) => s.id() == caller_sid,
            (None, Some(row), Some(caller)) => row == caller,
            _ => false,
        };
        // Presence check gated on lifecycle — a revoked or expired
        // row's `last_seen_at` may still be fresh (the last request
        // that arrived just before revocation), but calling it
        // "Online" post-revocation would confuse an admin reading
        // the panel. Short-circuit on !is_active.
        let online_cutoff = match chrono::Duration::from_std(ONLINE_WINDOW) {
            Ok(d) => Utc::now() - d,
            // Cast can only fail on a Duration too large for i64
            // milliseconds; not reachable with our 5 min constant.
            // Fall back to "never online" rather than panic — a
            // wrong badge is fixable, a request-path panic is not.
            Err(_) => DateTime::<Utc>::MAX_UTC,
        };
        let is_online = is_active && s.last_seen_at() > online_cutoff;
        Self {
            id: s.id(),
            user_id: s.user_id(),
            created_at: s.created_at(),
            expires_at: s.expires_at(),
            last_seen_at: s.last_seen_at(),
            created_ip: s.created_ip().map(IpGeoLocDto::unresolved),
            last_seen_ip: s.last_seen_ip().map(IpGeoLocDto::unresolved),
            user_agent: s.user_agent().map(str::to_owned),
            is_bound: jkt.is_some(),
            dpop_jkt_prefix,
            is_revoked,
            is_active,
            is_online,
            origin: s.origin(),
            is_current,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A session needs an `AdmittedCaller`, so a test needs one too.
    /// `admitted_for_test` is `#[cfg(test)]`-only — see its doc for why
    /// it is deliberately not behind `test_utils`.
    fn admitted() -> crate::domain::entities::admitted_caller::AdmittedCaller {
        let user = crate::domain::entities::user::User::new(
            "session-fixture@example.com".to_string(),
            Some("session-fixture".to_string()),
            Some("hash".to_string()),
            None,
            None,
            None,
            crate::domain::entities::user::UserRole::User,
            0,
            false,
        )
        .expect("fixture user");
        crate::domain::entities::admitted_caller::AdmittedCaller::admitted_for_test(user)
    }

    use chrono::Duration;

    fn base(revoked: bool, jkt: Option<&str>) -> Session {
        let mut s = Session::new(
            &admitted(),
            "refresh-token".to_string(),
            Some("192.0.2.1".to_string()),
            Some("Mozilla/5.0".to_string()),
            30,
            Uuid::new_v4(),
            crate::domain::entities::session::SessionOrigin::Password,
        );
        if revoked {
            s.revoke();
        }
        if let Some(k) = jkt {
            s = s.with_dpop_jkt(k.to_string());
        }
        s
    }

    fn oidc_session(sid: &str) -> Session {
        Session::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "rt".to_string(),
            Utc::now() + Duration::days(30),
            None,
            None,
            Utc::now(),
            false,
            Uuid::new_v4(),
            Some("dummy.id.token".to_string()),
            Some(sid.to_string()),
            None,
            crate::domain::entities::session::SessionOrigin::Oidc,
            Utc::now(),
            None,
        )
    }

    #[test]
    fn is_current_matches_on_session_id_without_dpop() {
        // The regression this closes: `is_current` needed BOTH sides
        // DPoP-bound, so every non-DPoP session — password login without
        // WebCrypto, NextCloud clients, CLI tools, pre-bind OIDC
        // redirects — saw no "this is you" row at all. Tolerable on the
        // admin panel; not on `GET /api/auth/sessions`, where that flag
        // is what stands between a user and revoking the laptop they are
        // holding.
        //
        // Caught by `auth_own_sessions.hurl` asserting `is_current ==
        // true` for a plain password login and getting `false`.
        let s = base(false, None);
        let own_id = s.id();

        let dto = SessionSummaryDto::from_session(s, None, Some(own_id));
        assert!(
            dto.is_current,
            "a caller holding this very session must see it flagged, DPoP or not",
        );
    }

    #[test]
    fn is_current_is_false_for_another_session_even_with_a_matching_key() {
        // Session id BEATS thumbprint rather than supplementing it. A
        // thumbprint identifies a KEY, so two sessions bound to the same
        // key both used to light up — two "this is you" rows, and a user
        // who revokes the wrong one. An id names exactly one row.
        let other = base(false, Some("same-key"));
        let unrelated_id = Uuid::new_v4();

        let dto = SessionSummaryDto::from_session(other, Some("same-key"), Some(unrelated_id));
        assert!(
            !dto.is_current,
            "the key matched but the session did not — identity must win",
        );
    }

    #[test]
    fn is_current_falls_back_to_dpop_when_the_token_carries_no_sid() {
        // The fallback is not dead code: a DPoP-bound caller whose token
        // predates `sid` still correlates, and dropping that would be a
        // regression for exactly the callers the feature was built for.
        let s = base(false, Some("bound-key"));

        let dto = SessionSummaryDto::from_session(s, Some("bound-key"), None);
        assert!(dto.is_current, "thumbprint match must still flag the row");
    }

    #[test]
    fn address_fields_are_objects_with_the_country_absent_until_resolved() {
        // The wire shape the geolocation work introduced: `created_ip` and
        // `last_seen_ip` are `{ ip, country? }` rather than bare strings, so a
        // country cannot exist without the address it belongs to.
        //
        // `country` is SKIPPED, not null, while nothing resolves it — which is
        // what makes enabling the feature additive for a client rather than a
        // change of shape. A regression that emitted `"country": null` would
        // still be valid JSON and still deserialise, so only an assertion on
        // the serialised text catches it.
        let dto = SessionSummaryDto::from(base(false, None));
        let json = serde_json::to_string(&dto).unwrap();

        assert!(
            json.contains(r#""created_ip":{"ip":"192.0.2.1"}"#),
            "created_ip must be an object carrying `ip`, with no country key \
             while unresolved: {json}"
        );
        assert!(
            !json.contains("\"country\""),
            "an unresolved lookup must omit `country` entirely, not emit null: {json}"
        );
    }

    #[test]
    fn dto_never_leaks_oidc_sid() {
        // The IdP-emitted `sid` uniquely correlates the row to a real
        // user's live IdP session and MUST stay server-side (used by
        // Back-Channel Logout matching, never useful to an admin
        // viewing sessions). Not even a prefix — see the DTO comment.
        let full_sid = "8aa711b3-7438-cb35-4089-71a202e12285";
        let dto = SessionSummaryDto::from(oidc_session(full_sid));
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            !json.contains(full_sid),
            "oidc_sid must never appear in the wire shape (not even a prefix): {json}"
        );
        assert!(
            !json.contains("oidc_sid"),
            "the `oidc_sid` key MUST NOT appear in the DTO shape: {json}"
        );
    }

    #[test]
    fn dto_never_leaks_oidc_id_token() {
        // The id_token itself must NEVER surface — it's a JWT carrying
        // user claims + a valid `id_token_hint` for RP-initiated logout.
        let dto = SessionSummaryDto::from(oidc_session("sid-1"));
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            !json.contains("dummy.id.token"),
            "oidc_id_token must never appear in the wire shape: {json}"
        );
    }

    #[test]
    fn dto_never_leaks_refresh_token() {
        let s = base(false, None);
        let dto = SessionSummaryDto::from(s);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            !json.contains("refresh-token"),
            "refresh_token must never appear in the wire shape"
        );
    }

    #[test]
    fn dto_truncates_dpop_jkt_to_8_chars() {
        // 44-char base64url thumbprint (SHA-256 → 32 bytes → ceil(32/3)*4 = 44)
        let full = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
        let dto = SessionSummaryDto::from(base(false, Some(full)));
        assert_eq!(dto.dpop_jkt_prefix.as_deref(), Some("abcdefgh"));
        assert!(dto.is_bound);
    }

    #[test]
    fn dto_unbound_session_has_no_prefix() {
        let dto = SessionSummaryDto::from(base(false, None));
        assert_eq!(dto.dpop_jkt_prefix, None);
        assert!(!dto.is_bound);
    }

    #[test]
    fn is_active_false_when_revoked() {
        let dto = SessionSummaryDto::from(base(true, None));
        assert!(dto.is_revoked);
        assert!(!dto.is_active);
    }

    #[test]
    fn is_active_true_for_fresh_unrevoked_session() {
        let dto = SessionSummaryDto::from(base(false, Some("jkt-abc")));
        assert!(!dto.is_revoked);
        assert!(dto.is_active);
    }

    #[test]
    fn dto_exposes_last_seen_at() {
        // Regression: the admin table renders "last seen X ago"
        // straight off this field, and clients that build
        // dashboards off the session API rely on it too. Guards
        // against a struct field being removed / renamed silently.
        let s = base(false, None);
        let expected = s.last_seen_at();
        let dto = SessionSummaryDto::from(s);
        assert_eq!(dto.last_seen_at, expected);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            json.contains("\"last_seen_at\""),
            "wire shape must include `last_seen_at`: {json}"
        );
    }

    /// A freshly-minted, unbound, unrevoked session ships with
    /// `last_seen_at = Utc::now()` from `Session::new`, so it
    /// MUST render as online. This is the green-dot happy path
    /// the admin panel keys off — regression here means the
    /// dashboard misses every currently-active session.
    #[test]
    fn dto_is_online_when_last_seen_is_fresh() {
        let dto = SessionSummaryDto::from(base(false, None));
        assert!(dto.is_online, "fresh session must be online: {dto:?}");
        assert!(dto.is_active);
    }

    /// A session whose `last_seen_at` is older than the
    /// [`ONLINE_WINDOW`] MUST render as offline even when the
    /// row is otherwise Active — that's the whole point of the
    /// presence vs lifecycle split. Constructed via `from_raw`
    /// so we can stamp a stale timestamp deterministically.
    #[test]
    fn dto_is_not_online_when_last_seen_is_stale() {
        let stale = Utc::now() - chrono::Duration::hours(1);
        let s = Session::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "rt".to_string(),
            Utc::now() + Duration::days(30),
            None,
            None,
            stale,
            false,
            Uuid::new_v4(),
            None,
            None,
            None,
            SessionOrigin::Password,
            stale,
            None,
        );
        let dto = SessionSummaryDto::from(s);
        assert!(!dto.is_online, "1h-idle session must not be online");
        assert!(dto.is_active, "stale-but-alive session stays active");
    }

    /// Anti-confusion guard: a revoked row whose `last_seen_at`
    /// happens to be fresh (the last request that landed just
    /// before revocation) must NOT surface as "Online" — an admin
    /// reading the panel post-revocation expects the green dot
    /// gone. `is_online` short-circuits on `!is_active`.
    #[test]
    fn dto_is_not_online_when_revoked_even_if_fresh() {
        let dto = SessionSummaryDto::from(base(true, None));
        assert!(dto.is_revoked);
        assert!(!dto.is_active);
        assert!(
            !dto.is_online,
            "revoked-but-fresh row must never render as online",
        );
    }

    /// Same anti-confusion guard for expiry: a session that's
    /// past `expires_at` but whose last request landed in the
    /// last 5 min must not surface as online.
    #[test]
    fn dto_is_not_online_when_expired_even_if_fresh() {
        let past = Utc::now() - Duration::days(1);
        let s = Session::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "rt".to_string(),
            past, // expires_at in the past
            None,
            None,
            past,
            false,
            Uuid::new_v4(),
            None,
            None,
            None,
            SessionOrigin::Password,
            Utc::now(), // last_seen_at fresh
            None,
        );
        let dto = SessionSummaryDto::from(s);
        assert!(!dto.is_active, "expired session is not active");
        assert!(
            !dto.is_online,
            "expired-but-fresh row must never render as online",
        );
    }

    #[test]
    fn fresh_session_has_last_seen_equal_to_created_at() {
        // The DB default is `NOW()` and `Session::new` mirrors
        // that with `Utc::now()` for BOTH columns — so a
        // freshly-minted session immediately counts as "recently
        // active" for the liveness gauges rather than showing up
        // as long-idle for the first flush interval.
        let s = base(false, None);
        assert_eq!(s.created_at(), s.last_seen_at());
    }

    #[test]
    fn from_raw_expired_session_is_not_active() {
        let past = Utc::now() - Duration::days(1);
        let s = Session::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "rt".to_string(),
            past,
            None,
            None,
            past,
            false,
            Uuid::new_v4(),
            None,
            None,
            None,
            crate::domain::entities::session::SessionOrigin::Unknown,
            past,
            None,
        );
        let dto = SessionSummaryDto::from(s);
        assert!(!dto.is_active);
        assert!(!dto.is_revoked); // exp-but-unrevoked distinct from revoked
    }
}

#[cfg(test)]
mod wire_shape_tests {
    //! Byte-level snapshot of the SessionSummaryDto JSON wire shape —
    //! the ISO-8601 timestamp pivot companion for `/api/admin/sessions`.
    //! Any accidental re-flip of chrono's default DateTime serialization
    //! trips here before an admin sees a 1970-year badge on their panel.

    use super::*;
    use crate::application::dtos::timestamp_helpers::epoch_to_datetime;

    fn fixture() -> SessionSummaryDto {
        SessionSummaryDto {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            created_at: epoch_to_datetime(1_700_000_000),
            expires_at: epoch_to_datetime(1_700_086_400),
            last_seen_at: epoch_to_datetime(1_700_000_300),
            created_ip: Some(IpGeoLocDto::unresolved("192.0.2.1")),
            last_seen_ip: Some(IpGeoLocDto::unresolved("192.0.2.9")),
            user_agent: Some("Mozilla/5.0".to_string()),
            is_bound: false,
            dpop_jkt_prefix: None,
            is_revoked: false,
            is_active: true,
            is_online: false,
            origin: SessionOrigin::Password,
            is_current: false,
        }
    }

    #[test]
    fn timestamps_serialize_as_rfc3339_utc_strings() {
        let json = serde_json::to_value(fixture()).unwrap();
        assert_eq!(json["created_at"], "2023-11-14T22:13:20Z");
        assert_eq!(json["expires_at"], "2023-11-15T22:13:20Z");
        assert_eq!(json["last_seen_at"], "2023-11-14T22:18:20Z");
    }
}
