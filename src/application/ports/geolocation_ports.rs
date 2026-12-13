//! Resolving an IP address to a country, as seen by the application layer.
//!
//! The port exists so the DTO enrichment below can live beside the DTO it
//! fills in, without the application layer knowing that the answer comes
//! from a memory-mapped MaxMind file — or, one day, from something else.
//! `docs/plan/ip-geolocation.md`.

use std::collections::HashMap;

use crate::application::dtos::ip_geoloc_dto::IpGeoLocDto;

/// Answers "which country is this address in?", or nothing.
///
/// Nothing covers two cases on purpose — no database configured, and a
/// database with no entry for this address. Neither is a fact about the
/// address, and a caller that cannot tell them apart cannot present a miss
/// as "unknown country".
#[cfg_attr(test, mockall::automock)]
pub trait CountryLookupPort: Send + Sync {
    /// ISO 3166-1 alpha-2, uppercase.
    fn country(&self, ip: &str) -> Option<String>;
}

/// Fills in `country` for every address in a response, resolving each
/// DISTINCT address once.
///
/// The dedupe is the reason this is a batch helper rather than a per-field
/// call: a session list routinely repeats one address — several sessions from
/// one home connection — and the map lives and dies with the response, so
/// unlike a long-lived cache it cannot serve a stale country after
/// `oxicloud geoip update` swaps the file. There is deliberately no cache
/// beyond this: the database is memory-mapped, a lookup is a tree walk in
/// the low hundreds of nanoseconds, and the page cache already is the cache.
pub fn resolve_countries<'a>(
    lookup: Option<&dyn CountryLookupPort>,
    addresses: impl IntoIterator<Item = &'a mut IpGeoLocDto>,
) {
    let Some(lookup) = lookup else {
        return;
    };
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    for addr in addresses {
        let country = seen
            .entry(addr.ip.clone())
            .or_insert_with(|| lookup.country(&addr.ip))
            .clone();
        addr.country = country;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_each_distinct_address_once() {
        // The dedupe, which is the whole point of the batch shape: a session
        // list repeats one address across several rows, and three rows from
        // one home connection must not cost three lookups.
        let mut lookup = MockCountryLookupPort::new();
        lookup
            .expect_country()
            .withf(|ip| ip == "198.51.100.7")
            .times(1)
            .returning(|_| Some("FR".to_string()));
        lookup
            .expect_country()
            .withf(|ip| ip == "203.0.113.9")
            .times(1)
            .returning(|_| None);

        let mut rows = [
            IpGeoLocDto::unresolved("198.51.100.7"),
            IpGeoLocDto::unresolved("203.0.113.9"),
            IpGeoLocDto::unresolved("198.51.100.7"),
        ];
        resolve_countries(Some(&lookup), rows.iter_mut());

        assert_eq!(rows[0].country.as_deref(), Some("FR"));
        assert_eq!(rows[1].country, None, "a miss stays a miss");
        assert_eq!(
            rows[2].country.as_deref(),
            Some("FR"),
            "the repeat must be filled from the same answer"
        );
    }

    #[test]
    fn without_a_lookup_every_address_stays_unresolved() {
        // The feature-off path: no database configured, so `country` is
        // absent on the wire and no client can tell that from "no entry for
        // this address" — which is the point.
        let mut rows = [IpGeoLocDto::unresolved("198.51.100.7")];
        resolve_countries(None, rows.iter_mut());
        assert_eq!(rows[0].country, None);
    }
}
