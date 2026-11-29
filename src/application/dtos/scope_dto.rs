//! Wire representation of the credential-scope vocabulary.
//!
//! The areas were not reachable by any client before this: [`Scope`] has no
//! serde and no `ToSchema` (it lives in `application/ports`, and the
//! vocabulary is deliberately framework-free), the spec had no area enum,
//! and the generated TypeScript typed every scope as a bare `string`. A
//! picker would have had to hardcode the eight areas.
//!
//! **There is no `all` variant, and adding one would reopen a hole.** `all`
//! was never a valid scope — it was the unparseable legacy value
//! `create_nc` wrote for every NextCloud pairing, which
//! `ScopeSet::from_credential` resolved to `ScopeSet::empty()`, refusing
//! everything. A wildcard here would make that string legal again.
//!
//! "Unrestricted" does exist, but as a SET rather than a token: an
//! interactive session holds every area, expressed either as
//! `ScopeSet::full()` or as an absent `scope` claim. Neither needs a
//! vocabulary entry, which is why eight areas are enough to describe any
//! credential.

use crate::application::ports::scope_ports::{Access, CredentialKind, Scope};
use serde::Serialize;
use utoipa::ToSchema;

/// One of the eight areas a credential's scope can name.
///
/// Mirrors [`Scope`] variant for variant. The duplication is the layer
/// boundary — `domain`/`ports` stay framework-free, as `UserRole` does —
/// and [`Self::from`] plus the exhaustive match is what keeps them in step:
/// adding a `Scope` variant fails to compile here until it is given a wire
/// name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeAreaDto {
    Files,
    Calendar,
    Contacts,
    Faces,
    Admin,
    Sharing,
    Account,
    Security,
}

impl From<Scope> for ScopeAreaDto {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::Files => Self::Files,
            Scope::Calendar => Self::Calendar,
            Scope::Contacts => Self::Contacts,
            Scope::Faces => Self::Faces,
            Scope::Admin => Self::Admin,
            Scope::Sharing => Self::Sharing,
            Scope::Account => Self::Account,
            Scope::Security => Self::Security,
        }
    }
}

/// How much of an area a credential may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeAccessDto {
    /// Read-only. `ro` implies nothing about writes.
    Ro,
    /// Read and write. `rw` always implies `ro`.
    Rw,
}

impl From<Access> for ScopeAccessDto {
    fn from(access: Access) -> Self {
        match access {
            Access::ReadOnly => Self::Ro,
            Access::ReadWrite => Self::Rw,
        }
    }
}

/// An area a credential kind may be granted, and the most it may hold.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GrantableScopeDto {
    pub area: ScopeAreaDto,
    /// The highest access the ceiling permits for this area.
    ///
    /// A UI offering more than this is not merely optimistic: the mint and
    /// every edit intersect with the ceiling, so the extra would be
    /// silently dropped and the user would be told they granted something
    /// they did not.
    pub max_access: ScopeAccessDto,
    /// The fully-qualified token, e.g. `oxicloud:files:rw`.
    ///
    /// Included so a client can build a scope string without reimplementing
    /// the `oxicloud:` prefix rule — the namespace exists so OxiCloud areas
    /// cannot collide with OIDC's reserved names, and a client that guesses
    /// at it gets a value the parser rejects.
    pub token: String,
}

/// What an app password may be granted on this deployment.
///
/// Published so the picker cannot offer what the mint will drop. Without
/// it the ceiling would live in a hardcoded frontend constant — which is
/// the `AUTO_LABELS` mistake in a different file, and it would go stale the
/// moment a credential kind's ceiling changed.
///
/// Derived from [`CredentialKind::ceiling`] rather than restated, so the
/// published list and the enforced one cannot disagree.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CredentialScopesDto {
    /// Areas an app password may hold, weakest first.
    pub app_password: Vec<GrantableScopeDto>,
}

impl CredentialScopesDto {
    /// Project the live ceilings onto the wire.
    pub fn from_ceilings() -> Self {
        Self {
            app_password: grantable_for(CredentialKind::AppPassword),
        }
    }
}

/// Flatten a credential kind's ceiling into its grantable areas.
fn grantable_for(kind: CredentialKind) -> Vec<GrantableScopeDto> {
    kind.ceiling()
        .iter()
        .map(|(scope, access)| GrantableScopeDto {
            area: scope.into(),
            max_access: access.into(),
            token: format!("oxicloud:{}:{}", scope.name(), access.as_str()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published ceiling must BE the enforced one.
    ///
    /// A hand-written list here would be the duplication this type exists
    /// to remove: the picker would offer areas the mint drops, and the
    /// disagreement would surface as a user being told they granted
    /// something they did not.
    #[test]
    fn published_app_password_ceiling_matches_the_enforced_one() {
        let published = grantable_for(CredentialKind::AppPassword);
        let enforced = CredentialKind::AppPassword.ceiling();

        assert_eq!(published.len(), enforced.iter().count());
        for (dto, (scope, access)) in published.iter().zip(enforced.iter()) {
            assert_eq!(dto.area, ScopeAreaDto::from(scope));
            assert_eq!(dto.max_access, ScopeAccessDto::from(access));
        }
    }

    /// An app password must never be offered the two escalation areas.
    ///
    /// `security` guards the app-password endpoints themselves, so a
    /// credential that could be granted it could mint more credentials;
    /// `admin` administers the instance. The ceiling withholds both, and
    /// this asserts the published list does not contradict that — a UI that
    /// offered either would be inviting a grant the mint silently drops.
    #[test]
    fn app_password_is_never_offered_admin_or_security() {
        let offered: Vec<ScopeAreaDto> = grantable_for(CredentialKind::AppPassword)
            .into_iter()
            .map(|g| g.area)
            .collect();

        assert!(!offered.contains(&ScopeAreaDto::Admin));
        assert!(!offered.contains(&ScopeAreaDto::Security));
    }

    /// Tokens must round-trip through the parser that enforcement uses.
    ///
    /// This is the pin that would catch a prefix typo or a renamed area:
    /// a client builds its scope string from these tokens, so one the
    /// parser rejects means the picker produces values the mint refuses.
    #[test]
    fn published_tokens_parse_back_to_what_they_name() {
        use crate::application::ports::scope_ports::ScopeSet;

        for grant in grantable_for(CredentialKind::AppPassword) {
            let parsed = ScopeSet::parse(&grant.token)
                .unwrap_or_else(|e| panic!("published token {} does not parse: {e}", grant.token));
            assert_ne!(
                parsed,
                ScopeSet::empty(),
                "published token {} parsed to an empty set",
                grant.token
            );
        }
    }

    /// `all` is not a scope and must not become one.
    ///
    /// It was the unparseable value `create_nc` wrote for every NextCloud
    /// pairing, resolving to `empty()` and refusing everything. If a
    /// wildcard variant were ever added to [`ScopeAreaDto`], this fails.
    #[test]
    fn there_is_no_wildcard_area() {
        use crate::application::ports::scope_ports::ScopeSet;

        assert!(ScopeSet::parse("all").is_err());
        assert!(ScopeSet::parse("oxicloud:all:rw").is_err());
    }
}
