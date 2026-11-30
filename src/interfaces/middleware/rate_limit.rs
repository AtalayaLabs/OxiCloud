//! IP-based rate limiting middleware for authentication endpoints.
//!
//! Uses `moka` TTL caches (already a project dependency) to track request
//! counts per client IP.  Each protected endpoint group gets its own
//! [`RateLimiter`] instance with independently tuneable limits.
//!
//! Client IP resolution is delegated to [`super::trusted_proxy::client_ip`],
//! which honours `OXICLOUD_TRUST_PROXY_CIDR` for proxy-header forwarding.
//!
//! When the limit is exceeded a `429 Too Many Requests` response is returned
//! with a `Retry-After` header indicating how many seconds to wait.

use axum::{
    http::{HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use moka::sync::Cache;
use std::sync::Arc;
use std::time::Duration;

/// A simple sliding-window counter keyed by IP address.
///
/// Each key lives for `window` seconds; every request increments the counter.
/// Once the counter reaches `max_requests` the request is rejected.
#[derive(Clone)]
pub struct RateLimiter {
    /// Maps `IP -> request_count` with automatic TTL expiration.
    cache: Cache<String, u32>,
    /// Maximum requests allowed within the window.
    max_requests: u32,
    /// Window duration in seconds (also used for `Retry-After`).
    window_secs: u64,
}

impl RateLimiter {
    /// Create a new rate limiter.
    ///
    /// * `max_requests`, ceiling per IP within the window
    /// * `window_secs` , sliding window duration
    /// * `max_entries` , upper bound on tracked IPs (evicts LRU when exceeded)
    pub fn new(max_requests: u32, window_secs: u64, max_entries: u64) -> Self {
        let cache = Cache::builder()
            .time_to_live(Duration::from_secs(window_secs))
            .max_capacity(max_entries)
            .build();
        Self {
            cache,
            max_requests,
            window_secs,
        }
    }

    /// Check whether the IP is allowed. Returns `Ok(current_count)` or
    /// `Err(StatusCode::TOO_MANY_REQUESTS)`.
    #[allow(clippy::result_unit_err)]
    pub fn check_and_increment(&self, ip: &str) -> Result<u32, ()> {
        // Lock-free read (borrows the key — no allocation), then one
        // write-back. The previous shape allocated the key TWICE and paid
        // a locking `entry()` op on top of the insert; moka's
        // `and_upsert_with` alternative benchmarked slower still
        // (benches/ROUND11.md §20). Read-then-write is not atomic, but it
        // never was — under a concurrent burst both shapes can undercount
        // the same way, which only makes the limiter marginally lenient,
        // never wrongly strict.
        let count = self.cache.get(ip).unwrap_or(0) + 1;

        // On re-insert moka resets the TTL; for rate limiting this is fine
        // because it means the window "slides" forward on activity.
        self.cache.insert(ip.to_string(), count);

        if count > self.max_requests {
            Err(())
        } else {
            Ok(count)
        }
    }

    /// Seconds the client should wait before retrying.
    pub fn retry_after(&self) -> u64 {
        self.window_secs
    }
}

// ─── Axum middleware factories ──────────────────────────────────────────────

/// Extract the most-likely real client IP from headers / connection info.
///
/// Proxy headers (`X-Forwarded-For`, `X-Real-Ip`) are only trusted when the
/// TCP peer address falls within `OXICLOUD_TRUST_PROXY_CIDR`.  Without a
/// configured CIDR list an attacker could spoof headers to bypass rate limiting.
pub fn extract_client_ip<B>(req: &Request<B>) -> String {
    super::trusted_proxy::client_ip(req, false)
}

/// Build a rate-limit response with the standard `Retry-After` header.
///
/// Public so handlers that do their own (non-middleware) rate checks —
/// e.g. the email-invite branch of `POST /api/grants`, where the limit
/// only applies to one subject variant — can return the same shape.
pub fn too_many_requests(retry_after: u64) -> Response {
    let body = serde_json::json!({
        "error": "Too many requests",
        "retry_after_secs": retry_after,
    });
    let mut resp = (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response();
    if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert("retry-after", val);
    }
    resp
}

/// Shared body of every per-endpoint limiter below.
///
/// The public wrappers differ only in the `endpoint` they name in the warning,
/// so the decision lives here once: each endpoint gets its own `RateLimiter`
/// (its own budget), but they all enforce it identically.
async fn enforce(
    limiter: &RateLimiter,
    endpoint: &'static str,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let ip = extract_client_ip(&req);
    match limiter.check_and_increment(&ip) {
        Ok(_) => next.run(req).await,
        Err(()) => {
            tracing::warn!(ip = %ip, endpoint, "Rate limit exceeded");
            too_many_requests(limiter.retry_after())
        }
    }
}

/// Axum middleware: rate-limit login attempts.
///
/// Inject via:
/// ```ignore
/// .layer(axum::middleware::from_fn_with_state(limiter, rate_limit_login))
/// ```
pub async fn rate_limit_login(
    State(limiter): axum::extract::State<Arc<RateLimiter>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    enforce(&limiter, "login", req, next).await
}

/// Axum middleware: rate-limit registration attempts.
pub async fn rate_limit_register(
    State(limiter): axum::extract::State<Arc<RateLimiter>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    enforce(&limiter, "register", req, next).await
}

/// Axum middleware: rate-limit token refresh attempts.
pub async fn rate_limit_refresh(
    State(limiter): axum::extract::State<Arc<RateLimiter>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    enforce(&limiter, "refresh", req, next).await
}

/// Axum middleware: rate-limit share-password verification.
///
/// `POST /api/s/{token}/verify` is unauthenticated and runs Argon2id at the
/// configured memory cost per call, so it is both a password oracle and a
/// memory amplifier — the same two properties that earned `/api/auth/login` a
/// limiter. It is budgeted from `login_max_requests`/`login_window_secs` for
/// exactly that reason: a share password is a password, and an operator who
/// tightens the login budget means to tighten password guessing everywhere.
pub async fn rate_limit_share_verify(
    State(limiter): axum::extract::State<Arc<RateLimiter>>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    enforce(&limiter, "share_verify", req, next).await
}

use axum::extract::State;

/// Backs off a client that is failing authentication in a loop.
///
/// Named for the behaviour rather than the surface: nothing here is
/// DAV-specific, and the knob (`OXICLOUD_RATE_LIMIT_AUTH_FAILURE_MAX`) is
/// deliberately generic so another auth surface can adopt it without a
/// second limit appearing beside this one. Applied today to the DAV doors,
/// which are where the flooding happens.
///
/// **Not NextCloud-specific either.** A client that has lost its credential
/// retries forever, and the shape is the same whichever door it knocks on:
/// `/webdav`, `/caldav`, `/carddav` and `/remote.php/dav` all answer 401
/// with a Basic challenge, and a client with nothing to send just asks
/// again — around ten times a second in the case that prompted this. For
/// a NextCloud pairing there is not even a protocol signal to tell it
/// otherwise: Login Flow v2's poll answers 404 for pending and for
/// refused alike. 429 with `Retry-After` is the only thing that makes any
/// of them stop.
///
/// **An address that is getting in is never backed off.** That exemption
/// is the point, not a refinement: Thunderbird, DAVx⁵, Finder and friends
/// do not send credentials preemptively — they probe, take the challenge,
/// and retry authenticated — so one FAILURE per request is what correct
/// behaviour looks like. Counting failures alone would throttle a healthy
/// sync, and a throttled sync costs a user their files while a noisy log
/// costs an operator attention. Behind NAT this under-throttles, one
/// working client exempting a broken one beside it, which is the right
/// direction to be wrong in.
pub struct AuthFailureBackoff {
    failures: RateLimiter,
    recent_success: moka::future::Cache<String, ()>,
}

/// Key an address's failures by the CLIENT as well, not the address alone.
///
/// Keying on IP alone is unusable where clients share one: on a single
/// host every one of them is `127.0.0.1`, so a single healthy DAV client
/// exempts a broken one beside it — and because a success refreshes the
/// exemption, it does so for as long as it keeps syncing. The flood then
/// never backs off, which is exactly what happened in testing.
///
/// The user agent separates them. It is CLIENT-CONTROLLED, so this is a
/// politeness and noise control, not a security boundary: anything that
/// wanted to evade it could vary the header. Password guessing is bounded
/// elsewhere, by the account lockout (`lockout_max_failures`), which keys
/// on the account rather than the connection.
///
/// Bounded and lossy on purpose — a cache key must not grow with a header
/// a caller chooses the length of.
fn backoff_key(ip: &str, user_agent: Option<&str>) -> String {
    const UA_KEY_LEN: usize = 96;
    match user_agent {
        Some(ua) if !ua.is_empty() => {
            let mut cut = ua.len().min(UA_KEY_LEN);
            // Never split a multi-byte character: the agent is arbitrary
            // client input, and slicing it by bytes is a reachable panic.
            while cut > 0 && !ua.is_char_boundary(cut) {
                cut -= 1;
            }
            format!("{ip}|{}", &ua[..cut])
        }
        _ => format!("{ip}|-"),
    }
}

impl AuthFailureBackoff {
    /// `window_secs` governs both halves, and must: an exemption that
    /// outlived the count it exempts would silently disable the limiter.
    pub fn new(max_failures: u32, window_secs: u64, max_entries: u64) -> Self {
        Self {
            failures: RateLimiter::new(max_failures, window_secs, max_entries),
            recent_success: moka::future::Cache::builder()
                .time_to_live(std::time::Duration::from_secs(window_secs))
                .max_capacity(max_entries)
                .build(),
        }
    }

    /// `Some(retry_after_secs)` when this address should be told to stop.
    ///
    /// Checks the exemption BEFORE counting, so a client that is
    /// authenticating never accumulates toward a limit it cannot reach.
    pub async fn check(&self, ip: &str, user_agent: Option<&str>) -> Option<u64> {
        let key = backoff_key(ip, user_agent);
        if self.recent_success.get(&key).await.is_some() {
            return None;
        }
        if self.failures.check_and_increment(&key).is_err() {
            return Some(self.failures.retry_after());
        }
        None
    }

    /// Record that this address authenticated, which exempts it.
    pub async fn note_success(&self, ip: &str, user_agent: Option<&str>) {
        self.recent_success
            .insert(backoff_key(ip, user_agent), ())
            .await;
    }
}

#[cfg(test)]
mod dav_backoff_tests {
    use super::*;

    /// **Legitimate traffic is never throttled**, which is why the
    /// exemption exists rather than a bare failure count.
    ///
    /// The case that matters: an address well over the failure limit that
    /// is nonetheless authenticating. That is the probe-then-authenticate
    /// pattern every spec-compliant DAV client uses — Thunderbird, DAVx⁵,
    /// Apple Calendar, file managers — where one FAILURE per request is
    /// correct behaviour. Counting failures alone would throttle a healthy
    /// sync, and a throttled sync costs a user their files.
    #[tokio::test]
    async fn an_authenticating_address_is_never_backed_off() {
        // One failure allowed per window, so the second would trip it.
        let b = AuthFailureBackoff::new(1, 60, 100);
        assert!(
            b.check("10.0.0.1", Some("mirall/35")).await.is_none(),
            "first failure is allowed"
        );

        // It got in — from here on it is exempt however many probes it
        // makes.
        b.note_success("10.0.0.1", Some("mirall/35")).await;
        for _ in 0..20 {
            assert!(
                b.check("10.0.0.1", Some("mirall/35")).await.is_none(),
                "an address that authenticates must never be throttled"
            );
        }
    }

    /// The loop this exists for: never gets in, keeps asking.
    #[tokio::test]
    async fn an_address_that_never_succeeds_is_told_to_stop() {
        let b = AuthFailureBackoff::new(2, 60, 100);
        assert!(b.check("10.0.0.2", Some("mirall/35")).await.is_none());
        assert!(b.check("10.0.0.2", Some("mirall/35")).await.is_none());
        let retry = b.check("10.0.0.2", Some("mirall/35")).await;
        assert!(retry.is_some(), "third failure trips the limit");
        assert!(
            retry.unwrap() > 0,
            "Retry-After must tell the client how long"
        );
    }

    /// **Two clients on ONE address are tracked apart.**
    ///
    /// The case that made the first version useless: on a single host
    /// every client is `127.0.0.1`, so keying by address alone let a
    /// healthy client's success exempt a broken one beside it — and
    /// because every success refreshes the exemption, it did so for as
    /// long as the healthy one kept syncing. The flood never backed off.
    ///
    /// The agent is client-controlled, so this is a politeness control
    /// rather than a security boundary; password guessing is bounded by
    /// the account lockout, which keys on the account.
    #[tokio::test]
    async fn one_healthy_client_does_not_exempt_a_broken_one_on_the_same_address() {
        let b = AuthFailureBackoff::new(1, 60, 100);
        let healthy = Some("DAVx5/4.3.6");
        let broken = Some("mirall/35.0.3");

        // The healthy client gets in, which exempts IT.
        b.note_success("127.0.0.1", healthy).await;
        for _ in 0..5 {
            assert!(b.check("127.0.0.1", healthy).await.is_none());
        }

        // The broken one, same address, is still counted and still told
        // to stop.
        assert!(
            b.check("127.0.0.1", broken).await.is_none(),
            "first is allowed"
        );
        assert!(
            b.check("127.0.0.1", broken).await.is_some(),
            "a broken client must back off even when a healthy one shares its address"
        );
    }

    /// No agent at all still works — it keys as its own bucket rather
    /// than sharing one with every other anonymous caller's agent.
    #[tokio::test]
    async fn a_missing_agent_is_its_own_bucket() {
        let b = AuthFailureBackoff::new(1, 60, 100);
        b.note_success("127.0.0.1", Some("mirall/35")).await;
        assert!(b.check("127.0.0.1", None).await.is_none());
        assert!(
            b.check("127.0.0.1", None).await.is_some(),
            "an agentless caller is not exempted by a named client's success"
        );
    }

    /// Per address, so one broken client cannot silence another.
    #[tokio::test]
    async fn the_backoff_is_per_address() {
        let b = AuthFailureBackoff::new(1, 60, 100);
        assert!(b.check("10.0.0.3", Some("mirall/35")).await.is_none());
        assert!(
            b.check("10.0.0.3", Some("mirall/35")).await.is_some(),
            "this one is over"
        );
        assert!(
            b.check("10.0.0.4", Some("mirall/35")).await.is_none(),
            "a different address starts from zero"
        );
    }
}
