use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

/// How a session was originally minted. Set at INSERT by the login
/// handler; carried over on refresh (a rotation doesn't change how the
/// user first authenticated). Stored as `text` server-side with a CHECK
/// constraint — see `migrations/20261013000000_sessions_origin.sql`.
///
/// `serde(rename_all = "snake_case")` so the wire values match the
/// column values one-to-one: `password | opaque | magic_link | oidc |
/// unknown`. `Unknown` is the fallback for pre-migration rows and any
/// future login path that hasn't been taught to stamp an origin yet.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrigin {
    Password,
    Opaque,
    MagicLink,
    Oidc,
    /// RFC 8628 device authorization grant — CLI, TV apps, headless
    /// clients that can't run a WebCrypto keypair. Always unbound at
    /// the DPoP middleware. Distinct origin because admin operators
    /// want to know "this login came from a headless device flow", not
    /// conflate it with browser password entry.
    Device,
    Unknown,
}

impl SessionOrigin {
    /// Wire / column string form. Kept out of `Display` to avoid
    /// accidental use in log lines where the Debug form is fine.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Opaque => "opaque",
            Self::MagicLink => "magic_link",
            Self::Oidc => "oidc",
            Self::Device => "device",
            Self::Unknown => "unknown",
        }
    }

    /// Parse from the column / wire string. Any unrecognised value
    /// maps to `Unknown` — matches the CHECK constraint's failure
    /// mode (impossible on well-behaved writes, defensive on load).
    /// Named `from_wire` (not `from_str`) to avoid shadowing the
    /// standard `std::str::FromStr::from_str` trait method, which
    /// would force us to pick a meaningless `Err` type when this
    /// helper is intentionally infallible.
    pub fn from_wire(s: &str) -> Self {
        match s {
            "password" => Self::Password,
            "opaque" => Self::Opaque,
            "magic_link" => Self::MagicLink,
            "oidc" => Self::Oidc,
            "device" => Self::Device,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    id: Uuid,
    user_id: Uuid,
    refresh_token: String,
    expires_at: DateTime<Utc>,
    created_ip: Option<String>,
    /// IP the session was last USED from, maintained by
    /// `LastSeenTracker` on its batched flush. `None` until the session
    /// serves a request. A mismatch against `created_ip` is the
    /// credential-theft signal the pair exists for.
    last_seen_ip: Option<String>,
    user_agent: Option<String>,
    created_at: DateTime<Utc>,
    revoked: bool,
    /// Groups all tokens issued from the same original login.
    /// Replaying a revoked token from this family triggers full-family revocation.
    family_id: Uuid,
    /// ID token from the OIDC login exchange. Used as `id_token_hint` on the
    /// RP-initiated logout URL so the IdP can terminate its own SSO session.
    /// `None` for password / magic-link sessions.
    oidc_id_token: Option<String>,
    /// OIDC session identifier (sid claim). Populated only when the IdP
    /// emits it. Enables per-device Back-Channel Logout — without it, a
    /// BCL notification would revoke all of the user's sessions rather
    /// than just the one that logged out on the far end.
    oidc_sid: Option<String>,
    /// DPoP JWK thumbprint (RFC 7638, base64url-encoded SHA-256) binding
    /// this session to a browser-held keypair. `None` for app-password
    /// / Nextcloud-client / pre-DPoP / unbound sessions — the DPoP
    /// middleware exempts them (see `docs/plan/dpop.md`).
    ///
    /// Immutable per-session: set at construction time, never updated.
    /// Downgrading a bound session by clearing the thumbprint would let
    /// a stolen cookie replay without the private key — the whole point
    /// of the binding is to prevent that.
    dpop_jkt: Option<String>,
    /// Scope set the credential was granted, in wire form. `None` means
    /// unrestricted, so a narrowed session must never lose it.
    scope: Option<String>,
    /// How this row was minted — see [`SessionOrigin`]. Required at
    /// construction so a callsite can't forget to record it (the
    /// admin sessions panel filters on this).
    origin: SessionOrigin,
    /// Wall-clock time the session was last observed serving an
    /// authenticated request. Set to `created_at` at construction so
    /// a freshly-minted session immediately counts as "recently
    /// active" for the liveness gauges; moved forward in batches by
    /// [`LastSeenTracker`](crate::infrastructure::services::last_seen_tracker)
    /// via a per-30 s UNNEST-based UPDATE, so per-request writes
    /// stay in-process. Distinct from `created_at` — that only moves
    /// on session rotation (silent refresh), so its resolution is
    /// capped at the access-token TTL. See `docs/plan/sessions.md`.
    last_seen_at: DateTime<Utc>,
}

impl Session {
    /// Create a session for an ADMITTED account.
    ///
    /// `admitted` is not decoration and not merely where the `user_id`
    /// comes from — it is the enforcement. An [`AdmittedCaller`] can
    /// only be obtained from `check_account_admission`, so a login door
    /// that forgets the account checks cannot reach this constructor:
    /// it fails to compile instead of minting a session for a
    /// deactivated account. That is precisely the bypass OPAQUE shipped
    /// with, and the device flow after it.
    ///
    /// Taking `user_id` FROM the proof rather than as its own argument
    /// is the other half: it makes "admitted user A, session for user
    /// B" unrepresentable rather than merely unlikely.
    ///
    /// [`Self::from_raw`] deliberately requires no proof — rehydrating
    /// a row that already exists is not admitting anyone, and demanding
    /// one there would mean re-running login checks to read a session.
    ///
    /// [`AdmittedCaller`]: crate::domain::entities::admitted_caller::AdmittedCaller
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        admitted: &crate::domain::entities::admitted_caller::AdmittedCaller,
        refresh_token: String,
        created_ip: Option<String>,
        user_agent: Option<String>,
        expires_in_days: i64,
        family_id: Uuid,
        origin: SessionOrigin,
    ) -> Self {
        if refresh_token.is_empty() {
            panic!("Session refresh_token cannot be empty");
        }

        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            user_id: admitted.user_id(),
            refresh_token,
            expires_at: now + Duration::days(expires_in_days),
            created_ip,
            // A brand-new session has served no request yet, so there is
            // nothing observed to record. The first per-request stamp
            // fills it.
            last_seen_ip: None,
            user_agent,
            created_at: now,
            revoked: false,
            family_id,
            oidc_id_token: None,
            oidc_sid: None,
            dpop_jkt: None,
            scope: None,
            origin,
            last_seen_at: now,
        }
    }

    /// The session that replaces this one on refresh. Everything that
    /// restricts or identifies the original login travels with it.
    pub fn rotated(
        &self,
        admitted: &crate::domain::entities::admitted_caller::AdmittedCaller,
        refresh_token: String,
        user_agent: Option<String>,
        expires_in_days: i64,
    ) -> Self {
        Self {
            oidc_id_token: self.oidc_id_token.clone(),
            oidc_sid: self.oidc_sid.clone(),
            dpop_jkt: self.dpop_jkt.clone(),
            scope: self.scope.clone(),
            ..Self::new(
                admitted,
                refresh_token,
                // Inherited, not re-captured: a mismatch with `last_seen_ip`
                // is the stolen-credential signal, which a thief's first
                // refresh would otherwise overwrite.
                self.created_ip.clone(),
                user_agent,
                expires_in_days,
                self.family_id,
                self.origin,
            )
        }
    }

    /// Record the scope the session was granted; `None` = unrestricted.
    pub fn with_scope(mut self, scope: Option<String>) -> Self {
        self.scope = scope;
        self
    }

    /// Bind the session to a DPoP-Nonce browser keypair. Called by every
    /// login handler when the client presented a well-formed thumbprint
    /// in its login request. Absent → session stays unbound (fail-open).
    ///
    /// Immutable once set: this method panics if called on a session
    /// that already has a thumbprint, so a callsite mistake can't
    /// silently overwrite the binding.
    pub fn with_dpop_jkt(mut self, jkt: String) -> Self {
        if self.dpop_jkt.is_some() {
            panic!("Session.dpop_jkt is immutable — call at construction time only");
        }
        self.dpop_jkt = Some(jkt);
        self
    }

    /// Attach an OIDC ID token — call on sessions minted via the OIDC exchange.
    /// The token is persisted with the session and re-emitted at logout as
    /// `id_token_hint` so the IdP can end its own SSO session.
    pub fn with_oidc_id_token(mut self, id_token: String) -> Self {
        self.oidc_id_token = Some(id_token);
        self
    }

    /// Attach the OIDC session identifier from the id_token's `sid` claim.
    /// Optional even for OIDC sessions — only present when the IdP emits
    /// sid (Keycloak requires "Backchannel Logout Session Required" on the
    /// client). Without it, Back-Channel Logout falls back to sub-based
    /// revocation which is coarser (all of the user's OxiCloud sessions).
    pub fn with_oidc_sid(mut self, sid: String) -> Self {
        self.oidc_sid = Some(sid);
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_raw(
        id: Uuid,
        user_id: Uuid,
        refresh_token: String,
        expires_at: DateTime<Utc>,
        created_ip: Option<String>,
        user_agent: Option<String>,
        created_at: DateTime<Utc>,
        revoked: bool,
        family_id: Uuid,
        oidc_id_token: Option<String>,
        oidc_sid: Option<String>,
        dpop_jkt: Option<String>,
        origin: SessionOrigin,
        last_seen_at: DateTime<Utc>,
        last_seen_ip: Option<String>,
    ) -> Self {
        Self {
            id,
            user_id,
            refresh_token,
            expires_at,
            created_ip,
            last_seen_ip,
            user_agent,
            created_at,
            revoked,
            family_id,
            oidc_id_token,
            oidc_sid,
            dpop_jkt,
            // Loaded via `with_scope`.
            scope: None,
            origin,
            last_seen_at,
        }
    }

    // Getters
    pub fn id(&self) -> Uuid {
        self.id
    }

    pub fn user_id(&self) -> Uuid {
        self.user_id
    }

    pub fn refresh_token(&self) -> &str {
        &self.refresh_token
    }

    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    pub fn created_ip(&self) -> Option<&str> {
        self.created_ip.as_deref()
    }

    /// Where the session was last USED from — see the field.
    pub fn last_seen_ip(&self) -> Option<&str> {
        self.last_seen_ip.as_deref()
    }

    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked
    }

    pub fn revoke(&mut self) {
        self.revoked = true;
    }

    pub fn family_id(&self) -> Uuid {
        self.family_id
    }

    pub fn oidc_id_token(&self) -> Option<&str> {
        self.oidc_id_token.as_deref()
    }

    pub fn oidc_sid(&self) -> Option<&str> {
        self.oidc_sid.as_deref()
    }

    pub fn dpop_jkt(&self) -> Option<&str> {
        self.dpop_jkt.as_deref()
    }

    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    pub fn origin(&self) -> SessionOrigin {
        self.origin
    }

    pub fn last_seen_at(&self) -> DateTime<Utc> {
        self.last_seen_at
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

    fn fresh_session() -> Session {
        Session::new(
            &admitted(),
            "refresh-token".to_string(),
            None,
            None,
            30,
            Uuid::new_v4(),
            SessionOrigin::Unknown,
        )
    }

    #[test]
    fn new_session_has_no_dpop_binding() {
        assert_eq!(fresh_session().dpop_jkt(), None);
    }

    #[test]
    fn with_dpop_jkt_stores_thumbprint() {
        let s = fresh_session().with_dpop_jkt("abc123".to_string());
        assert_eq!(s.dpop_jkt(), Some("abc123"));
    }

    #[test]
    #[should_panic(expected = "Session.dpop_jkt is immutable")]
    fn with_dpop_jkt_rejects_double_bind() {
        fresh_session()
            .with_dpop_jkt("first".to_string())
            .with_dpop_jkt("second".to_string());
    }

    #[test]
    fn from_raw_round_trips_dpop_jkt() {
        let s = Session::from_raw(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "token".to_string(),
            Utc::now(),
            None,
            None,
            Utc::now(),
            false,
            Uuid::new_v4(),
            None,
            None,
            Some("thumbprint-xyz".to_string()),
            SessionOrigin::Unknown,
            Utc::now(),
            None,
        );
        assert_eq!(s.dpop_jkt(), Some("thumbprint-xyz"));
    }

    #[test]
    fn session_origin_round_trip_snake_case_strings() {
        for o in [
            SessionOrigin::Password,
            SessionOrigin::Opaque,
            SessionOrigin::MagicLink,
            SessionOrigin::Oidc,
            SessionOrigin::Device,
            SessionOrigin::Unknown,
        ] {
            assert_eq!(SessionOrigin::from_wire(o.as_str()), o);
        }
        // Unknown catches typos / drift-off-column-values.
        assert_eq!(SessionOrigin::from_wire("bogus"), SessionOrigin::Unknown);
    }
}
