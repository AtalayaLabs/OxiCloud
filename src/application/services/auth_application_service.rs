use crate::application::dtos::user_dto::{
    AuthResponseDto, ChangePasswordDto, FullUserDto, LoginDto, PublicUserDto, RefreshTokenDto,
    RegisterDto, SelfUserDto, UpgradeToInternalDto, UserRoleDto,
};
use crate::application::ports::auth_ports::{
    OidcIdClaims, OidcServicePort, PasswordHasherPort, SessionStoragePort, TokenServicePort,
    UserStoragePort,
};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::user_lifecycle::{DeletionMode, LogoutReason};
use crate::application::services::user_lifecycle_service::UserLifecycleService;
use crate::common::config::{AuthMethod, AuthPolicy, DefaultQuotas, OidcConfig};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::entities::admitted_caller::AdmittedCaller;
use crate::domain::entities::magic_link_token::{MagicLinkResourceKind, MagicLinkStatus};
use crate::domain::entities::session::Session;
use crate::domain::entities::user::{User, UserFlags, UserRole};
use crate::domain::repositories::magic_link_token_repository::MagicLinkTokenRepository;
use crate::infrastructure::repositories::pg::SessionPgRepository;
use crate::infrastructure::repositories::pg::UserPgRepository;
use crate::infrastructure::services::jwt_service::JwtTokenService;
use crate::infrastructure::services::last_seen_tracker::LastSeenTracker;
use crate::infrastructure::services::oidc_service::OidcService;
use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
use moka::sync::Cache;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Duration;
use uuid::Uuid;

/// Decision returned by `classify_email_verification` — encodes the full
/// (email_verified × require_verified_email) matrix the OIDC callback's
/// email-verification gate needs. Pure function of two inputs; extracted
/// so a unit test can walk the matrix without any OIDC/DB machinery.
///
/// - `reject = true`  → the callback returns `OidcCallbackResult::Rejected`
///   with `reason` as the wire-visible key (mapped by the handler to a
///   distinct `login_error=<key>` on the /login redirect).
/// - `reject = false` + `reason = Some(...)` → accept path, but audit-log
///   the underlying risky signal (`oidc.email_unverified_accepted`) so
///   operators running with the flag off can still spot loose IdPs.
/// - `reject = false` + `reason = None`      → clean accept, no audit noise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EmailVerificationDecision {
    reject: bool,
    reason: Option<&'static str>,
}

/// Classify what the OIDC callback should do for a given
/// `email_verified` claim value under the deployment's
/// `OXICLOUD_REQUIRE_VERIFIED_EMAIL` posture.
///
/// | claim state           | require=true                     | require=false                                          |
/// |-----------------------|----------------------------------|--------------------------------------------------------|
/// | `Some(true)`  → verified | accept, silent                | accept, silent                                         |
/// | `Some(false)` → asserted-unverified | REJECT `idp_asserts_unverified` | accept, audit `idp_asserts_unverified_flag_off` |
/// | `None`        → claim absent      | REJECT `claim_absent_and_required` | accept, silent (absence isn't itself a signal) |
///
/// See `project_oidc_callback_error_specific_reasons` memory for the
/// audit-line / wire-key correlation rationale.
fn classify_email_verification(
    email_verified: Option<bool>,
    must_verify: bool,
) -> EmailVerificationDecision {
    match (email_verified, must_verify) {
        (Some(true), _) => EmailVerificationDecision {
            reject: false,
            reason: None,
        },
        (Some(false), true) => EmailVerificationDecision {
            reject: true,
            reason: Some("idp_asserts_unverified"),
        },
        (Some(false), false) => EmailVerificationDecision {
            reject: false,
            reason: Some("idp_asserts_unverified_flag_off"),
        },
        (None, true) => EmailVerificationDecision {
            reject: true,
            reason: Some("claim_absent_and_required"),
        },
        (None, false) => EmailVerificationDecision {
            reject: false,
            reason: None,
        },
    }
}

/// Validate a client-supplied DPoP JWK thumbprint. RFC 7638 §3 produces
/// a base64url-encoded SHA-256 (32 bytes → 43 base64url chars, no
/// padding). We accept exactly that shape; anything else is a client
/// bug or forgery attempt and gets rejected at the login boundary.
///
/// Returned string is the exact input on success — we don't
/// canonicalise the thumbprint further (it IS the canonical form).
fn validate_dpop_jkt(raw: &str) -> Result<String, &'static str> {
    if raw.len() != 43 {
        return Err("DPoP thumbprint must be 43 characters (base64url SHA-256)");
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("DPoP thumbprint contains non-base64url characters");
    }
    Ok(raw.to_string())
}

/// Caps a default quota to the free disk space. `0` (unlimited) passes
/// through untouched; a finite quota is never capped below 1 byte, because
/// a full disk (`avail == 0`) would otherwise yield `0` — unlimited.
fn cap_quota_to_available(base_quota: i64, role: &str, avail: Option<u64>) -> i64 {
    if base_quota == 0 {
        return 0;
    }
    match avail {
        Some(avail) => {
            let avail_i64 = i64::try_from(avail).unwrap_or(i64::MAX).max(1);
            if avail_i64 < base_quota {
                tracing::info!(
                    "Available disk space ({} bytes) is less than default {} quota ({} bytes) — capping quota",
                    avail,
                    role,
                    base_quota,
                );
                avail_i64
            } else {
                base_quota
            }
        }
        None => {
            tracing::warn!("Could not determine available disk space, using default quota");
            base_quota
        }
    }
}

/// Pure boolean composition for [`AuthApplicationService::auto_redirect_to_oidc`].
///
/// Extracted so the five-clause truth table can be pinned with a
/// trivial unit test — no service construction, no DB fixtures, no
/// OIDC state. The method on the service is a thin wrapper that
/// sources these inputs from its own config.
///
/// The five inputs correspond, in order, to:
///   1. `AutoRedirectIfStandaloneOidc` policy is in the policy vector
///   2. `oidc` is in `OXICLOUD_AUTH_METHODS` (operator-affirmed intent)
///   3. `oidc_enabled()` is true at runtime (the OIDC service is
///      actually wired — issuer, client id/secret, service in the
///      slot).
///   4. password login is live (`is_password_login_allowed()`)
///   5. magic-link login is live (`is_magic_link_login_allowed()`)
///
/// All five must align for the SPA to skip the chooser and bounce
/// straight to the IdP on page load. (2) and (3) are intentionally
/// kept as independent inputs — belt-and-braces: cross-validation A
/// at `config.rs:3941` panics at boot when `oidc` is in `AUTH_METHODS`
/// but `OXICLOUD_OIDC_ENABLED != true` so they usually agree, but a
/// runtime admin-panel tear-down (`state.config = None`) can still
/// flip `oidc_enabled()` to false mid-session without touching the
/// env-sourced allowlist. The guard keeps the SPA from auto-
/// redirecting to a dead authorize endpoint in that window.
fn should_auto_redirect_to_oidc(
    policy_set: bool,
    oidc_in_allowlist: bool,
    oidc_runtime_enabled: bool,
    password_login_allowed: bool,
    magic_link_login_allowed: bool,
) -> bool {
    policy_set
        && oidc_in_allowlist
        && oidc_runtime_enabled
        && !password_login_allowed
        && !magic_link_login_allowed
}

#[cfg(test)]
mod cap_quota_tests {
    use super::cap_quota_to_available;

    #[test]
    fn unlimited_passes_through() {
        assert_eq!(cap_quota_to_available(0, "user", Some(0)), 0);
        assert_eq!(cap_quota_to_available(0, "user", Some(10)), 0);
    }

    #[test]
    fn caps_to_available_space() {
        assert_eq!(cap_quota_to_available(100, "user", Some(40)), 40);
        assert_eq!(cap_quota_to_available(100, "user", Some(400)), 100);
    }

    #[test]
    fn full_disk_never_yields_unlimited() {
        assert_eq!(cap_quota_to_available(100, "user", Some(0)), 1);
    }

    #[test]
    fn unknown_space_keeps_base() {
        assert_eq!(cap_quota_to_available(100, "user", None), 100);
    }
}

#[cfg(test)]
mod auto_redirect_to_oidc_tests {
    //! Five-clause truth table for `auto_redirect_to_oidc` composed via
    //! the pure [`super::should_auto_redirect_to_oidc`] helper.
    //!
    //! Written against the free function (not the service method) so
    //! the matrix pins without any `AuthApplicationService` construction
    //! or DB fixtures. The thin method wrapper's only responsibility is
    //! to source these five booleans from its own fields; if a future
    //! refactor drops one of those sources (e.g. removes the runtime
    //! `oidc_enabled()` guard), the method's own doc contract fails
    //! loudly in review — the truth-table pin stays correct either way.
    //!
    //! Two regressions this file pins (both discovered 2026-10-16):
    //!
    //! * **Allowlist override** — before this commit the second input
    //!   was `oidc_enabled()` only. An operator with
    //!   `OIDC_ENABLED=true` + `AUTH_METHODS=magic_link` + policy on
    //!   would have been auto-redirected to the IdP — overriding
    //!   their written allowlist. Case ⑥ pins the regression.
    //!
    //! * **Dead-endpoint redirect** — mid-review, before amending this
    //!   commit, the composition dropped the runtime `oidc_enabled()`
    //!   check entirely. An operator with `AUTH_METHODS=oidc` + policy
    //!   on but with OIDC runtime wiring absent (incomplete admin
    //!   panel config, failed reload, admin-panel disable after boot)
    //!   would have been auto-redirected to a dead `/api/auth/oidc/
    //!   authorize` endpoint. Case ⑦ pins the regression.
    //!
    //! Both must hold — intent AND capability.
    use super::should_auto_redirect_to_oidc;

    // Shorthand for the five booleans in order:
    //   (policy, oidc_in_allowlist, oidc_runtime, password_live, magic_link_live)
    fn s(a: bool, b: bool, c: bool, d: bool, e: bool) -> bool {
        should_auto_redirect_to_oidc(a, b, c, d, e)
    }

    #[test]
    fn standalone_oidc_with_policy_fires() {
        // ① The canonical SSO-only shape: AUTH_METHODS=oidc, policy on,
        //    OIDC wired at runtime, password + magic-link both muted
        //    — must redirect.
        assert!(s(true, true, true, false, false));
    }

    #[test]
    fn policy_unset_never_fires() {
        // ② Policy not set — regardless of any other combination,
        //    stays false (operator didn't ask for auto-redirect).
        assert!(!s(false, true, true, false, false));
        assert!(!s(false, false, false, false, false));
        assert!(!s(false, true, true, true, true));
    }

    #[test]
    fn password_live_blocks_redirect() {
        // ③ `AUTH_METHODS=password,oidc` + policy on: password login
        //    page needs to render, so no auto-redirect.
        assert!(!s(true, true, true, true, false));
    }

    #[test]
    fn magic_link_live_blocks_redirect() {
        // ④ `AUTH_METHODS=magic_link,oidc` + policy on + OIDC-master
        //    rule NOT muting magic-link (e.g. magic-link somehow
        //    kept live): no auto-redirect, chooser must render.
        assert!(!s(true, true, true, false, true));
    }

    #[test]
    fn oidc_not_in_allowlist_blocks_redirect() {
        // ⑤ Operator wrote `AUTH_METHODS=password,magic_link`
        //    (OIDC not listed) but ALSO `OIDC_ENABLED=true` (loose
        //    mismatch — OIDC gets served anyway via the
        //    enabled-flag-wins semantic documented at
        //    authentication.md:62). Runtime says `oidc_enabled()`
        //    = true. Even so, auto-redirect stays off because the
        //    operator's allowlist did NOT affirm `oidc` as an
        //    intended method.
        assert!(!s(true, false, true, false, false));
    }

    #[test]
    fn magic_link_only_plus_oidc_enabled_no_oidc_in_methods_stays_off() {
        // ⑥ Config: AUTH_METHODS=magic_link, OIDC_ENABLED=true,
        //    policy on. Resolved state: password NOT allowed,
        //    magic-link NOT allowed (muted by OIDC-master rule),
        //    policy ON, OIDC runtime ON. Under the OLD runtime-
        //    only check this returned true and the SPA would
        //    auto-redirect to the IdP — overriding the operator's
        //    written allowlist. The allowlist check keeps auto-
        //    redirect OFF here: the operator did not list `oidc`.
        //    (OIDC still gets served via the loose semantic — just
        //    not auto-redirected to.)
        assert!(!s(true, false, true, false, false));
    }

    #[test]
    fn oidc_in_allowlist_but_runtime_off_stays_off() {
        // ⑦ Config: AUTH_METHODS=oidc, policy on, but OIDC runtime
        //    wiring IS NOT ready — issuer / client id / client
        //    secret missing, admin-panel config incomplete, provider
        //    reload failed, or admin disabled OIDC via admin panel
        //    after boot (`state.config = None`). Resolved state:
        //    operator intent IS "SSO only", but a redirect to
        //    /api/auth/oidc/authorize would hit a dead endpoint
        //    (ServiceUnavailable or similar). The runtime capability
        //    check keeps auto-redirect OFF so the SPA renders its
        //    "no auth method available" shell instead of bouncing
        //    the user to a broken flow.
        //    Pins the mid-review regression where the composition
        //    dropped the runtime guard entirely in favour of the
        //    allowlist alone.
        assert!(!s(true, true, false, false, false));
    }

    #[test]
    fn full_truth_table_thirty_two_cases() {
        // Belt-and-braces: enumerate every
        // (policy, oidc_in_allowlist, oidc_runtime, password, magic_link)
        // tuple and assert the formula holds. Catches any future
        // "clever" refactor that reorders the AND chain in a way the
        // per-case tests above might miss.
        for i in 0..32 {
            let policy = (i & 0b10000) != 0;
            let oidc_allow = (i & 0b01000) != 0;
            let oidc_run = (i & 0b00100) != 0;
            let pw = (i & 0b00010) != 0;
            let ml = (i & 0b00001) != 0;
            let expected = policy && oidc_allow && oidc_run && !pw && !ml;
            assert_eq!(
                s(policy, oidc_allow, oidc_run, pw, ml),
                expected,
                "mismatch at (policy={policy}, oidc_in_allowlist={oidc_allow}, \
                 oidc_runtime={oidc_run}, password_live={pw}, magic_link_live={ml})"
            );
        }
    }
}

#[cfg(test)]
mod dpop_jkt_tests {
    use super::validate_dpop_jkt;

    #[test]
    fn accepts_well_formed_thumbprint() {
        // 43 base64url chars — a real SHA-256 output shape
        let jkt = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_ABCDE";
        assert_eq!(validate_dpop_jkt(jkt).unwrap(), jkt);
    }

    #[test]
    fn rejects_wrong_length() {
        assert!(validate_dpop_jkt("").is_err());
        assert!(validate_dpop_jkt("too-short").is_err());
        assert!(
            validate_dpop_jkt(&"a".repeat(44)).is_err(),
            "44 chars must be rejected"
        );
    }

    #[test]
    fn rejects_padding() {
        // 43-char string ending in `=` is still 43 chars but invalid
        // base64url (padding never appears in URL_SAFE_NO_PAD).
        let with_pad = format!("{}{}", "a".repeat(42), "=");
        assert!(validate_dpop_jkt(&with_pad).is_err());
    }

    #[test]
    fn rejects_standard_base64_alphabet() {
        // `+` and `/` are standard base64 — url-safe uses `-` and `_`
        let with_plus = format!("{}+", "a".repeat(42));
        let with_slash = format!("{}/", "a".repeat(42));
        assert!(validate_dpop_jkt(&with_plus).is_err());
        assert!(validate_dpop_jkt(&with_slash).is_err());
    }
}

// Pure-function coverage for the OIDC email-verification decision
// matrix. Ships every leg of the 3×2 truth table so a future refactor
// that flips one arm trips its own dedicated assertion — no need for
// DB fixtures, mock OIDC service, or a full callback pipeline.
//
// The reject-branch `reason` values are the exact strings the app
// service hoists into `OidcCallbackResult::Rejected` and the handler
// then maps to `/login?login_error=<key>` — see the corresponding
// handler match arm in `interfaces/api/handlers/auth_handler.rs`. Keep
// these string literals in sync across all three sites (audit line +
// wire envelope + handler translation).
//
// Companion FE coverage: `frontend/src/lib/auth/loginError.test.ts`
// asserts the FE renders the right copy for each key.
#[cfg(test)]
mod classify_email_verification_tests {
    use super::{EmailVerificationDecision, classify_email_verification};

    fn assert_decision(
        got: EmailVerificationDecision,
        expected_reject: bool,
        expected_reason: Option<&'static str>,
    ) {
        assert_eq!(
            got,
            EmailVerificationDecision {
                reject: expected_reject,
                reason: expected_reason,
            },
        );
    }

    // ── ACCEPT paths ────────────────────────────────────────────

    #[test]
    fn verified_and_flag_on_accepts_silently() {
        assert_decision(classify_email_verification(Some(true), true), false, None);
    }

    #[test]
    fn verified_and_flag_off_accepts_silently() {
        assert_decision(classify_email_verification(Some(true), false), false, None);
    }

    #[test]
    fn unverified_and_flag_off_accepts_but_audits() {
        // Operator-override branch — accept, but leave a "loose IdP"
        // audit line so log tail can spot the risky signal after the fact.
        assert_decision(
            classify_email_verification(Some(false), false),
            false,
            Some("idp_asserts_unverified_flag_off"),
        );
    }

    #[test]
    fn claim_absent_and_flag_off_accepts_silently() {
        // Absence is a weaker signal than an explicit false — no audit
        // line, otherwise every log fills with noise for IdPs that
        // simply don't publish the claim.
        assert_decision(classify_email_verification(None, false), false, None);
    }

    // ── REJECT paths (the load-bearing new behaviour) ────────────

    #[test]
    fn unverified_and_flag_on_rejects_with_idp_asserts_unverified() {
        assert_decision(
            classify_email_verification(Some(false), true),
            true,
            Some("idp_asserts_unverified"),
        );
    }

    #[test]
    fn claim_absent_and_flag_on_rejects_with_claim_absent_and_required() {
        assert_decision(
            classify_email_verification(None, true),
            true,
            Some("claim_absent_and_required"),
        );
    }

    // ── Wire-key drift guard ────────────────────────────────────
    // These are the exact strings the handler switches on to pick the
    // `login_error=<key>` for the /login redirect. If either literal
    // changes here without updating the handler, the redirect silently
    // falls to `callback_denied` and the SPA shows the misleading
    // "sign-in link expired" copy — exactly the regression this whole
    // refactor was meant to prevent.
    #[test]
    fn reject_reasons_are_the_wire_keys_the_handler_switches_on() {
        assert_eq!(
            classify_email_verification(Some(false), true).reason,
            Some("idp_asserts_unverified"),
            "handler maps this reason → login_error=email_not_verified_at_idp",
        );
        assert_eq!(
            classify_email_verification(None, true).reason,
            Some("claim_absent_and_required"),
            "handler maps this reason → login_error=email_verification_required",
        );
    }
}

/// The per-login account checks every door shares.
///
/// These are pinned at the free functions rather than through `admit`
/// because that is where the rules live and it needs no service, no
/// config and no database — the lowest layer that would fail.
#[cfg(test)]
mod account_admission_tests {
    use super::{check_account_admission, check_email_verified, check_user_is_active};
    use crate::domain::entities::user::{User, UserRole};

    fn user(role: UserRole) -> User {
        User::new(
            "someone@example.com".to_string(),
            Some("someone".to_string()),
            Some("hash".to_string()),
            None,
            None,
            None,
            role,
            0,
            false,
        )
        .expect("fixture user")
    }

    #[test]
    fn an_active_user_passes() {
        assert!(check_user_is_active(&user(UserRole::User), "test").is_ok());
    }

    #[test]
    fn a_deactivated_user_is_refused() {
        let mut u = user(UserRole::User);
        u.deactivate();
        assert!(check_user_is_active(&u, "test").is_err());
    }

    /// The default: without `OXICLOUD_REQUIRE_VERIFIED_EMAIL` an
    /// unverified address is no obstacle, which is why switching every
    /// door onto these checks locks nobody out of an existing install.
    #[test]
    fn an_unverified_email_passes_when_the_policy_is_off() {
        let u = user(UserRole::User);
        assert!(!u.is_email_verified(), "fixture should start unverified");
        assert!(check_email_verified(&u, false, "test").is_ok());
    }

    #[test]
    fn an_unverified_email_is_refused_when_the_policy_is_on() {
        assert!(check_email_verified(&user(UserRole::User), true, "test").is_err());
    }

    #[test]
    fn a_verified_email_passes_when_the_policy_is_on() {
        let mut u = user(UserRole::User);
        u.mark_email_verified();
        assert!(check_email_verified(&u, true, "test").is_ok());
    }

    /// The carve-out, pinned because it is the kind of exemption a
    /// later "tighten everything" change deletes without realising: the
    /// rule is enforced AT LOGIN, so the exempt account is the one that
    /// could otherwise never log in to fix its own address.
    #[test]
    fn the_owner_is_exempt_from_the_email_requirement() {
        let u = user(UserRole::Owner);
        assert!(!u.is_email_verified());
        assert!(
            check_email_verified(&u, true, "test").is_ok(),
            "the Owner must not be locked out by an unverified address",
        );
    }

    /// The other half, and the one that is easy to get wrong: the
    /// exemption is NOT `at_least(Admin)`.
    ///
    /// One unlockable account is all the instance needs to recover, and
    /// there is exactly one Owner. Admins are plural and replaceable, so
    /// exempting every one of them widens the hole for no extra
    /// recovery. Written as a test because `at_least(Admin)` is the
    /// natural thing to reach for and reads as correct.
    #[test]
    fn admins_are_not_exempt() {
        let u = user(UserRole::Admin);
        assert!(!u.is_email_verified());
        assert!(
            check_email_verified(&u, true, "test").is_err(),
            "an admin with an unverified address must be refused — the \
             exemption is Owner-only, not at_least(Admin)",
        );
    }

    /// Order matters for the audit trail, not the outcome: a caller who
    /// is both deactivated and unverified must be recorded as
    /// `account_deactivated`, the more fundamental reason, rather than
    /// sending an operator looking at the mail flow.
    #[test]
    fn the_active_check_runs_before_the_email_check() {
        let mut u = user(UserRole::User);
        u.deactivate();
        let err = check_account_admission(&u, true, "test").expect_err("must refuse");
        assert_eq!(
            err.kind,
            crate::common::errors::ErrorKind::AccountDeactivated,
            "expected the deactivation reason, got {err:?}",
        );
    }

    #[test]
    fn a_healthy_account_passes_both() {
        let mut u = user(UserRole::User);
        u.mark_email_verified();
        assert!(check_account_admission(&u, true, "test").is_ok());
    }
}

/// Result of a successful OIDC callback. The handler layer inspects this to
/// decide whether to redirect to the regular frontend or complete a Nextcloud
/// Login Flow v2 session.
pub enum OidcCallbackResult {
    /// Regular web login — contains a one-time exchange code for the frontend.
    ///
    /// `pending_flow` carries a continuation the login started with: a job
    /// that needed a signed-in user, which the SPA resumes once it has
    /// exchanged the code. A NextCloud pairing is the only kind today.
    ///
    /// **A pairing is this variant, not a separate one.** It used to return
    /// early with its own arm, BEFORE the session was issued — so an SSO
    /// pairing never established a browser session, and the server minted
    /// the credential itself on a GET with nothing to confirm. Falling
    /// through means the browser arrives at the grant step signed in, where
    /// the POST, the scope consent and the browser binding apply to SSO
    /// exactly as they do to a password login.
    WebLogin {
        exchange_code: String,
        pending_flow: Option<String>,
    },
    /// Self-service link flow completed — the OIDC identity was
    /// attached to the already-authenticated user. Handler redirects
    /// the browser to `/profile?linked=1` (or `?link_error=<reason>`
    /// on the `LinkRefused` variant below).
    ///
    /// The user's existing session cookies remain valid (no new session
    /// is minted for the link flow — the user was already logged in
    /// when they started).
    LinkCompleted { user_id: Uuid },
    /// Self-service link refused by a safety check. `reason` is the
    /// stable enum-shaped key the handler surfaces on the
    /// `/profile?link_error=<reason>` redirect. See
    /// docs/plan/oidc-account-linking.md § Safety checks.
    LinkRefused { reason: &'static str },
    /// Auto-link decision refused during the OIDC LOGIN callback path
    /// (existing local user matched by email but the decision tree
    /// rejected). `reason` is one of `auto_link_disabled`,
    /// `auto_link_email_not_verified`, `auto_link_local_email_unverified`,
    /// `already_linked_elsewhere`;
    /// the handler maps each to a distinct CamelCase `error_type`
    /// on the 409 response so the login page can switch on it.
    /// See docs/plan/oidc-account-linking.md § Auto-link.
    AutoLinkRefused { reason: &'static str },
    /// OIDC login refused before any user lookup by a policy gate that
    /// carries a specific reason worth surfacing to the user. The
    /// handler maps each `reason` to a distinct `login_error=<key>`
    /// redirect, and the SPA renders targeted copy so the user can act
    /// on it (e.g. "verify your email at the IdP") instead of a
    /// misleading generic "sign-in link expired" toast.
    ///
    /// Current reasons — emit the same `reason=` as the
    /// `oidc.callback_rejected` audit line so log-tail correlation
    /// stays trivial:
    ///
    /// - `idp_asserts_unverified` — IdP explicitly claims
    ///   `email_verified=false` AND `OXICLOUD_REQUIRE_VERIFIED_EMAIL=true`.
    /// - `claim_absent_and_required` — IdP omitted the `email_verified`
    ///   claim AND `OXICLOUD_REQUIRE_VERIFIED_EMAIL=true`.
    ///
    /// See `project_oidc_callback_error_specific_reasons` memory.
    Rejected { reason: &'static str },
}

/// Outcome of a successful magic-link redemption. The auth tokens are
/// the same shape as a password login; the optional resource fields tell
/// the handler whether to deep-link to the invited resource or fall back
/// to the generic `/shared-with-me` landing.
/// Outcome of a `register` call. The handler maps this to either an
/// anti-enumerated uniform 200 (when SMTP is available — there's a
/// "check your email" cover story for the user) or the classic
/// 201/409 split (when SMTP is unavailable — without the cover story,
/// uniform responses would just be misleading UX with no security
/// benefit). Either way the service emits the same audit-log entries.
#[derive(Debug, Clone)]
pub enum RegisterResult {
    /// Boxed to avoid the `large_enum_variant` clippy warning —
    /// `PublicUserDto` is ~250 bytes, the other variants are zero-sized,
    /// so a heap-pointer indirection keeps the enum's stack size
    /// small. `register` is called once per request; the
    /// allocation cost is negligible.
    Created(Box<PublicUserDto>),
    UsernameTaken,
    EmailTaken,
}

/// Outcome of a `redeem_magic_link` call (PR 22).
///
/// - `Allowed(redemption)` — the token is valid and the browser
///   binding either matched or was overridden via the user's
///   explicit cross-browser confirmation. The token has been
///   atomically marked used.
/// - `NeedsCrossBrowserConfirm` — the token carries a
///   `request_challenge` but the incoming cookie didn't match.
///   The handler should render a confirmation page; the user
///   clicks Continue and we re-redeem with `cross_browser_confirmed = true`.
///   The token is NOT marked used yet — it stays redeemable.
#[derive(Debug)]
pub enum MagicLinkRedeemResult {
    /// Boxed to keep the enum's stack size small — `MagicLinkRedemption`
    /// is ~350 bytes while `NeedsCrossBrowserConfirm` is zero-sized.
    /// One redemption per request; the heap indirection is negligible.
    Allowed(Box<MagicLinkRedemption>),
    NeedsCrossBrowserConfirm,
}

#[derive(Debug, Clone)]
pub struct MagicLinkRedemption {
    pub auth: AuthResponseDto,
    pub resource_kind: Option<MagicLinkResourceKind>,
    pub resource_id: Option<Uuid>,
    /// A pending flow to resume, carried on the token row since send time.
    ///
    /// Mutually exclusive with `resource_*` at the schema level, so the
    /// redirect never has to choose between two destinations.
    pub pending_flow: Option<String>,
}

/// Why an OIDC flow was initiated — dispatched on at callback time.
///
/// `Login` (default) → normal login: JIT-provision or match existing
/// user, mint OxiCloud session.
///
/// `Link { user_id }` → self-service identity link
/// (`POST /api/auth/oidc/link/start`). The callback runs safety checks
/// and, on success, UPDATEs `federation_*` on the ALREADY-LOGGED-IN
/// user's row. See docs/plan/oidc-account-linking.md.
#[derive(Clone)]
enum FlowIntent {
    Login,
    Link { user_id: Uuid },
}

/// Tracks a pending OIDC authorization flow (CSRF + PKCE + nonce)
#[derive(Clone)]
struct PendingOidcFlow {
    pkce_verifier: String,
    nonce: String,
    /// When set, this OIDC flow was initiated from the Nextcloud Login Flow v2
    /// page. On successful callback the flow will mint an app-password and
    /// complete the Nextcloud login flow instead of issuing internal JWTs.
    nc_flow_token: Option<String>,
    /// What the callback should DO with a successful IdP response.
    /// Defaults to `Login` for every existing flow-mint call site;
    /// self-service linking sets `Link { user_id }`.
    intent: FlowIntent,
    /// `redirect_uri` sent on `/authorize`; the token request must repeat it
    /// (RFC 6749 §4.1.3), so it is fixed per flow, not per config (#117).
    redirect_uri: String,
    /// Also held as a cookie by the browser that started the flow. Without
    /// it a valid callback URL could be opened in somebody else's browser.
    browser_nonce: String,
}

/// A started OIDC flow: where to send the browser, and the binding to give it.
pub struct OidcFlowStart {
    pub authorize_url: String,
    pub state: String,
    pub browser_nonce: String,
    pub redirect: crate::common::config::OidcRedirect,
}

/// A finished login, kept briefly for a duplicate callback request from the
/// same browser (a stale service worker fetched it twice, #510).
#[derive(Clone)]
struct CompletedOidcLogin {
    exchange_code: String,
    browser_nonce: String,
}

/// What a callback's `state` entitles this browser to.
enum OidcFlowClaim {
    Fresh(PendingOidcFlow),
    Replay { exchange_code: String },
}

/// Tracks a pending one-time token exchange after successful OIDC callback
#[derive(Clone)]
struct PendingOidcToken {
    auth_response: AuthResponseDto,
    /// The flow that earned it and its browser binding: a planted
    /// `/login?oidc_code=…` link must not sign a victim into another account.
    state: String,
    browser_nonce: String,
}

/// Interior state for OIDC — protected by RwLock for hot-reload.
struct OidcState {
    service: Option<Arc<OidcService>>,
    config: Option<OidcConfig>,
}

pub struct AuthApplicationService {
    user_storage: Arc<UserPgRepository>,
    session_storage: Arc<SessionPgRepository>,
    password_hasher: Arc<Argon2PasswordHasher>,
    token_service: Arc<JwtTokenService>,
    /// Dispatcher for user-lifecycle events. `None` only in tests that don't
    /// exercise the lifecycle path; production DI always wires this.
    /// PersonalDriveLifecycleHook (registered on this dispatcher) owns the
    /// per-user folder provisioning that AuthApplicationService used to do
    /// inline pre-PR 3.
    user_lifecycle: Option<Arc<UserLifecycleService>>,
    /// App-password service, for cutting credentials off when the account
    /// password changes.
    ///
    /// Behind an `RwLock` for the same reason `oidc` is: DI builds auth
    /// services BEFORE app passwords, so this has to be wired after
    /// construction rather than through the builder. `None` when the
    /// feature is absent — a deployment without app passwords has no
    /// credentials to cut. Set via [`Self::set_app_passwords`].
    ///
    /// The lock is read only on a password change, which is rare, so it
    /// is nowhere near a hot path.
    app_passwords: std::sync::RwLock<
        Option<Arc<crate::application::services::app_password_service::AppPasswordService>>,
    >,
    /// Path to the storage directory, used for disk-space–aware quota calculation
    storage_path: PathBuf,
    /// Quota stamped on new accounts, per role. See [`Self::capped_quota`].
    default_quotas: DefaultQuotas,
    /// Whether default quotas are capped to the free space under
    /// `storage_path`. Only meaningful when blobs live on that disk; see
    /// [`Self::with_disk_capped_quotas`].
    cap_quotas_to_disk: bool,
    oidc: RwLock<OidcState>,
    /// Pending OIDC authorization flows keyed by state token (CSRF + PKCE + nonce).
    /// Auto-expires after 10 minutes via moka TTL; max 10 000 entries for DoS protection.
    pending_oidc_flows: Cache<String, PendingOidcFlow>,
    /// Pending one-time token codes for secure token delivery after OIDC callback.
    /// Auto-expires after 60 seconds via moka TTL; max 10 000 entries for DoS protection.
    pending_oidc_tokens: Cache<String, PendingOidcToken>,
    completed_oidc_logins: Cache<String, CompletedOidcLogin>,
    /// Back-Channel Logout replay guard — dedupes logout_tokens by their
    /// `jti` claim within the token's freshness window (5 min per BCL §2.6).
    /// A cooperative IdP will not re-send a logout_token, but the endpoint
    /// is public and unauthenticated so a rogue caller could try to; we
    /// short-circuit repeats to avoid burning DB writes on duplicates.
    /// Note: tokens without a jti bypass this guard — the validator has
    /// already enforced signature + freshness + subject-presence, so at
    /// worst a legitimate re-notification runs the (idempotent) revoke path
    /// a second time and returns "no rows changed".
    backchannel_logout_jti_seen: Cache<String, ()>,
    /// Magic-link token repository — populated when the magic-link feature
    /// is enabled (PR 8+). `None` means redemption endpoints return 503.
    magic_link_repo: Option<Arc<dyn MagicLinkTokenRepository>>,
    /// Per-user authorization flags (`role` / `is_external` / `active`),
    /// consulted by middleware guards on every WebDAV / CalDAV / CardDAV
    /// request. The short TTL keeps the "role changes apply without token
    /// rotation" property within seconds while removing one DB round-trip
    /// per request; the known mutation paths (`change_user_role`,
    /// `set_user_active`) also invalidate eagerly. `moka::future` so
    /// concurrent misses for one user coalesce into a single DB lookup
    /// (`try_get_with` single-flight) — every authenticated request
    /// calls this, so each 30 s TTL expiry used to fan out one SELECT
    /// per in-flight request of that user.
    user_flags_cache: moka::future::Cache<Uuid, UserFlags>,
    /// Self-service auth-method allowlist (mirrors
    /// `AuthConfig::allowed_auth_methods`). Empty = both methods
    /// allowed. Consulted by login / register / magic-link handlers via
    /// `is_password_login_allowed()` / `is_magic_link_login_allowed()`
    /// so callers don't have to reach for the app config.
    allowed_auth_methods: Vec<AuthMethod>,
    /// Minimum password length enforced by every password-bearing
    /// endpoint (setup, register, admin create, admin reset,
    /// self-service change-password). Mirrors
    /// `AuthConfig::min_password_length` and is advertised via
    /// `GET /api/config` so the SPA gates submit on the same value.
    /// Default 8 when the DI builder isn't called (test builds).
    min_password_length: u8,
    /// Seconds a rotated-away refresh token stays acceptable while its
    /// replacement is unused — mirrors `AuthConfig::refresh_token_grace_secs`.
    /// See [`Self::with_refresh_token_grace_secs`] and
    /// `docs/plan/refresh-token-grace.md`.
    ///
    /// **0 when the DI builder isn't called**, i.e. strict
    /// replay-detection-on-first-replay. A forgotten wiring therefore loses
    /// the grace rather than loosening detection, and the API pin in
    /// `tests/api/auth_refresh_grace.hurl` is what catches that it was
    /// forgotten.
    refresh_token_grace_secs: i64,
    /// The in-memory half of "has this session served a request?" — see
    /// [`LastSeenTracker::seen_since_flush`]. The grace needs it because the
    /// `last_seen_at` column trails real activity by up to one flush
    /// interval, and a child used one second ago must not read as untouched.
    ///
    /// Unset in test builds and when auth is disabled; the grace then falls
    /// back to the column alone, which is conservative in the wrong
    /// direction (more grace, not less) and is why the clock cap is not
    /// optional.
    ///
    /// A `OnceLock` rather than a constructor argument because DI builds the
    /// tracker AFTER this service (it only exists when auth does), the same
    /// ordering problem `reload_oidc` solves with interior mutability.
    last_seen_tracker: OnceLock<Arc<LastSeenTracker>>,
    /// Additive auth-policy switches (mirrors `AuthConfig::auth_policies`).
    /// Consulted by handlers / providers-info endpoint to compose the
    /// login-page UX hints (e.g. `AutoRedirectIfStandaloneOidc`) without
    /// reaching into the app config on every call.
    auth_policies: Vec<AuthPolicy>,
    /// Whether `POST /api/auth/login` refuses accounts whose
    /// `email_verified_at IS NULL`. Mirrors
    /// `AuthConfig::require_verified_email`.
    require_verified_email: bool,
    /// Snapshot of `OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS`, used
    /// to compute `SelfUserDto::is_upgradable`. Empty = unrestricted.
    /// Process-static, so a snapshot is honest here.
    registration_allowed_domains: Vec<String>,
    /// Shared handle on `AppState::registration_enabled` — NOT a copy
    /// of its value: an admin can flip the switch at runtime and
    /// `set_registration_setting` mirrors the change into this atomic.
    /// `None` in test builds that skip the DI builder; see
    /// [`Self::registration_open`] for the default.
    registration_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// OPAQUE envelope repo — populated when the OPAQUE substrate is
    /// wired (`OXICLOUD_AUTH_OPAQUE_MODE != off`). `login()` consults it to
    /// enforce the Phase 4 gate: once a user has completed at least
    /// one successful OPAQUE handshake (`opaque_migrated_at IS NOT
    /// NULL`), legacy `POST /api/auth/login` is refused for that
    /// account. `None` = substrate off, no gate applies.
    opaque_repo: Option<Arc<dyn crate::application::ports::opaque_ports::OpaqueRepositoryPort>>,
    /// Coaching-email dispatcher used by `login()` when it refuses a
    /// password attempt on an account that cannot accept one — OIDC-
    /// federated accounts and passwordless externals. The uniform
    /// `Invalid credentials` response is unchanged; the dispatcher
    /// sends a side-channel email to the real mailbox owner naming the
    /// correct method. `None` = SMTP not wired, no coaching dispatched
    /// (login still returns the uniform rejection).
    ///
    /// Wired post-construction in `common/di.rs` once both
    /// `AuthApplicationService` and `MagicLinkInviteService` exist —
    /// the DI factory builds `MagicLinkInviteService` AFTER wrapping
    /// `AuthApplicationService` in `Arc`, so a consuming builder won't
    /// work; a one-shot `OnceLock` is the minimum machinery for the
    /// "set-at-DI, read-forever" semantic.
    login_coaching_dispatcher: OnceLock<
        Arc<crate::application::services::magic_link_invite_service::MagicLinkInviteService>,
    >,
    /// Shared per-email + per-IP magic-link send limiters, consulted
    /// before `send_unbound_login_link` mints on the login-recovery
    /// path so an attacker can't use `POST /api/auth/login` as an
    /// alternate mint channel to exceed the quotas enforced on
    /// `POST /api/auth/magic-link/send`. These Arcs are the SAME
    /// instances the magic-link-send handler consults — a hit on
    /// either endpoint burns one unit of the other's budget. `None`
    /// = test build or SMTP off, in which case the recovery path
    /// mints without the limiter (test harnesses need to exercise
    /// the mint path without configuring rate budgets).
    login_recovery_per_email_rate_limiter:
        OnceLock<Arc<crate::interfaces::middleware::rate_limit::RateLimiter>>,
    login_recovery_per_ip_rate_limiter:
        OnceLock<Arc<crate::interfaces::middleware::rate_limit::RateLimiter>>,
}

/// TTL for [`AuthApplicationService::user_flags_cache`]. Upper bound on how
/// long a role / external / active change can take to be observed by the
/// per-request guards when it bypasses the eager invalidation paths.
const USER_FLAGS_CACHE_TTL: Duration = Duration::from_secs(30);
pub fn check_user_is_active(user: &User, origin: &'static str) -> Result<(), DomainError> {
    if user.is_active() {
        return Ok(());
    }
    tracing::info!(
        target: "audit",
        event = "auth.login_rejected",
        reason = "account_deactivated",
        origin = origin,
        user_id = %user.id(),
        username = %user.display_for_audit(),
        "🔐 login rejected: account deactivated for '{}' (via {})",
        user.display_for_audit(),
        origin,
    );
    Err(DomainError::new(
        ErrorKind::AccountDeactivated,
        "Auth",
        "Account deactivated",
    ))
}

/// The verified-email requirement, when `OXICLOUD_REQUIRE_VERIFIED_EMAIL`
/// is on.
///
/// **Only the Owner is exempt, not admins.** The exemption exists so
/// the instance cannot lock itself out: the rule is enforced at login, so
/// someone whose own address is unverified would have no way left to log
/// in and fix it. One unlockable account is all that takes, and there is
/// exactly one Owner.
///
/// Admins are plural and replaceable, so a standing exemption for every
/// one of them widens the hole for no extra recovery: an admin with an
/// unverified address verifies it like anybody else, and the Owner can
/// always reach them. Admin-created accounts are stamped verified at
/// creation ("admin fiat counts"), so the admins this refuses are the
/// ones promoted from a self-registered account — exactly the case where
/// an unverified address is worth questioning.
pub fn check_email_verified(
    user: &User,
    require_verified_email: bool,
    origin: &'static str,
) -> Result<(), DomainError> {
    if !require_verified_email || user.role() == UserRole::Owner || user.is_email_verified() {
        return Ok(());
    }
    tracing::info!(
        target: "audit",
        event = "auth.login_rejected",
        reason = "email_not_verified",
        origin = origin,
        user_id = %user.id(),
        username = %user.display_for_audit(),
        "🔐 login rejected: email not verified for '{}' (via {})",
        user.display_for_audit(),
        origin,
    );
    Err(DomainError::new(
        ErrorKind::AccessDenied,
        "Auth",
        "Email not verified",
    ))
}

/// Both per-login account checks, in the order a login door should ask
/// them.
///
/// **A new account rule goes HERE, and only here.** Every one of the
/// nine doors calls this function by this name — there is deliberately
/// no per-service wrapper or convenience alias to add it to by mistake,
/// because a rule added to a wrapper reaches only the doors that use the
/// wrapper, which is how the scattered checks this replaced came about.
/// [`AuthApplicationService::admit`] is the one caller that does
/// anything extra, and what it adds is the [`AdmittedCaller`] token, not
/// a rule.
///
/// Order is part of the contract: `active` is asked first, so a caller
/// who is both deactivated and unverified is audited as
/// `account_deactivated` — the more fundamental reason — rather than
/// sending an operator to look at the mail flow.
pub fn check_account_admission(
    user: &User,
    require_verified_email: bool,
    origin: &'static str,
) -> Result<(), DomainError> {
    check_user_is_active(user, origin)?;
    check_email_verified(user, require_verified_email, origin)
}

/// [`check_account_admission`] plus the proof that it passed.
///
/// The ONLY way to obtain an [`AdmittedCaller`], and therefore the only
/// way to reach `Session::new` — which is how a login door that forgets
/// the account checks becomes a compile error instead of a bypass.
///
/// A separate function from `check_account_admission` rather than a
/// synonym for it: that one answers "may this account have a session"
/// and is what the doors which mint NO session call (an app-password
/// request, the NextCloud login flow). This one answers the same
/// question and hands back the capability, for the doors that do. Same
/// rule, one implementation — **a new account rule goes in
/// `check_account_admission`**, never here.
pub fn admit(
    user: User,
    require_verified_email: bool,
    origin: &'static str,
) -> Result<AdmittedCaller, DomainError> {
    check_account_admission(&user, require_verified_email, origin)?;
    Ok(AdmittedCaller::new(user, origin))
}

#[async_trait::async_trait]
impl crate::application::ports::authorization_ports::UserFlagsInvalidatorPort
    for AuthApplicationService
{
    async fn invalidate_user_flags(&self, user_id: Uuid) {
        self.user_flags_cache.invalidate(&user_id).await;
    }
}

impl crate::application::ports::authorization_ports::AdminCallerPort for AuthApplicationService {
    async fn admin_caller_flags(&self, id: Uuid) -> Result<UserFlags, DomainError> {
        self.get_user_flags(id).await
    }
}

impl AuthApplicationService {
    pub fn new(
        user_storage: Arc<UserPgRepository>,
        session_storage: Arc<SessionPgRepository>,
        password_hasher: Arc<Argon2PasswordHasher>,
        token_service: Arc<JwtTokenService>,
        storage_path: PathBuf,
    ) -> Self {
        Self {
            user_storage,
            session_storage,
            password_hasher,
            token_service,
            user_lifecycle: None,
            app_passwords: std::sync::RwLock::new(None),
            storage_path,
            default_quotas: DefaultQuotas::default(),
            cap_quotas_to_disk: true,
            oidc: RwLock::new(OidcState {
                service: None,
                config: None,
            }),
            pending_oidc_flows: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(600))
                .build(),
            pending_oidc_tokens: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(60))
                .build(),
            completed_oidc_logins: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(120))
                .build(),
            backchannel_logout_jti_seen: Cache::builder()
                .max_capacity(10_000)
                // Matches OidcService::validate_logout_token freshness clamp
                // (5 min). Any token older than that fails validation before
                // reaching the jti check, so no need to remember jtis longer.
                .time_to_live(Duration::from_secs(300))
                .build(),
            magic_link_repo: None,
            user_flags_cache: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(USER_FLAGS_CACHE_TTL)
                .build(),
            allowed_auth_methods: vec![AuthMethod::Password, AuthMethod::MagicLink],
            min_password_length: 8,
            refresh_token_grace_secs: 0,
            last_seen_tracker: OnceLock::new(),
            auth_policies: Vec::new(),
            require_verified_email: false,
            registration_allowed_domains: Vec::new(),
            registration_enabled: None,
            opaque_repo: None,
            login_coaching_dispatcher: OnceLock::new(),
            login_recovery_per_email_rate_limiter: OnceLock::new(),
            login_recovery_per_ip_rate_limiter: OnceLock::new(),
        }
    }

    /// Attach the coaching-email dispatcher used by `login()` when it
    /// refuses a password attempt on an OIDC-federated or passwordless
    /// account. Wired post-construction from `common/di.rs` on an
    /// `Arc<AuthApplicationService>` once `MagicLinkInviteService`
    /// exists — hence `&self` + `OnceLock` rather than a consuming
    /// builder. Idempotent: a second call is a no-op (the OnceLock has
    /// already stored its value).
    pub fn set_login_coaching_dispatcher(
        &self,
        dispatcher: Arc<
            crate::application::services::magic_link_invite_service::MagicLinkInviteService,
        >,
    ) {
        let _ = self.login_coaching_dispatcher.set(dispatcher);
    }

    /// Share the magic-link-send per-email + per-IP limiters so the
    /// login-recovery path consults the SAME budgets the explicit
    /// `/api/auth/magic-link/send` handler does — closing the alternate
    /// mint channel. Wired from `common/di.rs` on `Arc<Self>`, same
    /// pattern as `set_login_coaching_dispatcher`.
    pub fn set_login_recovery_rate_limiters(
        &self,
        per_email: Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
        per_ip: Arc<crate::interfaces::middleware::rate_limit::RateLimiter>,
    ) {
        let _ = self.login_recovery_per_email_rate_limiter.set(per_email);
        let _ = self.login_recovery_per_ip_rate_limiter.set(per_ip);
    }

    /// Populates the auth-method allowlist + policy vector +
    /// `require_verified_email` snapshot from the loaded config.
    /// Called by the DI factory. If left uncalled (test builds),
    /// defaults are permissive: both self-service methods enabled,
    /// no policies, verified-email not required.
    /// Wire the refresh grace window (`OXICLOUD_REFRESH_TOKEN_GRACE_SECS`).
    ///
    /// Uncalled leaves it at 0 — strict, today's behaviour — so a DI wiring
    /// mistake costs the grace rather than loosening replay detection.
    pub fn with_refresh_token_grace_secs(mut self, secs: i64) -> Self {
        self.refresh_token_grace_secs = secs.max(0);
        self
    }

    /// Share the `last_seen_at` write-behind buffer, so the grace can tell a
    /// child that was used one second ago from one that was never used at
    /// all. Without it the grace reads only the column, which trails by up
    /// to a flush interval — see the field docs.
    ///
    /// `&self` because DI constructs the tracker after this service; the
    /// second call is ignored (the tracker is process-wide and built once).
    pub fn attach_last_seen_tracker(&self, tracker: Arc<LastSeenTracker>) {
        let _ = self.last_seen_tracker.set(tracker);
    }

    pub fn with_auth_policy(
        mut self,
        allowed_methods: Vec<AuthMethod>,
        auth_policies: Vec<AuthPolicy>,
        require_verified_email: bool,
        min_password_length: u8,
    ) -> Self {
        self.allowed_auth_methods = allowed_methods;
        self.auth_policies = auth_policies;
        self.require_verified_email = require_verified_email;
        self.min_password_length = min_password_length;
        self
    }

    /// Wire the self-registration policy, so `SelfUserDto::is_upgradable`
    /// answers the same question `POST /api/auth/upgrade-to-internal`
    /// enforces. Same reasoning as [`Self::with_auth_policy`]: one
    /// snapshot here beats every callsite reaching into `AppConfig`.
    ///
    /// `allowed_domains` is a snapshot — `OXICLOUD_REGISTRATION_ALLOWED_EMAIL_DOMAINS`
    /// is process-static. `registration_enabled` is the SHARED handle
    /// from `AppState`, not a copy of its value, because an admin can
    /// flip it at runtime: `set_registration_setting` writes the DB and
    /// mirrors into this atomic, so holding the `Arc` keeps every
    /// `/me`, login and refresh response current without a DB round
    /// trip. A snapshot would answer with whatever was true at boot.
    pub fn with_registration_policy(
        mut self,
        allowed_domains: Vec<String>,
        registration_enabled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.registration_allowed_domains = allowed_domains;
        self.registration_enabled = Some(registration_enabled);
        self
    }

    /// Is self-registration open? `true` when unwired, matching the
    /// `AppState` atomic's own default — a service built without the
    /// policy (tests, the admin-settings fixture) behaves as it did
    /// before this field existed.
    fn registration_open(&self) -> bool {
        self.registration_enabled
            .as_ref()
            .map(|f| f.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(true)
    }

    /// Advertised minimum password length. Used by `/api/config` so the
    /// SPA enforces the same rule client-side that
    /// [`require_password_length`](Self::require_password_length) does
    /// on the server.
    pub fn min_password_length(&self) -> u8 {
        self.min_password_length
    }

    /// Uniform password-length gate for every credential-bearing
    /// endpoint. Six sites used to inline `if pw.len() < 8 { … }`; this
    /// helper centralises the threshold on `AuthConfig::min_password_length`
    /// so operator overrides via `OXICLOUD_AUTH_MIN_PASSWORD_LENGTH`
    /// take effect everywhere at once.
    fn require_password_length(&self, password: &str) -> Result<(), DomainError> {
        let min = self.min_password_length as usize;
        if password.len() < min {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!("Password must be at least {min} characters long"),
            ));
        }
        Ok(())
    }

    /// True iff `POST /api/auth/login` is a supported endpoint on this
    /// deployment. Composes the OIDC `disable_password_login` legacy
    /// flag with the newer `OXICLOUD_AUTH_METHODS` allowlist.
    pub fn is_password_login_allowed(&self) -> bool {
        // Pure membership — `AuthConfig::from_env` auto-populates the
        // list when the operator didn't set AUTH_METHODS, so an empty
        // vec here would be a programming bug rather than "all methods
        // allowed".
        !self.password_login_disabled() && self.allowed_auth_methods.contains(&AuthMethod::Password)
    }

    /// True iff `POST /api/auth/magic-link/send` should accept
    /// requests on this deployment.
    ///
    /// Requires BOTH of:
    ///   * repo wired (SMTP configured, tokens can actually be minted);
    ///   * `MagicLink` is in `OXICLOUD_AUTH_METHODS` (or the allowlist
    ///     is empty = permissive default).
    ///
    /// The former OIDC-master guard (hard-disable magic-link whenever
    /// OIDC was enabled, deployment-wide) was retired on
    /// feat/registration — it blocked external users on OIDC
    /// deployments as a side effect. The MFA-bypass concern that
    /// motivated it is now enforced **per user** by
    /// `magic_link_eligibility()`: an OIDC-federated account's
    /// magic-link submit is refused with a coaching email ("sign in
    /// via SSO") unless the operator opts in via
    /// `OXICLOUD_AUTH_POLICIES=permit_magic_link_for_oidc_users`.
    /// Deployment-level mix of OIDC + magic-link is now first-class.
    pub fn is_magic_link_login_allowed(&self) -> bool {
        // Pure membership — see `is_password_login_allowed()` for the
        // rationale (no `is_empty()` escape hatch; AuthConfig::from_env
        // auto-populates when AUTH_METHODS is unset).
        self.magic_link_enabled() && self.allowed_auth_methods.contains(&AuthMethod::MagicLink)
    }

    /// True iff login should reject accounts with `email_verified_at IS
    /// NULL`. Backed by `OXICLOUD_REQUIRE_VERIFIED_EMAIL`.
    pub fn require_verified_email(&self) -> bool {
        self.require_verified_email
    }

    /// True iff the login SPA should auto-redirect to the OIDC
    /// authorize endpoint on page load (SSO-only, no click needed).
    ///
    /// Composed to be ALL of policy-set, operator-affirmed,
    /// runtime-serviceable, and effectively-standalone:
    ///   * `AutoRedirectIfStandaloneOidc` policy is in the vector, AND
    ///   * `oidc` is in `OXICLOUD_AUTH_METHODS` (operator-affirmed
    ///     intent — not just "OIDC happens to be running"), AND
    ///   * `oidc_enabled()` is true (the OIDC service is actually
    ///     wired — issuer, client id/secret, service in the slot;
    ///     prevents bouncing users to a dead authorize endpoint when
    ///     intent and runtime wiring disagree), AND
    ///   * OIDC is the only WORKING login method (password +
    ///     magic-link both refused by the composition of the
    ///     allowlist + OIDC-master rule).
    ///
    /// **Why both the allowlist AND `oidc_enabled()`.** This field
    /// signals operator intent AND runtime capability — both must
    /// hold, because a redirect target that doesn't serve is a
    /// dead-end for the user. Two misconfiguration shapes exist
    /// (both documented at `authentication.md:62`):
    ///
    ///   * `AUTH_METHODS` lists `oidc` but runtime wiring is absent
    ///     (operator-panel config incomplete, provider reload
    ///     failed, admin-panel disable after boot) → allowlist says
    ///     "yes", runtime says "no" — do NOT redirect.
    ///   * `OIDC_ENABLED=true` but `AUTH_METHODS` does not list
    ///     `oidc` (loose mismatch — OIDC gets served, "enabled flag
    ///     wins") → runtime says "yes", allowlist says "no" — do
    ///     NOT redirect (operator didn't affirm SSO-only intent).
    ///
    /// The OIDC-master rule in `is_magic_link_login_allowed()`
    /// gates purely on `oidc_enabled()` because its rationale is a
    /// runtime security property (the IdP enforces live 2FA /
    /// step-up — mailbox-possession must be refused whenever OIDC
    /// is actually serving, regardless of what the allowlist
    /// claims). Different composition, different reason.
    ///
    /// When the policy is set but other methods are also live, this
    /// is a silent no-op — the FE renders the multi-method chooser.
    /// If the policy is NOT set, this is always false regardless.
    pub fn auto_redirect_to_oidc(&self) -> bool {
        should_auto_redirect_to_oidc(
            self.auth_policies
                .contains(&AuthPolicy::AutoRedirectIfStandaloneOidc),
            self.allowed_auth_methods.contains(&AuthMethod::Oidc),
            self.oidc_enabled(),
            self.is_password_login_allowed(),
            self.is_magic_link_login_allowed(),
        )
    }

    /// Resolve a login-identifier (username OR email) to the account's
    /// registered email address. Mirrors the `POST /api/auth/login`
    /// dispatcher (`@` presence → email lookup, else → username
    /// lookup). Returns `None` when the identifier doesn't match any
    /// account — callers that need anti-enumeration semantics MUST
    /// still return their uniform response after logging the reason.
    ///
    /// The username namespace forbids `@` (PR 16), so the two paths
    /// are disjoint — no ambiguity.
    pub async fn resolve_login_identifier_to_email(&self, identifier: &str) -> Option<String> {
        if identifier.contains('@') {
            Some(identifier.to_string())
        } else {
            self.user_storage
                .get_user_by_username(identifier)
                .await
                .ok()
                .map(|u| u.email().to_string())
        }
    }

    /// Direct lookup helpers used by handlers that need the full `User`
    /// entity (not just the email). Mirrors the internal `user_storage`
    /// calls the service already makes in `login`. Currently used by
    /// the login handler to auto-mint a verification magic-link after
    /// a successful password check.
    pub async fn find_user_by_email(&self, email: &str) -> Result<User, DomainError> {
        self.user_storage.get_user_by_email(email).await
    }
    pub async fn find_user_by_username(&self, username: &str) -> Result<User, DomainError> {
        self.user_storage.get_user_by_username(username).await
    }

    /// Wire the magic-link token repository. Called from the DI factory
    /// when the magic-link feature is configured. Mirrors the
    /// `with_oidc` / `with_user_lifecycle` builder pattern.
    pub fn with_magic_link_repo(mut self, repo: Arc<dyn MagicLinkTokenRepository>) -> Self {
        self.magic_link_repo = Some(repo);
        self
    }

    /// Whether magic-link redemption is wired. Handlers should check this
    /// before attempting to redeem a token; `false` → return 503.
    pub fn magic_link_enabled(&self) -> bool {
        self.magic_link_repo.is_some()
    }

    /// Wire the OPAQUE envelope repo. Called by the DI factory when the
    /// OPAQUE substrate is configured (`OXICLOUD_AUTH_OPAQUE_MODE != off`).
    /// Enables the Phase 4 legacy-login gate — see the field docstring.
    pub fn with_opaque_repo(
        mut self,
        repo: Arc<dyn crate::application::ports::opaque_ports::OpaqueRepositoryPort>,
    ) -> Self {
        self.opaque_repo = Some(repo);
        self
    }

    /// Sets the quotas new accounts start with. Called by the DI factory
    /// from `OXICLOUD_DEFAULT_*_QUOTA_BYTES`; left uncalled, the historical
    /// 1 GiB / 100 GiB defaults apply.
    pub fn with_default_quotas(mut self, default_quotas: DefaultQuotas) -> Self {
        self.default_quotas = default_quotas;
        self
    }

    /// Turns the free-disk-space cap on default quotas on or off. The DI
    /// factory turns it off when any configured blob backend is remote
    /// (S3, Azure): the local disk then says nothing about how much can be
    /// stored, and capping to it would silently shrink the configured value.
    pub fn with_disk_capped_quotas(mut self, enabled: bool) -> Self {
        self.cap_quotas_to_disk = enabled;
        self
    }

    /// Returns the default quota for the given role, capped to the available
    /// disk space on the filesystem that hosts the storage directory when
    /// blobs live there. A configured quota of `0` (unlimited) is returned
    /// as is.
    fn capped_quota(&self, role: &UserRole) -> i64 {
        let base_quota = if role.at_least(UserRole::Admin) {
            self.default_quotas.admin_bytes
        } else {
            self.default_quotas.user_bytes
        };

        if !self.cap_quotas_to_disk {
            return base_quota;
        }

        cap_quota_to_available(
            base_quota,
            role.as_str(),
            Self::available_disk_space(&self.storage_path),
        )
    }

    /// Query the available space on the filesystem that contains `path`.
    fn available_disk_space(path: &std::path::Path) -> Option<u64> {
        use fs2::available_space;
        match available_space(path) {
            Ok(space) => Some(space),
            Err(e) => {
                tracing::warn!("Failed to query disk space for {:?}: {}", path, e);
                None
            }
        }
    }

    /// Configures the user-lifecycle dispatcher. Wired by the DI factory
    /// after core services are up. PR 1: only AuditLifecycleHook is
    /// registered, so calls without this configured silently no-op.
    pub fn with_user_lifecycle(mut self, lifecycle: Arc<UserLifecycleService>) -> Self {
        self.user_lifecycle = Some(lifecycle);
        self
    }

    /// Wire the app-password service, so a password change can cut
    /// credentials derived from the old one.
    ///
    /// Takes `&self` rather than being a builder because DI constructs
    /// auth services first and app passwords second — see the field.
    pub fn set_app_passwords(
        &self,
        app_passwords: Arc<crate::application::services::app_password_service::AppPasswordService>,
    ) {
        if let Ok(mut slot) = self.app_passwords.write() {
            *slot = Some(app_passwords);
        }
    }

    /// Disable every app password the user holds, after their account
    /// password changed.
    ///
    /// **Disable, not delete.** An `UPDATE` of `active` keeps each
    /// credential's label, scopes, expiry and device history, so the user
    /// re-enables the clients they still want instead of re-creating and
    /// re-scoping them. The merged credential list now shows device and
    /// prefix per row, which is what makes that audit possible: a user who
    /// changed their password because it leaked can see which credentials
    /// existed and decide, rather than being handed a blank list.
    ///
    /// Worth stating plainly: **re-enabling restores the SAME secret.** So
    /// this is a containment step, not a guarantee — if an app password
    /// itself leaked, the response is rotate or delete, and the UI says so.
    /// What this does guarantee is that no credential derived from the old
    /// account password keeps working unattended.
    ///
    /// Never fails the password change. The password is already written by
    /// the time this runs, so returning an error here would report failure
    /// for an operation that succeeded, and the user would not know their
    /// new password works. A failure is logged to the audit channel, which
    /// is the signal an operator can act on.
    async fn disable_app_passwords_after_password_change(
        &self,
        user_id: Uuid,
        reason: &'static str,
    ) {
        // Clone the Arc out of the lock rather than awaiting while
        // holding it: a std `RwLock` guard is not `Send`, so holding one
        // across an await would not compile — and even if it did, it
        // would block every other reader for the duration of a DB write.
        let Some(app_passwords) = self.app_passwords.read().ok().and_then(|slot| slot.clone())
        else {
            return;
        };

        match app_passwords.revoke_all_for_user(user_id).await {
            Ok(count) => {
                if count > 0 {
                    tracing::info!(
                        target: "audit",
                        event = "app_password.disabled_on_password_change",
                        reason = reason,
                        user_id = %user_id,
                        count = count,
                        "👮🏻‍♂️ Disabled {count} app password(s) after a password change",
                    );
                }
            }
            Err(e) => {
                tracing::error!(
                    target: "audit",
                    event = "app_password.disable_on_password_change_failed",
                    reason = reason,
                    user_id = %user_id,
                    error = %e,
                    "App passwords may still be live after a password change",
                );
            }
        }
    }

    /// Configures the OIDC service
    pub fn with_oidc(self, oidc_service: Arc<OidcService>, oidc_config: OidcConfig) -> Self {
        {
            let mut state = self.oidc.write().unwrap();
            state.service = Some(oidc_service);
            state.config = Some(oidc_config);
        }
        self
    }

    /// Hot-reload OIDC configuration at runtime (called from admin settings service)
    pub fn reload_oidc(&self, oidc_service: Arc<OidcService>, oidc_config: OidcConfig) {
        let mut state = self.oidc.write().unwrap();
        state.service = Some(oidc_service);
        state.config = Some(oidc_config);
    }

    /// Disable OIDC at runtime (called from admin settings service)
    pub fn disable_oidc(&self) {
        let mut state = self.oidc.write().unwrap();
        state.service = None;
        state.config = None;
    }

    /// Returns whether OIDC is configured and enabled
    pub fn oidc_enabled(&self) -> bool {
        let state = self.oidc.read().unwrap();
        state.service.is_some() && state.config.as_ref().is_some_and(|c| c.enabled)
    }

    /// Returns whether password login is disabled (OIDC-only mode)
    pub fn password_login_disabled(&self) -> bool {
        let state = self.oidc.read().unwrap();
        state
            .config
            .as_ref()
            .is_some_and(|c| c.disable_password_login)
    }

    /// Returns a clone of the OIDC config if available
    pub fn oidc_config(&self) -> Option<OidcConfig> {
        let state = self.oidc.read().unwrap();
        state.config.clone()
    }

    /// Returns an Arc clone of the OIDC service if available
    pub fn oidc_service(&self) -> Option<Arc<OidcService>> {
        let state = self.oidc.read().unwrap();
        state.service.clone()
    }

    /// Public registration. Returns one of three outcomes:
    /// - `Created(user)` — a user was actually created
    /// - `UsernameTaken` / `EmailTaken` — collision; no DB write
    ///
    /// The handler decides the HTTP shape based on whether SMTP is
    /// available (anti-enumeration uniform 200 vs classic 201/409).
    /// The service emits the same audit-log entries either way — the
    /// audit channel is the source of truth for the actual outcome.
    ///
    /// Real failures (DB error, password too short, etc.) surface as
    /// `Err`.
    pub async fn register(&self, dto: RegisterDto) -> Result<RegisterResult, DomainError> {
        // Username uniqueness (only when a username was supplied — None
        // is the "claim later" path, multiple NULLs are allowed by the
        // UNIQUE index per Postgres semantics).
        if let Some(ref username) = dto.username
            && self
                .user_storage
                .get_user_by_username(username)
                .await
                .is_ok()
        {
            tracing::info!(
                target: "audit",
                event = "auth.register",
                reason = "username_taken",
                attempted_username = %username,
                attempted_email = %dto.email,
                "🛂 register collision: username '{}' already exists",
                username,
            );
            return Ok(RegisterResult::UsernameTaken);
        }

        if self
            .user_storage
            .get_user_by_email(&dto.email)
            .await
            .is_ok()
        {
            tracing::info!(
                target: "audit",
                event = "auth.register",
                reason = "email_taken",
                attempted_email = %dto.email,
                "🛂 register collision: email '{}' is already registered",
                dto.email,
            );
            return Ok(RegisterResult::EmailTaken);
        }

        // SECURITY: Public registration ALWAYS creates regular users.
        // Admin users can only be created via:
        //   1. The one-time /api/setup endpoint (first boot)
        //   2. The admin panel (admin_create_user)
        let role = UserRole::User;
        let quota = self.capped_quota(&role);

        // Validate password length before hashing — only when one is
        // supplied. Omitted password means the user opts into the
        // magic-link bootstrap path.
        let password_hash = match dto.password {
            Some(ref pw) => {
                self.require_password_length(pw)?;
                Some(self.password_hasher.hash_password(pw).await?)
            }
            None => None,
        };

        let user = User::new(
            dto.email.clone(),
            dto.username.clone(),
            password_hash,
            None, // federation_kind: local password registration
            None, // federation_issuer
            None, // federation_subject
            role,
            quota,
            false,
        )
        .map_err(|e| {
            DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!("Error creating user: {}", e),
            )
        })?;

        // Save user
        let created_user = self.user_storage.create_user(user).await?;

        // Lifecycle: PersonalDriveLifecycleHook handles personal-folder
        // creation (was inlined here pre-PR 3); audit log + future
        // provisioning steps land here too.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_created(&created_user).await;
        }

        tracing::info!(
            target: "audit",
            event = "auth.register",
            reason = "created",
            user_id = %created_user.id(),
            username = %created_user.display_for_audit(),
            email = %created_user.email(),
            is_external = false,
            "🛂 user registered",
        );
        Ok(RegisterResult::Created(Box::new(PublicUserDto::new(
            created_user,
            false,
        ))))
    }

    /// Setup mints a password account; without password login it could
    /// never sign in. SSO-only installs bootstrap the admin via
    /// OXICLOUD_OIDC_ADMIN_GROUPS or the CLI instead (#112).
    pub fn ensure_setup_allowed(&self, username: &str) -> Result<(), DomainError> {
        if self.is_password_login_allowed() {
            return Ok(());
        }
        tracing::info!(
            target: "audit",
            event = "setup.rejected",
            reason = "password_login_disabled",
            attempted_username = %username,
            "👮🏻‍♂️ setup rejected: password login disabled by policy",
        );
        Err(DomainError::new(
            ErrorKind::AccessDenied,
            "Auth",
            "Password login is disabled; sign in with SSO to bootstrap the first admin",
        ))
    }

    /// Create the first user during initial system setup — the server
    /// **owner**.
    ///
    /// This is called by the `/api/setup` endpoint after verifying the setup
    /// token. The caller (handler) is responsible for:
    ///   1. Verifying the setup token
    ///   2. Checking that the system is not already initialized
    ///   3. Marking the system as initialized after this call succeeds
    ///
    /// Owner rather than Admin because a fresh install has exactly one
    /// candidate and no history to be wrong about: whoever runs setup is by
    /// definition the person standing the instance up. The caller's
    /// once-only guard (`is_system_initialized` plus the atomic
    /// `try_claim_initialization`) means no second request can arrive to
    /// claim ownership instead.
    ///
    /// The *upgrade* path is deliberately different — there, ops name the
    /// owner explicitly via `oxicloud user promote-to-owner`, because the
    /// earliest admin of a long-lived install may not be the current
    /// maintainer. That guess would be wrong often enough to matter; here
    /// there is nothing to guess.
    ///
    /// Without this, every new install would start with no owner and refuse
    /// admin-of-admin operations until someone ran a command they had no
    /// reason to know existed. See `docs/plan/role-hierarchy-owner.md` § 4.
    pub async fn setup_create_admin(
        &self,
        username: String,
        email: String,
        password: String,
    ) -> Result<PublicUserDto, DomainError> {
        self.ensure_setup_allowed(&username)?;

        // Validate username
        if username.len() < 2 || username.len() > 254 {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "Username must be between 2 and 254 characters".to_string(),
            ));
        }

        // Check for duplicate username
        if self
            .user_storage
            .get_user_by_username(&username)
            .await
            .is_ok()
        {
            return Err(DomainError::new(
                ErrorKind::AlreadyExists,
                "User",
                format!("User '{}' already exists", username),
            ));
        }

        // Check email uniqueness
        if self.user_storage.get_user_by_email(&email).await.is_ok() {
            return Err(DomainError::new(
                ErrorKind::AlreadyExists,
                "User",
                format!("Email '{}' is already registered", email),
            ));
        }

        // Validate password
        self.require_password_length(&password)?;

        let role = UserRole::Owner;
        let quota = self.capped_quota(&role);
        let password_hash = self.password_hasher.hash_password(&password).await?;

        let user = User::new(
            email,
            Some(username.clone()),
            Some(password_hash),
            None, // federation_kind: setup admin is local
            None, // federation_issuer
            None, // federation_subject
            role,
            quota,
            false,
        )
        .map_err(|e| {
            DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!("Error creating admin user: {}", e),
            )
        })?;

        // First-run admin is authoritative by definition — they set the
        // password themselves, at the console, on a fresh install. Mark
        // verified so `OXICLOUD_REQUIRE_VERIFIED_EMAIL` never locks the
        // sole account with root-level power out of their own instance.
        let mut user = user;
        user.mark_email_verified();

        let created_user = self.user_storage.create_user(user).await?;

        // Lifecycle: notify hooks. PR 3 moves home-folder creation into
        // PersonalDriveLifecycleHook fired here.
        // Lifecycle: PersonalDriveLifecycleHook provisions the admin's
        // home folder. Audit logs the creation event.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_created(&created_user).await;
        }

        tracing::info!(
            "Initial admin created via setup: {} ({})",
            username,
            created_user.id()
        );
        Ok(PublicUserDto::new(created_user, false))
    }

    pub async fn login(
        &self,
        dto: LoginDto,
        client_ip: Option<String>,
        user_agent: Option<String>,
    ) -> Result<AuthResponseDto, DomainError> {
        // Gate: policy may forbid password logins entirely (either the
        // legacy OIDC-only mode or the newer `OXICLOUD_AUTH_METHODS`
        // allowlist without `password`). Refuse BEFORE the user lookup
        // so we don't leak account existence via timing on a disabled
        // endpoint.
        if !self.is_password_login_allowed() {
            tracing::info!(
                target: "audit",
                event = "auth.login_rejected",
                reason = "password_login_disabled",
                attempted_username = %dto.username,
                "🔐 login rejected: password login disabled by policy",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Password login is disabled",
            ));
        }

        // Dispatch on `@` in the input: presence of `@` means an email
        // was typed, absence means a username. The two namespaces are
        // provably disjoint (PR 16 forbids `@` in usernames), so this
        // is unambiguous — one DB lookup, no fallback chain.
        let lookup = if dto.username.contains('@') {
            self.user_storage.get_user_by_email(&dto.username).await
        } else {
            self.user_storage.get_user_by_username(&dto.username).await
        };
        let user = lookup.map_err(|_| {
            // Audit: unknown-identifier login attempt. Reason key kept
            // stable so log search can aggregate without parsing the
            // human-readable message. Caller's client IP + request id
            // are attached automatically by the request-scope span.
            tracing::info!(
                target: "audit",
                event = "auth.login_rejected",
                reason = "unknown_user",
                attempted_username = %dto.username,
                "🔐 login rejected: no such user '{}'",
                dto.username,
            );
            DomainError::new(ErrorKind::AccessDenied, "Auth", "Invalid credentials")
        })?;

        // NOTE: the deactivated-account check used to live here, BEFORE
        // the password verify. That leaked "this account exists AND is
        // deactivated" to any password-guesser. The check now fires
        // AFTER a successful credential match via
        // `check_user_is_active` — see its doc — so a wrong-password
        // attempt on a deactivated account still collapses to the
        // generic "Invalid credentials" response.

        // Verify password using the injected hasher. If the user has no
        // password configured (externals, OIDC-only), short-circuit to
        // "invalid credentials" — the password-login path never accepts
        // a NULL hash. Before returning, dispatch a side-channel email
        // to the real mailbox owner that matches the account's actual
        // method:
        //   * OIDC-federated → SSO coaching email (we can't mint a
        //     session primitive for an IdP-owned identity).
        //   * No federation, no password → a REAL one-click magic-link
        //     login email. The user attempted to sign in, we know
        //     their account signs in via mailbox link, so give them
        //     the link they'd otherwise have to type into the login
        //     page a second time. Symmetric to the magic-link-send
        //     path's coaching: the uniform response the submitter sees
        //     still leaks nothing, but the legitimate owner stops
        //     wondering why their password "stopped working" and goes
        //     straight through.
        let Some(hash) = user.password_hash() else {
            let is_oidc = user.is_oidc_user();
            let coaching_reason: &'static str = if is_oidc { "oidc_user" } else { "no_password" };
            tracing::info!(
                target: "audit",
                event = "auth.login_rejected",
                reason = "no_password",
                coaching_reason = coaching_reason,
                user_id = %user.id(),
                username = %user.display_for_audit(),
                "🔐 login rejected: user has no password configured for '{}' (recovery: {})",
                user.display_for_audit(),
                coaching_reason,
            );
            if let Some(dispatcher) = self.login_coaching_dispatcher.get() {
                if is_oidc {
                    dispatcher.send_login_sso_coaching_email(&user).await;
                } else {
                    // Share the magic-link-send budgets so this login-
                    // recovery mint channel can't be used to exceed the
                    // quotas the dedicated send endpoint enforces. Both
                    // caps are keyed and spent identically to the
                    // explicit send path (per-email on `user.email()`,
                    // per-IP on the request's client address). A hit on
                    // either bucket skips the mint silently — the
                    // uniform 401 the attacker sees is unchanged, so
                    // nothing is leaked about the rate state.
                    let email_ok = self
                        .login_recovery_per_email_rate_limiter
                        .get()
                        .is_none_or(|rl| rl.check_and_increment(user.email()).is_ok());
                    let ip_ok = self
                        .login_recovery_per_ip_rate_limiter
                        .get()
                        .zip(client_ip.as_deref())
                        .is_none_or(|(rl, ip)| rl.check_and_increment(ip).is_ok());
                    if !email_ok || !ip_ok {
                        tracing::warn!(
                            target: "audit",
                            event = "auth.login_magic_link_rate_limited",
                            reason = if !email_ok { "rate_limited_email" } else { "rate_limited_ip" },
                            user_id = %user.id(),
                            username = %user.display_for_audit(),
                            "🔗 unbound login link suppressed for '{}' (shared magic-link quota exhausted)",
                            user.display_for_audit(),
                        );
                    } else if let Err(e) = dispatcher.send_unbound_login_link(&user).await {
                        tracing::warn!(
                            target: "audit",
                            event = "auth.login_magic_link_failed",
                            user_id = %user.id(),
                            error = %e.to_string(),
                            "🔗 unbound login link dispatch failed for '{}'",
                            user.display_for_audit(),
                        );
                    }
                }
            }
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Invalid credentials",
            ));
        };
        let is_valid = self
            .password_hasher
            .verify_password(&dto.password, hash)
            .await?;

        if !is_valid {
            tracing::info!(
                target: "audit",
                event = "auth.login_rejected",
                reason = "bad_password",
                user_id = %user.id(),
                username = %user.display_for_audit(),
                "🔐 login rejected: bad password for '{}'",
                user.display_for_audit(),
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Invalid credentials",
            ));
        }

        // Credentials matched — now the deactivated-account gate fires.
        // Distinct error_type (`AccountDeactivated` → 403) so the SPA
        // can show the real reason to a user who just proved possession
        // of the right password; a wrong-password attempt above still
        // collapses to the generic 401, keeping the deactivation
        // invisible to guessers.
        check_user_is_active(&user, "password")?;

        // Phase 4 gate: legacy password login is refused for users who
        // have completed at least one OPAQUE handshake
        // (`opaque_migrated_at IS NOT NULL`). A stale client or a
        // downgrade attacker with a stolen password blob is the only
        // caller who lands here — the SPA already probes
        // `POST /api/auth/opaque/login/lookup` and takes the OPAQUE
        // branch when an envelope exists. Admin password reset
        // atomically NULLs `opaque_migrated_at` (see
        // `opaque_pg_repository.rs::clear_registration`), so the
        // state is coherent — no `force_password_change`
        // carve-out is needed here.
        //
        // Checked AFTER password verify so an attacker without the
        // password learns nothing new about a user's OPAQUE status:
        // only a caller who supplied the right password gets the
        // distinguishing "use OPAQUE" signal, and that caller was
        // going to be redirected anyway.
        //
        // Fails OPEN on repo error — a transient DB blip must not
        // lock every migrated user out; the same login path will
        // succeed on the next attempt when the repo recovers, and
        // an operator reading the audit log sees the failure clearly.
        if let Some(opaque) = self.opaque_repo.as_ref() {
            match opaque.is_migrated(user.id()).await {
                Ok(true) => {
                    tracing::info!(
                        target: "audit",
                        event = "auth.login_rejected",
                        reason = "opaque_migrated_use_opaque",
                        user_id = %user.id(),
                        username = %user.display_for_audit(),
                        "🔐 legacy login refused: user is OPAQUE-migrated ('{}')",
                        user.display_for_audit(),
                    );
                    return Err(DomainError::new(
                        ErrorKind::AccessDenied,
                        "Auth",
                        "Password login refused: this account has migrated to OPAQUE",
                    ));
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        target: "audit",
                        event = "auth.opaque_migration_check_failed",
                        user_id = %user.id(),
                        error = %e,
                        "OPAQUE migration check failed — allowing legacy login as fallback"
                    );
                }
            }
        }

        // Gate: `OXICLOUD_REQUIRE_VERIFIED_EMAIL`. Checked AFTER password
        // validation so an attacker with only a username cannot probe
        // account verification state (the response shape is
        // `Invalid credentials` for bad passwords regardless of whether
        // the email is verified — a wrong-password observer learns
        // nothing).
        //
        // ADMIN EXEMPTION: admins are trusted by fiat and predate this
        // gate. Fresh admin accounts (admin_create_user /
        // setup_create_admin) are stamped verified at creation; the
        // exemption covers pre-existing admin accounts installed before
        // the flag shipped.
        //
        // The auto-send of a verification magic-link when this branch
        // fires is done at the handler layer (login handler triggers
        // `send_verification_link_authenticated`) rather than here —
        // the service returns the distinguished error and the handler
        // orchestrates the side effect. Keeps this method side-effect-
        // free on the audit path.
        // The account checks now live in `admit`, which every door runs.
        // The active check above stays where it is — it must fire after
        // the password verify for anti-enumeration, and before the
        // OPAQUE-migrated branch so a deactivated migrated user is told
        // "deactivated" rather than "use the OPAQUE endpoint". `admit`
        // re-reads it, which is a pure field read and costs nothing.
        let admitted = admit(user, self.require_verified_email, "password")?;

        // Mint the session — factored so the OPAQUE login handler
        // can reuse the exact same shape after a successful OPAQUE
        // handshake (Phase 1, `login/ke3`). Both paths converge here
        // so lifecycle + token + session-family semantics stay in
        // one place.
        self.mint_session_for_authenticated_user(
            admitted,
            dto.dpop_jkt,
            client_ip,
            user_agent,
            crate::domain::entities::session::SessionOrigin::Password,
        )
        .await
    }

    /// Emit a fresh session for a user who has ALREADY been
    /// authenticated by a mechanism the caller trusts (legacy
    /// password verify, OPAQUE KE3 success, magic-link redemption).
    ///
    /// This method does NOT verify any credential — the caller must
    /// have proven identity before invoking it. What it DOES do:
    ///
    ///   * Dispatch `on_user_login` lifecycle (so
    ///     `PersonalDriveLifecycleHook` can safety-net first-login
    ///     provisioning).
    ///   * Update `last_login_at` (in-memory; `create_session`
    ///     persists it as a side effect via its own transaction).
    ///   * Mint access + refresh tokens under a fresh token family.
    ///   * Persist the session row.
    ///   * Return the shared [`AuthResponseDto`] shape.
    ///
    /// Callers: `login()` (after password verify),
    /// `redeem_magic_link()` (after token redemption),
    /// `interfaces::api::handlers::opaque_auth_handler::login_ke3`
    /// (after OPAQUE handshake).
    pub async fn mint_session_for_authenticated_user(
        &self,
        admitted: AdmittedCaller,
        dpop_jkt: Option<String>,
        client_ip: Option<String>,
        user_agent: Option<String>,
        origin: crate::domain::entities::session::SessionOrigin,
    ) -> Result<AuthResponseDto, DomainError> {
        // Takes an `AdmittedCaller`, not a `User`: the account checks
        // cannot be skipped by a new door, because there is no way to
        // call this without having run them. OPAQUE `login/ke3` reached
        // here with a bare `User` and minted sessions for deactivated
        // accounts; that is now unrepresentable rather than unnoticed.
        // Read through the accessors rather than destructuring: the
        // fields are private so that `check_account_admission` stays the
        // only way to make one of these.
        let admitted_via = admitted.origin();
        // Success paths stay out of the audit channel (every login would
        // flood it); a debug line is enough to answer "which door minted
        // this session?" when tracing one.
        tracing::debug!(
            target: "oxicloud::authz",
            admitted_via,
            user_id = %admitted.user_id(),
            "minting session for an admitted caller",
        );
        // Lifecycle: dispatch login BEFORE register_login() so hooks
        // observing `last_login_at().is_none()` see "first ever login"
        // correctly. See tip #1 in user_lifecycle.rs.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_login(admitted.user()).await;
        }

        // Update last login (in-memory only — the DTO below carries it).
        // The full-row `update_user` this path used to issue was 100%
        // redundant: `create_session` stamps `last_login_at`/`updated_at`
        // in its own transaction right below, and nothing re-reads the row
        // in between. Dropping it removes one transaction + a 17-column
        // rewrite (incl. the up-to-512 KiB avatar) per password login
        // (benches/ROUND12.md §2, 4.45x).
        // Session FIRST, while the proof can still be borrowed; the user
        // is taken out of it afterwards for the parts that mutate.
        let refresh_token = self.token_service.generate_refresh_token();
        let mut session = Session::new(
            &admitted,
            refresh_token.clone(),
            client_ip,
            user_agent,
            self.token_service.refresh_token_expiry_days(),
            Uuid::new_v4(),
            origin,
        );
        let mut user = admitted.into_user();
        user.register_login();

        // Validate DPoP thumbprint FIRST — the same validated value
        // has to flow into both the JWT `cnf.jkt` claim (RFC 9449 §5)
        // and the session row's `dpop_jkt` column. Reject-before-mint
        // avoids issuing a token whose confirmation-key would be
        // rejected by the very next request's DPoP middleware.
        let validated_jkt = match dpop_jkt.as_deref() {
            Some(jkt) => Some(validate_dpop_jkt(jkt).map_err(|e| {
                tracing::info!(
                    target: "audit",
                    event = "auth.dpop_bind_rejected",
                    reason = "malformed_thumbprint",
                    user_id = %user.id(),
                    "🔐 DPoP bind rejected: {}", e,
                );
                DomainError::new(
                    ErrorKind::InvalidInput,
                    "Auth",
                    "dpop_jkt must be a 43-character base64url SHA-256 thumbprint (RFC 7638)",
                )
            })?),
            None => None,
        };

        // Construct the session FIRST so its id is available to the
        // token mint below — the `sid` claim lets the auth middleware
        // stamp per-session liveness with no DB round trip. Order
        // was reversed as part of the `last_seen_at` wiring
        // (`docs/plan/sessions.md`).
        //
        // Save session — new login starts a new token family. DPoP
        // binding is set at INSERT time and immutable thereafter (see
        // `docs/plan/dpop.md` — a mutable bind would let an attacker
        // downgrade a bound session by re-binding to their own key).

        // Generate tokens using the injected token service. The
        // access token carries the `cnf.jkt` binding when present,
        // so the DPoP middleware can enforce "bound → proof required"
        // straight from the already-validated JWT — no session-row
        // lookup on the hot path. `sid` correlates the token to the
        // session row constructed just above.
        let access_token = self.token_service.generate_access_token(
            &user,
            Some(session.id()),
            validated_jkt.as_deref(),
            None,
        )?;
        if let Some(jkt) = validated_jkt {
            // Success-path audit — records the bind so operators can
            // correlate a session_id in the panel with the exact moment
            // it acquired its DPoP thumbprint. Emitted BEFORE the move
            // (`with_dpop_jkt` consumes `jkt`) so the prefix is safe.
            // See `docs/plan/dpop.md` §Gate 10.
            let jkt_prefix: String = jkt.chars().take(8).collect();
            tracing::info!(
                target: "audit",
                event = "dpop.bound_at_login",
                session_id = %session.id(),
                user_id = %session.user_id(),
                origin = origin.as_str(),
                jkt_prefix = %jkt_prefix,
                "🔒 DPoP session bound at login"
            );
            session = session.with_dpop_jkt(jkt);
        }

        // Build the SelfUserDto BEFORE `session` moves into
        // `create_session` — the builder reads `session.dpop_jkt()`.
        let user_id = user.id();
        let user_dto = self.build_self_user_dto(user_id, &session).await?;
        self.session_storage.create_session(session).await?;

        // Authentication response
        let force_password_change = self.read_force_password_change(user_id).await;
        Ok(AuthResponseDto {
            user: user_dto,
            access_token,
            refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_service.refresh_token_expiry_secs(),
            force_password_change,
        })
    }

    /// Assemble a `SelfUserDto` for the given user + the session that
    /// mints them. Called by every `AuthResponseDto` path
    /// (login / refresh / OIDC / magic-link) so the wire shape stays
    /// consistent across login flavours and matches what `/api/auth/me`
    /// would return.
    ///
    /// Costs one wide SELECT (`get_user_with_derived_flags`) even when
    /// the caller already has a `User` in hand — acceptable because
    /// `/login`, `/refresh`, and the OIDC/magic-link callbacks are
    /// not hot inner loops. In exchange the composition stays uniform
    /// across all four callsites and OPAQUE / `is_online` flags land
    /// on the wire without a second lookup at each site.
    ///
    /// `is_dpop_bound` is derived from the session's own DPoP
    /// thumbprint — the session was just constructed, so this reads
    /// exactly the binding that will govern subsequent requests.
    async fn build_self_user_dto(
        &self,
        user_id: Uuid,
        session: &crate::domain::entities::session::Session,
    ) -> Result<SelfUserDto, DomainError> {
        // Session-context flavour — delegates to the shared builder
        // with the DPoP-bound flag derived from the session row's
        // thumbprint. See [`build_self_user_dto_for_id`] for the
        // handler-context flavour.
        self.build_self_user_dto_for_id(user_id, session.dpop_jkt().is_some())
            .await
    }

    /// Handler-context variant of [`build_self_user_dto`]. Called by
    /// every endpoint that returns a `SelfUserDto` from a REST handler
    /// (`GET /me`, `PATCH /me/profile`, `POST /upgrade-to-internal`)
    /// so the wire shape is byte-for-byte identical across them —
    /// avoids a "quiet lie" where a client PATCHes one shape and
    /// reads another on the very next `/me`.
    ///
    /// `is_dpop_bound` is passed in by the handler because the JWT
    /// `cnf.jkt` claim is where handler-scope code learns the caller's
    /// binding state (via `auth_user.dpop_jkt.is_some()`). Session-
    /// mint paths use [`build_self_user_dto`] and derive the flag from
    /// the freshly-created `Session` row instead.
    pub async fn build_self_user_dto_for_id(
        &self,
        user_id: Uuid,
        is_dpop_bound: bool,
    ) -> Result<SelfUserDto, DomainError> {
        let (user, flags) =
            UserStoragePort::get_user_with_derived_flags(&*self.user_storage, user_id).await?;
        // The IdP owns the avatar only when it actually sends one. A
        // federated account whose `picture` claim is absent has nothing
        // the IdP is asserting, so the user may set their own — and the
        // login sync no longer clears it (`sync_oidc_login_profile`).
        //
        // Keyed off the stored provenance, NOT off `image.is_none()`: once
        // such a user HAS set an avatar the image is present, and an
        // is-it-null test would then lock them out of changing it again.
        let can_edit_image = !user.is_oidc_user() || !flags.image_from_idp;
        // Mirrors the endpoint's own guards, in the same order. The
        // conjunction and the domain matcher both live in
        // `registration_policy`, which the register + upgrade handlers
        // also call — so the offer and the enforcement cannot disagree.
        let is_upgradable =
            crate::application::services::registration_policy::upgrade_offer_allowed(
                user.is_external(),
                user.is_oidc_user(),
                self.registration_open(),
                &self.registration_allowed_domains,
                user.email(),
            );
        let ui_preferences = user.ui_preferences().clone();
        let notify_on_share = user.notify_on_share();
        let force_password_change = self.read_force_password_change(user_id).await;
        let full = FullUserDto::build(user, flags);
        Ok(SelfUserDto::build(
            full,
            ui_preferences,
            notify_on_share,
            is_dpop_bound,
            force_password_change,
            can_edit_image,
            is_upgradable,
        ))
    }

    /// Read `force_password_change_at_next_login` for the given user,
    /// with fail-open semantics on repo error (returns `false` and
    /// logs a warn). Every callsite that builds an `AuthResponseDto`
    /// uses this — mint_session (legacy + OPAQUE), magic-link
    /// redemption, refresh, OIDC callback — so the flag surfaces
    /// consistently across all login shapes, and a DB blip doesn't
    /// spam every response with a spurious change-password prompt.
    async fn read_force_password_change(&self, user_id: Uuid) -> bool {
        self.user_storage
            .is_force_password_change(user_id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    target: "audit",
                    event = "auth.force_password_change_read_failed",
                    user_id = %user_id,
                    error = %e,
                    "force_password_change lookup failed; treating as false"
                );
                false
            })
    }

    /// Redeem a magic-link token and emit a fresh session in one shot.
    ///
    /// The flow:
    /// 1. Look up the token in the repo. Unknown token → `NotFound`.
    /// 2. Atomically transition `Pending → Used` via the repo's
    ///    `mark_used()` (single SQL UPDATE with `WHERE status='pending'`).
    ///    A second redemption attempt receives `Ok(false)` and is rejected
    ///    as `AccessDenied`.
    /// 3. Load the user, verify they're active.
    /// 4. Dispatch `on_user_login` (so PersonalDriveLifecycleHook can
    ///    safety-net any internal user whose first credential happens
    ///    to be a magic link — externals short-circuit by `is_external()`).
    /// 5. Register login + persist + issue session in the same pipeline
    ///    as password login.
    ///
    /// The returned `MagicLinkRedemption` carries the resource target so
    /// the handler can build the redirect URL.
    ///
    /// Returns `ServiceUnavailable` (mapped from `NotImplemented`) when
    /// the magic-link repo isn't wired — the handler maps that to HTTP 503.
    ///
    /// `incoming_challenge` is the value the handler read from the
    /// browser's `oxicloud_magic_request` cookie (or `None` if absent).
    /// `cross_browser_confirmed` is `true` when the user has clicked
    /// through the cross-browser confirmation page (PR 22).
    pub async fn redeem_magic_link(
        &self,
        token: &str,
        incoming_challenge: Option<&str>,
        cross_browser_confirmed: bool,
        client_ip: Option<String>,
        user_agent: Option<String>,
    ) -> Result<MagicLinkRedeemResult, DomainError> {
        let repo = self.magic_link_repo.as_ref().ok_or_else(|| {
            DomainError::new(
                ErrorKind::NotImplemented,
                "MagicLink",
                "magic-link feature is not configured on this server",
            )
        })?;

        // Defense-in-depth: if magic-link login was minted under an older
        // policy and the operator has since flipped OIDC on (or dropped
        // `MagicLink` from `OXICLOUD_AUTH_METHODS`), we must not honour
        // pre-existing login tokens. Invitation tokens (resource_kind =
        // File / Folder) are checked separately below — they represent
        // an admin-mediated invite, which is a distinct policy question
        // from "self-service login via email".
        //
        // We do the token lookup FIRST so we can classify by
        // `resource_kind()` before applying the gate — invitations
        // survive, plain logins do not.
        let mlt = repo.find_by_token(token).await?.ok_or_else(|| {
            // Audit: unknown / forged magic-link redemption. The first
            // 8 chars of the bogus token are logged so a recurring
            // probe pattern is recognisable without dumping the full
            // secret to the log stream.
            let token_preview: String = token.chars().take(8).collect();
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "unknown_token",
                token_prefix = %token_preview,
                "🔗 magic-link rejected: unknown token (prefix='{}…')",
                token_preview,
            );
            DomainError::new(
                ErrorKind::NotFound,
                "MagicLink",
                "unknown or invalid magic link",
            )
        })?;

        // Enforce the login-magic-link policy on stale tokens.
        // resource_kind = None means "plain login-via-email"; anything
        // else is an invite (which follows its own admin-mediated
        // trust chain). Refuse the login case if the current policy
        // forbids magic-link login.
        if mlt.resource_kind().is_none() && !self.is_magic_link_login_allowed() {
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "login_disabled_by_policy",
                token_id = %mlt.id(),
                user_id = %mlt.user_id(),
                "🔗 magic-link rejected: login-via-email disabled by policy (OIDC-master or allowlist)",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "MagicLink",
                "magic-link login is disabled",
            ));
        }

        // Friendly early-rejection messages. The atomic `mark_used`
        // below is the canonical single-use guard.
        if mlt.status() == MagicLinkStatus::Used {
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "already_used",
                token_id = %mlt.id(),
                user_id = %mlt.user_id(),
                "🔗 magic-link rejected: token already used for user {}",
                mlt.user_id(),
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "MagicLink",
                "this magic link has already been used",
            ));
        }
        if mlt.is_expired() {
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "expired",
                token_id = %mlt.id(),
                user_id = %mlt.user_id(),
                "🔗 magic-link rejected: token expired for user {}",
                mlt.user_id(),
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "MagicLink",
                "this magic link has expired",
            ));
        }

        // PR 22 — browser binding for login-via-email tokens. When the
        // token carries a `request_challenge`, compare it against the
        // cookie the handler extracted. Mismatch surfaces as a
        // cross-browser confirmation page (the handler renders the
        // HTML); the user clicks Continue and we re-enter with
        // `cross_browser_confirmed = true`. Invitation tokens have no
        // challenge — they bypass this check entirely (cross-device by
        // design). The token is NOT marked used on the prompt path —
        // it stays redeemable for the confirm round-trip.
        if let Some(expected) = mlt.request_challenge()
            && !cross_browser_confirmed
            && incoming_challenge != Some(expected)
        {
            tracing::info!(
                target: "audit",
                event = "magic_link.cross_browser_prompt",
                token_id = %mlt.id(),
                user_id = %mlt.user_id(),
                incoming_present = incoming_challenge.is_some(),
                "🔗 magic-link cross-browser: cookie absent or mismatched for user {}",
                mlt.user_id(),
            );
            return Ok(MagicLinkRedeemResult::NeedsCrossBrowserConfirm);
        }

        let consumed = repo.mark_used(mlt.id()).await?;
        if !consumed {
            // Either a concurrent redemption beat us, or the row was
            // marked expired by the sweeper between our find and update.
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "race_or_swept",
                token_id = %mlt.id(),
                user_id = %mlt.user_id(),
                "🔗 magic-link rejected: lost race to mark_used (user {})",
                mlt.user_id(),
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "MagicLink",
                "this magic link has already been used",
            ));
        }

        let mut user = self.user_storage.get_user_by_id(mlt.user_id()).await?;
        if !user.is_active() {
            tracing::info!(
                target: "audit",
                event = "magic_link.redemption_rejected",
                reason = "account_deactivated",
                token_id = %mlt.id(),
                user_id = %user.id(),
                username = %user.display_for_audit(),
                "🔗 magic-link rejected: account deactivated for '{}'",
                user.display_for_audit(),
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Account deactivated",
            ));
        }

        // Dispatch BEFORE register_login so hooks observing
        // `last_login_at().is_none()` see "first ever login" correctly.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_login(&user).await;
        }
        user.register_login();
        // PR 23: clicking the magic-link IS proof of email control —
        // stamp the verification (idempotent, preserves the first
        // timestamp). Applies to both invitation and login-via-email
        // tokens. Narrow single-column write: `last_login_at` is stamped
        // by `create_session` below, so the full-row `update_user` this
        // path used to issue only ever contributed the verification
        // timestamp (benches/ROUND12.md §3, 8.9x).
        user.mark_email_verified();
        self.user_storage.mark_email_verified(user.id()).await?;

        // Credentials matched (token redemption is the credential here)
        // — run the full account admission so a magic link minted before
        // deactivation can't be redeemed afterwards. See
        // `check_user_is_active` for why the check lives after the
        // credential path, not before.
        //
        // The email half is vacuous here, since redeeming a link IS
        // verification and `mark_email_verified` ran just above. It is
        // still the composed call rather than the single check, so a
        // rule added later cannot miss this door.
        // `admit` rather than `check_account_admission`: this door MINTS,
        // so it needs the proof that `Session::new` now demands.
        let admitted = admit(user, self.require_verified_email, "magic_link")?;
        let user = admitted.user();

        // Magic-link redemption is a GET redirect — no way to
        // thread `dpop_jkt` into a GET body. Session is minted
        // unbound; the SPA calls `POST /api/auth/dpop/bind`
        // post-redirect to bind it (see Gate 3). Token accordingly
        // ships without `cnf.jkt`. Session constructed first so
        // its id can feed the token's `sid` claim — see the login
        // path above for the rationale.
        let refresh_token = self.token_service.generate_refresh_token();
        let session = Session::new(
            &admitted,
            refresh_token.clone(),
            client_ip,
            user_agent,
            self.token_service.refresh_token_expiry_days(),
            Uuid::new_v4(),
            crate::domain::entities::session::SessionOrigin::MagicLink,
        );
        let access_token =
            self.token_service
                .generate_access_token(user, Some(session.id()), None, None)?;
        // Snapshot fields still needed for logging + DTO before
        // `session` and `user` are consumed by the storage call and
        // the DTO builder below.
        let user_id = user.id();
        let user_display = user.display_for_audit().to_string();
        let is_external = user.is_external();
        let user_dto = self.build_self_user_dto(user_id, &session).await?;
        self.session_storage.create_session(session).await?;

        tracing::info!(
            target: "audit",
            event = "magic_link.redeemed",
            user_id = %user_id,
            username = %user_display,
            is_external = is_external,
            resource_kind = ?mlt.resource_kind(),
            resource_id = ?mlt.resource_id(),
            cross_browser_confirmed = cross_browser_confirmed,
        );

        let force_password_change = self.read_force_password_change(user_id).await;
        let auth = AuthResponseDto {
            user: user_dto,
            access_token,
            refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_service.refresh_token_expiry_secs(),
            force_password_change,
        };

        Ok(MagicLinkRedeemResult::Allowed(Box::new(
            MagicLinkRedemption {
                auth,
                resource_kind: mlt.resource_kind(),
                resource_id: mlt.resource_id(),
                pending_flow: mlt.pending_flow().map(str::to_string),
            },
        )))
    }

    /// Verifies username/password credentials without creating a session.
    pub async fn verify_credentials(
        &self,
        username: &str,
        password: &str,
    ) -> Result<crate::application::dtos::user_dto::CurrentCaller, DomainError> {
        let user = self
            .user_storage
            .get_user_by_username(username)
            .await
            .map_err(|_| {
                DomainError::new(ErrorKind::AccessDenied, "Auth", "Invalid credentials")
            })?;

        let Some(hash) = user.password_hash() else {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Invalid credentials",
            ));
        };
        let is_valid = self.password_hasher.verify_password(password, hash).await?;

        if !is_valid {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Invalid credentials",
            ));
        }

        // Account admission, AFTER the password verify. It used to run
        // before, returning "Account deactivated" to a caller who had
        // proven nothing — which tells an unauthenticated prober that the
        // username exists and is deactivated. `check_user_is_active`
        // documents why that ordering is the weaker anti-enumeration
        // posture; this door is the one that had it.
        //
        // And via the composed call, because the NextCloud Login Flow v2
        // ends by handing the client an app password: a long-lived
        // credential, so it owes the same checks as a session mint.
        check_account_admission(&user, self.require_verified_email, "nextcloud_login_v2")?;

        Ok(crate::application::dtos::user_dto::CurrentCaller {
            // EVERY scope. This door verified a real PASSWORD, which is
            // the full credential — narrowing applies to credentials
            // DERIVED from it (app passwords, device tokens), never to
            // the password itself. A user who can type their password can
            // also mint an app password with any scope they like, so
            // capping here would restrict nothing and break the NC Login
            // Flow, which runs through this call.
            scopes: crate::application::ports::scope_ports::ScopeSet::full(),
            id: user.id(),
            // Straight off the entity this door already loaded and admitted.
            kind: if user.is_external() {
                crate::domain::entities::user::CallerKind::External
            } else {
                crate::domain::entities::user::CallerKind::Internal(user.role())
            },
            // This door mints an app password, not a JWT — no claims to
            // record.
            token: crate::domain::entities::presented_token::PresentedToken::default(),
            username: std::sync::Arc::from(user.username().unwrap_or("")),
            email: std::sync::Arc::from(user.email()),
            // The one caller is the NextCloud Login Flow v2
            // (`nextcloud/login_v2_handler.rs`), whose clients hold an
            // app password and are exempt from DPoP; the middleware
            // never reads a `CurrentCaller` populated here. Leaving None
            // is safe.
            dpop_jkt: None,
        })
    }

    /// The DPoP binding of the session this refresh token belongs to, for
    /// the gate on `POST /api/auth/refresh`
    /// (`middleware::dpop::require_dpop_on_refresh_layer`).
    ///
    /// `Ok(None)` for an unknown token as well as for an unbound session:
    /// the gate only ever ADDS a proof-of-possession requirement, and what
    /// an unknown refresh token means is the handler's call, not the
    /// middleware's. Reading the row twice (here and again in
    /// [`Self::refresh_token`]) is deliberate — both hit the unique index on
    /// `refresh_token`, and refresh runs about once an hour per session, so
    /// the second lookup buys a clean layer boundary very cheaply.
    pub async fn refresh_session_binding(
        &self,
        refresh_token: &str,
    ) -> Result<Option<String>, DomainError> {
        match self
            .session_storage
            .get_session_by_refresh_token(refresh_token)
            .await
        {
            Ok(session) => Ok(session.dpop_jkt().map(str::to_owned)),
            Err(_) => Ok(None),
        }
    }

    /// Is this replay of a revoked refresh token a LOST ROTATION RESPONSE
    /// rather than a stolen token? If so, re-deliver the response that was
    /// lost; otherwise `None` and the caller treats it as theft.
    ///
    /// The shape being recognised: `rotate_session` revoked `parent` and
    /// inserted a child in one transaction, the child's tokens went out in a
    /// response the client never applied (navigation, tab close, dropped
    /// connection, or a second tab racing the same rotation), and the client
    /// retried with the only token it has — the parent.
    ///
    /// Four conditions, and every other way a session gets revoked fails at
    /// least one of them:
    ///
    /// * **a successor exists** — logout, admin revoke and
    ///   `revoke_all_user_sessions` revoke WITHOUT inserting, so there is no
    ///   child and no grace;
    /// * **the successor is alive** — a real theft already ran
    ///   `revoke_session_family`, which revoked the child too;
    /// * **the successor has never served a request** (`last_seen_at` still
    ///   at `created_at`) — if the client used the child, it demonstrably
    ///   received it, so a replay of the parent is not a lost response. This
    ///   is what makes the window close on client PROGRESS rather than on a
    ///   clock. Note `last_seen_at` lands in ≤30s batches
    ///   (`LastSeenTracker`), so a child used seconds ago can still read as
    ///   unused — in that window this degrades to the clock cap below, which
    ///   is why the cap exists;
    /// * **within the cap** — `refresh_token_grace_secs` since the child was
    ///   created. Bounds the client that receives a child and then goes
    ///   quiet: without it a user who walked away would leave a replayable
    ///   parent for the remaining week of the refresh TTL.
    ///
    /// A rotation that is itself superseded (the client rotated again) fails
    /// the second condition, because that later rotation revoked the child.
    ///
    /// No row is written: the child's existing refresh token is re-sent with
    /// a freshly minted access token for the child session. A thief who
    /// replays the parent inside the window therefore receives exactly the
    /// token the legitimate client holds — so the next rotation by either
    /// side revokes it, and the other's replay trips detection as before.
    async fn try_grace_replay(
        &self,
        parent: &Session,
    ) -> Result<Option<AuthResponseDto>, DomainError> {
        let grace_secs = self.refresh_token_grace_secs;
        if grace_secs == 0 {
            return Ok(None);
        }

        let Some(child) = self
            .session_storage
            .find_family_successor(parent.family_id(), parent.created_at())
            .await?
        else {
            return Ok(None);
        };

        if child.is_revoked() || child.is_expired() {
            return Ok(None);
        }
        // "Never used" has two halves. The COLUMN trails real activity by up
        // to one `LastSeenTracker` flush, so a child used a second ago still
        // reads as untouched there; the tracker's unflushed set is the other
        // half. Strictly greater on the column because `last_seen_at` starts
        // AT `created_at` for a fresh row, so equality is "never seen".
        //
        // That invariant only holds because `create_session` / `rotate_session`
        // BIND `last_seen_at` — the column's `DEFAULT NOW()` is the DB clock
        // while `created_at` is the app clock, and the first version of this
        // check compared the two: every fresh row read as already-used and the
        // grace never fired once (caught by `auth_refresh_grace.hurl`).
        // Sessions created before that fix carry a DB-clock stamp and are
        // simply never graced — conservative, and self-correcting after one
        // rotation.
        let used = child.last_seen_at() > child.created_at()
            || self
                .last_seen_tracker
                .get()
                .is_some_and(|t| t.seen_since_flush(child.id()));
        if used {
            return Ok(None);
        }
        if chrono::Utc::now() - child.created_at() > chrono::Duration::seconds(grace_secs) {
            return Ok(None);
        }

        // The user has to pass the same gates a normal refresh applies —
        // a deactivated account must not be re-admitted by a graced
        // replay. Via the SAME call `refresh_token` makes, not a copy of
        // its checks: this arm used to hand-roll `is_active` under that
        // very comment, and so verified one of the two gates it claimed
        // to mirror.
        let user = self.user_storage.get_user_by_id(parent.user_id()).await?;
        check_account_admission(&user, self.require_verified_email, "refresh_grace")?;

        let access_token = self.token_service.generate_access_token(
            &user,
            Some(child.id()),
            child.dpop_jkt(),
            None,
        )?;
        let user_dto = self.build_self_user_dto(user.id(), &child).await?;
        let force_password_change = self.read_force_password_change(user.id()).await;

        tracing::info!(
            target: "audit",
            event = "auth.refresh_graced",
            reason = "successor_unused",
            user_id = %user.id(),
            family_id = %parent.family_id(),
            parent_session_id = %parent.id(),
            session_id = %child.id(),
            grace_secs,
            "👮🏻‍♂️ re-delivered a rotation whose response was lost instead of \
             treating the replay as theft",
        );

        Ok(Some(AuthResponseDto {
            user: user_dto,
            access_token,
            refresh_token: child.refresh_token().to_string(),
            token_type: "Bearer".to_string(),
            expires_in: self.token_service.refresh_token_expiry_secs(),
            force_password_change,
        }))
    }

    /// `_client_ip` is accepted and deliberately not stored. A rotated
    /// session INHERITS `created_ip` from its parent, so that column keeps
    /// meaning "where this session family was authorised" rather than
    /// drifting to "where it last refreshed" — see the `Session::new` call
    /// below. The refresh request's own address is not lost: the ordinary
    /// per-request stamp records it as `last_seen_ip`, which is exactly what it
    /// is.
    ///
    /// The parameter stays in the signature because callers have it and a
    /// future use (rate limiting, geo-anomaly alerting) wants it here
    /// rather than threaded in again.
    pub async fn refresh_token(
        &self,
        dto: RefreshTokenDto,
        _client_ip: Option<String>,
        user_agent: Option<String>,
    ) -> Result<AuthResponseDto, DomainError> {
        // Get valid session
        let session = self
            .session_storage
            .get_session_by_refresh_token(&dto.refresh_token)
            .await?;

        // Reuse detection: a revoked token being replayed indicates the token was
        // stolen after rotation. Invalidate the entire family to protect all devices.
        //
        // …unless the replay is the one benign shape that produces it: a
        // rotation whose RESPONSE never reached the client, so the client
        // still holds the parent and has never seen the child. See
        // `try_grace_replay` and `docs/plan/refresh-token-grace.md`.
        if session.is_revoked() {
            if let Some(graced) = self.try_grace_replay(&session).await? {
                return Ok(graced);
            }
            tracing::warn!(
                user_id = %session.user_id(),
                family_id = %session.family_id(),
                "Refresh token reuse detected — revoking entire token family"
            );
            self.session_storage
                .revoke_session_family(session.family_id())
                .await?;
            // Lifecycle: TokenReused logout — fired once per logical
            // revoke-family call. PR 4 may refine to per-session firing.
            if let Some(lc) = &self.user_lifecycle
                && let Ok(user) = self.user_storage.get_user_by_id(session.user_id()).await
            {
                lc.dispatch_logout(user, LogoutReason::TokenReused);
            }
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Session expired or invalid",
            ));
        }

        if session.is_expired() {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Session expired or invalid",
            ));
        }

        // Get user
        let user = self.user_storage.get_user_by_id(session.user_id()).await?;

        // Re-run the account checks. A refresh is a re-admission, not a
        // formality: this used to check `is_active` inline — with a
        // hand-rolled error, no audit line, and no email check — so a
        // session established before `OXICLOUD_REQUIRE_VERIFIED_EMAIL`
        // was turned on could refresh indefinitely and outlive the
        // requirement. Both kinds render 403, so the wire shape is
        // unchanged; what is new is the audit line and the email half.
        // `admit` rather than `check_account_admission`: a refresh MINTS a
        // new session row, so it needs the proof `Session::new` demands.
        // A refresh is a re-admission, not a formality.
        let admitted = admit(user, self.require_verified_email, "refresh")?;
        let user = admitted.user();

        // Rotate the session first so the new row's id is available
        // to the token mint below — the `sid` claim tracks the
        // freshly-inserted row, not the revoked parent. Order
        // reversed as part of the `last_seen_at` wiring
        // (`docs/plan/sessions.md`).
        //
        // New session inherits the family_id so reuse of any ancestor triggers
        // full-family revocation. Revoking the old session and inserting the
        // new one happen in ONE transaction (`rotate_session`) — this path
        // used to pay two BEGIN/COMMIT pairs per refresh, and DAV clients
        // rotate constantly (benches/ROUND12.md §4).
        //
        // The DPoP binding travels with the family: if the parent session
        // was bound to a browser-held keypair, the refreshed session MUST
        // be bound to the same one (see `docs/plan/dpop.md` Gate 7). Same
        // browser → same key → same jkt. Skipping this would let a
        // refresh silently downgrade the session to unbound, and every
        // subsequent request would fail DPoP verification once required
        // mode enforces per-session binding.
        let new_refresh_token = self.token_service.generate_refresh_token();
        let mut new_session = Session::new(
            &admitted,
            new_refresh_token.clone(),
            // `created_ip` is INHERITED, not re-captured from this refresh
            // — the same reasoning the `origin` argument below gives, and
            // for a sharper reason.
            //
            // Re-capturing would make the column mean "IP at the last
            // rotation", which for a client refreshing hourly is a moving
            // value, and it would destroy the pair's whole purpose: a
            // mismatch between `created_ip` and `last_seen_ip` is the
            // stolen-credential signal, and a thief who refreshes once
            // would overwrite the honest value with their own. Inheriting
            // keeps "where this session family was authorised" stable for
            // the family's life, which is the question an operator reading
            // the device list is actually asking.
            //
            // `client_ip` of the refresh request is not discarded: it is
            // observed as `last_seen_ip` by the ordinary per-request stamp.
            session.created_ip().map(str::to_owned),
            user_agent,
            self.token_service.refresh_token_expiry_days(),
            session.family_id(),
            // A rotation doesn't change how the user first authenticated,
            // so origin is inherited from the parent row. Also keeps the
            // admin panel's origin column stable across the natural
            // refresh cycle apiFetch triggers on every 401.
            session.origin(),
        );
        if let Some(jkt) = session.dpop_jkt() {
            new_session = new_session.with_dpop_jkt(jkt.to_string());
        }
        // Carry over the OIDC provenance so RP-initiated logout still
        // works after a refresh. Without this, an OIDC session rotates
        // into a row with `oidc_id_token = NULL` on the very first
        // refresh (which apiFetch triggers transparently on any 401),
        // and the `/api/auth/logout` handler then has no `id_token_hint`
        // to build the IdP's `end_session_endpoint` URL — user gets a
        // local-only logout and stays signed in on the IdP.
        // `oidc_sid` follows the same rule so Back-Channel Logout can
        // still target this device via the IdP's sid claim after refresh.
        if let Some(id_token) = session.oidc_id_token() {
            new_session = new_session.with_oidc_id_token(id_token.to_string());
        }
        if let Some(sid) = session.oidc_sid() {
            new_session = new_session.with_oidc_sid(sid.to_string());
        }

        // Mint the access token AFTER the new session is fully
        // configured — the `sid` claim points at the new row's id,
        // and `cnf.jkt` inherits from the parent so DPoP proof
        // enforcement (Gate 9) still holds across the rotation.
        let access_token = self.token_service.generate_access_token(
            user,
            Some(new_session.id()),
            session.dpop_jkt(),
            None,
        )?;

        // Build the SelfUserDto before `new_session` is consumed by
        // the rotate call — the builder reads `session.dpop_jkt()`
        // to compute `is_dpop_bound`.
        let user_id = user.id();
        let user_dto = self.build_self_user_dto(user_id, &new_session).await?;

        self.session_storage
            .rotate_session(session.id(), new_session)
            .await?;

        // Refresh re-reads the flag so an admin flip mid-session
        // surfaces on the next refresh even if it wasn't set at
        // initial login. The SPA's post-refresh flow (silent, on
        // its own timer) can then route the user to change-password
        // without waiting for an explicit re-login.
        let force_password_change = self.read_force_password_change(user_id).await;
        Ok(AuthResponseDto {
            user: user_dto,
            access_token,
            refresh_token: new_refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_service.refresh_token_expiry_secs(),
            force_password_change,
        })
    }

    /// Revoke the caller's session and, when the session was minted through
    /// OIDC, build the RP-initiated logout URL so the browser can also end
    /// the IdP's SSO session (fixes shared-computer scenario where local
    /// logout alone would let the next `/login` visit silently re-auth
    /// through a still-valid IdP cookie).
    ///
    /// Returns `Ok(None)` for:
    /// - non-OIDC sessions (password / magic-link) — nothing to propagate;
    /// - OIDC sessions where the IdP's discovery doesn't advertise an
    ///   `end_session_endpoint` — no way to propagate. Callers should still
    ///   clear local cookies; the IdP session will time out on its own.
    ///
    /// `post_logout_redirect_uri` MUST be registered on the OIDC client
    /// (Keycloak: "Valid post logout redirect URIs"), else the IdP refuses
    /// the redirect back and the user is left on the IdP error page.
    pub async fn logout(
        &self,
        user_id: Uuid,
        refresh_token: &str,
        post_logout_redirect_uri: &str,
    ) -> Result<Option<String>, DomainError> {
        // Get session
        let session = match self
            .session_storage
            .get_session_by_refresh_token(refresh_token)
            .await
        {
            Ok(s) => s,
            // If the session doesn't exist, we consider the logout successful
            Err(_) => return Ok(None),
        };

        // Verify that the session belongs to the user
        if session.user_id() != user_id {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "The session does not belong to the user",
            ));
        }

        // Capture the id_token BEFORE revocation so we can build the
        // RP-initiated logout URL. Revocation only flips a boolean, so the
        // row (and its oidc_id_token column) survives — this order is
        // defensive against a future change that hard-deletes on revoke.
        let id_token_hint = session.oidc_id_token().map(str::to_string);

        // Revoke session
        let logged_out_user = session.user_id();
        self.session_storage.revoke_session(session.id()).await?;
        // …and drop the cached flags, so the revoked `sid` is in the set
        // on the very next request rather than within the TTL.
        self.invalidate_user_flags(logged_out_user).await;

        // Lifecycle: notify hooks. One extra DB roundtrip per logout
        // (user load) is acceptable — logout is rare. Failure to load
        // the user is non-fatal: we already revoked the session.
        if let Some(lc) = &self.user_lifecycle
            && let Ok(user) = self.user_storage.get_user_by_id(user_id).await
        {
            lc.dispatch_logout(user, LogoutReason::UserInitiated);
        }

        // If this was an OIDC session AND the IdP advertises an
        // end_session_endpoint, build the RP-initiated logout URL.
        // Otherwise return None — the caller clears local state either way.
        let Some(id_token) = id_token_hint else {
            return Ok(None);
        };
        let oidc = { self.oidc.read().unwrap().service.clone() };
        let Some(oidc) = oidc else {
            return Ok(None);
        };
        oidc.build_end_session_url(&id_token, post_logout_redirect_uri)
            .await
    }

    /// OIDC Back-Channel Logout 1.0 entry point.
    ///
    /// Called by the public BCL handler with an unvalidated logout_token
    /// (as delivered by the IdP over server-to-server HTTP). This method
    /// owns the full flow:
    ///
    ///   1. Validate the token (signature + spec-mandated claims).
    ///   2. Reject replays via the `jti` seen-cache (best-effort — tokens
    ///      without a jti are impossible to dedupe cheaply, so the revoke
    ///      path stays idempotent as a safety net).
    ///   3. Prefer `sid` (per-device revocation) over `sub` (all-device)
    ///      when both are present — matches the intent of the IdP that
    ///      chose to include `sid`.
    ///   4. Dispatch per-user lifecycle hooks so downstream systems
    ///      (websocket subscriptions, etc.) can react.
    ///
    /// Returns the count of session rows actually flipped from
    /// `revoked=false` to `revoked=true` — 0 is a fine outcome (already
    /// logged out or unknown user; both are indistinguishable from the
    /// IdP's viewpoint and both mean "OxiCloud has no live session for
    /// that identity").
    pub async fn backchannel_logout(&self, logout_token: &str) -> Result<u64, DomainError> {
        let oidc = {
            let state = self.oidc.read().unwrap();
            state.service.clone().ok_or_else(|| {
                DomainError::new(
                    ErrorKind::InternalError,
                    "OIDC",
                    "OIDC service not configured — cannot process backchannel logout",
                )
            })?
        };

        let claims = oidc.validate_logout_token(logout_token).await?;

        // Replay guard. Insertion-first-then-check: `get()` + `insert()`
        // is racy across concurrent BCL calls with the same jti (both
        // could observe absent, both would run the revocation), but the
        // revocation is idempotent so at worst we double-audit. If it
        // matters more we can move to `entry().or_insert()` semantics.
        if let Some(jti) = claims.jti.as_ref() {
            if self.backchannel_logout_jti_seen.get(jti).is_some() {
                tracing::info!(
                    target: "audit",
                    event = "oidc.backchannel_logout_replayed",
                    jti = %jti,
                    "👮🏻‍♂️ OIDC backchannel-logout token replayed — ignored"
                );
                return Ok(0);
            }
            self.backchannel_logout_jti_seen.insert(jti.clone(), ());
        }

        // Resolve which sessions to revoke.
        let affected_user_ids: Vec<Uuid> = if let Some(sid) = claims.sid.as_ref() {
            self.session_storage
                .revoke_sessions_by_oidc_sid(sid)
                .await?
        } else if let Some(sub) = claims.sub.as_ref() {
            // Pass claims.iss (the id_token's real issuer URL from the
            // logout_token), NOT the OIDC service's provider_name
            // display label. Post Phase B of the federation-identity
            // rename, `auth.users.federation_issuer` stores the iss
            // URL — matching on the display label misses every row.
            self.session_storage
                .revoke_user_sessions_by_federation_subject(&claims.iss, sub)
                .await?
                .into_iter()
                .collect()
        } else {
            // Validator already enforced sub-or-sid presence; being here
            // means the validator has drifted. Fail loud.
            return Err(DomainError::new(
                ErrorKind::InternalError,
                "OIDC",
                "backchannel_logout: validator returned claims without sub or sid",
            ));
        };

        // Deduped because sid-based revocation could theoretically match
        // multiple sessions for the same user if the IdP re-issued sids.
        //
        // Hoisted OUT of the `user_lifecycle` branch below, and it must
        // stay out: the cache drop that follows is what makes the IdP's
        // revocation take effect, and nesting it under an optional hook
        // dispatcher would silently condition a security outcome on
        // whether a deployment configured lifecycle hooks.
        let unique: std::collections::HashSet<Uuid> = affected_user_ids.iter().copied().collect();

        // The revocation stamped `revoked_at`, so the affected sessions are
        // in the bounded revoked-sid set and their already-issued access
        // tokens stop working — but only once a request reads the set.
        // Without this drop that happens on the `user_flags_cache` TTL, so
        // the IdP would say "this session is over" and we would keep
        // honouring it for up to 30 s. Same posture as `change_password`,
        // which drops the cache for exactly this reason.
        //
        // NOT a revocation cutoff. The cutoff is one user-wide `iat`
        // watermark, so it cannot express "the one session the IdP named"
        // — and in the `sid` branch that is precisely the scope. The
        // per-session set covers both branches, which is why neither needs
        // one.
        for uid in &unique {
            self.invalidate_user_flags(*uid).await;
        }

        // Dispatch lifecycle hooks per unique affected user. Best-effort;
        // hook failures don't undo the revocation (which already committed).
        if let Some(lc) = &self.user_lifecycle {
            for uid in unique {
                if let Ok(user) = self.user_storage.get_user_by_id(uid).await {
                    lc.dispatch_logout(user, LogoutReason::IdpNotification);
                }
            }
        }

        Ok(affected_user_ids.len() as u64)
    }

    pub async fn logout_all(&self, user_id: Uuid) -> Result<u64, DomainError> {
        // Revoke all user sessions
        let revoked_count = self
            .session_storage
            .revoke_all_user_sessions(user_id)
            .await?;

        // …and stop the access tokens those sessions already handed out.
        // Without this, "sign out everywhere" only stopped RENEWAL: the
        // revoked row holds the refresh token, while every access token
        // minted from it stayed valid for the rest of its hour.
        self.stamp_revocation_cutoff(user_id).await;

        Ok(revoked_count)
    }

    /// Stamp the revocation cutoff and drop the cached flags so it is
    /// observed on the next request rather than within the cache TTL.
    ///
    /// Only for revoke-ALL. The cutoff is a single `iat` watermark, so it
    /// cannot express "every session except this one" — see
    /// `change_password`, which keeps the caller's session alive on
    /// purpose.
    ///
    /// Failure is logged, not propagated: the sessions are already
    /// revoked, so the caller's operation succeeded and the remaining
    /// exposure is bounded by the access-token TTL. Returning an error
    /// here would tell the user their logout failed when most of it
    /// landed.
    /// Drop a user's cached flags so a just-written revocation is seen on
    /// their next request instead of within the 30 s TTL.
    ///
    /// Needed by the PER-SESSION paths, which write only
    /// `auth.sessions.revoked_at` and so have no cutoff to stamp. Without
    /// it, `DELETE /api/admin/sessions/{id}` would still take effect, but
    /// up to half a minute later — and an operator revoking a session is
    /// usually responding to something.
    async fn invalidate_user_flags(&self, user_id: Uuid) {
        self.user_flags_cache.invalidate(&user_id).await;
    }

    async fn stamp_revocation_cutoff(&self, user_id: Uuid) {
        if let Err(e) = self.user_storage.set_sessions_valid_from_now(user_id).await {
            tracing::error!(
                target: "audit",
                event = "auth.revocation_cutoff_failed",
                reason = "write_failed",
                user_id = %user_id,
                error = %e,
                "👮🏻‍♂️ sessions revoked but the cutoff was not stamped — access tokens stay valid until they expire",
            );
            return;
        }
        self.user_flags_cache.invalidate(&user_id).await;
    }

    /// External → internal account upgrade.
    ///
    /// Contract:
    ///   * Caller must be authenticated as the user being upgraded.
    ///     Session-elevation is not required — being logged in as
    ///     yourself IS the proof of intent.
    ///   * User must be `is_external = true` — else the entity refuses
    ///     with `UserError::AlreadyInternal`, surfaced as `error_type =
    ///     "AlreadyInternal"` (409).
    ///   * OIDC-linked users are refused (the IdP owns their identity).
    ///   * If `dto.password` is `None`, the deployment MUST have magic-
    ///     link login enabled — otherwise the upgraded user would have
    ///     no login path. Refused with `error_type = "PasswordRequired"`
    ///     (400) in that case.
    ///   * Domain-allowlist check lives at the HANDLER layer, mirroring
    ///     the register handler — the service doesn't hold that config.
    ///
    /// On success:
    ///   * User's `is_external` flipped to `false`.
    ///   * `password_hash` set from the provided password (Argon2id) or
    ///     left as-is (magic-link-only upgrade).
    ///   * `storage_quota_bytes` set to the default user quota (capped
    ///     by disk).
    ///   * `PersonalDriveLifecycleHook::on_upgraded_to_internal` runs and
    ///     provisions the home drive + root folder + owner grant via the
    ///     atomic CTE. Failure at this step is logged but the row update
    ///     stands — the next login's `on_user_login` safety-net retries
    ///     provisioning.
    ///   * `user_flags_cache` invalidated eagerly so per-request guards
    ///     (WebDAV / CalDAV / CardDAV) observe the new `is_external`
    ///     within cache-round-trip time, not the 30-second TTL.
    ///   * Audit log emits `event="user.upgraded_to_internal"` via the
    ///     `AuditLifecycleHook` on the dispatched event.
    pub async fn upgrade_to_internal(
        &self,
        caller_id: Uuid,
        dto: UpgradeToInternalDto,
    ) -> Result<PublicUserDto, DomainError> {
        let mut user = self.user_storage.get_user_by_id(caller_id).await?;

        // Precondition: caller is currently external. Fast-path 409 so
        // the audit log carries a clear reason before the entity's own
        // guard fires.
        if !user.is_external() {
            tracing::info!(
                target: "audit",
                event = "user.upgrade_rejected",
                reason = "already_internal",
                user_id = %user.id(),
                username = %user.display_for_audit(),
                "👮🏻‍♂️ upgrade refused: user is already internal",
            );
            return Err(DomainError::new(
                ErrorKind::Conflict,
                "User",
                "Account is already internal",
            ));
        }

        // OIDC-linked: never. The IdP owns identity and role.
        if user.is_oidc_user() {
            tracing::info!(
                target: "audit",
                event = "user.upgrade_rejected",
                reason = "oidc_user",
                user_id = %user.id(),
                "👮🏻‍♂️ upgrade refused: OIDC-linked user is managed by the IdP",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                "SSO/OIDC accounts are managed by your identity provider",
            ));
        }

        // Password policy composite:
        //   * Provided → validate + hash.
        //   * Omitted   → only accepted when magic-link login is on
        //     for this deployment (otherwise no login path post-upgrade).
        let password_hash = match dto.password.as_deref() {
            Some(pw) if !pw.is_empty() => {
                self.require_password_length(pw)?;
                Some(self.password_hasher.hash_password(pw).await?)
            }
            _ => {
                if !self.is_magic_link_login_allowed() {
                    tracing::info!(
                        target: "audit",
                        event = "user.upgrade_rejected",
                        reason = "password_required",
                        user_id = %user.id(),
                        "👮🏻‍♂️ upgrade refused: password omitted but magic-link login is not available on this deployment",
                    );
                    return Err(DomainError::new(
                        ErrorKind::InvalidInput,
                        "User",
                        "Password is required — magic-link login is not enabled on this deployment",
                    ));
                }
                None
            }
        };

        // Quota policy: same as a fresh regular-user signup.
        let quota = self.capped_quota(&UserRole::User);

        user.promote_to_internal(password_hash, quota)
            .map_err(|e| {
                // The entity refuses `AlreadyInternal` here belt-and-braces
                // against a race with a concurrent upgrade; the pre-check
                // above already covers the intended path.
                DomainError::new(
                    ErrorKind::Conflict,
                    "User",
                    format!("Upgrade refused: {}", e),
                )
            })?;

        let updated = self.user_storage.update_user(user).await?;

        // Invalidate the flags cache so subsequent per-request guards
        // observe the new `is_external=false` without waiting for the
        // 30-second TTL. Same pattern as `change_user_role`.
        self.user_flags_cache.invalidate(&caller_id).await;

        // Dispatch — home-drive provisioning happens here. Log-and-
        // continue: a provisioning failure leaves the row updated and
        // the next login's safety-net (`on_user_login`) retries.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_upgraded_to_internal(&updated).await;
        }

        Ok(PublicUserDto::new(updated, false))
    }

    /// Admin-driven external → internal promotion.
    ///
    /// Same wire outcome as [`Self::upgrade_to_internal`] but the actor
    /// is an operator, not the target user. The target's password stays
    /// as it was (usually `None` — magic-link-only accounts) so the
    /// deployment MUST have magic-link login enabled, otherwise the
    /// promoted user has no login path at all.
    ///
    /// Refuses:
    /// - Target is already internal → 409 `AlreadyInternal`.
    /// - Target is OIDC-linked → 403 (IdP owns identity).
    /// - Magic-link login disabled deployment-wide → 400 with a hint.
    ///
    /// On success:
    /// - `is_external → false`, `storage_quota_bytes → capped default`.
    /// - Home-drive provisioning fires via
    ///   `PersonalDriveLifecycleHook::on_upgraded_to_internal` — same
    ///   hook the self-upgrade path uses.
    /// - `user_flags_cache` invalidated on the target so per-request
    ///   guards observe the new flag within one cache round-trip.
    /// - Audit line `event = "user.promoted_to_internal_by_admin"`
    ///   with `by = <admin_id>`, `target_id = <user_id>`.
    pub async fn admin_promote_external_to_internal(
        &self,
        admin_id: Uuid,
        target_id: Uuid,
    ) -> Result<PublicUserDto, DomainError> {
        self.require_can_modify(admin_id, target_id).await?;

        let mut user = self.user_storage.get_user_by_id(target_id).await?;

        if !user.is_external() {
            tracing::info!(
                target: "audit",
                event = "user.promote_rejected",
                reason = "already_internal",
                by = %admin_id,
                target_id = %target_id,
                "👮🏻‍♂️ admin-promote refused: target user is already internal",
            );
            return Err(DomainError::new(
                ErrorKind::Conflict,
                "User",
                "Account is already internal",
            ));
        }

        if user.is_oidc_user() {
            tracing::info!(
                target: "audit",
                event = "user.promote_rejected",
                reason = "oidc_user",
                by = %admin_id,
                target_id = %target_id,
                "👮🏻‍♂️ admin-promote refused: OIDC-linked user is managed by the IdP",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                "SSO/OIDC accounts are managed by your identity provider",
            ));
        }

        // Admin can't set a password on the target's behalf, so the
        // upgraded account MUST have magic-link login available on the
        // deployment — otherwise no login path exists post-promotion.
        if !self.is_magic_link_login_allowed() {
            tracing::info!(
                target: "audit",
                event = "user.promote_rejected",
                reason = "no_login_path",
                by = %admin_id,
                target_id = %target_id,
                "👮🏻‍♂️ admin-promote refused: magic-link login disabled and admin can't set the target's password",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "Cannot promote: magic-link login is disabled on this deployment, so the user would have no login path.",
            ));
        }

        let quota = self.capped_quota(&UserRole::User);

        user.promote_to_internal(None, quota).map_err(|e| {
            DomainError::new(
                ErrorKind::Conflict,
                "User",
                format!("Promote refused: {}", e),
            )
        })?;

        let updated = self.user_storage.update_user(user).await?;

        // Invalidate the target's flags cache — same reason as the
        // self-upgrade path.
        self.user_flags_cache.invalidate(&target_id).await;

        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_upgraded_to_internal(&updated).await;
        }

        tracing::info!(
            target: "audit",
            event = "user.promoted_to_internal_by_admin",
            by = %admin_id,
            target_id = %target_id,
            "👮🏻‍♂️ external user promoted to internal by admin",
        );

        Ok(PublicUserDto::new(updated, false))
    }

    /// `keep_session_id` — when `Some`, revoke every OTHER session for
    /// this user but leave the identified one alive. Classic
    /// "password change" pattern: log the user out from other devices
    /// but keep the current one authenticated so the SPA can complete
    /// follow-up work (OPAQUE envelope re-registration) without
    /// racing a session-death 401. When `None`, revokes all sessions
    /// (preserves the original behaviour for callers without session
    /// context).
    ///
    /// Handler-layer callers should extract the current session_id
    /// from the request's refresh-token cookie and pass it in; other
    /// callers (CLI, tests, admin flows that don't have a specific
    /// current session) leave it `None`.
    pub async fn change_password(
        &self,
        user_id: Uuid,
        dto: ChangePasswordDto,
        keep_session_id: Option<Uuid>,
    ) -> Result<(), DomainError> {
        // Get user
        let mut user = self.user_storage.get_user_by_id(user_id).await?;

        // Two structural refusals. Order chosen so the more-specific
        // "your credential is IdP-managed" wins for pure-OIDC users
        // (which is the case the message text addresses); the
        // deployment-wide "password auth is off" wins for everyone
        // else on an SSO-only deployment.
        //
        //   1. Pure-OIDC user (SSO-linked AND no local password).
        //      Hybrid accounts with an OIDC linkage BUT also a
        //      `password_hash` on file are a legitimate posture on
        //      deployments that offer SSO alongside password auth —
        //      they can and must be able to rotate the local
        //      credential from this endpoint.
        //
        //   2. Deployment has password auth disabled globally
        //      (`OXICLOUD_AUTH_METHODS` missing `password`, or the
        //      legacy `OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN` alias).
        //      Even a user who still has `password_hash` from before
        //      the operator flipped this shouldn't be updating that
        //      hash — they can't USE it to log in, and leaving a
        //      write path exposed keeps a live credential the
        //      operator likely wanted retired.
        if user.is_oidc_user() && !user.has_password() {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Password changes are not available for SSO/OIDC accounts. Your password is managed by your identity provider.",
            ));
        }
        if !self.is_password_login_allowed() {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Password login is disabled on this deployment; password change is not available.",
            ));
        }

        // Verify current password using the injected hasher
        let Some(hash) = user.password_hash() else {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Current password is incorrect",
            ));
        };
        let is_valid = self
            .password_hasher
            .verify_password(&dto.current_password, hash)
            .await?;

        if !is_valid {
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Auth",
                "Current password is incorrect",
            ));
        }

        // Validate new password
        self.require_password_length(&dto.new_password)?;

        // Reject same-as-current. Load-bearing when the caller is on
        // an admin-picked temp password (force_password_change_at_next_login
        // = TRUE): silently accepting the same string would clear the
        // force flag without the user actually rotating the credential,
        // defeating the whole "temporary password" pattern. Verify
        // against the stored hash (constant-time via `verify_password`)
        // rather than string-comparing plaintexts, so length / case
        // typos on the caller's part still fail cleanly. Handler
        // layer remaps the message to `error_type: "PasswordUnchanged"`.
        let same_as_current = self
            .password_hasher
            .verify_password(&dto.new_password, hash)
            .await?;
        if same_as_current {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "New password must differ from the current password",
            ));
        }

        // Hash new password and update user
        let new_hash = self
            .password_hasher
            .hash_password(&dto.new_password)
            .await?;
        user.update_password_hash(Some(new_hash));

        // Save updated user
        self.user_storage.update_user(user.clone()).await?;

        // OPAQUE envelope handling: the OLD envelope was bound to the
        // OLD passphrase via the OPRF. Left in place, the next OPAQUE
        // login with the NEW password would derive a mismatched OPRF
        // output and fail the AKE with InvalidCredentials → user
        // locked out (Phase 3 SPA doesn't fall back OPAQUE→legacy).
        //
        // The RESPONSIBILITY for re-minting the envelope belongs to
        // the SPA — see `frontend/src/lib/api/endpoints/profile.ts`
        // → `changePassword` → `syncOpaqueEnvelope(newPw)`. That call
        // hits the session-authenticated `/register/*` endpoints
        // immediately after this handler returns 200. It works
        // because we keep the current session alive below
        // (`revoke_other_user_sessions` instead of the full-revocation
        // call this handler used to make).
        //
        // The server does NOT clear the envelope here. The SPA
        // re-registration is monotonic — the envelope transitions
        // straight from OLD-password bound to NEW-password bound
        // without a null intermediate. This matters for the migration
        // ledger: `opaque_migrated_at` stays intact, admin dashboards
        // don't see a spurious "unmigrated" blip.
        //
        // Recovery for the rare SPA-failure case: the operator runs
        // `oxicloud-cli opaque reset --user <id>` to null the
        // envelope; the user's next login goes through legacy path
        // (since `hasOpaque: false` after the CLI reset) and silent-
        // migration mints a fresh envelope under the new password.

        // Clear the admin-set "temporary password" marker — the user
        // has just picked their own password, so the next-login prompt
        // has served its purpose. Failure here is non-fatal (login
        // will just keep prompting until an admin resets or a later
        // change_password succeeds), but log so ops sees any
        // consistent drift.
        if let Err(e) = self.user_storage.clear_force_password_change(user_id).await {
            tracing::warn!(
                target: "audit",
                event = "auth.force_password_change_clear_failed",
                user_id = %user_id,
                error = %e,
                "clear_force_password_change failed after change_password success"
            );
        }

        // Evict the cached UserFlags entry so
        // `require_no_password_change_pending` sees the just-cleared
        // flag on the next request — otherwise the caller would keep
        // hitting 403 PasswordChangeRequired until the 30 s TTL rolls
        // over. (The revoke_all_user_sessions below will force a
        // re-login anyway, but the cache eviction covers the window
        // between change_password success and the new session mint.)
        self.user_flags_cache.invalidate(&user_id).await;

        // Session revocation posture: classic "password change" pattern
        // — kill every OTHER session for this user (any device / tab
        // that had cached the old credential), but keep the caller's
        // CURRENT session alive so the SPA can complete the OPAQUE
        // envelope re-registration on the same session cookie that
        // successfully hit this endpoint. Without the `keep_session_id`
        // preservation, `syncOpaqueEnvelope` in profile.ts would 401
        // (session gone), the envelope would stay bound to the OLD
        // password, and the user would be locked out on next OPAQUE
        // login. `None` = caller has no session context (CLI, admin
        // flows), fall back to full revocation.
        match keep_session_id {
            Some(keep) => {
                self.session_storage
                    .revoke_other_user_sessions(user_id, keep)
                    .await?;
                // The other devices' sids are now in the revoked set; drop
                // the cache so their next request reads it. This is what
                // closes the window the cutoff could not touch here —
                // their access tokens stop working now, while the
                // caller's kept session is untouched.
                self.invalidate_user_flags(user_id).await;
            }
            None => {
                self.session_storage
                    .revoke_all_user_sessions(user_id)
                    .await?;
                // Full revocation, so the cutoff applies.
                self.stamp_revocation_cutoff(user_id).await;
            }
        }

        // NOTE the asymmetry above. The `Some(keep)` branch gets NO
        // cutoff, and must not: the cutoff is one `iat` watermark for the
        // whole user, so stamping it would invalidate the kept session's
        // access token too — and that session is kept precisely so the
        // SPA can finish the OPAQUE envelope re-registration on the cookie
        // it already holds. Stamping would 401 `syncOpaqueEnvelope` and
        // leave the envelope bound to the OLD password, which is the
        // lockout the comment above describes.
        //
        // And the obvious escape hatch does NOT exist, which is worth
        // writing down because it looks like it should. `/api/auth/refresh`
        // carries no `auth_middleware`, so one might stamp the cutoff here
        // and let the SPA's interceptor turn the caller's 401 into a
        // transparent refresh-and-retry. It cannot: `/api/auth/opaque/` is
        // on the `AUTH_PRIMITIVES` bypass list in
        // `frontend/src/lib/api/transport.ts`, where a 401 is deliberately
        // treated as genuine ("bad credentials") and never retried. So the
        // envelope sync would hard-fail and stay bound to the OLD
        // password.
        //
        // The cost is therefore real and bounded: in the keep-one case the
        // OTHER devices' access tokens stay usable until they expire
        // (default 1 h) even though their sessions can no longer renew.
        // Closing it needs per-session revocation — a `revoked_at` on
        // `auth.sessions` plus a bounded revoked-sid set — not a wider
        // cutoff.

        // Lifecycle: PasswordChanged logout — fired once per logical
        // revoke-all call. PR 4 may refine to per-session firing.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_logout(user, LogoutReason::PasswordChanged);
        }

        // Sessions are cut above; app passwords are credentials DERIVED
        // from the account and were surviving a password change entirely.
        // Someone changing their password because it leaked would have
        // kept every app password working — including any an attacker had
        // minted with the stolen password.
        self.disable_app_passwords_after_password_change(user_id, "change_password")
            .await;

        Ok(())
    }

    /// Update the profile image for a non-OIDC user.
    pub async fn update_user_image(
        &self,
        caller_id: Uuid,
        image: Option<String>,
    ) -> Result<(), DomainError> {
        // Same query `/me` uses, so the offer and the enforcement read the
        // same bit — a UI that shows the edit affordance and a server that
        // refuses it is the drift this avoids.
        let (user, flags) =
            UserStoragePort::get_user_with_derived_flags(&*self.user_storage, caller_id).await?;

        if user.is_oidc_user() && flags.image_from_idp {
            tracing::info!(
                target: "audit",
                event = "user_profile.rejected",
                reason = "avatar_managed_by_idp",
                caller_id = %caller_id,
                "👮🏻‍♂️ avatar change refused: the identity provider supplies this account's picture",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                "Avatar is managed by your identity provider and cannot be changed here",
            ));
        }

        if let Some(ref img) = image {
            const MAX_BYTES: usize = 524_288; // 512 KiB
            if img.len() > MAX_BYTES {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    "Image exceeds maximum allowed size (512 KiB)",
                ));
            }
            let valid = img.starts_with("https://")
                || img.starts_with("http://")
                || img.starts_with("data:image/png;base64,")
                || img.starts_with("data:image/webp;base64,")
                || img.starts_with("data:image/jpeg;base64,");
            if !valid {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    "Image must be an https/http URL or a data URI (png, webp, jpeg)",
                ));
            }
        }

        self.user_storage
            .update_image(caller_id, image)
            .await
            .map_err(DomainError::from)?;

        Ok(())
    }

    pub async fn get_user(&self, user_id: Uuid) -> Result<PublicUserDto, DomainError> {
        let user = self.user_storage.get_user_by_id(user_id).await?;
        Ok(PublicUserDto::new(user, false))
    }

    /// Cached, image-free lookup of the caller's authorization flags
    /// (`role` / `is_external` / `active`). This is the per-request fast
    /// path for middleware guards: the full `get_user` row fetch drags the
    /// `image` column (a data URI of up to 512 KiB) across the wire, which
    /// a sync client issuing hundreds of DAV requests per minute paid on
    /// every single one just to read a boolean.
    ///
    /// Staleness is bounded by [`USER_FLAGS_CACHE_TTL`]; role and active
    /// changes made through this service invalidate the entry eagerly.
    /// Look up the session id for a refresh token string. Returns
    /// `Ok(None)` when the token doesn't match any session (typo,
    /// revoked, expired), `Err` only on real storage errors. Used by
    /// the change-password handler to identify the caller's current
    /// session so `revoke_other_user_sessions` can spare it while
    /// killing the rest.
    ///
    /// Kept as a thin lookup — this handler doesn't care about the
    /// full Session entity, only its id, so the caller doesn't have
    /// to reason about the wire shape of `Session`.
    pub async fn get_session_id_by_refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<Option<Uuid>, DomainError> {
        match self
            .session_storage
            .get_session_by_refresh_token(refresh_token)
            .await
        {
            Ok(session) => Ok(Some(session.id())),
            Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Bind a DPoP JWK thumbprint to an EXISTING session — the
    /// post-redirect path for OIDC and magic-link, whose redemptions
    /// are GET requests and can't thread the thumbprint through the
    /// login body. The SPA calls this once, immediately after the
    /// redirect lands, with the thumbprint it generated at page load.
    ///
    /// Emits `auth.dpop_bind_rejected` on validation failure or when
    /// the caller tries to re-bind an already-bound session (anti-
    /// downgrade guard). Emits `dpop.bound_at_login` (with
    /// `method = "post_redirect_bind"`) on the accept path so operators
    /// can correlate binding events with sessions — same event name as
    /// the POST-flow bind at `mint_session_for_authenticated_user`, per
    /// `docs/plan/dpop.md` §Gate 10.
    pub async fn bind_dpop_jkt_to_session(
        &self,
        session_id: Uuid,
        dpop_jkt: &str,
    ) -> Result<(), DomainError> {
        let validated = validate_dpop_jkt(dpop_jkt).map_err(|e| {
            tracing::info!(
                target: "audit",
                event = "auth.dpop_bind_rejected",
                reason = "malformed_thumbprint",
                session_id = %session_id,
                "🔐 DPoP bind rejected: {}", e,
            );
            DomainError::new(
                ErrorKind::InvalidInput,
                "Auth",
                "dpop_jkt must be a 43-character base64url SHA-256 thumbprint (RFC 7638)",
            )
        })?;
        match self
            .session_storage
            .bind_dpop_jkt(session_id, &validated)
            .await
        {
            Ok(()) => {
                // Same event as the POST-flow bind at
                // `mint_session_for_authenticated_user`; `method` is the
                // constant `"post_redirect_bind"` because this path is
                // exclusively OIDC-callback + magic-link redemption (both
                // create the session unbound and hand off to this
                // endpoint post-redirect — see `docs/plan/dpop.md`
                // Gate 3). Consumers can `origin`-join with the session
                // row to disambiguate if they need finer granularity.
                let jkt_prefix: String = validated.chars().take(8).collect();
                tracing::info!(
                    target: "audit",
                    event = "dpop.bound_at_login",
                    session_id = %session_id,
                    method = "post_redirect_bind",
                    jkt_prefix = %jkt_prefix,
                    "🔒 DPoP session bound at login (post-redirect)"
                );
                Ok(())
            }
            Err(e) if e.kind == ErrorKind::AlreadyExists => {
                tracing::info!(
                    target: "audit",
                    event = "auth.dpop_bind_rejected",
                    reason = "already_bound",
                    session_id = %session_id,
                    "🔐 DPoP bind rejected: session already bound",
                );
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn get_user_flags(&self, user_id: Uuid) -> Result<UserFlags, DomainError> {
        // Single-flight: concurrent misses for the same user coalesce
        // into ONE storage lookup; errors are never cached (same herd
        // shape ROUND3 fixed for basic-auth, minus the Argon2 cost).
        self.user_flags_cache
            .try_get_with(user_id, async {
                Ok::<_, DomainError>(self.user_storage.get_user_flags(user_id).await?)
            })
            .await
            // try_get_with hands back `Arc<DomainError>` shared by all
            // waiters; DomainError isn't Clone, so rebuild a fresh one
            // preserving the kind / entity / message.
            .map_err(|shared: std::sync::Arc<DomainError>| {
                DomainError::new(shared.kind, shared.entity_type, shared.message.clone())
            })
    }

    /// Apply a profile update on behalf of the calling user (PR 24).
    ///
    /// Hard rules:
    /// - **OIDC users are rejected outright (403)** — their profile
    ///   fields are owned by the IdP. Mirroring writes here would
    ///   create silent divergence.
    /// - **Username is claim-once**: present in `dto` ↔ caller's
    ///   current username must be `None`. Subsequent attempts are
    ///   rejected with 409 `UsernameImmutable`. The immutability
    ///   avoids DAV / NextCloud client breakage (paths include the
    ///   username as a stable identifier).
    /// - **Username uniqueness** is enforced on claim against other
    ///   users (`get_user_by_username`).
    /// - **Given / family names** are freely settable; passing an
    ///   empty string is rejected (use no field for "no change").
    ///
    /// The method is idempotent on no-op DTOs (all fields absent) and
    /// emits an `auth.profile_updated` audit line listing which fields
    /// changed.
    pub async fn update_profile_with_perms(
        &self,
        caller_id: Uuid,
        dto: crate::application::dtos::user_dto::UpdateProfileDto,
        locale_registry: &crate::common::locale::LocaleRegistry,
    ) -> Result<PublicUserDto, DomainError> {
        let mut user = self.user_storage.get_user_by_id(caller_id).await?;

        // For OIDC-managed users, refuse the patch ONLY when it touches
        // a field the IdP owns (currently `given_name` / `family_name`
        // — see `UpdateProfileDto::touches_idp_managed_fields`). Local-
        // only fields (ui_preferences, notify_on_share, preferred_locale,
        // claim-once username) stay editable — those are personal
        // OxiCloud preferences, not identity data pushed by the IdP.
        if user.is_oidc_user() && dto.touches_idp_managed_fields() {
            tracing::info!(
                target: "audit",
                event = "auth.profile_update_rejected",
                reason = "oidc_user",
                caller_id = %caller_id,
                "👤 profile update rejected: caller is OIDC-managed",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                "Your name is managed by the identity provider and \
                 cannot be edited here. Update it at the IdP — changes \
                 will propagate on your next sign-in.",
            ));
        }

        let mut changed: Vec<&'static str> = Vec::new();

        // ── Username (claim-once) ──────────────────────────────
        if let Some(ref candidate) = dto.username {
            if user.username().is_some() {
                tracing::info!(
                    target: "audit",
                    event = "auth.profile_update_rejected",
                    reason = "username_immutable",
                    caller_id = %caller_id,
                    "👤 profile update rejected: username already claimed",
                );
                return Err(DomainError::new(
                    ErrorKind::AlreadyExists,
                    "User",
                    "Username is already claimed and cannot be changed. \
                     Contact an administrator if you need to rename.",
                ));
            }
            // Uniqueness against other users.
            if self
                .user_storage
                .get_user_by_username(candidate)
                .await
                .is_ok()
            {
                tracing::info!(
                    target: "audit",
                    event = "auth.profile_update_rejected",
                    reason = "username_taken",
                    caller_id = %caller_id,
                    attempted_username = %candidate,
                    "👤 profile update rejected: username '{}' is taken",
                    candidate,
                );
                return Err(DomainError::new(
                    ErrorKind::AlreadyExists,
                    "User",
                    format!("Username '{}' is already taken", candidate),
                ));
            }
            user.set_username(candidate.clone()).map_err(|e| {
                DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    format!("Invalid username: {}", e),
                )
            })?;
            changed.push("username");
        }

        // ── Given / family names ───────────────────────────────
        if let Some(ref g) = dto.given_name {
            if g.trim().is_empty() {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    "given_name cannot be an empty string. Omit the field \
                     to leave it unchanged.",
                ));
            }
            user.set_given_name(Some(g.clone()));
            changed.push("given_name");
        }
        if let Some(ref f) = dto.family_name {
            if f.trim().is_empty() {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    "family_name cannot be an empty string. Omit the field \
                     to leave it unchanged.",
                ));
            }
            user.set_family_name(Some(f.clone()));
            changed.push("family_name");
        }

        // ── Preferred locale ─────────────────────────────────────
        // Treat `""` as an explicit clear (frontend may send the empty
        // string when the user picks "Use server default"). Any other
        // non-empty value must resolve against the LocaleRegistry — an
        // unknown code is a 400 so the client can show the user a
        // useful error rather than silently dropping the change.
        if let Some(ref code) = dto.preferred_locale {
            let trimmed = code.trim();
            if trimmed.is_empty() {
                user.set_preferred_locale(None);
                changed.push("preferred_locale");
            } else if let Some(canonical) = locale_registry.parse(trimmed) {
                user.set_preferred_locale(Some(canonical.as_str().to_string()));
                changed.push("preferred_locale");
            } else {
                tracing::info!(
                    target: "audit",
                    event = "auth.profile_update_rejected",
                    reason = "unknown_locale",
                    caller_id = %caller_id,
                    attempted_locale = %trimmed,
                    "👤 profile update rejected: locale '{}' not in registry",
                    trimmed,
                );
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    format!(
                        "Unknown locale '{}'. Use one of the codes returned \
                         by /api/i18n/locales.",
                        trimmed,
                    ),
                ));
            }
        }

        // ── Share-notification opt-out (PR N1) ───────────────────
        // Boolean field; absent → no change. Idempotent — setting the
        // same value twice is fine but doesn't re-emit an audit row
        // because `changed` won't pick it up.
        if let Some(notify) = dto.notify_on_share
            && notify != user.notify_on_share()
        {
            user.set_notify_on_share(notify);
            changed.push("notify_on_share");
        }

        // ── UI preferences shallow-merge ──────────────────────────
        // The other fields above modify the in-memory `user` and land
        // via `update_user(user)` at the end. UI preferences take a
        // different path because the merge has to happen at write
        // time in SQL — two devices PATCH'ing partial patches
        // concurrently would otherwise race and clobber each other if
        // we did merge-then-write in application code. See
        // `UserPgRepository::update_ui_preferences` for the SQL.
        //
        // Boundary validation only: shape must be a JSON object.
        // Contents are opaque to the server — no key inspection here.
        // Size cap is enforced by the schema CHECK constraint; a
        // violating merge surfaces as a repo error.
        let ui_prefs_patch = if let Some(patch) = dto.ui_preferences.as_ref() {
            if !patch.is_object() {
                return Err(DomainError::validation_error(
                    "ui_preferences must be a JSON object".to_string(),
                ));
            }
            Some(patch.clone())
        } else {
            None
        };

        if changed.is_empty() && ui_prefs_patch.is_none() {
            // No-op — return the current user without a DB write.
            return Ok(PublicUserDto::new(user, false));
        }

        // Persist the typed-field changes first (if any). Skip the
        // `update_user` call entirely when only `ui_preferences`
        // changed — the shallow-merge SQL below is authoritative for
        // that field, and running `update_user` unnecessarily would
        // rewrite every column with its current in-memory value.
        if !changed.is_empty() {
            self.user_storage.update_user(user).await?;
        }

        if let Some(patch) = ui_prefs_patch {
            self.user_storage
                .update_ui_preferences(caller_id, &patch)
                .await?;
            changed.push("ui_preferences");
        }

        tracing::info!(
            target: "audit",
            event = "auth.profile_updated",
            caller_id = %caller_id,
            fields = ?changed,
            "👤 profile updated for {}",
            caller_id,
        );

        // Refetch so the returned DTO reflects the merged JSONB bag
        // (the in-memory `user` above holds the pre-merge value).
        let refreshed = self.user_storage.get_user_by_id(caller_id).await?;
        Ok(PublicUserDto::new(refreshed, false))
    }

    // Alias for consistency with handler method
    pub async fn get_user_by_id(&self, user_id: Uuid) -> Result<PublicUserDto, DomainError> {
        self.get_user(user_id).await
    }

    /// Load the full `User` entity for the given id. Unlike
    /// `get_user_by_id` this returns the domain entity (not a DTO), so
    /// callers can read fields like `notify_on_share()`,
    /// `preferred_locale()`, or `is_external()` without round-tripping
    /// through the DTO shape. Used by `grant_handler::create_grant` to
    /// hand the granter entity to `RecipientNotificationService`.
    pub async fn get_user_entity(
        &self,
        user_id: Uuid,
    ) -> Result<crate::domain::entities::user::User, DomainError> {
        UserStoragePort::get_user_by_id(&*self.user_storage, user_id).await
    }

    /// Load the full `User` entity + `UserDerivedFlags` for the given
    /// id in ONE query. See
    /// [`UserRepository::get_user_with_derived_flags`](crate::domain::repositories::user_repository::UserRepository::get_user_with_derived_flags)
    /// for the shape and the SELECT that drives it. Used by
    /// `/api/auth/me` to build a `SelfUserDto` and by future admin
    /// single-user views to build a `FullUserDto` without paying two
    /// round-trips.
    pub async fn get_user_with_derived_flags(
        &self,
        user_id: Uuid,
    ) -> Result<
        (
            crate::domain::entities::user::User,
            crate::domain::repositories::user_repository::UserDerivedFlags,
        ),
        DomainError,
    > {
        UserStoragePort::get_user_with_derived_flags(&*self.user_storage, user_id).await
    }

    /// Login-style identifier lookup: dispatches on `@` in the input
    /// (email path when present, username path when not), identical
    /// to `login()`'s dispatch. Exposed so the OPAQUE login handler
    /// (`opaque_auth_handler::login_ke1`) can resolve the same
    /// identifier shape without duplicating the `@` heuristic.
    ///
    /// Returns the raw DB error on miss — callers are responsible
    /// for the anti-enum shape (do NOT surface the DomainError kind
    /// distinction to unauthenticated clients).
    pub async fn lookup_user_for_login(
        &self,
        identifier: &str,
    ) -> Result<crate::domain::entities::user::User, DomainError> {
        if identifier.contains('@') {
            self.user_storage.get_user_by_email(identifier).await
        } else {
            self.user_storage.get_user_by_username(identifier).await
        }
    }

    /// Visibility-checked profile lookup for `GET /api/users/{id}`.
    ///
    /// Returns `NotFound` (not `AccessDenied`) when the caller has no
    /// legitimate relationship with the target — anti-enumeration: an
    /// attacker probing random UUIDs cannot distinguish "user doesn't
    /// exist" from "exists but you can't see them".
    ///
    /// Visibility rule, evaluated top-to-bottom:
    ///   1. **Self lookup** — `caller_id == target_id` always succeeds.
    ///   2. **Shared-grant relationship** — caller and target appear
    ///      together on at least one row of `storage.role_grants`,
    ///      either direction (caller-as-granter / target-as-subject,
    ///      or target-as-granter / caller-as-subject). Applies to both
    ///      internal and external callers. This is what lets an
    ///      external user resolve the display name + photo of the
    ///      internal user who shared a folder with them — the
    ///      `granted_by` column on the grant Bob received is Alice's
    ///      user_id, and SharedWithMe needs to render her vignette.
    ///   3. **External callers stop here.** Any remaining check would
    ///      let them enumerate the user directory; they have no
    ///      legitimate need beyond resolving people they're already in
    ///      a grant relationship with.
    ///   4. *(Internal callers only)* Target is internal AND
    ///      `expose_system_users` is on → already broadly visible via
    ///      the system address book; no extra check.
    ///   5. *(Internal callers only)* Caller is admin → always visible.
    ///   6. Anything else → `NotFound`.
    ///
    /// Subject-group co-membership is intentionally NOT a visibility
    /// path in v1; can be added later if a concrete need surfaces.
    pub async fn get_user_profile(
        &self,
        caller_id: Uuid,
        target_id: Uuid,
        expose_system_users: bool,
        pool: &sqlx::PgPool,
    ) -> Result<PublicUserDto, DomainError> {
        // (1) Self — a single fetch suffices (the check compares the input
        // UUIDs, so the target read is never needed on this path).
        //
        // Both branches use `get_user_with_derived_flags` (not the narrow
        // `get_user_by_id`) so `PublicUserDto.is_online` on the wire
        // reflects the same EXISTS subquery the admin list uses. Without
        // this the FE presence dot would only light up on list-derived
        // paths (admin seed); single fetches from share pickers / group
        // members would show every user as offline regardless of real
        // state. See `docs/plan/userdto-refactor.md`.
        if caller_id == target_id {
            let (caller, flags) = self
                .user_storage
                .get_user_with_derived_flags(caller_id)
                .await?;
            return Ok(PublicUserDto::new(caller, flags.is_online));
        }

        // Caller and target are independent point reads (the self-case already
        // returned; the branch above compares input UUIDs, not fetched data) —
        // overlap them with `join!` instead of two serial round-trips.
        // `caller_res?` first preserves the caller-error precedence of the old
        // sequential form. (benches/ROUND23.md §P1)
        //
        // `caller` uses the narrow `get_user_by_id` because we only read
        // `is_external()` off it for the visibility gate; nothing about
        // the caller ships on the wire. Only `target` needs the wider
        // projection.
        let (caller_res, target_res) = tokio::join!(
            self.user_storage.get_user_by_id(caller_id),
            self.user_storage.get_user_with_derived_flags(target_id)
        );
        let caller = caller_res?;

        // Anti-enumeration: NotFound for everything that doesn't pass.
        // Convert a real NotFound on `target` to the same anonymous 404,
        // so existence isn't leaked through differential responses.
        //
        // Destructure the (User, UserDerivedFlags) tuple immediately so
        // `target` keeps its historical `User` shape (accessors still
        // work below); the flags come along as `target_flags` for the
        // `is_online` propagation into the returned `PublicUserDto`.
        let (target, target_flags) = match target_res {
            Ok(u) => u,
            Err(e) if e.kind == ErrorKind::NotFound => {
                tracing::info!(
                    target: "audit",
                    event = "user_profile.rejected",
                    reason = "target_not_found",
                    caller_id = %caller_id,
                    caller_is_external = caller.is_external(),
                    target_id = %target_id,
                    "👮🏻‍♂️ user-profile rejected: target '{}' does not exist (caller {})",
                    target_id,
                    caller_id,
                );
                return Err(DomainError::new(
                    ErrorKind::NotFound,
                    "User",
                    "User not found",
                ));
            }
            Err(e) => return Err(e),
        };

        // (2) Shared-grant relationship — works for both internal and
        // external callers. LIMIT 1 + the (granted_by) and
        // (subject_type, subject_id) indexes keep this cheap.
        let related: Option<i32> = sqlx::query_scalar(
            r#"
            SELECT 1
              FROM storage.role_grants
             WHERE (granted_by = $1 AND subject_type = 'user' AND subject_id = $2)
                OR (granted_by = $2 AND subject_type = 'user' AND subject_id = $1)
             LIMIT 1
            "#,
        )
        .bind(caller_id)
        .bind(target_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| {
            DomainError::internal_error("UserProfile", format!("visibility query: {}", e))
        })?;

        if related.is_some() {
            return Ok(PublicUserDto::new(target, target_flags.is_online));
        }

        // (3) External callers stop here — no directory enumeration.
        if caller.is_external() {
            // Audit: an external user tried to look up someone they
            // don't share a grant with. Surfaces enumeration probes
            // from compromised magic-link sessions.
            tracing::info!(
                target: "audit",
                event = "user_profile.rejected",
                reason = "external_caller_no_relationship",
                caller_id = %caller_id,
                target_id = %target_id,
                target_is_external = target.is_external(),
                "👮🏻‍♂️ user-profile rejected: external user '{}' has no grant relationship with '{}'",
                caller_id,
                target_id,
            );
            return Err(DomainError::new(
                ErrorKind::NotFound,
                "User",
                "User not found",
            ));
        }

        // (4) Internal target + system-address-book exposed: already public.
        if !target.is_external() && expose_system_users {
            return Ok(PublicUserDto::new(target, target_flags.is_online));
        }

        // (5) Admin caller (or higher): always visible.
        if caller.role().at_least(UserRole::Admin) {
            return Ok(PublicUserDto::new(target, target_flags.is_online));
        }

        // (6) No relationship — anti-enumeration NotFound.
        // Audit: an internal user with no visibility path probed a user
        // they don't share with. Usually benign (stale UI state), but
        // recurring patterns from the same caller are worth surfacing.
        tracing::info!(
            target: "audit",
            event = "user_profile.rejected",
            reason = "no_visibility_path",
            caller_id = %caller_id,
            target_id = %target_id,
            target_is_external = target.is_external(),
            "👮🏻‍♂️ user-profile rejected: internal user '{}' has no visibility on '{}' (target is_external={})",
            caller_id,
            target_id,
            target.is_external(),
        );
        Err(DomainError::new(
            ErrorKind::NotFound,
            "User",
            "User not found",
        ))
    }

    /// Username-keyed sibling of [`Self::get_user_profile`], routing every
    /// lookup through the same visibility check as the user-profile REST
    /// endpoint. Preserves the anti-enum shape end-to-end: whether the
    /// username doesn't exist OR the caller has no visibility path, the
    /// response is `NotFound`.
    ///
    /// AuthZ audit #11 (2026-07-12): NextCloud OCS user-provisioning
    /// (`nextcloud/ocs_handler.rs::user_provisioning_response`) used to
    /// resolve `userid` via bare `get_user_by_username`, gated only by a
    /// bespoke `caller.role == "admin"` shortcut. Admins bypassed the
    /// `expose_system_users` gate; non-admins got a `403 Insufficient
    /// privileges` for any cross-user probe (leaking existence via the
    /// differential vs a genuine 404); zero audit lines. This wrapper
    /// closes all three.
    ///
    /// The username→id resolution happens here so the target isn't
    /// leaked through the audit line as a plaintext username on failure:
    /// the `target_username_not_found` event carries the string
    /// (unavoidable — we resolved it, we log it), but every other
    /// downstream event keys off `target_id` after resolution, matching
    /// the id-based endpoint.
    pub async fn get_user_profile_by_username_with_perms(
        &self,
        caller_id: Uuid,
        username: &str,
        expose_system_users: bool,
        pool: &sqlx::PgPool,
    ) -> Result<PublicUserDto, DomainError> {
        let target = match self.user_storage.get_user_by_username(username).await {
            Ok(u) => u,
            Err(e) if e.kind == ErrorKind::NotFound => {
                tracing::info!(
                    target: "audit",
                    event = "user_profile.rejected",
                    reason = "target_username_not_found",
                    caller_id = %caller_id,
                    target_username = %username,
                    "👮🏻‍♂️ user-profile rejected: username '{}' does not exist (caller {})",
                    username,
                    caller_id,
                );
                return Err(DomainError::new(
                    ErrorKind::NotFound,
                    "User",
                    "User not found",
                ));
            }
            Err(e) => return Err(e),
        };
        self.get_user_profile(caller_id, target.id(), expose_system_users, pool)
            .await
    }

    // New method to get user by username - needed for admin user handling
    pub async fn get_user_by_username(&self, username: &str) -> Result<PublicUserDto, DomainError> {
        let user = self.user_storage.get_user_by_username(username).await?;
        Ok(PublicUserDto::new(user, false))
    }

    /// How many users can administer this instance.
    ///
    /// Drives `/api/auth/status`, whose `initialized` and
    /// `registration_allowed` both fall back to "does any administrator
    /// exist". That must count the **owner** too: setup creates the first
    /// user as `Owner`, so a literal `role = 'admin'` count reports zero
    /// administrators for a freshly-installed instance that has one — and
    /// the endpoint would then answer "not initialized, registration open".
    pub async fn count_admin_users(&self) -> Result<i64, DomainError> {
        // Scalar COUNT(*) — the old form fetched every admin's FULL row (incl.
        // the up-to-512 KiB avatar `image` + `ui_preferences` JSONB) only to
        // call `.len()`, on a status/init endpoint that is polled at bootstrap
        // (benches/ROUND29.md §G).
        self.user_storage.count_privileged_users().await
    }

    /// Lists internal users only. External (grant-only) users are filtered
    /// out so that internal-user surfaces — system address book, OCS
    /// sharee search, etc. — never expose external identities. Admin
    /// surfaces that need the full list should call
    /// [`list_user_summaries_including_external_with_perms`] instead.
    pub async fn list_users(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<PublicUserDto>, DomainError> {
        let users = self.user_storage.list_users(limit, offset, false).await?;
        Ok(users
            .into_iter()
            .map(|u| PublicUserDto::new(u, false))
            .collect())
    }

    /// Admin-only user listing. Returns `Vec<FullUserDto>` — same
    /// `FullUserDto` shape [`SelfUserDto`] embeds, so the FE reads
    /// admin table rows and `/me` responses through identical field
    /// paths. Includes the avatar (`user.image`) and presence
    /// (`user.is_online`) so the admin table renders the vignette +
    /// green dot without per-row follow-up fetches to
    /// `/api/users/{id}` (the N+1 that motivated the widening — see
    /// `docs/plan/userdto-refactor.md` § N+1). This is the sole
    /// admin-visible listing path; the former flat
    /// `list_users_including_external_with_perms` variant was
    /// retired when `?summary` was dropped.
    pub async fn list_user_summaries_including_external_with_perms<A: AuthorizationEngine>(
        &self,
        authorization: &A,
        caller_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<FullUserDto>, DomainError> {
        self.require_admin_caller(authorization, caller_id).await?;
        let rows = self
            .user_storage
            .list_users_with_derived_flags(limit, offset, true)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(user, flags)| FullUserDto::build(user, flags))
            .collect())
    }

    /// The hierarchy gate: may `caller` administer `target`?
    ///
    /// Every administrative mutation of another account goes through here.
    /// The rule is a strict rank comparison — `caller.outranks(target)` —
    /// which yields the three properties issue #690 asks for:
    ///
    /// - An admin may act on regular users.
    /// - An admin may NOT act on another admin. Peers cannot demote,
    ///   deactivate, delete or reset each other, so one rogue or
    ///   compromised admin account cannot lock the others out.
    /// - Nobody may act on the owner, because nothing outranks them.
    ///
    /// **Self is allowed through**, deliberately. The hierarchy answers
    /// "may I act on someone else?"; it has nothing to say about your own
    /// account, and a caller never outranks themselves, so folding self
    /// into the rank comparison would silently forbid every self-directed
    /// admin action at once.
    ///
    /// That is exactly what an earlier version of this did, and it broke a
    /// legitimate flow: an admin tightening their OWN quota (which the
    /// NextCloud chunked-upload test does, to exercise the 507 path)
    /// started returning 400. Setting your own quota is harmless, and
    /// there was never a guard against it.
    ///
    /// The self-directed actions that ARE refused — changing your own
    /// role, deleting your own account, deactivating yourself — are
    /// refused individually by the methods that own them, because each is
    /// its own rule with its own reason (escalation confusion, an
    /// irreversible footgun, locking yourself out). Those three are the
    /// set that existed before this hierarchy landed, and the set that
    /// still exists after it.
    ///
    /// Both lookups hit the single-flight, image-free flags cache, so the
    /// gate costs two cache reads and no profile hydration.
    async fn require_can_modify(
        &self,
        caller_id: Uuid,
        target_id: Uuid,
    ) -> Result<(), DomainError> {
        if caller_id == target_id {
            return Ok(());
        }

        let caller = self.get_user_flags(caller_id).await?;
        let target = self.get_user_flags(target_id).await?;

        if !caller.role.outranks(target.role) {
            tracing::info!(
                target: "audit",
                event = "user.admin_mutation_rejected",
                reason = "does_not_outrank",
                caller_id = %caller_id,
                caller_role = %caller.role,
                target_id = %target_id,
                target_role = %target.role,
                "👮🏻‍♂️ admin mutation refused: {} does not outrank {}",
                caller.role,
                target.role,
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                format!(
                    "Insufficient privileges: a {} cannot perform administrative \
                     actions on a {}.",
                    caller.role, target.role
                ),
            ));
        }

        Ok(())
    }

    /// Hand the instance to another user. **Only the current owner may do
    /// this**, and it is the only way the owner's own role ever changes.
    ///
    /// The target must be an account that can actually receive it: internal
    /// (an external, IdP-provisioned identity may not hold a privileged
    /// role), active, and able to log in. Handing ownership to an account
    /// nobody can sign into would strand the instance with an unreachable
    /// owner and no way back short of the CLI.
    ///
    /// Deliberately NOT gated by `require_can_modify`: that asks "do you
    /// outrank them?", and the answer here is yes for every valid target,
    /// which is not the question. The question is "are you the owner?".
    ///
    /// And that question is answered by the POLICY, declared per verb on
    /// the route in `admin_handler` as `[role(MinRole::Owner)]`. It used
    /// to be a hand-rolled `caller.role != UserRole::Owner` here — a GATE
    /// in the grant layer, where a role check names no resource. One door
    /// reaches this method (AGENTS.md § Grant vs scope on counting them),
    /// so one declaration leaves nothing uncovered.
    pub async fn transfer_ownership(
        &self,
        caller_id: Uuid,
        new_owner_id: Uuid,
    ) -> Result<(), DomainError> {
        if caller_id == new_owner_id {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "You already own this instance.",
            ));
        }

        let target = self.user_storage.get_user_by_id(new_owner_id).await?;

        // Each of these would leave ownership held by an account that
        // cannot exercise it. Refuse with a reason rather than let the
        // transfer succeed into a dead end.
        let refusal = if target.is_external() {
            Some(("target_external", "an external account"))
        } else if !target.is_active() {
            Some(("target_inactive", "a deactivated account"))
        } else if target.username().is_none() {
            Some(("target_no_username", "an account with no username"))
        } else {
            None
        };

        if let Some((reason, described)) = refusal {
            tracing::info!(
                target: "audit",
                event = "server_owner.transfer_rejected",
                reason = reason,
                caller_id = %caller_id,
                target_id = %new_owner_id,
                "👮🏻‍♂️ ownership transfer refused: target is {described}",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!("Ownership cannot be transferred to {described}."),
            ));
        }

        self.user_storage
            .transfer_ownership(caller_id, new_owner_id)
            .await?;

        // Both rows changed rank, and the flags cache is what every
        // authorization check reads. Leaving it stale would let the former
        // owner keep owner powers for up to the TTL.
        self.user_flags_cache.invalidate(&caller_id).await;
        self.user_flags_cache.invalidate(&new_owner_id).await;

        tracing::info!(
            target: "audit",
            event = "server_owner.transferred",
            from_user_id = %caller_id,
            to_user_id = %new_owner_id,
            "👑 server ownership transferred",
        );

        Ok(())
    }

    /// Service-layer gate for administrator-scoped user-directory operations.
    /// The route middleware remains a cheap first line of defence, but the
    /// application service is authoritative so alternate callers cannot bypass
    /// policy.  The lookup is the existing single-flight, image-free flags
    /// cache; a hot authorization check does not hydrate the user profile.
    async fn require_admin_caller<A: AuthorizationEngine>(
        &self,
        authorization: &A,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        crate::application::ports::authorization_ports::AdminCallerPort::require_admin_caller(
            self,
            authorization,
            caller_id,
        )
        .await
    }

    /// Searches internal users only. See [`list_users`] for the rationale.
    pub async fn search_users(
        &self,
        query: &str,
        limit: i64,
    ) -> Result<Vec<PublicUserDto>, DomainError> {
        let users = self.user_storage.search_users(query, limit, false).await?;
        Ok(users
            .into_iter()
            .map(|u| PublicUserDto::new(u, false))
            .collect())
    }

    /// Username-only search for the NC sharee autocomplete: identical
    /// predicate / order / limit to [`search_users`], but the repository
    /// projects just `username` — no 21-column hydration (incl. the
    /// up-to-512 KiB avatar `image`) per matched row, per keystroke
    /// (benches/ROUND12.md §1). NULL usernames (email-only signups) are
    /// filtered app-side, exactly like the wide flow's post-limit filter.
    pub async fn search_sharee_usernames(
        &self,
        query: &str,
        limit: i64,
    ) -> Result<Vec<String>, DomainError> {
        let names = self
            .user_storage
            .search_usernames(query, limit, false)
            .await?;
        Ok(names.into_iter().flatten().collect())
    }

    // ========================================================================
    // Admin Session Management Methods
    // ========================================================================
    //
    // AuthZ posture: /api/admin/* is already protected by a
    // `require_admin` router layer (see
    // `interfaces/api/routes.rs::admin_router`) — but every admin
    // method here still calls `require_admin_caller` as a
    // defense-in-depth check, matching the pattern
    // `list_user_summaries_including_external_with_perms` established.
    // If a handler is ever wired outside the /admin subtree, the AuthZ
    // still holds.

    /// List sessions for the admin panel. `user_id_filter = Some(uuid)`
    /// narrows to one user; `None` returns cross-user. `include_revoked`
    /// controls whether to show revoked / expired rows — default UX
    /// hides them (checkbox to opt in for forensics).
    pub async fn admin_list_sessions_with_perms<A: AuthorizationEngine>(
        &self,
        authorization: &A,
        caller: crate::application::dtos::session_dto::SessionCaller<'_>,
        user_id_filter: Option<Uuid>,
        include_revoked: bool,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<crate::application::dtos::session_dto::SessionSummaryDto>, DomainError> {
        self.require_admin_caller(authorization, caller.id).await?;
        self.list_sessions_scoped(caller, user_id_filter, include_revoked, limit, offset)
            .await
    }

    /// The listing itself, with the scope already decided by the caller.
    ///
    /// Shared by the admin surface above and `list_own_sessions` below so
    /// the two cannot drift: the only difference between them is WHO may
    /// ask and for whose rows, which is settled before this runs. A second
    /// copy of the pagination and DTO mapping is how one surface would
    /// quietly keep rendering a field the other had learned not to.
    async fn list_sessions_scoped(
        &self,
        caller: crate::application::dtos::session_dto::SessionCaller<'_>,
        user_id_filter: Option<Uuid>,
        include_revoked: bool,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<crate::application::dtos::session_dto::SessionSummaryDto>, DomainError> {
        let sessions = self
            .session_storage
            .list_sessions_paginated(user_id_filter, include_revoked, limit, offset)
            .await?;
        Ok(sessions
            .into_iter()
            .map(|s| {
                crate::application::dtos::session_dto::SessionSummaryDto::from_session(
                    s,
                    caller.dpop_jkt,
                    caller.session_id,
                )
            })
            .collect())
    }

    /// A user's own sessions — the self-service half of
    /// `/api/admin/sessions`.
    ///
    /// Takes no `AuthorizationEngine`, and that is the design rather than
    /// an omission: the scope is not a grant to check but a filter that
    /// cannot be widened. The caller's own id IS the filter, so there is
    /// no resource to name and no way to express "someone else's" —
    /// deny-by-default by construction, in the spirit of
    /// `src/AGENTS.md` § Grant vs scope.
    pub async fn list_own_sessions(
        &self,
        caller: crate::application::dtos::session_dto::SessionCaller<'_>,
        include_revoked: bool,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<crate::application::dtos::session_dto::SessionSummaryDto>, DomainError> {
        // Read the id before the move — `SessionCaller` is not `Copy`
        // (it holds a borrowed thumbprint).
        let own_id = caller.id;
        self.list_sessions_scoped(caller, Some(own_id), include_revoked, limit, offset)
            .await
    }

    /// Admin-driven session revocation. Sets `revoked = true` — the
    /// row remains for audit visibility, but its refresh token is
    /// dead and the next access-token refresh 401s naturally.
    ///
    /// Emits an audit line + counter increment so operators can trace
    /// who killed which session and when.
    pub async fn admin_revoke_session_with_perms<A: AuthorizationEngine>(
        &self,
        authorization: &A,
        caller: crate::application::dtos::session_dto::SessionCaller<'_>,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        self.require_admin_caller(authorization, caller.id).await?;
        // Resolve target user for the audit line before revocation —
        // once the session row is revoked the user_id is still readable
        // but the ORDER is stable this way.
        let target_user_id = self
            .session_storage
            .get_session_by_id(session_id)
            .await
            .ok()
            .map(|s| s.user_id());
        self.revoke_session_and_invalidate(session_id, target_user_id)
            .await?;
        tracing::info!(
            target: "audit",
            event = "admin.session_revoked",
            caller_id = %caller.id,
            session_id = %session_id,
            target_user_id = target_user_id.map(|u| u.to_string()).unwrap_or_default(),
            "👮🏻‍♂️ Admin revoked session",
        );
        metrics::counter!("oxicloud_admin_session_revoked_total").increment(1);
        Ok(())
    }

    /// Revoke the row and drop the owner's cached flags.
    ///
    /// Shared by the admin and self-service revokes because the cache drop
    /// is the half that is easy to omit and invisible when omitted: without
    /// it the row is revoked but the session keeps answering until the
    /// `user_flags_cache` TTL rolls over, so a button that reports success
    /// does nothing for up to 30 s. That was the OIDC backchannel bug
    /// (`0228c1433`), and one copy of this means a third revoke surface
    /// cannot reintroduce it.
    ///
    /// `target_user_id` is passed in rather than re-read: both callers have
    /// already resolved it for their audit line, and re-reading a row that
    /// was just revoked is a second round trip for the same answer.
    async fn revoke_session_and_invalidate(
        &self,
        session_id: Uuid,
        target_user_id: Option<Uuid>,
    ) -> Result<(), DomainError> {
        self.session_storage.revoke_session(session_id).await?;
        if let Some(uid) = target_user_id {
            self.invalidate_user_flags(uid).await;
        }
        Ok(())
    }

    /// Revoke one of the caller's OWN sessions — the self-service half of
    /// `admin_revoke_session_with_perms`.
    ///
    /// A session that does not exist and one that belongs to somebody else
    /// are the SAME answer: `NotFound`. Session ids are unguessable, but
    /// distinguishing the two would turn this endpoint into an oracle for
    /// "is this id a live session", so the refusal is uniform and the audit
    /// line carries the truth — the canonical anti-enumeration shape from
    /// `src/AGENTS.md`.
    ///
    /// Revoking the CURRENT session is allowed, and deliberately so: it is
    /// a logout that happens to be spelled as a revoke, and refusing it
    /// would mean a user looking at their session list cannot act on the
    /// row they most want to act on. The FE flags that row (`is_current`)
    /// so the choice is informed rather than surprising.
    pub async fn revoke_own_session(
        &self,
        caller: crate::application::dtos::session_dto::SessionCaller<'_>,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        let owner_id = self
            .session_storage
            .get_session_by_id(session_id)
            .await
            .ok()
            .map(|s| s.user_id());

        if owner_id != Some(caller.id) {
            tracing::info!(
                target: "audit",
                event = "session.revocation_rejected",
                reason = if owner_id.is_none() {
                    "session_not_found"
                } else {
                    "session_belongs_to_another_user"
                },
                caller_id = %caller.id,
                session_id = %session_id,
                owner_id = owner_id.map(|u| u.to_string()).unwrap_or_default(),
                "👮🏻‍♂️ self-service session revoke refused",
            );
            return Err(DomainError::not_found("Session", session_id.to_string()));
        }

        self.revoke_session_and_invalidate(session_id, owner_id)
            .await?;
        tracing::info!(
            target: "audit",
            event = "session.revoked_by_owner",
            caller_id = %caller.id,
            session_id = %session_id,
            "👮🏻‍♂️ user revoked one of their own sessions",
        );
        metrics::counter!("oxicloud_own_session_revoked_total").increment(1);
        Ok(())
    }

    // ========================================================================
    // Admin User Management Methods
    // ========================================================================

    /// Admin-only: create a user bypassing registration guards.
    pub async fn admin_create_user(
        &self,
        caller_id: Uuid,
        dto: crate::application::dtos::settings_dto::AdminCreateUserDto,
    ) -> Result<FullUserDto, DomainError> {
        if dto.sso_pending
            && dto
                .email
                .as_ref()
                .is_none_or(|email| email.trim().is_empty())
        {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "SSO users require an email",
            ));
        }
        // Normalise the username up-front — trim + lowercase — and use
        // the canonical form for every downstream check + generated
        // value below. `User::new` also normalises internally, but the
        // placeholder-email fallback and the duplicate-check error
        // message live above that call, so they'd otherwise capture the
        // raw wire input (e.g. `UpperCase@oxicloud.local`).
        // See docs/plan/username-lowercase.md § Design decision 5.
        let username = User::validate_username(&dto.username).map_err(|e| {
            DomainError::new(ErrorKind::InvalidInput, "User", format!("Username: {e}"))
        })?;

        // Check for duplicate username
        if self
            .user_storage
            .get_user_by_username(&username)
            .await
            .is_ok()
        {
            return Err(DomainError::new(
                ErrorKind::AlreadyExists,
                "User",
                format!("User '{username}' already exists"),
            ));
        }

        // Email: use provided or generate placeholder from the
        // canonical (lowercase) username.
        let email = dto
            .email
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| format!("{username}@oxicloud.local"));

        // Check email uniqueness
        if self.user_storage.get_user_by_email(&email).await.is_ok() {
            return Err(DomainError::new(
                ErrorKind::AlreadyExists,
                "User",
                format!("Email '{}' is already registered", email),
            ));
        }

        // Validate password
        if !dto.sso_pending {
            self.require_password_length(&dto.password)?;
        }

        // Determine role. Omitting `role` means "regular user" — the
        // documented default. Every typed variant is allowed to pass
        // through here; the policy decisions are left to the rank
        // check below:
        //
        //   - `Owner` reaches the `caller_role.outranks(role)` guard,
        //     which refuses the create with 403 `AccessDenied` because
        //     an owner does not outrank another owner (strict
        //     comparison). Short-circuiting here with 400 would mask
        //     that "the policy is about hierarchy, not about input
        //     being malformed" distinction the admin UI uses to
        //     branch the error UX.
        //   - `Admin` / `User` fall through to the same rank check
        //     with the same semantics.
        let role = match dto.role {
            None => UserRole::User,
            Some(UserRoleDto::Admin) => UserRole::Admin,
            Some(UserRoleDto::User) => UserRole::User,
            Some(UserRoleDto::Owner) => UserRole::Owner,
        };

        // You may only create an account you could subsequently administer.
        // Without this an admin could mint a peer admin — an account they
        // are then forbidden to demote, deactivate or delete — which is a
        // way around the hierarchy rather than an exception to it. Creating
        // an owner is refused for every caller: ownership moves only
        // through transfer.
        let caller_role = self.get_user_flags(caller_id).await?.role;
        if !caller_role.outranks(role) {
            tracing::info!(
                target: "audit",
                event = "user.admin_create_rejected",
                reason = "does_not_outrank_requested_role",
                caller_id = %caller_id,
                caller_role = %caller_role,
                requested_role = %role,
                "👮🏻‍♂️ user creation refused: {caller_role} cannot create a {role}",
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "User",
                format!("Insufficient privileges: a {caller_role} cannot create a {role}."),
            ));
        }

        let is_external = dto.is_external.unwrap_or(false);
        if dto.sso_pending && (role != UserRole::User || is_external || !dto.password.is_empty()) {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "SSO pre-provisioning requires an internal regular user without a password",
            ));
        }

        // Forbid external + admin combo. The DB `users_external_not_admin`
        // CHECK constraint would catch this too, but a 400 with an
        // explanatory message is friendlier than a generic 500 from a
        // constraint violation. See the CHECK definition in
        // migrations/20260612000002_auth_users_is_external.sql for the
        // rationale.
        if is_external && role.is_privileged() {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!(
                    "External users cannot hold the {role} role. To grant an external \
                     user a privileged role, first convert them to internal (set \
                     is_external = false), then update the role separately."
                ),
            ));
        }

        // External users never own storage. The DB `users_external_no_storage`
        // CHECK constraint enforces this; setting quota=0 here keeps the
        // domain consistent and matches `User::new(..., is_external = true)`.
        let quota = if is_external {
            0
        } else {
            dto.quota_bytes.unwrap_or_else(|| self.capped_quota(&role))
        };

        let password_hash = if dto.sso_pending {
            None
        } else {
            Some(self.password_hasher.hash_password(&dto.password).await?)
        };

        // Create domain entity. External users are created with
        // is_external=true and role forced to User (the admin+external
        // combo was rejected above). For external users the supplied
        // password hash is persisted so the audit trail is preserved,
        // even though they authenticate via magic-link / OIDC.
        let user = if is_external {
            User::new(
                email,
                Some(username.clone()),
                password_hash,
                None, // federation_kind: admin-created external, no federation link yet
                None, // federation_issuer
                None, // federation_subject
                UserRole::User,
                0,
                true,
            )
        } else {
            User::new(
                email,
                Some(username.clone()),
                password_hash,
                None, // federation_kind: admin-created local user
                None, // federation_issuer
                None, // federation_subject
                role,
                quota,
                false,
            )
        }
        .map_err(|e| {
            DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                format!("Error creating user: {}", e),
            )
        })?;

        // Admin fiat counts as verification. When
        // `OXICLOUD_REQUIRE_VERIFIED_EMAIL` is set, admin-created users
        // still get to log in without a magic-link round-trip — the
        // operator explicitly vouched for the address at creation. This
        // mirrors the OIDC-JIT convention (see `redeem_pending_oidc_token`
        // and `login_oidc_callback` which also stamp
        // `email_verified_at` on first sight).
        let mut user = user;
        user.mark_email_verified();

        // Persist
        let created = if dto.sso_pending {
            self.user_storage.create_sso_pending_user(user).await?
        } else {
            self.user_storage.create_user(user).await?
        };

        // Deactivate if requested (User::new always sets active=true)
        if let Some(false) = dto.active {
            self.user_storage
                .set_user_active_status(created.id(), false)
                .await?;
        }

        // Lifecycle: PersonalDriveLifecycleHook handles the home-folder
        // provisioning (idempotent + short-circuits on is_external).
        // Audit logs the creation event.
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_created(&created).await;
        }

        tracing::info!(
            "Admin created user: {} ({}, is_external={})",
            dto.username,
            created.id(),
            created.is_external()
        );
        // Return `FullUserDto` — same shape as `GET /api/admin/users/{id}`
        // and one row of the admin list. Admin surfaces uniformly return
        // FullUserDto so the SPA / test asserts don't need to know which
        // admin endpoint they came from. Fresh user has no session yet
        // (`is_online = false`) and no OPAQUE registration; `has_password`
        // reflects whatever the admin passed in the DTO.
        let created_id = created.id();
        let (user, flags) =
            UserStoragePort::get_user_with_derived_flags(&*self.user_storage, created_id).await?;
        Ok(FullUserDto::build(user, flags))
    }

    /// Admin-only: reset a user's password.
    pub async fn admin_reset_password(
        &self,
        caller_id: Uuid,
        user_id: Uuid,
        new_password: &str,
    ) -> Result<(), DomainError> {
        self.require_can_modify(caller_id, user_id).await?;

        // Block password reset for OIDC-provisioned users
        let user = self.user_storage.get_user_by_id(user_id).await?;
        if user.is_oidc_user() {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "Auth",
                "Cannot reset password for SSO/OIDC accounts. The user's password is managed by their identity provider.",
            ));
        }

        self.require_password_length(new_password)?;
        let hash = self.password_hasher.hash_password(new_password).await?;
        self.user_storage.change_password(user_id, &hash).await?;

        // Mark the admin-picked password as temporary so the user gets
        // prompted to pick their own on next login. Two branches:
        //
        //   * OPAQUE wired: `clear_registration` is the atomic write
        //     that (a) NULLs the OPAQUE envelope + migration mark so
        //     the migrated user drops back to legacy login (the old
        //     envelope is bound to the OLD passphrase and would fail
        //     OPAQUE KE3), and (b) sets `force_password_change`.
        //     Silent-migration on the next legacy login re-mints a
        //     fresh envelope bound to the admin's new password; the
        //     force flag then routes the SPA to change-password.
        //
        //   * OPAQUE off: no envelope to invalidate; just flip the
        //     force flag directly via user_storage. Same downstream
        //     behaviour — SPA sees force_password_change=true on
        //     the next login response and routes accordingly.
        //
        // Both writes are non-fatal (logged at warn on failure): the
        // password reset itself succeeded, and a stale force flag is
        // recoverable on the next admin reset.
        if let Some(opaque) = self.opaque_repo.as_ref() {
            if let Err(e) = opaque.clear_registration(user_id).await {
                tracing::warn!(
                    target: "audit",
                    event = "auth.admin_reset_opaque_clear_failed",
                    user_id = %user_id,
                    error = %e,
                    "OPAQUE clear_registration failed during admin password reset — \
                     force flag + envelope invalidation deferred to next opportunity"
                );
            }
        } else if let Err(e) = self.user_storage.set_force_password_change(user_id).await {
            tracing::warn!(
                target: "audit",
                event = "auth.admin_reset_force_flag_failed",
                user_id = %user_id,
                error = %e,
                "set_force_password_change failed during admin password reset — \
                 user will not be prompted to change from admin's temp password"
            );
        }

        // Invalidate all existing sessions so the user must re-login
        // with the new password.  Mirrors the behaviour of change_password().
        self.session_storage
            .revoke_all_user_sessions(user_id)
            .await?;

        // And stamp the cutoff, so "must re-login" is true immediately
        // rather than once each access token expires. This one matters
        // most of the three: an admin resetting a password is often
        // responding to a compromise, and an attacker holding a live
        // access token kept using it for the rest of the hour.
        self.stamp_revocation_cutoff(user_id).await;

        // Evict the cached UserFlags row so the next authenticated
        // request from this user (on their next session) sees the
        // updated force_password_change value without waiting for
        // the 30s TTL. The middleware
        // `require_no_password_change_pending` reads from this cache
        // — a stale FALSE would keep the API open to the admin's
        // temp-password holder until the TTL rolled over.
        self.user_flags_cache.invalidate(&user_id).await;

        // Same reasoning as `change_password`, and more urgent: an admin
        // resetting a password is usually responding to a compromise or a
        // lost account, so credentials derived from the old password must
        // not keep syncing. The user re-enables what they recognise.
        self.disable_app_passwords_after_password_change(user_id, "admin_reset_password")
            .await;

        tracing::info!(
            target: "audit",
            event = "auth.admin_reset_password",
            user_id = %user_id,
            opaque_wired = self.opaque_repo.is_some(),
            "👮🏻‍♂️ Admin reset password — sessions revoked, force-change flag set"
        );
        Ok(())
    }

    /// Get a single user by ID (for admin panel).
    ///
    /// Returns `FullUserDto` — same shape as one row of
    /// `/api/admin/users` — so admin single-user views (detail modal,
    /// per-user edit page) render the same fields the list surfaces.
    /// The single-row admin view is the canonical observation surface
    /// for admin-visible signals like `email_verified_at` /
    /// `has_password` / `opaque_registered` / `last_login_at` — none
    /// of which live on the peer-view `PublicUserDto`. See
    /// `docs/plan/userdto-refactor.md`.
    pub async fn get_user_admin(&self, user_id: Uuid) -> Result<FullUserDto, DomainError> {
        let (user, flags) =
            UserStoragePort::get_user_with_derived_flags(&*self.user_storage, user_id).await?;
        Ok(FullUserDto::build(user, flags))
    }

    /// Delete a user by ID (admin only).
    ///
    /// Runs the whole flow in a single transaction so the lifecycle
    /// hooks (`SessionRevocationLifecycleHook` revoking sessions with
    /// audit, `AuthzCacheLifecycleHook` invalidating the Moka cache,
    /// `PersonalDriveLifecycleHook` for future trash policy, …) can do
    /// their work atomically with the user DELETE. If any hook returns
    /// `Err`, the transaction rolls back and the user remains intact.
    pub async fn delete_user_admin(
        &self,
        caller_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        // Irreversible and self-inflicted: refuse regardless of rank.
        if caller_id == user_id {
            tracing::info!(
                target: "audit",
                event = "user.delete_rejected",
                reason = "self_target",
                caller_id = %caller_id,
                "👮🏻‍♂️ delete refused: callers cannot delete their own account",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "You cannot delete your own account.",
            ));
        }
        self.require_can_modify(caller_id, user_id).await?;

        let user = self.user_storage.get_user_by_id(user_id).await?;
        tracing::info!(
            "Admin deleting user: {} ({})",
            user.display_for_audit(),
            user_id
        );

        let mut tx = self
            .user_storage
            .pool()
            .begin()
            .await
            .map_err(|e| DomainError::internal_error("Auth", format!("begin tx: {}", e)))?;

        // Hooks run inside the tx, BEFORE the user DELETE. They see the
        // row still present and can write cleanup queries against the
        // same tx (e.g. session revocation with per-session audit).
        if let Some(lc) = &self.user_lifecycle {
            lc.dispatch_deleted(&user, DeletionMode::AdminDelete, &mut tx)
                .await?;
        }

        // Now the DELETE — FK CASCADE handles the downstream cleanup
        // (sessions, folders, files, …) for anything the hooks didn't
        // explicitly remove.
        sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::internal_error("Auth", format!("delete user: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| DomainError::internal_error("Auth", format!("commit: {}", e)))?;

        Ok(())
    }

    /// Activate or deactivate a user (admin only).
    ///
    /// **Reactivation collision handling** — when a deactivated account
    /// holds a mixed-case username from before the lowercase-usernames
    /// migration (its row was skipped by that migration precisely
    /// because it was deactivated), reactivating it can produce a
    /// username collision if `LOWER(other.username) == LOWER(this.username)`
    /// for an active row. We resolve the collision by:
    ///
    /// 1. Re-normalising via `User::set_username` (returns the
    ///    canonical lowercase form on success).
    /// 2. If the canonical form is already taken by another active
    ///    row, probe `<lower>-2`, `-3`, … via the shared
    ///    `find_free_username_suffix` helper.
    /// 3. Persist the resolved name BEFORE flipping `active = true`
    ///    so no time window has two-active-users with the same
    ///    lowercase form.
    ///
    /// See `docs/plan/username-lowercase.md § Design decision 7`.
    /// Without this, un-soft-deleting the only pre-migration
    /// mixed-case survivor would refuse-to-boot on the next restart.
    pub async fn set_user_active(
        &self,
        caller_id: Uuid,
        user_id: Uuid,
        active: bool,
    ) -> Result<(), DomainError> {
        // Asymmetric on purpose, preserving the guard this replaced:
        // deactivating yourself locks you out, while activating an
        // account you are already authenticated on is a no-op worth
        // nobody's error message.
        if caller_id == user_id && !active {
            tracing::info!(
                target: "audit",
                event = "user.deactivate_rejected",
                reason = "self_target",
                caller_id = %caller_id,
                "👮🏻‍♂️ deactivate refused: callers cannot deactivate themselves",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "You cannot deactivate your own account.",
            ));
        }
        self.require_can_modify(caller_id, user_id).await?;

        // Only the activate direction needs the collision-resolution
        // dance — deactivation just flips a bit.
        if active {
            self.resolve_reactivation_collision(user_id).await?;
        }
        self.user_storage
            .set_user_active_status(user_id, active)
            .await?;
        self.user_flags_cache.invalidate(&user_id).await;
        Ok(())
    }

    /// Pre-flight for `set_user_active(active = true)`: ensures the
    /// target user's username is canonical (lowercase) AND unique
    /// against currently-active accounts. Renames the target row if
    /// either invariant would break.
    ///
    /// NULL usernames (OPAQUE-migrated accounts) are a no-op — nothing
    /// to normalise, nothing to collide.
    async fn resolve_reactivation_collision(&self, user_id: Uuid) -> Result<(), DomainError> {
        let target = self.user_storage.get_user_by_id(user_id).await?;
        let Some(current) = target.username().map(str::to_string) else {
            return Ok(());
        };

        let canonical = current.to_ascii_lowercase();

        // Look for another ACTIVE user holding the canonical form.
        // The migration CLI's `find_free_username_suffix` probes
        // directly via a pool; here we don't have the pool
        // (`AuthApplicationService` holds a `dyn UserRepository`
        // trait object). Use `get_user_by_username` — the repo
        // normalises input to lowercase before bind, so this
        // resolves against the canonical row.
        let collision = self
            .user_storage
            .get_user_by_username(&canonical)
            .await
            .ok()
            .filter(|other| other.id() != user_id && other.is_active());

        let chosen_name = match collision {
            None => canonical,
            Some(_) => {
                // Collision — probe `<canonical>-2`, `-3`, … via
                // repository lookups. Same shape as the migration
                // CLI's `find_free_username_suffix`, just against
                // the repo trait instead of a raw pool. Both paths
                // agree by construction on the numbering scheme.
                //
                // Cap at 10_000 (matches the shared helper's cap —
                // see `docs/plan/username-lowercase.md § 3. Suffix-
                // collision robustness`). Reaching the cap means
                // the account universe has an anomaly worth
                // investigating; loud abort beats silent truncation.
                const SUFFIX_PROBE_CAP: i32 = 10_000;
                let mut chosen: Option<String> = None;
                for n in 2..=SUFFIX_PROBE_CAP {
                    let candidate = format!("{canonical}-{n}");
                    match self.user_storage.get_user_by_username(&candidate).await {
                        Ok(_) => continue,
                        Err(_) => {
                            chosen = Some(candidate);
                            break;
                        }
                    }
                }
                let suffixed = chosen.ok_or_else(|| {
                    DomainError::internal_error(
                        "User",
                        format!(
                            "reactivation-collision suffix probe exhausted \
                             {SUFFIX_PROBE_CAP} candidates for base '{canonical}'"
                        ),
                    )
                })?;
                tracing::info!(
                    target: "audit",
                    event = "user.reactivation_renamed",
                    reason = "collision_with_active",
                    target_id = %user_id,
                    from = %current,
                    to = %suffixed,
                    "🔄 user reactivation renamed to avoid username collision",
                );
                suffixed
            }
        };

        if target.username() != Some(chosen_name.as_str()) {
            let mut renamed = target;
            renamed
                .set_username(chosen_name)
                .map_err(|e| DomainError::internal_error("User", format!("set_username: {e}")))?;
            self.user_storage.update_user(renamed).await?;
        }
        Ok(())
    }

    /// Change user role (admin only).
    ///
    /// Assignable roles are `"admin"` and `"user"` — **`"owner"` is not
    /// assignable here.** Ownership moves only through the dedicated
    /// transfer flow, which swaps both rows in one transaction; conferring
    /// it through this endpoint would create a second owner and trip
    /// `idx_users_single_owner` with an opaque constraint error.
    ///
    /// The current owner is equally not a valid *target*: demoting them
    /// would leave the instance ownerless, and the demoted owner could not
    /// reach `/api/admin` to undo it. Recovery would need the CLI.
    ///
    /// Refuses a privileged role when the target is external (grant-only).
    /// The DB CHECK `users_external_not_privileged` would also refuse this
    /// at COMMIT, but surfacing it here yields a clean `InvalidInput` error
    /// with an audit line naming the reason, instead of a bare
    /// constraint-violation stringified out of Postgres.
    pub async fn change_user_role(
        &self,
        caller_id: Uuid,
        user_id: Uuid,
        role: UserRoleDto,
    ) -> Result<(), DomainError> {
        // Your own role is not yours to set, at any rank. Kept separate
        // from the hierarchy check because it is a self rule, not a
        // ranking one — an owner is equally forbidden from demoting
        // themselves here (that is what transfer-ownership is for).
        if caller_id == user_id {
            tracing::info!(
                target: "audit",
                event = "user.role_change_rejected",
                reason = "self_target",
                caller_id = %caller_id,
                "👮🏻‍♂️ role change refused: callers cannot change their own role",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "You cannot change your own role.",
            ));
        }
        self.require_can_modify(caller_id, user_id).await?;

        let requested = match role {
            UserRoleDto::Admin => UserRole::Admin,
            UserRoleDto::User => UserRole::User,
            UserRoleDto::Owner => {
                return Err(DomainError::new(
                    ErrorKind::InvalidInput,
                    "User",
                    "Owner cannot be assigned through this endpoint. \
                     Use transfer-ownership instead."
                        .to_string(),
                ));
            }
        };

        let target = self.user_storage.get_user_by_id(user_id).await?;

        if target.role() == UserRole::Owner {
            tracing::info!(
                target: "audit",
                event = "user.role_change_rejected",
                reason = "target_is_owner",
                target_id = %user_id,
                "👮🏻‍♂️ role change refused: the server owner cannot be demoted here",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "The server owner's role cannot be changed here. Transfer ownership instead.",
            ));
        }

        if requested.is_privileged() && target.is_external() {
            tracing::info!(
                target: "audit",
                event = "user.role_change_rejected",
                reason = "external_cannot_be_privileged",
                target_id = %user_id,
                requested_role = %requested,
                "👮🏻‍♂️ role change refused: external users cannot hold a privileged role",
            );
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "External accounts cannot hold a privileged role. Promote the user to internal first.",
            ));
        }

        self.user_storage
            .change_role(user_id, requested.as_str())
            .await?;
        self.user_flags_cache.invalidate(&user_id).await;
        Ok(())
    }

    /// Update user's storage quota (admin only)
    pub async fn update_user_quota(
        &self,
        caller_id: Uuid,
        user_id: Uuid,
        quota_bytes: i64,
    ) -> Result<(), DomainError> {
        self.require_can_modify(caller_id, user_id).await?;

        if quota_bytes < 0 {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "User",
                "Quota must be non-negative".to_string(),
            ));
        }
        self.user_storage
            .update_storage_quota(user_id, quota_bytes)
            .await
    }

    /// Check if a user has enough quota for an upload of the given size
    pub async fn check_quota(
        &self,
        user_id: Uuid,
        additional_bytes: i64,
    ) -> Result<bool, DomainError> {
        let user = self.user_storage.get_user_by_id(user_id).await?;
        let quota = user.storage_quota_bytes();
        if quota <= 0 {
            // 0 or negative means unlimited
            return Ok(true);
        }
        Ok(user.storage_used_bytes() + additional_bytes <= quota)
    }

    /// Count users efficiently
    pub async fn count_users_efficient(&self) -> Result<i64, DomainError> {
        self.user_storage.count_users().await
    }

    // ========================================================================
    // OIDC Methods
    // ========================================================================

    /// Mint state + nonce + PKCE, store the pending flow with the redirect
    /// entry chosen for `origin`, and build the authorize URL.
    async fn begin_oidc_flow(
        &self,
        oidc: &OidcService,
        nc_flow_token: Option<String>,
        intent: FlowIntent,
        origin: Option<&str>,
    ) -> Result<OidcFlowStart, DomainError> {
        use rand_core::{OsRng, RngCore};
        use sha2::{Digest, Sha256};
        let random_hex = || {
            let mut b = [0u8; 32];
            OsRng.fill_bytes(&mut b);
            b
        };
        let state_token = hex::encode(random_hex());
        let nonce = hex::encode(random_hex());
        let browser_nonce = hex::encode(random_hex());
        let pkce_verifier = base64_url_encode(&random_hex());
        let pkce_challenge = base64_url_encode(&Sha256::digest(pkce_verifier.as_bytes()));
        let redirect = self
            .oidc_config()
            .map(|c| c.redirect_for_origin(origin))
            .ok_or_else(|| {
                DomainError::new(
                    ErrorKind::InternalError,
                    "OIDC",
                    "OIDC config not available",
                )
            })?;

        let authorize_url = oidc
            .get_authorize_url(&state_token, &nonce, &pkce_challenge, &redirect.uri)
            .await?;
        // Stored only once the URL exists (auto-expires after 10 min via moka TTL).
        self.pending_oidc_flows.insert(
            state_token.clone(),
            PendingOidcFlow {
                pkce_verifier,
                nonce,
                nc_flow_token,
                intent,
                redirect_uri: redirect.uri.clone(),
                browser_nonce: browser_nonce.clone(),
            },
        );
        Ok(OidcFlowStart {
            authorize_url,
            state: state_token,
            browser_nonce,
            redirect,
        })
    }

    /// Prepare the OIDC authorization flow: generates CSRF state, PKCE pair,
    /// nonce, stores them in pending_oidc_flows, and returns the authorize URL.
    /// Begin an OIDC authorize redirect.
    ///
    /// `pending_flow` is a continuation to carry through the IdP round trip,
    /// stored against the OIDC state so [`oidc_callback`] can hand it back
    /// to the SPA. A NextCloud pairing is the only kind today.
    ///
    /// **It rides in the STATE, not in a redirect parameter**, which is what
    /// keeps it out of the user's hands: the browser never carries it to the
    /// IdP and back, so nothing a caller sends can swap one pairing for
    /// another on the return leg.
    pub async fn prepare_oidc_authorize(
        &self,
        pending_flow: Option<&str>,
        origin: Option<&str>,
    ) -> Result<OidcFlowStart, DomainError> {
        let oidc = self.oidc_service().ok_or_else(|| {
            DomainError::new(
                ErrorKind::InternalError,
                "OIDC",
                "OIDC service not configured",
            )
        })?;

        let flow = self
            .begin_oidc_flow(
                &oidc,
                pending_flow.map(str::to_string),
                FlowIntent::Login,
                origin,
            )
            .await?;

        tracing::info!(
            "OIDC authorize flow prepared (state={}...)",
            &flow.state[..8]
        );

        Ok(flow)
    }

    /// Prepare an OIDC authorize flow for the SELF-SERVICE LINK path.
    /// Same PKCE + nonce dance as `prepare_oidc_authorize`, but the
    /// pending-flow entry carries `FlowIntent::Link { user_id }` so the
    /// callback branches to the link handler instead of the login one.
    ///
    /// The caller MUST have already authenticated the user (this method
    /// takes user_id from the current session context). See
    /// docs/plan/oidc-account-linking.md § UX flow — link.
    pub async fn prepare_oidc_link(
        &self,
        user_id: Uuid,
        origin: Option<&str>,
    ) -> Result<OidcFlowStart, DomainError> {
        let oidc = self.oidc_service().ok_or_else(|| {
            DomainError::new(
                ErrorKind::InternalError,
                "OIDC",
                "OIDC service not configured",
            )
        })?;

        // Anti-scope-creep pre-check: refuse if the user is already
        // linked. Callers get an immediate error rather than round-
        // tripping through the IdP just to be refused at callback time.
        // (The callback still re-checks — this is a UX shortcut, not
        // the source of truth.)
        let user = self.user_storage.get_user_by_id(user_id).await?;
        if user.federation_kind().is_some() {
            return Err(DomainError::new(
                ErrorKind::AlreadyExists,
                "Federation",
                "This user is already linked to a federation identity. \
                 Unlink first before re-linking.",
            ));
        }

        let flow = self
            .begin_oidc_flow(&oidc, None, FlowIntent::Link { user_id }, origin)
            .await?;

        tracing::info!(
            target: "audit",
            event = "federation.link_started",
            user_id = %user_id,
            "🔗 self-service OIDC link flow initiated"
        );

        Ok(flow)
    }

    /// Detach the current OIDC identity from a user. Refuses if the
    /// user has no other authentication credential — otherwise the
    /// user would lock themselves out of their own account.
    ///
    /// "Other credential" = local password OR OPAQUE envelope on file.
    /// Magic-link doesn't count as a safe fallback: the OIDC-master
    /// rule refuses magic-link for OIDC-linked users, so its behavior
    /// FLIPS after unlink, creating surprise; and it depends on SMTP
    /// wiring which may not be present. See
    /// docs/plan/oidc-account-linking.md § Unlink refusal.
    /// Run the safety checks + UPDATE for the self-service link flow.
    /// Called from `oidc_callback` when `FlowIntent::Link { user_id }`
    /// was set at flow-start time. Returns `OidcCallbackResult` variants
    /// that the handler translates to a redirect (LinkCompleted →
    /// `/profile?linked=1`, LinkRefused → `/profile?link_error=<key>`).
    ///
    /// Safety checks (all refusals are wire-visible as `link_error=`):
    /// - Session valid — target user exists (state's user_id points to
    ///   a real row). If not, `session_expired`.
    /// - IdP provided an email — else `email_not_provided`.
    /// - Emails match under normalize_email_for_link — else
    ///   `email_mismatch`.
    /// - Identity `(kind, iss, sub)` not already linked to a DIFFERENT
    ///   user — else `already_linked_elsewhere`.
    /// - Current user isn't already linked to a DIFFERENT identity —
    ///   else `already_linked`. Same identity → idempotent success.
    async fn complete_oidc_link(
        &self,
        user_id: Uuid,
        claims: &OidcIdClaims,
    ) -> Result<OidcCallbackResult, DomainError> {
        use crate::common::text::normalize_email_for_link;

        // 1. Session validity — the target user must still exist.
        let user = match self.user_storage.get_user_by_id(user_id).await {
            Ok(u) => u,
            Err(_) => {
                tracing::info!(
                    target: "audit",
                    event = "federation.link_refused",
                    user_id = %user_id,
                    reason = "session_expired",
                    "🔗 link refused — target user not found (session may have ended)",
                );
                return Ok(OidcCallbackResult::LinkRefused {
                    reason: "session_expired",
                });
            }
        };

        // 2. IdP must provide an email — without it we can't verify
        //    ownership.
        let idp_email = match claims.email.as_ref() {
            Some(e) => e,
            None => {
                tracing::info!(
                    target: "audit",
                    event = "federation.link_refused",
                    user_id = %user_id,
                    reason = "email_not_provided",
                    "🔗 link refused — IdP did not return an email claim",
                );
                return Ok(OidcCallbackResult::LinkRefused {
                    reason: "email_not_provided",
                });
            }
        };

        // 3. Email match under +alias normalization.
        if normalize_email_for_link(idp_email) != normalize_email_for_link(user.email()) {
            tracing::info!(
                target: "audit",
                event = "federation.link_refused",
                user_id = %user_id,
                reason = "email_mismatch",
                oxicloud_email_normalized = %normalize_email_for_link(user.email()),
                idp_email_normalized = %normalize_email_for_link(idp_email),
                "🔗 link refused — IdP email doesn't match OxiCloud user email",
            );
            return Ok(OidcCallbackResult::LinkRefused {
                reason: "email_mismatch",
            });
        }

        // 4. Idempotent-if-same / refuse-if-different: check the current
        //    user's link state before we touch it.
        match (
            user.federation_kind(),
            user.federation_issuer(),
            user.federation_subject(),
        ) {
            (None, None, None) => {
                // Fresh — proceed to link.
            }
            (Some(kind), Some(iss), Some(sub))
                if kind.as_str() == "oidc" && iss == claims.iss && sub == claims.sub =>
            {
                // Same identity → idempotent no-op success.
                tracing::info!(
                    target: "audit",
                    event = "federation.link_completed",
                    user_id = %user_id,
                    reason = "idempotent_repeat",
                    federation_issuer = %claims.iss,
                    federation_subject = %claims.sub,
                    "🔗 link no-op — user already linked to this same identity",
                );
                return Ok(OidcCallbackResult::LinkCompleted { user_id });
            }
            _ => {
                tracing::info!(
                    target: "audit",
                    event = "federation.link_refused",
                    user_id = %user_id,
                    reason = "already_linked",
                    "🔗 link refused — user already linked to a different identity; unlink first",
                );
                return Ok(OidcCallbackResult::LinkRefused {
                    reason: "already_linked",
                });
            }
        }

        // 5. Identity not already linked to a DIFFERENT user. The
        //    UNIQUE(kind, issuer, subject) index would catch this at
        //    UPDATE time via link_federation_identity's AlreadyExists
        //    error, but we pre-check to emit a clean audit line and
        //    avoid the "AlreadyExists on user" confusion in the
        //    downstream error mapping.
        if let Ok(other) = self
            .user_storage
            .get_user_by_federation_subject(&claims.iss, &claims.sub)
            .await
            && other.id() != user_id
        {
            tracing::info!(
                target: "audit",
                event = "federation.link_refused",
                user_id = %user_id,
                other_user_id = %other.id(),
                reason = "already_linked_elsewhere",
                "🔗 link refused — this OIDC identity is already linked to a different OxiCloud user",
            );
            return Ok(OidcCallbackResult::LinkRefused {
                reason: "already_linked_elsewhere",
            });
        }

        // All checks passed — commit the link.
        self.user_storage
            .link_federation_identity(user_id, "oidc", &claims.iss, &claims.sub)
            .await?;

        tracing::info!(
            target: "audit",
            event = "federation.link_completed",
            user_id = %user_id,
            federation_kind = "oidc",
            federation_issuer = %claims.iss,
            federation_subject = %claims.sub,
            "🔗 self-service OIDC link completed",
        );

        Ok(OidcCallbackResult::LinkCompleted { user_id })
    }

    pub async fn unlink_oidc(&self, user_id: Uuid) -> Result<(), DomainError> {
        let user = self.user_storage.get_user_by_id(user_id).await?;

        // Idempotent: unlinking an already-unlinked user is a success.
        if user.federation_kind().is_none() {
            tracing::info!(
                target: "audit",
                event = "federation.unlinked",
                user_id = %user_id,
                already_unlinked = true,
                "🔗 unlink no-op — user was not linked"
            );
            return Ok(());
        }

        // The guard. `has_password` reads password_hash.is_some();
        // `opaque_registered` needs a separate lookup because the User
        // entity doesn't carry that flag today. We do that as a
        // targeted query rather than dragging the full opaque_envelope
        // column across the wire.
        let opaque_registered = self.user_storage.is_opaque_registered(user_id).await?;
        if !user.has_password() && !opaque_registered {
            tracing::info!(
                target: "audit",
                event = "federation.unlink_refused",
                user_id = %user_id,
                reason = "no_alternative_auth",
                "👮🏻‍♂️ unlink refused — user has no password/OPAQUE fallback"
            );
            return Err(DomainError::new(
                ErrorKind::AccessDenied,
                "Federation",
                "Cannot unlink — set a password first, or you will be locked out.",
            ));
        }

        self.user_storage
            .unlink_federation_identity(user_id)
            .await?;

        tracing::info!(
            target: "audit",
            event = "federation.unlinked",
            user_id = %user_id,
            "🔗 OIDC identity unlinked"
        );
        Ok(())
    }

    /// Resolve a callback's `state` for the browser presenting it.
    ///
    /// Checked before the flow is consumed, so a stranger opening the URL
    /// cannot burn the login of the browser that owns it.
    fn claim_oidc_flow(
        &self,
        state: &str,
        browser_nonce: Option<&str>,
    ) -> Result<OidcFlowClaim, DomainError> {
        let pending = self.pending_oidc_flows.get(state);
        let completed = self.completed_oidc_logins.get(state);
        let expected = pending
            .as_ref()
            .map(|f| f.browser_nonce.as_str())
            .or(completed.as_ref().map(|c| c.browser_nonce.as_str()));

        let reason = match expected {
            None => "invalid_or_expired_state",
            Some(expected) if browser_nonce != Some(expected) => "browser_mismatch",
            Some(_) => {
                if let Some(flow) = self.pending_oidc_flows.remove(state) {
                    return Ok(OidcFlowClaim::Fresh(flow));
                }
                match completed {
                    Some(done) => {
                        return Ok(OidcFlowClaim::Replay {
                            exchange_code: done.exchange_code,
                        });
                    }
                    // A concurrent duplicate consumed the flow just now.
                    None => "invalid_or_expired_state",
                }
            }
        };
        tracing::warn!(
            target: "audit",
            event = "oidc.callback_rejected",
            reason = reason,
            "👮🏻‍♂️ OIDC callback refused: state unknown, expired, or started in another browser",
        );
        Err(DomainError::new(
            ErrorKind::AccessDenied,
            "OIDC",
            "Invalid or expired OIDC state — possible CSRF attack. Please try logging in again.",
        ))
    }

    /// Handle the OIDC callback: validate CSRF state, exchange code with PKCE,
    /// validate ID token nonce, find or create user (JIT provisioning),
    /// issue internal tokens, and return a one-time exchange code.
    ///
    /// If the pending flow carries a Nextcloud flow token, this method returns
    /// `Err(NcOidcComplete { .. })` with a special error kind so the handler
    /// layer can complete the Nextcloud flow instead.
    pub async fn oidc_callback(
        &self,
        code: &str,
        state: &str,
        browser_nonce: Option<&str>,
        locale_registry: &crate::common::locale::LocaleRegistry,
        client_ip: Option<String>,
        user_agent: Option<String>,
    ) -> Result<OidcCallbackResult, DomainError> {
        // 0. Validate CSRF state + browser binding and retrieve PKCE verifier,
        //    nonce and optional NC token
        let PendingOidcFlow {
            pkce_verifier,
            nonce,
            nc_flow_token,
            intent,
            redirect_uri,
            browser_nonce,
        } = match self.claim_oidc_flow(state, browser_nonce)? {
            OidcFlowClaim::Fresh(flow) => flow,
            OidcFlowClaim::Replay { exchange_code } => {
                tracing::info!(
                    target: "audit",
                    event = "oidc.callback_replayed",
                    reason = "duplicate_callback",
                    "👮🏻‍♂️ Replayed a recently-completed OIDC login for a duplicate callback (consumed state)",
                );
                // No continuation on a REPLAY: the state entry that
                // held it was consumed by the first callback, and that
                // one already carried it. A replay is a duplicate
                // request, so the first response is the real one.
                return Ok(OidcCallbackResult::WebLogin {
                    exchange_code,
                    pending_flow: None,
                });
            }
        };

        // Clone the Arc and config out of the RwLock so we don't hold the lock across await points
        let (oidc, oidc_config) = {
            let state = self.oidc.read().unwrap();
            let svc = state.service.clone().ok_or_else(|| {
                DomainError::new(
                    ErrorKind::InternalError,
                    "OIDC",
                    "OIDC service not configured",
                )
            })?;
            let cfg = state.config.clone().ok_or_else(|| {
                DomainError::new(
                    ErrorKind::InternalError,
                    "OIDC",
                    "OIDC config not available",
                )
            })?;
            (svc, cfg)
        };

        // 1. Exchange authorization code for tokens (with PKCE verifier)
        let token_set = oidc
            .exchange_code(code, &pkce_verifier, &redirect_uri)
            .await?;

        // 2. Validate ID token and extract claims (with nonce verification)
        let claims = oidc
            .validate_id_token(&token_set.id_token, Some(&nonce))
            .await?;

        // 3. Try to enrich claims from UserInfo endpoint if email is missing
        let claims = if claims.email.is_none() {
            match oidc.fetch_user_info(&token_set.access_token).await {
                Ok(user_info) => OidcIdClaims {
                    email: user_info.email.or(claims.email),
                    preferred_username: user_info.preferred_username.or(claims.preferred_username),
                    name: user_info.name.or(claims.name),
                    given_name: user_info.given_name.or(claims.given_name),
                    family_name: user_info.family_name.or(claims.family_name),
                    email_verified: user_info.email_verified.or(claims.email_verified),
                    locale: user_info.locale.or(claims.locale),
                    groups: if user_info.groups.is_empty() {
                        claims.groups
                    } else {
                        user_info.groups
                    },
                    ..claims
                },
                Err(e) => {
                    tracing::warn!(
                        "Failed to fetch UserInfo (continuing with ID token claims): {}",
                        e
                    );
                    claims
                }
            }
        } else {
            claims
        };

        // ────────────────────────────────────────────────────────────
        // Flow-intent dispatch — if this callback was initiated by
        // the self-service link path (`POST /api/auth/oidc/link/start`),
        // divert here BEFORE the login-specific processing (email
        // verification gate / JIT / session mint). Login stays on the
        // fall-through path. See docs/plan/oidc-account-linking.md.
        // ────────────────────────────────────────────────────────────
        if let FlowIntent::Link {
            user_id: target_user_id,
        } = intent
        {
            return self.complete_oidc_link(target_user_id, &claims).await;
        }

        let provider_name = oidc.provider_name().to_string();
        // Email-verification gate. The operator flag
        // `OXICLOUD_REQUIRE_VERIFIED_EMAIL` is the master switch — an
        // operator who opts out is telling us they trust the configured
        // IdP end-to-end (e.g. corporate SSO where the directory already
        // vets identities out-of-band). Both rejection reasons collapse
        // to the same "flag off → accept" behaviour so the operator
        // lever means what it says.
        //
        // Two distinct signals are audit-logged even in the accept path
        // so operators can spot risky IdP behaviour after the fact:
        //
        //   Some(false)  → IdP is ACTIVELY asserting the email is
        //                  unverified. Riskier than absence: it's the
        //                  first-login takeover primitive (attacker
        //                  types victim's address into an IdP-with-no-
        //                  verify). Emit at info-level either way; the
        //                  reject branch adds `oidc.callback_rejected`,
        //                  the accept branch adds
        //                  `oidc.email_unverified_accepted` so operators
        //                  running with the flag off can still see the
        //                  underlying risky signal in the audit log.
        //   None         → IdP simply doesn't publish the claim.
        //                  Weaker signal; rejected only when the flag
        //                  is on. No audit line on the accept branch
        //                  (the absence of a signal is not itself a
        //                  signal — logging it would just be noise).
        //
        // We only evaluate when an email is present in the claims —
        // no email → nothing to verify (the JIT path synthesises a
        // placeholder later).
        if let Some(email) = &claims.email {
            let must_verify = self.require_verified_email();
            let decision = classify_email_verification(claims.email_verified, must_verify);
            if let Some(reason) = decision.reason {
                tracing::info!(
                    target: "audit",
                    event = if decision.reject { "oidc.callback_rejected" } else { "oidc.email_unverified_accepted" },
                    reason = reason,
                    provider = %provider_name,
                    email = %email,
                    "👮🏻‍♂️ OIDC callback: email-verification signal"
                );
            }
            if decision.reject {
                // Return `Ok(Rejected)` rather than `Err(AccessDenied)` so
                // the handler can map this specific `reason` to a distinct
                // `login_error=<key>` on the /login redirect — instead of
                // being lumped into the generic `callback_denied` bucket
                // (which shows a misleading "sign-in link expired" toast).
                // See `project_oidc_callback_error_specific_reasons` memory.
                //
                // `decision.reason` on a reject-branch is guaranteed Some
                // by `classify_email_verification`'s match arms; the fallback
                // to "callback_denied" defends against a future refactor
                // adding a reject branch without a reason (currently
                // unreachable).
                return Ok(OidcCallbackResult::Rejected {
                    reason: decision.reason.unwrap_or("callback_denied"),
                });
            }
        }

        // 4. Determine username and email
        let oidc_username = claims
            .preferred_username
            .clone()
            .or(claims.name.clone())
            .unwrap_or_else(|| format!("oidc_{}", &claims.sub[..8.min(claims.sub.len())]));
        // Placeholder-email fallback when the IdP omits `email` from
        // the claim set. Lowercase the local-part so the fake address
        // matches the storage convention for other placeholder-email
        // paths (see `admin_create_user`'s `<username>@oxicloud.local`).
        let oidc_email = claims
            .email
            .clone()
            .unwrap_or_else(|| format!("{}@oidc.local", oidc_username.to_ascii_lowercase()));

        // 5. Look up existing user by OIDC subject.
        //
        // Two-step lookup implements the Phase B lazy-rebind of the
        // federation-identity rename (docs/plan/ocm.md § Phase B):
        //   1. Canonical lookup keyed on the id_token's real `iss` claim.
        //      Post-migration this is what every fresh JIT row uses.
        //   2. Legacy fallback keyed on the OXICLOUD_OIDC_PROVIDER_NAME
        //      display label. Fires for rows minted before the rename.
        //      If the fallback hits, the row is rebound to the real iss
        //      before this branch returns — first login after upgrade
        //      self-heals the user; no admin action needed.
        // If both miss, JIT provisioning kicks in below and writes the
        // canonical value from the start.
        let canonical = self
            .user_storage
            .get_user_by_federation_subject(&claims.iss, &claims.sub)
            .await;
        let lookup_result = match canonical {
            Ok(u) => Ok(u),
            // Only fall through to the legacy lookup if the canonical one
            // said "not found" — treat all OTHER errors as fatal to avoid
            // masking DB failures with a lookup that would probably fail
            // the same way. NotFound is the only benign case here.
            Err(e) if e.kind == ErrorKind::NotFound => {
                self.user_storage
                    .get_user_by_federation_subject(&provider_name, &claims.sub)
                    .await
            }
            Err(e) => Err(e),
        };
        let user = match lookup_result {
            Ok(mut existing_user) => {
                // Lazy-rebind: if the row's stored issuer doesn't match
                // the real iss claim, update it now. Covers the legacy-
                // label case (fallback hit) AND any drift accumulated
                // during Phase A when JIT was still writing labels.
                // rebind_federation_issuer is a guarded UPDATE — same-value
                // no-op costs nothing.
                if existing_user.federation_issuer() != Some(claims.iss.as_str()) {
                    let old = existing_user
                        .federation_issuer()
                        .map(str::to_string)
                        .unwrap_or_default();
                    self.user_storage
                        .rebind_federation_issuer(existing_user.id(), &claims.iss)
                        .await?;
                    tracing::info!(
                        target: "audit",
                        event = "federation.issuer_rebound",
                        reason = "lazy_backfill",
                        user_id = %existing_user.id(),
                        federation_kind = "oidc",
                        old_issuer = %old,
                        new_issuer = %claims.iss,
                        "🔗 federation_issuer rebound from legacy label to true iss URL",
                    );
                }
                // User exists — dispatch login BEFORE register_login() so
                // hooks observe `last_login_at = None` on the very first
                // login (see tip #1 in the trait docstring).
                if let Some(lc) = &self.user_lifecycle {
                    lc.dispatch_login(&existing_user).await;
                }
                // Decide BEFORE mutating: the row just fetched already
                // carries the stored avatar + verification stamp, so the
                // repeat-login common case (same IdP picture, already
                // verified) skips the DB entirely — the old shape rewrote
                // all 17 columns per login, and even a guarded UPDATE
                // would ship the avatar over the wire just to compare it
                // (benches/ROUND12.md §3b).
                // Unconditional, because this condition cannot see the one
                // thing it now has to: `image_source`. A user whose stored
                // avatar already EQUALS the claim can still have the wrong
                // provenance — an account created before the column existed,
                // or by a build that did not stamp it — and this test skipped
                // the sync for exactly those rows, leaving them permanently
                // marked user-owned while the IdP supplied the picture.
                //
                // Nothing is lost by dropping it: the statements behind
                // `sync_oidc_login_profile` are each guarded in SQL, so the
                // repeat-login case still matches no rows and writes nothing
                // — no dead tuple, no WAL. The decision about whether a write
                // is needed now lives in ONE place, next to the rule it
                // implements, instead of being half here and half there.
                existing_user.register_login();
                // Only when the IdP sent one, mirroring what the DB does.
                // An unconditional set wrote `None` into the in-memory
                // entity while the row kept the user's own avatar, so the
                // response to THIS login reported no avatar for a user who
                // has one — a quiet lie that the next `/me` silently
                // corrected, which is the hardest kind to notice.
                if claims.picture.is_some() {
                    existing_user.set_image(claims.picture.clone());
                }
                // PR 23: retroactive email verification for OIDC users
                // who predate the column. The OIDC callback already
                // enforced `claims.email_verified == true` upstream, so
                // any user reaching this branch has a verified email
                // by the IdP's word; stamping is safe and idempotent.
                existing_user.mark_email_verified();
                // Narrow guarded sync instead of the 17-column row rewrite:
                // persists the IdP avatar + the verification stamp only
                // when either actually changed; `last_login_at` is stamped
                // by `create_session` at the end of this flow
                // (benches/ROUND12.md §3).
                self.user_storage
                    .sync_oidc_login_profile(existing_user.id(), claims.picture.as_deref())
                    .await?;
                existing_user
            }
            Err(e) if e.kind != ErrorKind::NotFound => return Err(e),
            Err(_) => {
                // User doesn't exist by federation subject — try to
                // match by email under the same normalization the
                // self-service link flow uses (lowercase + strip
                // `+alias`). Three possible outcomes:
                //   * 0 matches → JIT provision (existing branch).
                //   * 1 match  → run the auto-link decision tree.
                //   * >1 match → refuse `email_ambiguous`. Two local
                //     rows collapsing to the same normalized email
                //     (`alice@example.com` + `alice+work@example.com`)
                //     mean we can't safely pick one to auto-link;
                //     admin must resolve.
                let normalized = crate::common::text::normalize_email_for_link(&oidc_email);
                let mut candidates = Vec::new();
                for user in self
                    .user_storage
                    .list_users_by_normalized_email(&normalized)
                    .await?
                {
                    // An admin's pending SSO approval is independent of local
                    // credentials. Adding a fallback password must not revoke it.
                    let pending_sso = self.user_storage.is_sso_pending(user.id()).await?
                        && user.role() == UserRole::User
                        && user.is_active()
                        && !user.is_external();
                    let trusted = pending_sso
                        || local_email_trusted(
                            &user,
                            self.user_storage.is_opaque_registered(user.id()).await?,
                        );
                    candidates.push(LinkCandidate {
                        user,
                        pending_sso,
                        trusted,
                    });
                }
                // A squatter's unverified `victim+x@` row must not make the
                // victim's own account ambiguous.
                if candidates.iter().any(|c| c.trusted) {
                    candidates.retain(|c| c.trusted);
                }

                if candidates.len() > 1 {
                    tracing::warn!(
                        target: "audit",
                        event = "federation.auto_link_refused",
                        reason = "email_ambiguous",
                        normalized_email = %normalized,
                        candidate_count = candidates.len(),
                        "🔗 auto-link refused — multiple local users normalize to the IdP email",
                    );
                    return Ok(OidcCallbackResult::AutoLinkRefused {
                        reason: "email_ambiguous",
                    });
                }

                if let Some(LinkCandidate {
                    user: matched,
                    pending_sso,
                    trusted,
                }) = candidates.into_iter().next()
                {
                    // Auto-link decision tree — see
                    // docs/plan/oidc-account-linking.md § Auto-link.
                    if let Some(reason) = auto_link_refusal(
                        oidc_config.auto_link_email_match,
                        pending_sso,
                        claims.email_verified,
                        matched.federation_kind().is_none(),
                        trusted,
                    ) {
                        tracing::warn!(
                            target: "audit",
                            event = "federation.auto_link_refused",
                            user_id = %matched.id(),
                            reason = reason,
                            "🔗 auto-link refused",
                        );
                        // Ok(AutoLinkRefused) rather than Err(AlreadyExists)
                        // so the handler can map each reason to a distinct
                        // stable CamelCase error_type (AutoLinkDisabled /
                        // AutoLinkEmailNotVerified / AutoLinkAlreadyLinked-
                        // Elsewhere). Bubbling as a generic AlreadyExists
                        // would collapse all three reasons into "Already
                        // Exists" on the wire and leave the SPA without a
                        // switch arm for user-facing copy.
                        return Ok(OidcCallbackResult::AutoLinkRefused { reason });
                    }

                    // All checks passed — commit the auto-link, re-fetch
                    // to observe the fresh federation columns, then run
                    // the same login-side effects as the "existing user"
                    // arm above (lifecycle dispatch, register_login,
                    // avatar/verification sync).
                    if pending_sso {
                        self.user_storage
                            .claim_sso_pending_identity(
                                matched.id(),
                                &claims.iss,
                                &claims.sub,
                                &normalized,
                            )
                            .await?;
                    } else {
                        self.user_storage
                            .link_federation_identity(
                                matched.id(),
                                "oidc",
                                &claims.iss,
                                &claims.sub,
                            )
                            .await?;
                    }
                    tracing::info!(
                        target: "audit",
                        event = "federation.auto_linked",
                        reason = "email_match_verified",
                        user_id = %matched.id(),
                        federation_kind = "oidc",
                        federation_issuer = %claims.iss,
                        federation_subject = %claims.sub,
                        "🔗 OIDC identity auto-linked to existing local user via verified email match",
                    );
                    let mut linked_user = self.user_storage.get_user_by_id(matched.id()).await?;
                    if let Some(lc) = &self.user_lifecycle {
                        lc.dispatch_login(&linked_user).await;
                    }
                    linked_user.register_login();
                    linked_user.set_image(claims.picture.clone());
                    linked_user.mark_email_verified();
                    self.user_storage
                        .sync_oidc_login_profile(linked_user.id(), claims.picture.as_deref())
                        .await?;
                    // Yield the linked user — same shape as the
                    // Ok(existing_user) arm's tail expression.
                    linked_user
                } else {
                    // No email match — JIT provision (existing behavior).
                    if !oidc_config.auto_provision {
                        return Err(DomainError::new(
                            ErrorKind::AccessDenied,
                            "OIDC",
                            "Auto-provisioning is disabled. Contact admin to create your account.",
                        ));
                    }

                    // Determine role from OIDC groups
                    let role = self.map_oidc_role(&claims.groups, &oidc_config);

                    let quota = self.capped_quota(&role);

                    // Sanitize username: if it looks like an email, extract the local part
                    // (some OIDC providers like Keycloak use email as the preferred username)
                    let base_username = if oidc_username.contains('@') {
                        oidc_username.split('@').next().unwrap_or(&oidc_username)
                    } else {
                        &oidc_username
                    };

                    // Lowercase at JIT derivation. `validate_username` in
                    // `User::new` would lowercase too, but the collision
                    // check below (`get_user_by_username`) needs the
                    // canonical form BEFORE `User::new` is called —
                    // otherwise `Alice` from an IdP claim would look
                    // "free" against an `alice` row on the first pass
                    // and fail the DB unique constraint at INSERT time.
                    // See `docs/plan/username-lowercase.md § 2. OIDC JIT
                    // derivation`.
                    //
                    // ASCII-only by the char-filter below, so
                    // `to_ascii_lowercase()` is deterministic and
                    // locale-safe.
                    let mut username = base_username
                        .chars()
                        .filter(|c| {
                            c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.'
                        })
                        .take(32)
                        .collect::<String>()
                        .to_ascii_lowercase();

                    // Filter helper: removes any chars that are not valid in a username.
                    // Lowercases too so the collision-suffix path below writes canonical form.
                    let filter_username_chars = |s: &str| {
                        s.chars()
                            .filter(|c| {
                                c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.'
                            })
                            .take(32)
                            .collect::<String>()
                            .to_ascii_lowercase()
                    };

                    // Ensure minimum length (the padding suffix must also be filtered).
                    // Matches `User::validate_username` and the DB CHECK (2-64 chars).
                    if username.len() < 2 {
                        let filtered_sub = filter_username_chars(&claims.sub);
                        username = format!("user_{}", &filtered_sub[..filtered_sub.len().min(8)]);
                    }

                    // Check for username collision
                    if self
                        .user_storage
                        .get_user_by_username(&username)
                        .await
                        .is_ok()
                    {
                        let filtered_sub = filter_username_chars(&claims.sub);
                        let suffix = &filtered_sub[..filtered_sub.len().min(4)];
                        username = format!("{}_{}", &username[..username.len().min(27)], suffix);
                    }

                    let mut new_user = User::new(
                        oidc_email,
                        Some(username.clone()),
                        None,
                        Some(crate::domain::entities::user::FederationKind::Oidc),
                        // Phase B canonical value: the id_token's real `iss`
                        // claim (validated to equal discovery.issuer in
                        // OidcService). No more display-label writes at JIT —
                        // legacy rows are fixed via lazy rebind in the
                        // existing-user branch above.
                        Some(claims.iss.clone()),
                        Some(claims.sub.clone()),
                        role,
                        quota,
                        false,
                    )
                    .map_err(|e| {
                        DomainError::new(
                            ErrorKind::InvalidInput,
                            "OIDC",
                            format!("Failed to create OIDC user: {}", e),
                        )
                    })?;
                    new_user.set_image(claims.picture.clone());
                    new_user.set_given_name(claims.given_name.clone());
                    new_user.set_family_name(claims.family_name.clone());
                    // PR C: provision the user's preferred_locale from the
                    // OIDC `locale` claim AT JIT ONLY. Subsequent logins
                    // never re-apply this — a UI-driven choice ("I prefer
                    // English even though my IdP says fr-CA") must not be
                    // silently overwritten on the next sign-in. We validate
                    // the claim against the registry so an obscure or
                    // malformed code (e.g. `klingon`, `fr-FR-x-private`)
                    // doesn't end up stored only to fail at render time;
                    // unresolvable claims fall through to NULL → server
                    // default.
                    if let Some(claim) = claims.locale.as_deref()
                        && let Some(canonical) = locale_registry.parse(claim)
                    {
                        new_user.set_preferred_locale(Some(canonical.as_str().to_string()));
                    }
                    // PR 23: the OIDC callback rejected any caller upstream
                    // whose `email_verified` claim wasn't true, so users
                    // reaching this branch have an IdP-vetted email. Stamp
                    // the verification at JIT-create time.
                    new_user.mark_email_verified();

                    let created_user = self.user_storage.create_user(new_user).await?;

                    // Lifecycle: created (audit + home-folder provisioning) +
                    // login (no register_login() for a fresh OIDC user means
                    // `last_login_at` is naturally None → first-login detection
                    // works). PersonalDriveLifecycleHook creates the home folder.
                    if let Some(lc) = &self.user_lifecycle {
                        lc.dispatch_created(&created_user).await;
                        lc.dispatch_login(&created_user).await;
                    }

                    tracing::info!(
                        "OIDC user provisioned: {} (provider: {}, sub: {})",
                        created_user.id(),
                        provider_name,
                        claims.sub
                    );

                    created_user
                }
            }
        };

        let user = if let Some(role) = oidc_login_role(
            user.role(),
            user.is_external(),
            &claims.groups,
            &oidc_config,
        ) {
            self.user_storage
                .change_role(user.id(), role.as_str())
                .await?;
            self.user_flags_cache.invalidate(&user.id()).await;
            self.user_storage.get_user_by_id(user.id()).await?
        } else {
            user
        };

        // A pairing no longer branches here. It used to return EARLY — before
        // the session issuance below — so an SSO pairing never got a browser
        // session and the server minted the credential itself on a GET, with
        // no consent and nothing binding it to the browser that asked. Now it
        // falls through and rides back as a continuation on the normal login,
        // so SSO reaches the same grant step as every other method.
        if nc_flow_token.is_some() {
            tracing::info!(
                user = %user.display_for_audit(),
                "OIDC login successful, carrying a pending flow back to the SPA"
            );
        }

        // 6. Issue internal tokens (same as regular login). OIDC
        // callback is a GET redirect — no way to thread `dpop_jkt`
        // through the browser's redirect chain. Session is minted
        // unbound; the SPA calls `POST /api/auth/dpop/bind` post-
        // redirect to bind it (see Gate 3). Token accordingly ships
        // without `cnf.jkt`. Session constructed first so its id
        // feeds the token's `sid` claim.
        //
        // IdP-side credentials are validated by now; this gates the mint
        // on LOCAL account state. JIT provisioning above creates fresh
        // users as active, so it is load-bearing for returning federated
        // users an admin has since deactivated.
        //
        // It used to sit AFTER the session was built — harmless, since
        // nothing was persisted yet, but the proof `Session::new` now
        // requires cannot be produced later than the thing that needs it.
        // The type moved the check to where it belonged.
        let admitted = admit(user, self.require_verified_email, "oidc")?;
        let user = admitted.user();
        let refresh_token = self.token_service.generate_refresh_token();

        let mut session = Session::new(
            &admitted,
            refresh_token.clone(),
            client_ip,
            user_agent,
            self.token_service.refresh_token_expiry_days(),
            Uuid::new_v4(),
            crate::domain::entities::session::SessionOrigin::Oidc,
        )
        .with_oidc_id_token(token_set.id_token.clone());
        // Bind the IdP's session identifier so Back-Channel Logout can
        // revoke this specific device (see auth_ports::OidcLogoutClaims
        // and session_pg_repository::revoke_sessions_by_oidc_sid). IdPs
        // that don't emit sid leave this None; BCL then falls back to
        // sub-based revocation.
        if let Some(sid) = claims.sid.as_ref() {
            session = session.with_oidc_sid(sid.clone());
        }
        // Mint AFTER session is fully configured so `sid` claim
        // aligns with the row about to be inserted.
        let access_token =
            self.token_service
                .generate_access_token(user, Some(session.id()), None, None)?;
        // Build the SelfUserDto before `session` is consumed by the
        // storage call — the builder reads `session.dpop_jkt()`
        // (None here since OIDC callbacks land unbound and the SPA
        // finishes binding post-redirect).
        let user_id = user.id();
        let user_dto = self.build_self_user_dto(user_id, &session).await?;
        self.session_storage.create_session(session).await?;

        let force_password_change = self.read_force_password_change(user_id).await;
        let auth_response = AuthResponseDto {
            user: user_dto,
            access_token,
            refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: self.token_service.refresh_token_expiry_secs(),
            force_password_change,
        };

        // 7. Store auth response behind a one-time exchange code (Fix #4: no tokens in URL)
        let mut code_bytes = [0u8; 32];
        use rand_core::{OsRng, RngCore};
        OsRng.fill_bytes(&mut code_bytes);
        let exchange_code = hex::encode(code_bytes);

        // Store auth response (auto-expires after 60 s via moka TTL)
        self.pending_oidc_tokens.insert(
            exchange_code.clone(),
            PendingOidcToken {
                auth_response,
                state: state.to_string(),
                browser_nonce: browser_nonce.clone(),
            },
        );

        self.completed_oidc_logins.insert(
            state.to_string(),
            CompletedOidcLogin {
                exchange_code: exchange_code.clone(),
                browser_nonce,
            },
        );

        tracing::info!("OIDC login successful, one-time exchange code generated");

        Ok(OidcCallbackResult::WebLogin {
            exchange_code,
            // Rides back with the login so the SPA can resume it. `None` for
            // an ordinary sign-in.
            pending_flow: nc_flow_token,
        })
    }

    /// Exchange a one-time code for the authentication tokens.
    /// The code is single-use and expires after 60 seconds (moka TTL).
    ///
    /// `browser_nonce` looks up what the caller's browser holds for a flow's
    /// `state`. Checked before the code is consumed, so a stranger cannot
    /// burn it.
    pub fn exchange_oidc_token<'a>(
        &self,
        one_time_code: &str,
        browser_nonce: impl FnOnce(&str) -> Option<&'a str>,
    ) -> Result<AuthResponseDto, DomainError> {
        let reason = match self.pending_oidc_tokens.get(one_time_code) {
            Some(p) if browser_nonce(&p.state) != Some(p.browser_nonce.as_str()) => {
                "browser_mismatch"
            }
            Some(_) => match self.pending_oidc_tokens.remove(one_time_code) {
                Some(pending) => return Ok(pending.auth_response),
                // A concurrent duplicate consumed the code just now.
                None => "invalid_or_expired_code",
            },
            None => "invalid_or_expired_code",
        };
        tracing::warn!(
            target: "audit",
            event = "oidc.exchange_rejected",
            reason = reason,
            "👮🏻‍♂️ OIDC code exchange refused: code unknown, expired, or earned in another browser",
        );
        Err(DomainError::new(
            ErrorKind::AccessDenied,
            "OIDC",
            "Invalid or expired exchange code. Please try logging in again.",
        ))
    }

    /// Map OIDC groups to internal role.
    ///
    /// Tops out at [`UserRole::Admin`] on purpose: **ownership is never
    /// conferred by an identity provider.** Group membership is
    /// administered outside this instance, so an `owner_groups` setting
    /// would hand whoever controls the IdP the one role no local admin can
    /// act on. Ownership is claimed at setup or assigned by the CLI — both
    /// require access to the instance itself.
    fn map_oidc_role(&self, groups: &[String], config: &OidcConfig) -> UserRole {
        oidc_login_role(UserRole::User, false, groups, config).unwrap_or(UserRole::User)
    }

    // `create_personal_folder` was removed in PR 3 of the
    // UserLifecycleHook migration — home-folder provisioning is now
    // owned by `PersonalDriveLifecycleHook` in folder_service.rs and runs
    // via `dispatch_created` / `dispatch_login`.
}

fn oidc_login_role(
    current: UserRole,
    external: bool,
    groups: &[String],
    config: &OidcConfig,
) -> Option<UserRole> {
    if current == UserRole::Owner || external || config.admin_groups.trim().is_empty() {
        return None;
    }
    let administrator = groups.iter().any(|group| {
        config
            .admin_groups
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .any(|name| name.eq_ignore_ascii_case(group))
    });
    let role = if administrator {
        UserRole::Admin
    } else {
        UserRole::User
    };
    (role != current).then_some(role)
}

#[cfg(test)]
mod oidc_role_sync_tests {
    use super::*;
    #[test]
    fn signed_group_mapping_updates_returning_accounts_and_preserves_local_owner() {
        let config = OidcConfig {
            admin_groups: "example-admins".into(),
            ..Default::default()
        };
        let groups = vec!["example-admins".into()];
        assert_eq!(
            oidc_login_role(UserRole::User, false, &groups, &config),
            Some(UserRole::Admin)
        );
        assert_eq!(
            oidc_login_role(UserRole::Admin, false, &[], &config),
            Some(UserRole::User)
        );
        assert_eq!(oidc_login_role(UserRole::Owner, false, &[], &config), None);
        assert_eq!(
            oidc_login_role(UserRole::User, true, &groups, &config),
            None
        );
        assert_eq!(
            oidc_login_role(UserRole::Admin, false, &[], &OidcConfig::default()),
            None
        );
    }
}

/// URL-safe base64 encoding without padding (RFC 4648 §5)
fn base64_url_encode(input: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(input)
}

// ── Phase 4 gate: end-to-end service-level integration test ─────────────
//
// The repo layer proves `is_migrated` returns the right bool
// (`opaque_pg_repository.rs::is_migrated_tracks_mark_and_clear_state_transitions`).
// This module proves the WIRING between `is_migrated` and `login()` —
// that a mark_migrated actually flips a subsequent legacy login from
// success to `OpaqueLoginRequired`-shaped `AccessDenied`. Without
// this test, the field / builder / gate could rot independently
// (silent field rename, missing `.with_opaque_repo` call in the
// factory, etc.) and only surface when an operator actually rolls
// out the substrate.
//
// Runs against the real test DB (same `oxicloud_test` guard as the
// other integration_tests modules). Gated on `all(test, feature = "integration_tests")`
// so the module compiles ONLY during `cargo test --features integration_tests`:
// a plain library build strips it, keeping `#[test]`-only imports from
// tripping the unused-imports lint. Mirrors the pattern in
// `folder_service::cascade_hook_integration_tests`.
#[cfg(all(test, feature = "integration_tests"))]
mod phase4_gate_integration_tests {
    use super::*;
    use crate::application::ports::opaque_ports::OpaqueRepositoryPort;
    use crate::infrastructure::repositories::pg::{
        OpaquePgRepository, SessionPgRepository, UserPgRepository,
    };
    use crate::infrastructure::services::jwt_service::JwtTokenService;
    use crate::infrastructure::services::password_hasher::Argon2PasswordHasher;
    use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
    use sqlx::postgres::PgPoolOptions;
    use std::path::PathBuf;

    /// Assemble a minimal `AuthApplicationService` wired with the
    /// real repos + a real (fast-KSF) password hasher against the
    /// integration test DB. Only what `login()` and the Phase 4
    /// gate touch — no lifecycle dispatcher, no magic-link repo,
    /// no OIDC. Returns the service, a handle to the concrete
    /// OPAQUE repo (so the test can call `mark_migrated` /
    /// `clear_registration` directly), and the pool for seeding.
    async fn build_service() -> (
        AuthApplicationService,
        Arc<OpaquePgRepository>,
        Arc<sqlx::PgPool>,
        Arc<Argon2PasswordHasher>,
    ) {
        let pool = Arc::new(
            PgPoolOptions::new()
                .max_connections(4)
                .connect(&test_db_url())
                .await
                .expect("connect to integration-test PostgreSQL"),
        );
        ensure_clean_test_db(&pool).await;

        let user_repo = Arc::new(UserPgRepository::new(pool.clone()));
        let session_repo = Arc::new(SessionPgRepository::new(pool.clone()));
        // Fast Argon2 so this test finishes in ms rather than seconds.
        // Real deployments run at the OXICLOUD_HASH_* values; the gate
        // logic under test doesn't care about hash cost.
        let hasher = Arc::new(Argon2PasswordHasher::new(8, 1, 1));
        let token = Arc::new(JwtTokenService::new(
            "test-secret-do-not-use-in-prod-minimum-32-chars".to_string(),
            3600,
            86400,
        ));
        let opaque_repo = Arc::new(OpaquePgRepository::new(pool.clone()));

        let svc = AuthApplicationService::new(
            user_repo,
            session_repo,
            hasher.clone(),
            token,
            PathBuf::from("/tmp"),
        )
        .with_opaque_repo(opaque_repo.clone());

        (svc, opaque_repo, pool, hasher)
    }

    /// Seed a user with a password hash + verified email — the
    /// minimum shape `login()` accepts. `email_verified_at` set so
    /// the (default-off) `require_verified_email` gate doesn't
    /// interfere with the Phase 4 branch we're isolating.
    async fn seed_user_with_password(
        pool: &sqlx::PgPool,
        hasher: &Argon2PasswordHasher,
        email: &str,
        password: &str,
    ) -> uuid::Uuid {
        use crate::application::ports::auth_ports::PasswordHasherPort;

        let id = uuid::Uuid::new_v4();
        let hash = hasher.hash_password(password).await.expect("hash password");
        sqlx::query(
            r#"
            INSERT INTO auth.users (
                id, username, email, password_hash, role,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, active,
                email_verified_at
            ) VALUES (
                $1, NULL, $2, $3, 'user'::auth.userrole,
                0, 0, NOW(), NOW(), TRUE, NOW()
            )
            "#,
        )
        .bind(id)
        .bind(email)
        .bind(hash)
        .execute(pool)
        .await
        .expect("seed test user");
        id
    }

    /// The full Phase 4 gate lifecycle: legacy login works, marking
    /// migrated flips subsequent legacy logins to the `OpaqueLoginRequired`
    /// shape, and admin-reset (`clear_registration`) re-opens legacy.
    ///
    /// The single test covers all three transitions so a regression
    /// in any leg (missing `with_opaque_repo`, wrong error message,
    /// clear-not-nulling-migrated-at) fails one assertion instead of
    /// three separate tests reporting the same drift.
    #[tokio::test]
    async fn login_flow_across_mark_migrated_and_clear_registration() {
        let (svc, opaque_repo, pool, hasher) = build_service().await;
        let email = format!("phase4-{}@example.invalid", uuid::Uuid::new_v4());
        let user_id = seed_user_with_password(&pool, &hasher, &email, "s3cret-passphrase").await;

        // Baseline — no envelope, no migration mark → legacy works.
        svc.login(
            crate::application::dtos::user_dto::LoginDto {
                username: email.clone(),
                password: "s3cret-passphrase".to_string(),
                dpop_jkt: None,
            },
            None,
            None,
        )
        .await
        .expect("baseline legacy login must succeed");

        // Simulate a successful OPAQUE handshake landing.
        opaque_repo
            .mark_migrated(user_id)
            .await
            .expect("mark migrated");

        // Now the Phase 4 gate fires: same credentials, same call,
        // but AccessDenied with the exact message the handler layer
        // remaps to `403 OpaqueLoginRequired`.
        let refused = svc
            .login(
                crate::application::dtos::user_dto::LoginDto {
                    username: email.clone(),
                    password: "s3cret-passphrase".to_string(),
                    dpop_jkt: None,
                },
                None,
                None,
            )
            .await
            .expect_err("legacy login must be refused post-migration");
        assert_eq!(
            refused.kind,
            ErrorKind::AccessDenied,
            "gate must return AccessDenied"
        );
        assert_eq!(
            refused.message, "Password login refused: this account has migrated to OPAQUE",
            "message must match what the handler remaps to `OpaqueLoginRequired` — \
             change either both sides at once or the handler stops recognising it"
        );

        // Wrong password on a migrated user MUST return the same
        // shape as any other wrong-password (`Invalid credentials`),
        // NOT the OPAQUE-migrated message — the gate lives AFTER the
        // password check specifically so an attacker without the
        // password learns nothing about migration state.
        let wrong = svc
            .login(
                crate::application::dtos::user_dto::LoginDto {
                    username: email.clone(),
                    password: "wrong-password".to_string(),
                    dpop_jkt: None,
                },
                None,
                None,
            )
            .await
            .expect_err("wrong password must still fail");
        assert_eq!(wrong.message, "Invalid credentials");

        // Admin-side password reset (clear_registration NULLs
        // opaque_migrated_at atomically) must re-open the fallback —
        // otherwise the admin-reset user is locked out (envelope
        // gone, gate still refusing).
        opaque_repo
            .clear_registration(user_id)
            .await
            .expect("clear registration");
        svc.login(
            crate::application::dtos::user_dto::LoginDto {
                username: email,
                password: "s3cret-passphrase".to_string(),
                dpop_jkt: None,
            },
            None,
            None,
        )
        .await
        .expect("legacy login must succeed again after admin clear_registration");
    }

    /// Seed a user at an explicit role. Separate from
    /// [`seed_user_with_password`] (which hard-codes `'user'`) because
    /// the ownership tests need admins and owners without paying Argon2.
    async fn seed_user_with_role(pool: &sqlx::PgPool, email: &str, role: &str) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"
            INSERT INTO auth.users (
                id, username, email, password_hash, role,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, active, email_verified_at
            ) VALUES (
                $1, NULL, $2, NULL, $3::auth.userrole,
                0, 0, NOW(), NOW(), TRUE, NOW()
            )
            "#,
        )
        .bind(id)
        .bind(email)
        .bind(role)
        .execute(pool)
        .await
        .expect("seed test user at role");
        id
    }

    async fn role_of(pool: &sqlx::PgPool, id: uuid::Uuid) -> String {
        sqlx::query_scalar::<_, String>("SELECT role::text FROM auth.users WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read back role")
    }

    /// **The single-owner invariant is enforced by the DATABASE, and
    /// this is the only place that can prove it.**
    ///
    /// The API cannot: every route that could confer ownership either
    /// refuses outright (`admin_create_user` and `change_user_role` both
    /// reject `'owner'`) or *moves* it (`transfer_ownership` demotes and
    /// promotes in one transaction). So an API-level test would be
    /// asserting the absence of a path rather than the presence of a
    /// guard, and would still pass if `idx_users_single_owner` were
    /// dropped tomorrow.
    ///
    /// That matters because the API is not the only writer. `oxicloud
    /// user promote-to-owner` issues `UPDATE auth.users SET role =
    /// 'owner'` from a separate process, and its "is there already an
    /// owner?" check is a read followed by a write — two operators
    /// running it concurrently race. The index is what actually makes a
    /// second owner unrepresentable rather than merely unlikely.
    ///
    /// **One test, two parts, and it must stay that way.** Ownership is
    /// a global singleton, so any two tests that each need to be the
    /// only owner cannot run concurrently — and cargo runs tests in
    /// parallel against this shared database. Split across two
    /// `#[tokio::test]`s, they fail at *seeding* with the very
    /// constraint they exist to verify, which reads like a broken
    /// invariant rather than a broken test. Keep new ownership
    /// assertions inside this function.
    #[tokio::test]
    async fn the_database_permits_exactly_one_owner() {
        let (_svc, _opaque, pool, _hasher) = build_service().await;
        let tag = uuid::Uuid::new_v4();

        let first =
            seed_user_with_role(&pool, &format!("owner-a-{tag}@example.invalid"), "owner").await;

        // Direct INSERT — the shape a second writer (CLI, SQL console,
        // a future code path) would take.
        let second_id = uuid::Uuid::new_v4();
        let insert = sqlx::query(
            r#"
            INSERT INTO auth.users (
                id, username, email, password_hash, role,
                storage_quota_bytes, storage_used_bytes,
                created_at, updated_at, active
            ) VALUES ($1, NULL, $2, NULL, 'owner'::auth.userrole, 0, 0, NOW(), NOW(), TRUE)
            "#,
        )
        .bind(second_id)
        .bind(format!("owner-b-{tag}@example.invalid"))
        .execute(&*pool)
        .await;

        let err = insert.expect_err("a second owner row must be rejected");
        assert!(
            err.to_string().contains("idx_users_single_owner"),
            "expected the single-owner index to reject this, got: {err}"
        );

        // Promoting an existing admin is the same violation by another
        // route — this is the one the CLI's TOCTOU window would hit.
        let admin =
            seed_user_with_role(&pool, &format!("admin-{tag}@example.invalid"), "admin").await;
        let promote =
            sqlx::query("UPDATE auth.users SET role = 'owner'::auth.userrole WHERE id = $1")
                .bind(admin)
                .execute(&*pool)
                .await;
        assert!(
            promote.is_err(),
            "promoting a second owner must be rejected while an owner exists"
        );

        // The existing owner is untouched by both failures.
        assert_eq!(role_of(&pool, first).await, "owner");
        assert_eq!(role_of(&pool, admin).await, "admin");

        sqlx::query("DELETE FROM auth.users WHERE id = ANY($1)")
            .bind(vec![first, admin])
            .execute(&*pool)
            .await
            .expect("clean up");

        // ── Part 2: why transfer demotes BEFORE it promotes ──────────
        //
        // The index is checked per statement, not per transaction, so
        // the intuitive order — promote the heir, then demote the
        // outgoing owner — briefly holds two owners and fails. The
        // reverse passes through zero owners, which is legal and never
        // observable outside the transaction.
        //
        // Pinned because the working order looks arbitrary at the
        // callsite and would be an easy "tidy-up" for someone to swap.
        let owner =
            seed_user_with_role(&pool, &format!("xfer-owner-{tag}@example.invalid"), "owner").await;
        let heir =
            seed_user_with_role(&pool, &format!("xfer-heir-{tag}@example.invalid"), "admin").await;

        // Wrong order: promote first.
        let mut tx = pool.begin().await.expect("begin");
        let promote_first =
            sqlx::query("UPDATE auth.users SET role = 'owner'::auth.userrole WHERE id = $1")
                .bind(heir)
                .execute(&mut *tx)
                .await;
        assert!(
            promote_first.is_err(),
            "promoting before demoting must trip the single-owner index"
        );
        tx.rollback().await.expect("rollback");

        // Nothing moved.
        assert_eq!(role_of(&pool, owner).await, "owner");
        assert_eq!(role_of(&pool, heir).await, "admin");

        // Right order: demote, then promote — the repository's order.
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("UPDATE auth.users SET role = 'admin'::auth.userrole WHERE id = $1")
            .bind(owner)
            .execute(&mut *tx)
            .await
            .expect("demote outgoing owner");
        sqlx::query("UPDATE auth.users SET role = 'owner'::auth.userrole WHERE id = $1")
            .bind(heir)
            .execute(&mut *tx)
            .await
            .expect("promote heir");
        tx.commit().await.expect("commit transfer");

        assert_eq!(role_of(&pool, owner).await, "admin");
        assert_eq!(role_of(&pool, heir).await, "owner");

        sqlx::query("DELETE FROM auth.users WHERE id = ANY($1)")
            .bind(vec![owner, heir])
            .execute(&*pool)
            .await
            .expect("clean up");
    }
}

fn oidc_email_link_allowed(
    auto_link: bool,
    pending: bool,
    verified: Option<bool>,
    unlinked: bool,
) -> bool {
    (auto_link || pending) && verified == Some(true) && unlinked
}

/// A local account whose email matches the IdP's.
struct LinkCandidate {
    user: User,
    pending_sso: bool,
    trusted: bool,
}

/// May the local account's own email claim be believed? Anyone can register
/// a stranger's address, so it counts only once proven, or while nobody has
/// ever held a way into the account.
fn local_email_trusted(user: &User, opaque_registered: bool) -> bool {
    user.is_email_verified()
        || (!user.has_password() && !opaque_registered && user.last_login_at().is_none())
}

/// Reason key when the matched account must not be linked, `None` to link.
fn auto_link_refusal(
    auto_link: bool,
    pending: bool,
    verified: Option<bool>,
    unlinked: bool,
    local_trusted: bool,
) -> Option<&'static str> {
    if oidc_email_link_allowed(auto_link, pending, verified, unlinked) {
        // Refused rather than linked with the credentials wiped: grants and
        // shares the squatter planted would outlive the wipe.
        (!local_trusted).then_some("auto_link_local_email_unverified")
    } else if !auto_link && !pending {
        Some("auto_link_disabled")
    } else if verified != Some(true) {
        Some("auto_link_email_not_verified")
    } else {
        Some("already_linked_elsewhere")
    }
}

#[cfg(test)]
mod oidc_browser_binding_tests {
    use super::*;

    /// Only the in-process flow caches are used; the pool never connects.
    fn service() -> AuthApplicationService {
        let pool = Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://invalid:5432/none")
                .expect("lazy pool"),
        );
        AuthApplicationService::new(
            Arc::new(UserPgRepository::new(pool.clone())),
            Arc::new(SessionPgRepository::new(pool)),
            Arc::new(Argon2PasswordHasher::new(8, 1, 1)),
            Arc::new(JwtTokenService::new("secret".to_string(), 3600, 86400)),
            PathBuf::from("."),
        )
    }

    /// `state` alone used to be enough: an attacker could have a victim open
    /// their callback URL (signing the victim into the attacker's account),
    /// and anyone replaying a used URL was handed the victim's login code.
    #[tokio::test]
    async fn a_callback_works_only_in_the_browser_that_started_the_flow() {
        let auth = service();
        auth.pending_oidc_flows.insert(
            "pending".into(),
            PendingOidcFlow {
                pkce_verifier: String::new(),
                nonce: String::new(),
                nc_flow_token: None,
                intent: FlowIntent::Login,
                redirect_uri: String::new(),
                browser_nonce: "mine".into(),
            },
        );
        auth.completed_oidc_logins.insert(
            "done".into(),
            CompletedOidcLogin {
                exchange_code: "code".into(),
                browser_nonce: "mine".into(),
            },
        );

        for state in ["pending", "done"] {
            for stranger in [None, Some("theirs")] {
                assert!(
                    auth.claim_oidc_flow(state, stranger).is_err(),
                    "{state} handed to a browser presenting {stranger:?}"
                );
            }
        }
        // The refusals above must not have used the owner's flow up.
        assert!(matches!(
            auth.claim_oidc_flow("pending", Some("mine")),
            Ok(OidcFlowClaim::Fresh(_))
        ));
        assert!(auth.claim_oidc_flow("pending", Some("mine")).is_err());
        // The same browser's duplicate request still gets its code (#510).
        assert!(matches!(
            auth.claim_oidc_flow("done", Some("mine")),
            Ok(OidcFlowClaim::Replay { exchange_code }) if exchange_code == "code"
        ));
    }

    /// Binding only the callback left login CSRF open: an attacker kept their
    /// own unused code and had a victim open `/login?oidc_code=…`.
    #[tokio::test]
    async fn a_login_code_works_only_in_the_browser_that_earned_it() {
        let auth = service();
        let auth_response = serde_json::from_value(serde_json::json!({
            "user": {
                "full": {
                    "user": {
                        "id": Uuid::nil(), "email": "attacker@example.com",
                        "role": "user", "is_external": false
                    },
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "active": true,
                    "storage_quota_bytes": 0,
                    "storage_used_bytes": 0,
                    "sso_pending": false,
                    "has_password": false,
                    "opaque_registered": false,
                    "opaque_migrated": false
                },
                "ui_preferences": {},
                "notify_on_share": false,
                "is_dpop_bound": false,
                "force_password_change": false,
                "can_edit_image": false,
                "is_upgradable": false
            },
            "access_token": "attacker-token",
            "refresh_token": "r",
            "token_type": "Bearer",
            "expires_in": 1
        }))
        .expect("auth response");
        auth.pending_oidc_tokens.insert(
            "code".into(),
            PendingOidcToken {
                auth_response,
                state: "state".into(),
                browser_nonce: "mine".into(),
            },
        );

        for stranger in [None, Some("theirs")] {
            assert!(
                auth.exchange_oidc_token("code", |_| stranger).is_err(),
                "session handed to a browser presenting {stranger:?}"
            );
        }
        // The refusals above must not have used the owner's code up.
        let mine = |state: &str| (state == "state").then_some("mine");
        let session = auth.exchange_oidc_token("code", mine).expect("own browser");
        assert_eq!(session.access_token, "attacker-token");
        assert!(auth.exchange_oidc_token("code", mine).is_err());
    }
}

#[cfg(test)]
mod sso_preprovision_policy_tests {
    use super::{User, UserRole, auto_link_refusal, local_email_trusted, oidc_email_link_allowed};

    fn local_user(password: Option<&str>) -> User {
        User::new(
            "victim@example.com".into(),
            Some("squatter".into()),
            password.map(Into::into),
            None,
            None,
            None,
            UserRole::User,
            0,
            false,
        )
        .expect("valid user")
    }

    /// Anyone could register the victim's address with their own password and
    /// wait: the victim's first SSO login was linked to that account while
    /// the attacker's credentials kept working.
    #[test]
    fn unverified_local_account_with_credentials_is_not_auto_linked() {
        let refusal = |user: &User, opaque| {
            auto_link_refusal(
                true,
                false,
                Some(true),
                true,
                local_email_trusted(user, opaque),
            )
        };
        let unverified = Some("auto_link_local_email_unverified");

        let mut squatted = local_user(Some("$argon2id$hash"));
        assert_eq!(refusal(&squatted, false), unverified);
        assert_eq!(refusal(&local_user(None), true), unverified);
        let mut was_logged_in = local_user(None);
        was_logged_in.register_login();
        assert_eq!(refusal(&was_logged_in, false), unverified);

        assert_eq!(refusal(&local_user(None), false), None);
        squatted.mark_email_verified();
        assert_eq!(refusal(&squatted, false), None);
    }

    #[test]
    fn pending_invitation_requires_verified_email_and_unlinked_identity() {
        assert!(oidc_email_link_allowed(false, true, Some(true), true));
        for verified in [None, Some(false)] {
            assert!(!oidc_email_link_allowed(false, true, verified, true));
        }
        assert!(!oidc_email_link_allowed(false, false, Some(true), true));
        assert!(!oidc_email_link_allowed(false, true, Some(true), false));
        assert!(oidc_email_link_allowed(true, false, Some(true), true));
    }
}
