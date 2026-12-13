//! An IP address and what resolving it yielded.
//!
//! Distinct from [`geo_dto`](super::geo_dto), which is the photo map's EXIF
//! coordinates — same word, unrelated feature.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// An address, and what the geolocation database says about it.
///
/// **This replaced a bare `String` on three wire fields** —
/// `SessionSummaryDto::created_ip`, `SessionSummaryDto::last_seen_ip` and
/// `AppPasswordSummaryDto::last_used_ip` — rather than sitting beside them as
/// a `*_country` sibling. The reason is that siblings permit a state that
/// cannot exist: `created_country: "FR"` with `created_ip: null` is a country
/// for an address we never recorded, representable by the type and forbidden
/// by nothing. Nested, a country cannot exist without its address.
///
/// Grouping an existing field is the one breaking change in the geolocation
/// design, so it was taken while every consumer was still ours. See
/// `docs/plan/ip-geolocation.md`.
///
/// `country` is `None` whenever the lookup produced nothing, and that
/// deliberately covers two cases at once: the feature is off (no database
/// configured) or the database has no entry for this address. Neither is a
/// fact about the address, so neither is worth distinguishing on the wire —
/// and a client that cannot tell them apart cannot accidentally present a
/// miss as "unknown country".
// `Deserialize` because `FullUserDto` carries one and is itself
// deserialised (the plugin user-lifecycle hook round-trips it). `country`
// needs `default` to survive the `skip_serializing_if` above it: a payload
// written by us omits the field entirely when it did not resolve.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IpGeoLocDto {
    /// The address itself, as observed.
    pub ip: String,
    /// ISO 3166-1 alpha-2, uppercase. The client renders a localised name
    /// with `Intl.DisplayNames`, so no country NAME crosses the wire — which
    /// is also why the database's own ten languages go unused: `Intl` covers
    /// all sixteen of ours.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub country: Option<String>,
}

impl IpGeoLocDto {
    /// An address with no lookup performed — the shape every call site
    /// produces until the resolver lands.
    pub fn unresolved(ip: impl Into<String>) -> Self {
        Self {
            ip: ip.into(),
            country: None,
        }
    }
}
