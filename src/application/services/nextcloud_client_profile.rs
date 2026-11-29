//! What a NextCloud-style client is, derived from its user agent.
//!
//! One module because the label and the scope preselection read the SAME
//! value at the SAME point for the SAME flow — the client's user agent,
//! captured at `POST /index.php/login/v2` and carried on the pending flow.
//! Two tables would drift, and a drift here is invisible: it degrades to
//! the fallback rather than failing.
//!
//! **Why the user agent at all.** The credential a pairing mints used to be
//! labelled `"Nextcloud"` for every client, so five pairings produced five
//! identical rows and a user could not tell which was their old phone. And
//! every pairing received the whole app-password ceiling, which is more
//! than the desktop and mobile apps use — they sync files only, while
//! calendar and contacts on those platforms belong to DAVx⁵ or the OS, with
//! their own credentials.
//!
//! **Why it is safe to key on.** The agent is client-controlled, so a
//! forged one gains NOTHING: the preselection is only a default on a
//! consent screen the user confirms, and the ceiling still applies
//! afterwards. The worst case of claiming to be DAVx⁵ is exactly what the
//! client would have received anyway.
//!
//! **This table will rot** as client names change and new ones appear, so
//! an unrecognised agent falls back to the full ceiling rather than to a
//! guess — never silently narrowed — and the tests assert the FALLBACK as
//! well as the matches. A table that recognised nothing would still pass a
//! test that only checks the agents it knows.

use crate::application::ports::scope_ports::{Access, CredentialKind, Scope, ScopeSet};

/// A recognised client, and what it should get by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientProfile {
    /// Human label for the credential, e.g. `"Nextcloud desktop (macOS)"`.
    pub label: String,
    /// Scopes to PRESELECT on the consent screen. Not a grant: the user
    /// confirms, and the ceiling applies after.
    pub suggested_scopes: ScopeSet,
}

/// Files only — what the NextCloud desktop and mobile apps actually use.
fn files_only() -> ScopeSet {
    ScopeSet::empty().with(Scope::Files, Access::ReadWrite)
}

/// Files, calendars and contacts — a DAV client's three.
fn files_calendar_contacts() -> ScopeSet {
    ScopeSet::empty()
        .with(Scope::Files, Access::ReadWrite)
        .with(Scope::Calendar, Access::ReadWrite)
        .with(Scope::Contacts, Access::ReadWrite)
}

/// Platform from a desktop-client agent, for the label only.
fn platform(ua: &str) -> Option<&'static str> {
    let ua = ua.to_ascii_lowercase();
    if ua.contains("macos") || ua.contains("macintosh") || ua.contains("darwin") {
        return Some("macOS");
    }
    if ua.contains("windows") {
        return Some("Windows");
    }
    // Android before Linux: an Android agent usually names both, and the
    // more specific answer is the useful one.
    if ua.contains("android") {
        return Some("Android");
    }
    if ua.contains("iphone") || ua.contains("ipad") || ua.contains("ios") {
        return Some("iOS");
    }
    if ua.contains("linux") {
        return Some("Linux");
    }
    None
}

/// Identify a pairing client from its user agent.
///
/// `None` for an unrecognised or absent agent — the caller then uses the
/// full ceiling and a generic label, so a new client is never narrowed by a
/// table that has not heard of it.
pub fn profile_for(user_agent: Option<&str>) -> Option<ClientProfile> {
    let ua = user_agent?.trim();
    if ua.is_empty() {
        return None;
    }
    let lower = ua.to_ascii_lowercase();

    // Desktop client. Its agent contains both `mirall` and a platform
    // token, so platform detection runs inside this arm rather than as a
    // competing rule.
    if lower.contains("mirall") {
        let label = match platform(ua) {
            Some(p) => format!("Nextcloud desktop ({p})"),
            None => "Nextcloud desktop".to_string(),
        };
        return Some(ClientProfile {
            label,
            suggested_scopes: files_only(),
        });
    }

    if lower.contains("nextcloud-android") {
        return Some(ClientProfile {
            label: "Nextcloud for Android".to_string(),
            suggested_scopes: files_only(),
        });
    }

    if lower.contains("nextcloud-ios") {
        return Some(ClientProfile {
            label: "Nextcloud for iOS".to_string(),
            suggested_scopes: files_only(),
        });
    }

    // DAVx⁵ offers "Login with Nextcloud" and comes through this same
    // flow, which is why keying scopes off "it came from the NC login
    // flow" would break precisely the client that needs calendars and
    // contacts.
    if lower.contains("davx5") || lower.contains("davdroid") {
        return Some(ClientProfile {
            label: "DAVx⁵".to_string(),
            suggested_scopes: files_calendar_contacts(),
        });
    }

    None
}

/// Scopes to preselect for a pairing, with the ceiling as the fallback.
///
/// An unrecognised client gets everything an app password may hold —
/// today's behaviour — so this never narrows a client the table has not
/// heard of.
pub fn suggested_scopes(user_agent: Option<&str>) -> ScopeSet {
    profile_for(user_agent)
        .map(|p| p.suggested_scopes)
        .unwrap_or_else(|| CredentialKind::AppPassword.ceiling())
}

/// Label for a pairing's credential.
///
/// `fallback` is used when the agent means nothing to us — the caller
/// passes the provenance-bearing default (`"Nextcloud"` or
/// `"Nextcloud (OIDC)"`), so an unrecognised client keeps the behaviour it
/// has today rather than getting a blank or a guess.
pub fn label_for(user_agent: Option<&str>, fallback: &str) -> String {
    profile_for(user_agent)
        .map(|p| p.label)
        .unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A REAL agent, copied from `auth.app_passwords.last_used_ua` on a
    /// live instance rather than invented.
    ///
    /// Note `mirall/35.0.3`: a two-digit major. An earlier fixture here
    /// guessed `3.13.0`, so anything keyed on a version shape would
    /// already be broken — which is why this matches the client NAME only
    /// and never parses a version.
    const REAL_DESKTOP_UA: &str = "Mozilla/5.0 (Macintosh) mirall/35.0.3 (Nextcloud, macos-25.6.0 \
         ClientArchitecture: arm64 OsArchitecture: arm64)";

    #[test]
    fn recognises_the_real_desktop_client() {
        let p = profile_for(Some(REAL_DESKTOP_UA)).expect("mirall recognised");
        assert_eq!(p.label, "Nextcloud desktop (macOS)");
        assert_eq!(p.suggested_scopes, files_only());
    }

    #[test]
    fn recognises_the_desktop_client_with_its_platform() {
        let ua = "Mozilla/5.0 (Macintosh) mirall/3.13.0 (Nextcloud, macos-23.5.0)";
        let p = profile_for(Some(ua)).expect("mirall recognised");
        assert_eq!(p.label, "Nextcloud desktop (macOS)");
        assert_eq!(p.suggested_scopes, files_only());
    }

    #[test]
    fn recognises_the_mobile_apps_as_files_only() {
        for ua in ["Nextcloud-android/3.27.1", "Nextcloud-iOS/5.0.3"] {
            let p = profile_for(Some(ua)).expect("mobile recognised");
            assert_eq!(p.suggested_scopes, files_only());
        }
    }

    /// DAVx⁵ is the reason a blanket files-only rule would be wrong: it
    /// comes through this same flow and needs calendars and contacts.
    #[test]
    fn davx5_gets_calendar_and_contacts() {
        let p = profile_for(Some("DAVx5/4.3.6-ose (okhttp/4.12.0)")).expect("davx5");
        assert_eq!(p.suggested_scopes, files_calendar_contacts());
    }

    /// **The load-bearing test.** The table will rot, so an unrecognised
    /// agent must fall back to the full ceiling rather than to a guess — a
    /// suite that only checked the known agents would pass with a broken
    /// fallback, and the failure is invisible because it degrades instead
    /// of erroring.
    #[test]
    fn an_unrecognised_client_is_never_narrowed() {
        for ua in [None, Some(""), Some("   "), Some("SomeFutureClient/9.0")] {
            assert_eq!(profile_for(ua), None, "ua {ua:?} should be unrecognised");
            assert_eq!(
                suggested_scopes(ua),
                CredentialKind::AppPassword.ceiling(),
                "ua {ua:?} must fall back to the ceiling"
            );
        }
    }

    /// The fallback label keeps the provenance the caller chose, so an
    /// unrecognised client behaves exactly as it does today.
    #[test]
    fn an_unrecognised_client_keeps_the_callers_label() {
        assert_eq!(label_for(None, "Nextcloud (OIDC)"), "Nextcloud (OIDC)");
        assert_eq!(label_for(Some("Weird/1.0"), "Nextcloud"), "Nextcloud");
    }

    /// Android agents usually name Linux too, so the more specific answer
    /// has to win — otherwise every Android device labels as Linux.
    #[test]
    fn android_beats_linux_in_the_label() {
        let p = profile_for(Some("mirall/3.13.0 (Nextcloud, Linux Android 14)")).expect("mirall");
        assert_eq!(p.label, "Nextcloud desktop (Android)");
    }

    /// Suggestions must be a SUBSET of the ceiling, or the consent screen
    /// would preselect something the mint then drops — telling the user
    /// they granted what they did not.
    #[test]
    fn every_suggestion_fits_the_app_password_ceiling() {
        let ceiling = CredentialKind::AppPassword.ceiling();
        for ua in [
            "mirall/3.13.0",
            "Nextcloud-android/3.27.1",
            "Nextcloud-iOS/5.0.3",
            "DAVx5/4.3.6",
        ] {
            let s = suggested_scopes(Some(ua));
            assert!(
                ceiling.satisfies(s),
                "suggestion for {ua} exceeds the ceiling"
            );
        }
    }
}
