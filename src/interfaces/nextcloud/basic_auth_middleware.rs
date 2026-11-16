use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::Engine;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::application::dtos::folder_dto::FolderDto;
use crate::common::di::AppState;
use crate::interfaces::middleware::auth::CurrentCaller;

/// Markerless-chroot cache: default-drive root folder id → `FolderDto`.
///
/// This middleware wraps EVERY protected NextCloud route (DAV files,
/// per-chunk uploads, trashbin, previews, avatars, OCS polls). With the
/// app-password verification already cached, the chroot resolution was the
/// last per-request DB work: `find_default_for_user` (now cached in
/// `DrivePgRepository`) plus this folder-by-PK fetch. A desktop sync run
/// issues hundreds of these per minute for a value that changes only on a
/// root-folder rename — the 30 s TTL bounds that staleness (mirrors
/// `drive_role_cache` / the default-drive cache; measured in
/// `benches/CHROOT-CACHE.md`).
///
/// Only the MARKERLESS branch is cached: it targets the caller's own
/// default drive root, so no per-request authorization decision is being
/// skipped. The drive-marker branch keeps its `get_folder_with_perms`
/// check on every request.
// `Arc<FolderDto>` values: a hit hands back a refcount bump instead of a
// deep clone of the DTO's ~5 owned Strings (moka's `get` clones `V`), and
// the same `Arc` then rides inside `NcSession` for the whole request.
static NC_CHROOT_CACHE: LazyLock<moka::sync::Cache<uuid::Uuid, Arc<FolderDto>>> =
    LazyLock::new(|| {
        moka::sync::Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(30))
            .build()
    });

#[derive(Debug, thiserror::Error)]
pub enum NextcloudAuthError {
    #[error("Unauthorized")]
    Unauthorized,
    #[error("Nextcloud services unavailable")]
    ServiceUnavailable,
    #[error("Internal error: {0}")]
    Internal(String),
}

impl IntoResponse for NextcloudAuthError {
    fn into_response(self) -> Response {
        match self {
            NextcloudAuthError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Basic realm=\"OxiCloud\"")],
                "Unauthorized",
            )
                .into_response(),
            NextcloudAuthError::ServiceUnavailable => {
                (StatusCode::SERVICE_UNAVAILABLE, "Nextcloud unavailable").into_response()
            }
            NextcloudAuthError::Internal(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            }
        }
    }
}

pub async fn basic_auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, NextcloudAuthError> {
    tracing::debug!("[NC] {} {}", request.method(), request.uri());

    // ── Back off a client that is failing in a loop ──────────────────
    //
    // A NextCloud client whose pairing was refused or expired retries at
    // roughly ten requests a second, forever: Login Flow v2 gives it no way
    // to learn it was refused, so nothing it receives tells it to stop
    // except a 429 with `Retry-After`.
    //
    // Only an address with NO recent success is ever counted — the
    // exemption lives in `AuthFailureBackoff` and is checked before the count,
    // so a client that is authenticating never accumulates toward a limit
    // it cannot reach.
    let client_ip = crate::interfaces::middleware::rate_limit::extract_client_ip(&request);
    // Keyed by agent too: on one host every client is 127.0.0.1, so keying
    // by address alone lets a healthy client's success exempt a broken one
    // beside it for as long as it keeps syncing.
    let client_ua = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(retry_after) = state
        .core
        .auth_failure_backoff
        .check(&client_ip, client_ua.as_deref())
        .await
    {
        tracing::info!(
            target: "audit",
            event = "auth.failure_throttled",
            reason = "repeated_failures_no_recent_success",
            protocol = "nextcloud",
            client_ip = %client_ip,
            "👮🏻‍♂️ DAV auth failing in a loop; answering 429 so the client backs off"
        );
        return Ok(crate::interfaces::middleware::rate_limit::too_many_requests(retry_after));
    }

    // Borrow the Authorization header directly rather than cloning the whole
    // HeaderMap per NC sync request; the borrow ends at `parse_basic_auth`
    // below, before any request mutation (benches/ROUND14.md §A4).
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            // DEBUG, not warn. A credential-less request is the FIRST half
            // of the Basic handshake — the client probes, we answer 401
            // with `WWW-Authenticate`, it retries with credentials. That is
            // the protocol working, not a fault.
            //
            // At warn it also doubled the noise: the access log already
            // records `status=401` for the same request, so an operator got
            // two lines per probe. A NextCloud client that has lost its
            // credential — a refused or expired pairing — retries its sync
            // loop indefinitely, and there is nothing we can send to stop
            // it: Login Flow v2 has no "denied" reply, and its poll answers
            // 404 for pending and for gone alike. So this path is not just
            // expected, it is expected to REPEAT, and it must not bury the
            // log while it does.
            tracing::debug!(
                target: "oxicloud::nextcloud::auth",
                method = %request.method(),
                uri = %request.uri(),
                "no Authorization header; answering 401 with a Basic challenge"
            );
            NextcloudAuthError::Unauthorized
        })?;

    let (raw_username, password) =
        parse_basic_auth(auth_header).ok_or(NextcloudAuthError::Unauthorized)?;

    // Canonicalise the whole Basic-Auth username to lowercase.
    //
    // Usernames are canonical (lowercase) in the DB post-migration
    // (`docs/plan/username-lowercase.md`), and NC / DAVX5 clients that
    // cached URLs from before the migration keep sending `Alice:pass`
    // — the server continues to accept that indefinitely by
    // lowercasing here. Safe for the multi-drive `user~drive_uuid`
    // composite because UUID hex `[0-9a-f-]` lowercases to itself.
    //
    // ASCII-only by `validate_username`'s charset check, so
    // `to_ascii_lowercase` is deterministic and locale-safe.
    let raw_username = raw_username.to_ascii_lowercase();

    // ── Multi-drive composite-username parse ────────────────────────
    // POC wire shape: `{username}~{drive_marker}` may appear in the
    // Basic Auth header. `~` was chosen because it needs no URL
    // encoding and doesn't collide with UUID hyphens. The marker
    // after `~` is a chroot SELECTOR (handled by `NcSession` via the
    // URL `{user}` segment), NOT an auth credential — the password
    // is verified against the username PREFIX. The middleware just
    // peels the prefix off so the app-password lookup uses the
    // canonical name. When no `~` is present, the request is a
    // plain single-drive ("home") NC sync.
    //
    // Reject `name~` (empty marker) and `~marker` (empty username)
    // at the auth boundary rather than treating them as "missing
    // marker" — they are unambiguous typos that would otherwise
    // silently fall into a different code path.
    // Borrow the prefix / marker out of the already-owned `raw_username`
    // (`split_once` yields `&str` slices) instead of allocating a duplicate
    // `String` per request — `username` is only ever passed by reference, and
    // `raw_username` outlives every use before it moves into `NcSession`
    // (benches/ROUND29.md §E).
    let (username, drive_marker): (&str, Option<&str>) = match raw_username.split_once('~') {
        Some(("", _)) => {
            tracing::warn!(
                "[NC] 401 malformed composite username (empty prefix): {}",
                raw_username
            );
            return Err(NextcloudAuthError::Unauthorized);
        }
        Some((_, "")) => {
            tracing::warn!(
                "[NC] 401 malformed composite username (empty marker): {}",
                raw_username
            );
            return Err(NextcloudAuthError::Unauthorized);
        }
        Some((u, m)) => (u, Some(m)),
        None => (raw_username.as_str(), None),
    };
    if drive_marker.is_some() && !state.nc_drive_markers() {
        tracing::info!(
            target: "audit",
            event = "auth.nc_basic_rejected",
            reason = "drive_marker_with_links",
            username = %username,
            "👮🏻‍♂️ NC Basic auth rejected: user~<drive> logins are off while links are on"
        );
        return Err(NextcloudAuthError::Unauthorized);
    }

    // Check account lockout before attempting password verification (saves CPU).
    // The lockout is per (account, IP), see #323 for rationale.
    let client_ip = crate::interfaces::middleware::rate_limit::extract_client_ip(&request);
    if let Some(auth_svc) = state.auth_service.as_ref()
        && let Err(secs) = auth_svc.login_lockout.check(username, &client_ip)
    {
        tracing::warn!(
            username = %username,
            client_ip = %client_ip,
            lockout_remaining_secs = secs,
            "[NC] Account locked, too many failed attempts from this IP"
        );
        return Err(NextcloudAuthError::Unauthorized);
    }

    let nextcloud = state
        .nextcloud
        .as_ref()
        .ok_or(NextcloudAuthError::ServiceUnavailable)?;

    // `client_ip` above already went through the trusted-proxy resolution,
    // so it is the client's address rather than a reverse proxy's. Both
    // values reach the DB only on an auth-cache MISS.
    let user_agent = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok());

    match nextcloud
        .app_passwords
        .verify_basic_auth(username, &password, Some(client_ip.as_str()), user_agent)
        .await
    {
        // No role in this tuple, deliberately: the Basic-auth cache has a
        // 300 s TTL, so a role from it can name one the user no longer
        // holds. The live one is read below, from the 30 s flags cache.
        //
        // Scopes ARE in it, and they are now EDITABLE — so the cache is
        // kept honest by invalidation rather than by immutability. Every
        // write that changes what a credential may do (scope edit, disable,
        // rotate, delete) calls `invalidate_auth_cache_for_user`, so a
        // narrowing takes effect on the next request instead of within the
        // TTL. A write that skipped that call would leave this tuple naming
        // access the credential no longer has.
        Ok((user_id, uname, email, scopes)) => {
            // Reset lockout counter on success
            if let Some(auth_svc) = state.auth_service.as_ref() {
                auth_svc.login_lockout.record_success(username, &client_ip);
            }
            // External users must never authenticate against the NC
            // surface — that whole subtree (WebDAV files, uploads,
            // trashbin, OCS user info, sharees autocomplete, etc.) has
            // no semantic meaning for a magic-link-only principal, and
            // an app password would be a persistent credential
            // bypassing the magic-link-eligibility rule. POST
            // /api/auth/app-passwords also gates externals upfront;
            // this is the belt-and-braces check in case one slipped
            // through (e.g. user later flipped to is_external).
            // One `get_user_flags` read answers THREE questions, so take
            // all three from it. It used to read `is_external` and ignore
            // the rest of the struct:
            //
            //   * `is_external` — the belt-and-braces check described
            //     above.
            //   * `active` — a DEACTIVATED account used to keep the whole
            //     NC surface. The `verify_basic_auth` result is cached for
            //     300 s and its own `is_active` check runs only on a miss,
            //     so an admin disabling an account did not stop a syncing
            //     client. This surface accepts no Bearer credential, so
            //     this middleware is its only gate — there is no other
            //     path that would have caught it.
            //   * `role` — the LIVE role. The one returned by
            //     `verify_basic_auth` comes from that same 300 s cache, so
            //     a demoted admin kept admin here.
            //
            // Failure to read the flags is a REFUSAL, not a skip. The old
            // `&& let Ok(flags)` form admitted the caller when the lookup
            // errored, which is the fail-open shape `src/AGENTS.md`
            // forbids: an auth helper's error arm must deny.
            let Some(auth_svc) = state.auth_service.as_ref() else {
                return Err(NextcloudAuthError::Unauthorized);
            };
            let flags = match auth_svc
                .auth_application_service
                .get_user_flags(user_id)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(
                        target: "audit",
                        event = "auth.nc_basic_rejected",
                        reason = "flags_unavailable",
                        user_id = %user_id,
                        error = %e,
                        "👮🏻‍♂️ NC Basic auth refused — could not read the live account state",
                    );
                    return Err(NextcloudAuthError::Unauthorized);
                }
            };
            if flags.is_external {
                tracing::info!(
                    target: "audit",
                    event = "auth.nc_basic_rejected",
                    reason = "external_user",
                    user_id = %user_id,
                    "👮🏻‍♂️ External user attempted NC Basic auth — rejected"
                );
                return Err(NextcloudAuthError::Unauthorized);
            }
            if !flags.active {
                tracing::info!(
                    target: "audit",
                    event = "auth.nc_basic_rejected",
                    reason = "account_deactivated",
                    user_id = %user_id,
                    "👮🏻‍♂️ Deactivated account attempted NC Basic auth — rejected"
                );
                return Err(NextcloudAuthError::Unauthorized);
            }
            // Populate the deferred `user_id` field on the request
            // tracing span (declared in `middleware/trace_span.rs::ClientIpMakeSpan`).
            // Mirrors what `interfaces/middleware/auth.rs` does for the
            // JWT path so the two auth surfaces produce log lines with
            // the same structured shape — without this, every NC
            // request would appear in the logs with `user_id=-`,
            // making it harder to correlate WebDAV / OCS activity to
            // a specific principal.
            // `field::display` renders lazily into the subscriber's buffer —
            // no per-request `to_string` (mirrors the JWT path since ROUND5).
            tracing::Span::current().record("user_id", tracing::field::display(user_id));
            // One shared identity: the same `Arc` serves the
            // `Arc<CurrentCaller>` extension AND `NcSession.user` (the old
            // code built the struct, cloned it for the extension, then
            // moved the original — 2-3 String allocs per request).
            // Nextcloud clients are always unbound — they authenticate
            // with app passwords via Basic Auth, no WebCrypto, no DPoP.
            // Middleware exempts unbound sessions per Gate 9 design.
            let current_user = Arc::new(CurrentCaller {
                // From the `auth.app_passwords` row — every NC client
                // authenticates with one, so this door never sees a
                // JWT claim.
                scopes,
                // The same single flags read that answered `active` and the
                // live role — § the one-read rule in this file's header.
                kind: crate::domain::entities::user::CallerKind::from_flags(&flags),
                // NextCloud Basic auth: no JWT, so no `sid` or `iat`.
                token: crate::domain::entities::presented_token::PresentedToken::default(),
                id: user_id,
                username: uname,
                email,
                dpop_jkt: None,
            });

            // ── Resolve chroot from the Basic Auth drive marker ─────
            // No marker → caller's default personal drive's root folder
            // (post-D0 every internal user has one — provisioned by the
            // lifecycle hook via the atomic four-write transaction in
            // §3 of docs/plan/drive.md). With a marker →
            // `get_folder_with_perms` enforces per-folder access (404
            // anti-enumeration on miss / no-read). Today this is the
            // sole chroot source; tomorrow it'll come from the
            // app-password row instead.
            //
            // Pre-D0 this lookup name-matched `"My Folder - <username>"`
            // against the user's root folders; that broke after the
            // wrapper was renamed to `"Personal"` and shared across all
            // users — name-matching was the wrong axis. The drive lookup
            // is the right one: name-independent, secondary-drive-safe.
            use crate::application::ports::folder_ports::FolderUseCase;
            use crate::domain::repositories::drive_repository::DriveRepository;
            let chroot = match drive_marker {
                None => {
                    match state
                        .drive_repo
                        .find_default_for_user(current_user.id)
                        .await
                    {
                        Ok(drive_with_name) => {
                            let root_id = drive_with_name.drive.root_folder_id;
                            match NC_CHROOT_CACHE.get(&root_id) {
                                Some(cached) => Some(cached),
                                None => {
                                    let fetched = state
                                        .applications
                                        .folder_service
                                        .get_folder(&root_id.to_string())
                                        .await
                                        .ok()
                                        .map(Arc::new);
                                    if let Some(f) = &fetched {
                                        NC_CHROOT_CACHE.insert(root_id, Arc::clone(f));
                                    }
                                    fetched
                                }
                            }
                        }
                        Err(_) => None,
                    }
                }
                Some(folder_id) => state
                    .applications
                    .folder_service
                    .get_folder_with_perms(
                        folder_id,
                        crate::domain::services::authorization::Subject::User(current_user.id),
                    )
                    .await
                    .ok()
                    .map(Arc::new),
            };
            if chroot.is_none() {
                tracing::info!(
                    target: "audit",
                    event = "auth.nc_basic_rejected",
                    reason = if drive_marker.is_some() { "drive_not_readable" } else { "no_default_drive" },
                    user_id = %current_user.id,
                    marker = ?drive_marker,
                    "👮🏻‍♂️ NC Basic auth rejected: chroot not resolvable"
                );
                return Err(NextcloudAuthError::Unauthorized);
            }

            // Record from the local before it moves into the session —
            // the old code re-read the just-inserted extension and paid a
            // `to_string` for the span value.
            if let Some(c) = &chroot {
                tracing::Span::current().record("chroot_id", tracing::field::display(&c.id));
            }
            request.extensions_mut().insert(Arc::clone(&current_user));
            request.extensions_mut().insert(Arc::new(
                crate::interfaces::nextcloud::session::NcSession {
                    user: current_user,
                    raw_username,
                    chroot,
                },
            ));
            // Getting in is what grants the exemption above. The
            // probe-then-authenticate clients depend on it, and so does any
            // client whose first request in a window is unauthenticated.
            state
                .core
                .auth_failure_backoff
                .note_success(&client_ip, client_ua.as_deref())
                .await;
            Ok(next.run(request).await)
        }
        Err(_) => {
            tracing::info!(
                target: "audit",
                event = "auth.nc_basic_rejected",
                reason = "bad_credentials",
                username = %username,
                "👮🏻‍♂️ NC Basic auth rejected: bad credentials"
            );
            // Record failed attempt for lockout tracking
            if let Some(auth_svc) = state.auth_service.as_ref() {
                auth_svc.login_lockout.record_failure(username, &client_ip);
            }
            Err(NextcloudAuthError::Unauthorized)
        }
    }
}

/// Parse a `Basic` Authorization header into `(username, password)`.
pub fn parse_basic_auth(header_value: &str) -> Option<(String, String)> {
    let mut parts = header_value.splitn(2, ' ');
    let scheme = parts.next()?.trim();
    let encoded = parts.next()?.trim();

    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, pass) = decoded.split_once(':')?;

    // Canonicalise the username to lowercase here too, so any caller
    // that reaches for `parse_basic_auth` directly (bypassing the
    // middleware wrapper) also sees the canonical form. Redundant with
    // the middleware's explicit `to_ascii_lowercase` on `raw_username`
    // — belt-and-braces to keep the invariant local to the parser too.
    // See `docs/plan/username-lowercase.md § 4. NextCloud DAV surface`.
    Some((user.to_ascii_lowercase(), pass.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_valid_basic_auth() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("alice:secret123");
        let header = format!("Basic {}", encoded);
        let (user, pass) = parse_basic_auth(&header).expect("should parse");
        assert_eq!(user, "alice");
        assert_eq!(pass, "secret123");
    }

    #[test]
    fn test_parse_basic_auth_with_colon_in_password() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("user:pass:with:colons");
        let header = format!("Basic {}", encoded);
        let (user, pass) = parse_basic_auth(&header).expect("should parse");
        assert_eq!(user, "user");
        assert_eq!(pass, "pass:with:colons");
    }

    #[test]
    fn test_parse_basic_auth_bearer_scheme_rejected() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("user:pass");
        let header = format!("Bearer {}", encoded);
        assert!(parse_basic_auth(&header).is_none());
    }

    #[test]
    fn test_parse_basic_auth_missing_colon() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("nocolon");
        let header = format!("Basic {}", encoded);
        assert!(parse_basic_auth(&header).is_none());
    }

    #[test]
    fn test_parse_basic_auth_invalid_base64() {
        assert!(parse_basic_auth("Basic not-valid-base64!!!").is_none());
    }

    #[test]
    fn test_parse_basic_auth_case_insensitive_scheme() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("user:pass");
        let header = format!("BASIC {}", encoded);
        let result = parse_basic_auth(&header);
        assert!(result.is_some());
    }
}
