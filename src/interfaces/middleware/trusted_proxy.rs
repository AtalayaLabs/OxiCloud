//! Trusted-proxy CIDR list and client IP resolution.
//!
//! Set `OXICLOUD_TRUST_PROXY_CIDR` to a comma-separated list of CIDR blocks
//! whose source IPs are trusted to set `X-Forwarded-For` / `X-Real-Ip`:
//!
//! ```text
//! OXICLOUD_TRUST_PROXY_CIDR=127.0.0.1/32,10.0.0.0/8,172.16.0.0/12,::1/128
//! ```
//!
//! When the TCP peer address falls inside one of those CIDRs,
//! `X-Forwarded-For` is read from the RIGHT, skipping trusted hops: the
//! first untrusted address is the client. Entries further left arrived in
//! the client's own request and prove nothing. `X-Real-Ip` is used only
//! when there is no `X-Forwarded-For`.  When the peer is **not** trusted,
//! or no proxy headers are present, the raw TCP peer address is returned.
//!
//! IPv4-mapped IPv6 addresses (`::ffff:x.x.x.x`) are automatically
//! normalised to their IPv4 equivalent before CIDR lookup.

use axum::extract::ConnectInfo;
use axum::http::Request;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;

// ─── CIDR list ───────────────────────────────────────────────────────────────

static TRUSTED_CIDRS: OnceLock<Vec<(IpAddr, u8)>> = OnceLock::new();

fn trusted_cidrs() -> &'static [(IpAddr, u8)] {
    TRUSTED_CIDRS.get_or_init(|| {
        let mut cidrs: Vec<(IpAddr, u8)> = std::env::var("OXICLOUD_TRUST_PROXY_CIDR")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| parse_cidr(s.trim()))
            .collect();

        // Backward-compat: OXICLOUD_TRUST_PROXY_HEADERS=true trusts all source IPs.
        let legacy = std::env::var("OXICLOUD_TRUST_PROXY_HEADERS")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        if legacy {
            tracing::warn!(
                "OXICLOUD_TRUST_PROXY_HEADERS is deprecated — \
                 use OXICLOUD_TRUST_PROXY_CIDR to restrict trusted proxy source IPs. \
                 Falling back to trust all IPs (0.0.0.0/0 and ::/0)."
            );
            cidrs.push(("0.0.0.0".parse().unwrap(), 0));
            cidrs.push(("::".parse().unwrap(), 0));
        }

        cidrs
    })
}

fn parse_cidr(s: &str) -> Option<(IpAddr, u8)> {
    let (addr_s, prefix_s) = s.split_once('/')?;
    let addr: IpAddr = addr_s.parse().ok()?;
    let prefix: u8 = prefix_s.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if prefix > max {
        return None;
    }
    Some((addr, prefix))
}

// ─── CIDR matching ───────────────────────────────────────────────────────────

fn ipv4_in_cidr(base: Ipv4Addr, prefix: u8, ip: Ipv4Addr) -> bool {
    if prefix == 0 {
        return true;
    }
    let shift = 32 - u32::from(prefix);
    let mask = !0u32 << shift;
    (u32::from(base) & mask) == (u32::from(ip) & mask)
}

fn ipv6_in_cidr(base: Ipv6Addr, prefix: u8, ip: Ipv6Addr) -> bool {
    if prefix == 0 {
        return true;
    }
    let shift = 128 - u32::from(prefix);
    let mask = !0u128 << shift;
    (u128::from(base) & mask) == (u128::from(ip) & mask)
}

/// Normalise an IP to IPv4 if it is an IPv4-mapped IPv6 address.
fn normalise(ip: IpAddr) -> IpAddr {
    if let IpAddr::V6(v6) = ip
        && let Some(v4) = v6.to_ipv4_mapped()
    {
        return IpAddr::V4(v4);
    }
    ip
}

fn cidr_contains(base: IpAddr, prefix: u8, target: IpAddr) -> bool {
    let base = normalise(base);
    let target = normalise(target);
    match (base, target) {
        (IpAddr::V4(b), IpAddr::V4(t)) => ipv4_in_cidr(b, prefix, t),
        (IpAddr::V6(b), IpAddr::V6(t)) => ipv6_in_cidr(b, prefix, t),
        _ => false,
    }
}

/// Logs the loaded CIDR list at INFO level.  Call once at startup, after the
/// tracing subscriber is initialised, to make the effective configuration
/// visible in the logs.
pub fn log_config() {
    let cidrs = trusted_cidrs();
    if cidrs.is_empty() {
        tracing::info!(
            "trusted proxy CIDRs: none — X-Forwarded-For/X-Real-Ip headers will be ignored"
        );
    } else {
        let list: Vec<String> = cidrs
            .iter()
            .map(|(addr, prefix)| format!("{addr}/{prefix}"))
            .collect();
        tracing::info!("trusted proxy CIDRs: {}", list.join(", "));
    }
}

/// Browser-facing origin of a request (`X-Forwarded-*`, else `Host`), in
/// [`crate::common::config::normalize_origin`] form. Selects among the
/// operator's OIDC redirect entries only (#117).
pub fn request_origin(headers: &axum::http::HeaderMap) -> Option<String> {
    let (scheme, host) = crate::interfaces::middleware::dpop::external_scheme_host(headers);
    crate::common::config::normalize_origin(&scheme, &host)
}

/// Returns `true` when `peer` falls inside one of the configured CIDR ranges.
pub fn is_trusted_proxy(peer: IpAddr) -> bool {
    in_cidrs(trusted_cidrs(), peer)
}

fn in_cidrs(cidrs: &[(IpAddr, u8)], ip: IpAddr) -> bool {
    cidrs
        .iter()
        .any(|&(base, prefix)| cidr_contains(base, prefix, ip))
}

// ─── IP extraction ───────────────────────────────────────────────────────────

/// One forwarded address: bare, with a port, or bracketed IPv6.
fn parse_forwarded_ip(entry: &str) -> Option<IpAddr> {
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| {
            let v6 = entry.strip_prefix('[')?.strip_suffix(']')?;
            v6.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
        })
        .map(normalise)
}

/// The client address a TRUSTED peer reports, or `None` to use the peer.
fn forwarded_client_ip(headers: &axum::http::HeaderMap, cidrs: &[(IpAddr, u8)]) -> Option<IpAddr> {
    let mut client = None;
    let mut has_xff = false;
    // Several header lines are one list, in order.
    let entries = headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .flat_map(|line| line.as_bytes().rsplit(|b| *b == b','))
        .map(|entry| entry.trim_ascii())
        .filter(|entry| !entry.is_empty());
    for entry in entries {
        has_xff = true;
        // Garbage was not written by a trusted hop, so nothing left of it
        // counts either; keep the last hop that is vouched for.
        let Some(ip) = std::str::from_utf8(entry).ok().and_then(parse_forwarded_ip) else {
            break;
        };
        client = Some(ip);
        if !in_cidrs(cidrs, ip) {
            break;
        }
    }
    if has_xff {
        return client;
    }
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_forwarded_ip(v.trim()))
}

/// Resolve the effective client IP for a request.
///
/// * `include_port` — when `true` the returned string for direct (non-proxied)
///   connections includes the port, e.g. `"127.0.0.1:12345"`.  Pass `false`
///   for contexts that only need the bare IP (e.g. rate-limiting keys).
pub fn client_ip<B>(req: &Request<B>, include_port: bool) -> String {
    let peer: Option<SocketAddr> = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);

    client_ip_from_parts(req.headers(), peer, include_port)
}

/// A resolved client-IP source, held without allocating a `String`.
/// [`std::fmt::Display`] renders it directly into the
/// caller's buffer (the tracing span's field storage), so the per-request
/// span factory no longer materializes an intermediate `String` on every
/// request (benches/ROUND13.md §H2). Bytes rendered are identical to
/// [`client_ip`]/[`client_ip_from_parts`] for all four cases.
pub enum ClientIpDisplay {
    /// Proxy-forwarded client address (`X-Forwarded-For` / `X-Real-Ip`).
    Forwarded(IpAddr),
    /// Direct TCP peer, rendered with the port.
    PeerWithPort(SocketAddr),
    /// Direct TCP peer, rendered as the bare IP.
    PeerIp(IpAddr),
    /// No connection info available.
    Unknown,
}

impl std::fmt::Display for ClientIpDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientIpDisplay::Forwarded(ip) => write!(f, "{ip}"),
            ClientIpDisplay::PeerWithPort(addr) => write!(f, "{addr}"),
            ClientIpDisplay::PeerIp(ip) => write!(f, "{ip}"),
            ClientIpDisplay::Unknown => f.write_str("unknown"),
        }
    }
}

/// Zero-allocation twin of [`client_ip_from_parts`]: resolves the client-IP
/// source without producing an owned `String`.
pub fn client_ip_display_from_parts(
    headers: &axum::http::HeaderMap,
    peer: Option<SocketAddr>,
    include_port: bool,
) -> ClientIpDisplay {
    resolve(headers, peer, include_port, trusted_cidrs())
}

fn resolve(
    headers: &axum::http::HeaderMap,
    peer: Option<SocketAddr>,
    include_port: bool,
    cidrs: &[(IpAddr, u8)],
) -> ClientIpDisplay {
    let Some(peer) = peer else {
        return ClientIpDisplay::Unknown;
    };
    if in_cidrs(cidrs, peer.ip())
        && let Some(ip) = forwarded_client_ip(headers, cidrs)
    {
        return ClientIpDisplay::Forwarded(ip);
    }
    if include_port {
        ClientIpDisplay::PeerWithPort(peer)
    } else {
        ClientIpDisplay::PeerIp(peer.ip())
    }
}

/// Zero-allocation twin of [`client_ip`] for the request-span factory.
pub fn client_ip_display<B>(req: &Request<B>, include_port: bool) -> ClientIpDisplay {
    let peer: Option<SocketAddr> = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    client_ip_display_from_parts(req.headers(), peer, include_port)
}

/// Same as [`client_ip`], but operates on already-extracted parts (headers
/// plus an optional TCP peer).  Handlers that don't take a full `Request<B>`,
/// e.g. those that consume the body via `Json<…>`, can still derive a stable
/// client identifier with this entry point.
pub fn client_ip_from_parts(
    headers: &axum::http::HeaderMap,
    peer: Option<SocketAddr>,
    include_port: bool,
) -> String {
    client_ip_display_from_parts(headers, peer, include_port).to_string()
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve with `lines` as the X-Forwarded-For header lines and the
    /// proxies 127.0.0.0/8, 10.0.0.0/8 and fd00::/8 trusted.
    fn via(peer: &str, lines: &[&str], real_ip: Option<&str>) -> String {
        let cidrs: Vec<_> = ["127.0.0.0/8", "10.0.0.0/8", "fd00::/8"]
            .into_iter()
            .filter_map(parse_cidr)
            .collect();
        let mut headers = axum::http::HeaderMap::new();
        for line in lines {
            headers.append("x-forwarded-for", line.parse().unwrap());
        }
        if let Some(ip) = real_ip {
            headers.insert("x-real-ip", ip.parse().unwrap());
        }
        resolve(&headers, Some(peer.parse().unwrap()), false, &cidrs).to_string()
    }

    /// The leftmost entry was trusted, so behind an appending proxy a client
    /// chose its own address and rotated past rate limit and lockout.
    #[test]
    fn a_client_cannot_choose_its_address_behind_an_appending_proxy() {
        for forged in ["1.1.1.1", "2.2.2.2, 3.3.3.3", "10.9.9.9", "garbage", ""] {
            let line = format!("{forged}, 203.0.113.7");
            assert_eq!(
                via("127.0.0.1:9", &[&line], None),
                "203.0.113.7",
                "{forged:?}"
            );
            // The proxy may append its own header line instead.
            assert_eq!(
                via("127.0.0.1:9", &[forged, "203.0.113.7"], None),
                "203.0.113.7",
                "{forged:?}"
            );
        }
    }

    #[test]
    fn trusted_hops_are_skipped_and_an_overwriting_proxy_still_works() {
        assert_eq!(via("127.0.0.1:9", &["203.0.113.7"], None), "203.0.113.7");
        assert_eq!(
            via("127.0.0.1:9", &["6.6.6.6, 203.0.113.7, 10.0.0.2"], None),
            "203.0.113.7"
        );
        // A client inside the trusted range is still the client.
        assert_eq!(
            via("127.0.0.1:9", &["10.0.0.5, 10.0.0.2"], None),
            "10.0.0.5"
        );
    }

    #[test]
    fn garbage_falls_back_to_the_last_vouched_address() {
        assert_eq!(via("127.0.0.1:9", &["unknown"], None), "127.0.0.1");
        assert_eq!(
            via("127.0.0.1:9", &["6.6.6.6, unknown, 10.0.0.2"], None),
            "10.0.0.2"
        );
        // A present but unusable list must not hand over to X-Real-Ip.
        assert_eq!(
            via("127.0.0.1:9", &["unknown"], Some("6.6.6.6")),
            "127.0.0.1"
        );
    }

    #[test]
    fn ports_brackets_and_mapped_addresses_are_accepted() {
        for (entry, ip) in [
            ("203.0.113.7:4711", "203.0.113.7"),
            ("2001:db8::1", "2001:db8::1"),
            ("[2001:db8::1]", "2001:db8::1"),
            ("[2001:db8::1]:443", "2001:db8::1"),
            ("::ffff:203.0.113.7", "203.0.113.7"),
        ] {
            assert_eq!(via("[fd00::2]:9", &[entry], None), ip, "{entry}");
        }
    }

    #[test]
    fn real_ip_is_the_fallback_and_an_untrusted_peer_is_never_believed() {
        assert_eq!(via("127.0.0.1:9", &[], Some("203.0.113.7")), "203.0.113.7");
        assert_eq!(via("127.0.0.1:9", &[], Some("junk")), "127.0.0.1");
        assert_eq!(
            via("198.51.100.1:9", &["203.0.113.7"], Some("203.0.113.7")),
            "198.51.100.1"
        );
    }

    #[test]
    fn ipv4_cidr_host() {
        let base: Ipv4Addr = "192.168.1.1".parse().unwrap();
        assert!(ipv4_in_cidr(base, 32, "192.168.1.1".parse().unwrap()));
        assert!(!ipv4_in_cidr(base, 32, "192.168.1.2".parse().unwrap()));
    }

    #[test]
    fn ipv4_cidr_subnet() {
        let base: Ipv4Addr = "10.0.0.0".parse().unwrap();
        assert!(ipv4_in_cidr(base, 8, "10.255.255.255".parse().unwrap()));
        assert!(!ipv4_in_cidr(base, 8, "11.0.0.1".parse().unwrap()));
    }

    #[test]
    fn ipv4_cidr_any() {
        let base: Ipv4Addr = "0.0.0.0".parse().unwrap();
        assert!(ipv4_in_cidr(base, 0, "1.2.3.4".parse().unwrap()));
    }

    #[test]
    fn ipv6_cidr_loopback() {
        let base: Ipv6Addr = "::1".parse().unwrap();
        assert!(ipv6_in_cidr(base, 128, "::1".parse().unwrap()));
        assert!(!ipv6_in_cidr(base, 128, "::2".parse().unwrap()));
    }

    #[test]
    fn ipv4_mapped_matches_v4_cidr() {
        // ::ffff:127.0.0.1 should match 127.0.0.1/8
        let base = IpAddr::V4("127.0.0.0".parse().unwrap());
        let mapped = IpAddr::V6("::ffff:127.0.0.1".parse().unwrap());
        assert!(cidr_contains(base, 8, mapped));
    }

    #[test]
    fn parse_cidr_valid() {
        assert_eq!(
            parse_cidr("10.0.0.0/8"),
            Some((IpAddr::V4("10.0.0.0".parse().unwrap()), 8))
        );
        assert_eq!(
            parse_cidr("::1/128"),
            Some((IpAddr::V6("::1".parse().unwrap()), 128))
        );
    }

    #[test]
    fn parse_cidr_invalid_prefix() {
        assert!(parse_cidr("10.0.0.0/33").is_none());
        assert!(parse_cidr("::1/129").is_none());
        assert!(parse_cidr("notanip/8").is_none());
    }
}
