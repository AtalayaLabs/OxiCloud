//! Pending NextCloud Login Flow v2 state.
//!
//! **In process, not persisted.** A restart drops pending flows: the
//! client's next poll 404s and the user starts again from the client,
//! which is indistinguishable from the flow expiring normally. And a
//! multi-instance deployment needs sticky sessions, because a flow created
//! on one instance is invisible to another.
//!
//! That constraint is shared with the OPAQUE login exchange and the
//! realtime ticket store, so it is a property of the deployment rather
//! than of this module. Full reasoning, and the rule for whether new auth
//! state belongs here or in the database:
//! `docs/architecture/auth-state-storage.md`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand_core::RngCore;
use uuid::Uuid;

/// Maximum number of concurrent pending login flows to prevent memory exhaustion.
const MAX_PENDING_FLOWS: usize = 1000;

#[derive(Debug, Clone)]
pub struct LoginFlowInfo {
    pub poll_token: String,
    pub poll_endpoint: String,
    pub login_url: String,
}

#[derive(Debug)]
pub enum LoginFlowError {
    TooManyPendingFlows,
}

/// What a pending flow will do once its login completes.
///
/// **Generic on purpose.** A pending flow is not necessarily a NextCloud
/// pairing — a later one might issue an API key or authorise something
/// else — so the SPA resolves the kind and picks a destination from a
/// CLOSED map in its own code. Nothing the caller sends can aim the
/// browser, and adding a kind is one variant here plus one entry there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    /// NextCloud Login Flow v2: drive selection, scope consent, then an
    /// app password handed to the polling client.
    NextcloudPairing,
}

impl FlowKind {
    /// Wire name. Stable — the SPA keys its destination map on it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextcloudPairing => "nextcloud_pairing",
        }
    }
}

/// What a caller needs to resume a pending flow after logging in.
#[derive(Debug, Clone)]
pub struct PendingFlowInfo {
    pub kind: FlowKind,
    /// Seconds left before the flow expires.
    ///
    /// The deadline the user is shown, and the reason an expired flow
    /// cannot be recovered in the browser: the CLIENT polls the old token,
    /// so a fresh flow would carry a token it never learns.
    pub expires_in_secs: u64,
}

/// Outcome of a browser claiming a pending flow.
#[derive(Debug, PartialEq, Eq)]
pub enum BrowserClaim {
    /// First browser to load this flow's login URL. Hold `nonce`.
    Claimed { nonce: String },
    /// The bound browser, returning with its nonce.
    Matches,
    /// Another browser — or the bound one having lost its cookie. The two
    /// are indistinguishable, so both get a confirmation rather than a
    /// refusal.
    Mismatch,
    /// Unknown or expired flow.
    NoSuchFlow,
}

#[derive(Debug, Clone)]
pub struct LoginResult {
    pub server: String,
    pub login_name: String,
    pub app_password: String,
}

#[derive(Debug)]
struct PendingFlow {
    created_at: Instant,
    poll_token: String,
    /// Set after the user authenticates on the login page **and** has more
    /// than one root drive — the flow is paused until the user picks a
    /// drive on the picker page. Consumed by `take_pending_user` when the
    /// picker submission arrives, so the second step is single-use even
    /// if the flow token leaks. `None` for single-drive accounts (legacy
    /// path goes straight to `completed`).
    pending_user_id: Option<Uuid>,
    /// App-password label to persist when this multi-drive flow finally
    /// completes. Stashed by `resolve_drive_or_complete` (login_v2_handler)
    /// alongside `pending_user_id` so `handle_drive_pick` can preserve
    /// provenance (`"Nextcloud"` vs `"Nextcloud (OIDC)"`) across the
    /// picker round-trip. Consumed by `take_pending_app_password_label`.
    pending_app_password_label: Option<String>,
    /// The CLIENT's user agent, captured on `POST /index.php/login/v2`.
    ///
    /// **The only point at which it is visible.** Every later request in
    /// this flow comes from the BROWSER the client launched, so the grant
    /// page sees Safari or Firefox and never `mirall`. Scope preselection
    /// and the credential's label both need the client, so the value is
    /// captured here and carried on the flow.
    ///
    /// Without this, both features read the browser's agent, classify every
    /// pairing as unrecognised, fall back to the full ceiling — and appear
    /// to work while doing nothing, because nothing errors.
    ///
    /// `None` when the client sent no `User-Agent`, which is legitimate:
    /// the fallback is the full ceiling and a generic label.
    client_user_agent: Option<String>,
    /// Opaque nonce for the browser that FIRST loaded this flow's login
    /// URL — the one the client launched.
    ///
    /// **This is what stops a one-click pairing grant.** In Login Flow v2
    /// whoever holds the token can be granted, which is why the login URL
    /// is meant to be opened BY the client and never shared. Today that
    /// property is already exploitable on the OIDC path: a victim who
    /// opens `GET /login/v2/flow/{token}/oidc` with a live IdP session
    /// reaches the grant step with no prompt, and one click hands an app
    /// password to whoever is polling.
    ///
    /// Binding on first load lets a grant from a DIFFERENT browser be
    /// recognised and confirmed explicitly, rather than completed
    /// silently — the posture `redeem_magic_link` already takes with
    /// `cross_browser_confirmed`.
    ///
    /// `None` until the login URL is loaded once. Set-once: a second
    /// browser never overwrites the first, or the binding would mean
    /// nothing.
    browser_nonce: Option<String>,
    kind: FlowKind,
    completed: Option<LoginResult>,
}

#[derive(Default)]
struct FlowState {
    flows: HashMap<String, PendingFlow>,
    poll_to_flow: HashMap<String, String>,
}

#[derive(Clone)]
pub struct NextcloudLoginFlowService {
    ttl: Duration,
    /// Uses `std::sync::Mutex` (not `tokio::sync::Mutex`) because the lock is
    /// never held across an `.await` point — all operations are synchronous
    /// HashMap lookups/inserts. This avoids the overhead of an async mutex.
    /// **Constraint:** Do not add `.await` calls inside any `self.state.lock()` scope.
    state: Arc<Mutex<FlowState>>,
}

impl NextcloudLoginFlowService {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Arc::new(Mutex::new(FlowState::default())),
        }
    }

    pub fn new_stub() -> Self {
        Self::new(Duration::from_secs(600))
    }

    /// Open a pending flow.
    ///
    /// `client_user_agent` is the CLIENT's, from the request that called
    /// this — see [`PendingFlow::client_user_agent`] for why it cannot be
    /// read later. Truncated like every other stored agent.
    pub fn initiate(
        &self,
        base_url: &str,
        client_user_agent: Option<&str>,
    ) -> Result<LoginFlowInfo, LoginFlowError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);

        if state.flows.len() >= MAX_PENDING_FLOWS {
            return Err(LoginFlowError::TooManyPendingFlows);
        }

        let poll_token = random_hex(64);
        let flow_token = random_hex(48);

        state
            .poll_to_flow
            .insert(poll_token.clone(), flow_token.clone());
        state.flows.insert(
            flow_token.clone(),
            PendingFlow {
                created_at: Instant::now(),
                poll_token: poll_token.clone(),
                pending_user_id: None,
                pending_app_password_label: None,
                client_user_agent: client_user_agent
                    .map(crate::domain::entities::app_password::AppPassword::truncate_user_agent),
                browser_nonce: None,
                // Only one kind exists today. `initiate` is the NextCloud
                // entry point; a second kind gets its own constructor
                // rather than a parameter nobody passes.
                kind: FlowKind::NextcloudPairing,
                completed: None,
            },
        );

        Ok(LoginFlowInfo {
            poll_token: poll_token.clone(),
            poll_endpoint: format!("{}/login/v2/poll", base_url.trim_end_matches('/')),
            login_url: format!(
                "{}/login/v2/flow/{}",
                base_url.trim_end_matches('/'),
                flow_token
            ),
        })
    }

    /// The client's user agent for a pending flow, if it sent one.
    ///
    /// Read rather than taken: the grant page needs it to preselect scopes,
    /// and the mint needs it again for the label, so a consuming accessor
    /// would make the order of those two load-bearing.
    pub fn client_user_agent(&self, flow_token: &str) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        state
            .flows
            .get(flow_token)
            .and_then(|f| f.client_user_agent.clone())
    }

    /// What this flow is, and how long it has left.
    ///
    /// `None` for an unknown or expired flow — which the caller must
    /// present as "start again from your client", never as a retry here:
    /// the client polls the old token and cannot be told about a new one.
    pub fn describe(&self, flow_token: &str) -> Option<PendingFlowInfo> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);

        let flow = state.flows.get(flow_token)?;
        let elapsed = flow.created_at.elapsed();
        Some(PendingFlowInfo {
            kind: flow.kind,
            expires_in_secs: self.ttl.saturating_sub(elapsed).as_secs(),
        })
    }

    /// Refuse a pending flow: drop it so it can never be completed.
    ///
    /// Returns whether a flow was actually removed, so the caller can tell
    /// "refused" from "there was nothing there" — an already-expired or
    /// already-completed token answers `false`.
    ///
    /// **This is why a Deny button is not merely cosmetic.** Walking away
    /// from the consent step leaves the token live for the rest of its TTL,
    /// completable by anyone who still holds it; the client, meanwhile,
    /// polls until it times out either way. Refusing explicitly closes that
    /// window immediately.
    ///
    /// The client is told nothing: Login Flow v2 has no "denied" reply, and
    /// its poll answers 404 for pending and for gone alike. Inventing a
    /// distinct refusal would be a protocol extension no NextCloud client
    /// reads, so the honest outcome is that the client times out — the same
    /// thing it does when a user closes the tab, which is what most
    /// refusals look like in practice.
    pub fn deny(&self, flow_token: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        state.flows.remove(flow_token).is_some()
    }

    pub fn flow_exists(&self, flow_token: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        state.flows.contains_key(flow_token)
    }

    /// Stash a verified user_id on the flow so a follow-up drive-pick
    /// request can prove "this browser just authenticated" without
    /// asking for the password again. Returns `false` if the flow
    /// token is unknown or expired.
    ///
    /// Only used on multi-drive accounts — single-drive logins go
    /// straight to [`complete`](Self::complete).
    pub fn mark_awaiting_drive(&self, flow_token: &str, user_id: Uuid) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        match state.flows.get_mut(flow_token) {
            Some(pending) => {
                pending.pending_user_id = Some(user_id);
                true
            }
            None => false,
        }
    }

    /// Consume the stashed user_id (single-use). Returns the user_id
    /// when the flow is in "awaiting drive choice" state, or `None`
    /// when the flow is unknown, expired, or was never marked. Single-
    /// use semantics make this safe even if the flow token leaks: the
    /// second drive-pick attempt finds nothing to consume.
    /// Claim this flow for a browser, or report that another already has it.
    ///
    /// Returns the nonce the caller should hold (its own on a first claim,
    /// which it then stores in a cookie), and whether the presented nonce
    /// matched. Set-once by design: the FIRST browser to load the login
    /// URL is the one the client launched, and letting a later one
    /// overwrite the binding would make it meaningless.
    ///
    /// `presented` is `None` on a first visit — no cookie yet — which is
    /// the normal path and claims the flow.
    pub fn claim_browser(&self, flow_token: &str, presented: Option<&str>) -> BrowserClaim {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);

        let Some(flow) = state.flows.get_mut(flow_token) else {
            return BrowserClaim::NoSuchFlow;
        };

        match (&flow.browser_nonce, presented) {
            // First load: this browser becomes the bound one.
            (None, _) => {
                let nonce = random_hex(32);
                flow.browser_nonce = Some(nonce.clone());
                BrowserClaim::Claimed { nonce }
            }
            // The bound browser, returning.
            (Some(bound), Some(p)) if bound == p => BrowserClaim::Matches,
            // A different browser, or the same one without its cookie.
            // Indistinguishable here, and treated the same: the user is
            // asked to confirm rather than refused, because losing a
            // cookie is a legitimate way to arrive in this state.
            (Some(_), _) => BrowserClaim::Mismatch,
        }
    }

    pub fn take_pending_user(&self, flow_token: &str) -> Option<Uuid> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        state
            .flows
            .get_mut(flow_token)
            .and_then(|pending| pending.pending_user_id.take())
    }

    /// Stash the app-password label to use when the flow eventually
    /// completes via `handle_drive_pick`. Called alongside
    /// `mark_awaiting_drive` so the multi-drive round-trip preserves
    /// the provenance string passed in at the auth step
    /// (`"Nextcloud"` for password login, `"Nextcloud (OIDC)"` for OIDC).
    /// Silently no-ops when the flow token is unknown or expired —
    /// the earlier `mark_awaiting_drive` on the same token is the
    /// authoritative "exists?" signal so we don't need to log again.
    pub fn set_pending_app_password_label(&self, flow_token: &str, label: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        if let Some(pending) = state.flows.get_mut(flow_token) {
            pending.pending_app_password_label = Some(label.to_string());
        }
    }

    /// Consume the stashed app-password label (single-use). Returns
    /// `None` when the flow was never marked, was password-shortcut
    /// (single-drive), or the token is unknown / expired — the caller
    /// falls back to a sensible default in that case.
    pub fn take_pending_app_password_label(&self, flow_token: &str) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);
        state
            .flows
            .get_mut(flow_token)
            .and_then(|pending| pending.pending_app_password_label.take())
    }

    pub fn complete(
        &self,
        flow_token: &str,
        username: &str,
        server: &str,
        app_password: &str,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);

        let pending = match state.flows.get_mut(flow_token) {
            Some(pending) => pending,
            None => return false,
        };

        pending.completed = Some(LoginResult {
            server: server.to_string(),
            login_name: username.to_string(),
            app_password: app_password.to_string(),
        });

        true
    }

    pub fn poll(&self, poll_token: &str) -> Option<LoginResult> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut state, self.ttl);

        let flow_token = state.poll_to_flow.get(poll_token).cloned()?;
        let pending = state.flows.get_mut(&flow_token)?;

        if let Some(result) = pending.completed.take() {
            state.poll_to_flow.remove(poll_token);
            state.flows.remove(&flow_token);
            Some(result)
        } else {
            None
        }
    }
}

fn prune_expired(state: &mut FlowState, ttl: Duration) {
    let now = Instant::now();
    let expired: Vec<String> = state
        .flows
        .iter()
        .filter(|(_, flow)| now.duration_since(flow.created_at) > ttl)
        .map(|(token, _)| token.clone())
        .collect();

    for flow_token in expired {
        if let Some(flow) = state.flows.remove(&flow_token) {
            state.poll_to_flow.remove(&flow.poll_token);
        }
    }
}

fn random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; len.div_ceil(2)];
    rand_core::OsRng.fill_bytes(&mut bytes);
    let mut out = hex::encode(bytes);
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> NextcloudLoginFlowService {
        NextcloudLoginFlowService::new(Duration::from_secs(600))
    }

    #[test]
    fn test_initiate_returns_valid_tokens() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();

        assert!(!info.poll_token.is_empty());
        assert!(
            info.login_url
                .starts_with("https://cloud.example.com/login/v2/flow/")
        );
        assert_eq!(
            info.poll_endpoint,
            "https://cloud.example.com/login/v2/poll"
        );
    }

    /// **Deny REVOKES, it does not merely navigate away.**
    ///
    /// The point of the button: a refused pairing must stop being
    /// completable at once. Leaving the token live for the rest of its TTL
    /// would let anyone still holding it — another tab, a shared link, the
    /// crafted link the browser binding exists for — finish the pairing the
    /// user just refused.
    ///
    /// So this asserts the flow is gone AND that completing it afterwards
    /// fails. Asserting only `describe() == None` would pass on a flow that
    /// was merely hidden from the lookup.
    #[test]
    fn deny_makes_the_flow_uncompletable() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let token = info
            .login_url
            .rsplit('/')
            .next()
            .expect("token in the login url")
            .to_string();

        assert!(svc.flow_exists(&token), "precondition: the flow is live");
        assert!(svc.deny(&token), "deny reports it removed something");

        assert!(!svc.flow_exists(&token));
        assert!(svc.describe(&token).is_none());
        assert!(
            !svc.complete(&token, "user", "https://cloud.example.com", "secret"),
            "a refused pairing must not be completable"
        );
    }

    /// **A refusal must not poison the next attempt.**
    ///
    /// The natural thing a user does after refusing is try again — often
    /// from the same client, seconds later. So denying has to remove ONE
    /// flow, not disturb the map: a `clear()` where a `remove()` belonged
    /// would pass every other test here, because each one works with a
    /// single flow.
    #[test]
    fn deny_leaves_other_flows_alone_and_a_retry_succeeds() {
        let svc = service();
        let first = svc.initiate("https://cloud.example.com", None).unwrap();
        let second = svc.initiate("https://cloud.example.com", None).unwrap();
        let t1 = first.login_url.rsplit('/').next().unwrap().to_string();
        let t2 = second.login_url.rsplit('/').next().unwrap().to_string();
        assert_ne!(t1, t2, "each initiate mints its own flow");

        assert!(svc.deny(&t1));

        // The untouched flow is still live and still completable — the
        // retry case, and the one a `clear()` would break.
        assert!(svc.flow_exists(&t2));
        assert!(svc.complete(&t2, "user", "https://cloud.example.com", "secret"));
    }

    /// Denying twice, or denying something already gone, is not an error —
    /// but it must report `false` so a caller can tell the two apart. The
    /// HTTP layer deliberately answers 200 either way, to avoid telling a
    /// prober which tokens are live.
    #[test]
    fn deny_reports_false_when_there_was_nothing_to_refuse() {
        let svc = service();
        assert!(!svc.deny("never-existed"));

        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let token = info.login_url.rsplit('/').next().unwrap().to_string();
        assert!(svc.deny(&token));
        assert!(
            !svc.deny(&token),
            "second refusal has nothing left to remove"
        );
    }

    #[test]
    fn test_flow_exists_after_initiate() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();

        // Extract flow token from login URL.
        let flow_token = info.login_url.rsplit('/').next().unwrap();
        assert!(svc.flow_exists(flow_token));
    }

    #[test]
    fn test_flow_not_found_for_unknown_token() {
        let svc = service();
        assert!(!svc.flow_exists("nonexistent-token"));
    }

    #[test]
    fn test_poll_returns_none_before_completion() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        assert!(svc.poll(&info.poll_token).is_none());
    }

    #[test]
    fn test_complete_and_poll_full_sequence() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let flow_token = info.login_url.rsplit('/').next().unwrap();

        // Complete the flow.
        let completed = svc.complete(
            flow_token,
            "alice",
            "https://cloud.example.com",
            "APP-PASS-12345",
        );
        assert!(completed);

        // Poll should return the result exactly once.
        let result = svc.poll(&info.poll_token).expect("should return result");
        assert_eq!(result.login_name, "alice");
        assert_eq!(result.server, "https://cloud.example.com");
        assert_eq!(result.app_password, "APP-PASS-12345");

        // Second poll should return None (consumed).
        assert!(svc.poll(&info.poll_token).is_none());
    }

    #[test]
    fn test_complete_unknown_flow_returns_false() {
        let svc = service();
        assert!(!svc.complete("nonexistent", "alice", "https://x.com", "pass"));
    }

    #[test]
    fn test_expired_flows_are_pruned() {
        let svc = NextcloudLoginFlowService::new(Duration::from_millis(1));
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let flow_token = info.login_url.rsplit('/').next().unwrap();

        // Wait for expiry.
        std::thread::sleep(Duration::from_millis(10));

        assert!(!svc.flow_exists(flow_token));
        assert!(svc.poll(&info.poll_token).is_none());
    }

    #[test]
    fn test_mark_awaiting_drive_then_take_pending_user() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let flow_token = info.login_url.rsplit('/').next().unwrap();
        let uid = Uuid::new_v4();

        assert!(svc.mark_awaiting_drive(flow_token, uid));
        // First take consumes the slot.
        assert_eq!(svc.take_pending_user(flow_token), Some(uid));
        // Second take must return None (single-use).
        assert_eq!(svc.take_pending_user(flow_token), None);
    }

    #[test]
    fn test_mark_awaiting_drive_unknown_flow_returns_false() {
        let svc = service();
        assert!(!svc.mark_awaiting_drive("nonexistent", Uuid::new_v4()));
    }

    #[test]
    fn test_take_pending_user_without_mark_returns_none() {
        let svc = service();
        let info = svc.initiate("https://cloud.example.com", None).unwrap();
        let flow_token = info.login_url.rsplit('/').next().unwrap();
        // Flow exists but mark_awaiting_drive was never called.
        assert_eq!(svc.take_pending_user(flow_token), None);
    }

    #[test]
    fn test_max_pending_flows_cap() {
        let svc = NextcloudLoginFlowService::new(Duration::from_secs(600));
        for _ in 0..MAX_PENDING_FLOWS {
            svc.initiate("https://cloud.example.com", None).unwrap();
        }
        // The next initiate should fail
        assert!(svc.initiate("https://cloud.example.com", None).is_err());
    }
}
