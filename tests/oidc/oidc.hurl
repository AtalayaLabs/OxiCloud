# =============================================================
# OxiCloud — OIDC happy-path integration test
# =============================================================
# Drives the full SSO flow against the fake IdP under
# tests/oidc/fake_idp/ (panva/node-oidc-provider with an auto-approve
# interaction handler) and asserts every contract the SPA depends on.
# Pinned regression: commit d1bbe8ba changed the callback's frontend
# redirect from `/?oidc_code=…` to `/login?oidc_code=…` — Step 5's
# `Location matches "^…/login\?oidc_code=…"` is the assertion that
# would have caught that bug before users hit it.
#
# Flow walked manually (no auto-follow) so each handler is asserted
# independently:
#
#   1. Bootstrap: create the local admin (provider list works
#      regardless of admin presence, but the rest of the test
#      lives more comfortably with a fully-initialised server).
#   2. GET /api/auth/oidc/providers — SPA reads this to render
#      the SSO button.
#   3. GET /api/auth/oidc/authorize — server mints state + PKCE,
#      redirects to the IdP.
#   4. GET <IdP>/auth (+ full redirect chain) — fake-idp
#      auto-approves login + consent, OxiCloud's callback
#      JIT-provisions the user and redirects to
#      {frontend_url}/login?oidc_code=… The final 404 (no SPA
#      shell in test config) IS the test signal: we assert on
#      the URL we landed at, which is the d1bbe8ba contract.
#   5. POST /api/auth/oidc/exchange — SPA swaps the one-time
#      code for tokens + cookies.
#   6. GET /api/auth/me — proves the cookie session is live AND
#      that every OIDC profile claim (name → username, given_name,
#      family_name, picture → image, email, groups → admin role)
#      was JIT-provisioned correctly into the local user record.
#   7. POST /api/auth/refresh — rotation of all three cookies;
#      proves the SPA's session-renewal path works on top of
#      an OIDC-provisioned account.
#   8. GET /api/auth/me — the refreshed cookies authenticate too.
#   9. Existing-user re-login — a second OIDC flow with the same
#      `sub` resolves to the same local user, not a duplicate.
#  10. Anti-takeover — an unverified-email callback is rejected.
#  11. POST /api/auth/oidc/exchange — replay-protection: the
#      one-time code is single-use, second exchange returns 401.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — Create the local admin
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/setup
Content-Type: application/json
{
  "username": "{{username}}",
  "email":    "{{email}}",
  "password": "{{password}}"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 2 — Provider discovery for the SPA
#
# Was `GET /api/auth/oidc/providers` (retired on feat/registration);
# OIDC enablement + provider list moved to `/api/config.auth.oidc`
# as the `providers: [...]` array (forward-compatible with planned
# multi-provider deployments). This test instance (`server-with-oidc.env`)
# configures one provider, so `providers.length == 1`.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/config

HTTP 200
[Asserts]
jsonpath "$.auth.oidc.enabled" == true
jsonpath "$.auth.oidc.providers" count == 1
# tests/common/server-with-oidc.env sets OXICLOUD_OIDC_PROVIDER_NAME=MockSSO.
jsonpath "$.auth.oidc.providers[0].provider_name" == "MockSSO"
jsonpath "$.auth.oidc.providers[0].authorize_endpoint" == "/api/auth/oidc/authorize"
jsonpath "$.auth.password.enabled" == true
# Deployment-wide OIDC-master-mutes-magic-link rule retired on
# feat/registration — `/api/config.auth.{method}.enabled` mirrors
# `OXICLOUD_AUTH_METHODS` directly, so `magic_link` listed there is
# `true` here. Per-user enforcement (OIDC-federated users refused +
# coaching email) handles the MFA-bypass concern that the deployment
# rule used to defend against; see `tests/oidc/magic_link_coaching.hurl`
# for the matrix pin and `docs/config/authentication.md §
# Magic-link eligibility` for the full table.
jsonpath "$.auth.magic_link.enabled" == true


# ─────────────────────────────────────────────────────────────
# Step 2b — Magic-link endpoint accepts requests on an OIDC-enabled
#           deployment. The former OIDC-master-mutes-magic-link rule
#           (deployment-wide 403 whenever OIDC was on) retired on
#           feat/registration — a server with `magic_link` listed in
#           `AUTH_METHODS` serves the endpoint regardless of OIDC,
#           and the per-user eligibility matrix in
#           `magic_link_eligibility()` decides what happens next:
#           external users (no credential at all) get a login link;
#           OIDC-federated users get a coaching email; password users
#           get a coaching email unless the operator opted in via
#           `permit_magic_link_for_password_users`.
#
#           The response here is uniform (200, "Check your inbox")
#           for the anti-enumeration guarantee — the unknown-email
#           case lands on the same shape as a real one. The matrix
#           pin lives in `tests/oidc/magic_link_coaching.hurl`.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/magic-link/send
Content-Type: application/json
{ "email": "someone@example.com" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 3 — SPA-initiated authorize. Server returns a 302 with
#          state + PKCE challenge in the Location URL.
#          [Options] location: false keeps Hurl from following
#          the redirect so we can capture the target intact.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

# 307 (not 302): handler uses axum Redirect::temporary, which preserves
# the request method on follow. For a GET-initiated SSO flow it makes
# no practical difference, but the assertion has to match what's emitted.
HTTP 307
[Captures]
idp_url: header "Location"
[Asserts]
# panva/node-oidc-provider publishes authorize at /auth (not
# /authorize). The OXICLOUD_OIDC_ISSUER_URL points at the issuer
# root; the discovery doc tells OxiCloud the actual endpoint.
header "Location" matches "^{{oidc_authorize_endpoint}}\\?"
header "Location" contains "state="
header "Location" contains "code_challenge="
header "Location" contains "code_challenge_method=S256"
header "Location" contains "client_id=oxicloud-test"
header "Location" contains "redirect_uri="


# ─────────────────────────────────────────────────────────────
# Step 4 — Walk the entire IdP + OxiCloud redirect chain.
#
#          The fake IdP's auto-approve handler resolves login +
#          consent silently and 302s back to OxiCloud's callback;
#          the callback validates state + exchanges code with the
#          IdP, JIT-provisions the user, then 307s the browser to
#          {frontend_url}/login?oidc_code=…
#
#          With `location: true` Hurl follows the whole chain and
#          lands on the SPA login URL. The SvelteKit SPA serves
#          `/login` from `static-dist/login.html` with 200 — this
#          is the production contract. The runner (`tests/oidc/run.sh`)
#          builds `static-dist/` before launching the server so
#          local and CI both see the production behaviour. Without
#          that build the route would 404 via the ServeDir fallback.
#
#          A pre-d1bbe8ba server would have redirected to
#          `http://localhost:8087/?oidc_code=…` instead — the
#          `landed_at` regex below catches that regardless.
# ─────────────────────────────────────────────────────────────
GET {{idp_url}}
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
landed_at: url
oidc_code: url regex "oidc_code=([a-f0-9]+)"
[Asserts]
# The d1bbe8ba regression guard. The exact contract the SvelteKit
# SPA depends on — `/login`, not `/`.
variable "landed_at" matches "^http://localhost:8087/login\\?oidc_code=[a-f0-9]+$"


# ─────────────────────────────────────────────────────────────
# Step 5 — Swap the one-time code for a session.
#          Response sets the HttpOnly auth cookies + the
#          double-submit CSRF cookie the SPA reads to populate
#          X-CSRF-Token on subsequent mutating requests.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{oidc_code}}" }

HTTP 200
[Captures]
oidc_session_user: jsonpath "$.user.full.user.username"
# Snapshotted so Step 7's refresh can prove the tokens rotated
# rather than being re-issued unchanged. The refresh handler in
# auth_handler.rs always rotates all three cookies (access JWT,
# refresh UUID, CSRF UUID); a regression that silently keeps the
# old refresh token would let a leaked refresh credential live
# forever — exactly the kind of issue token-family rotation exists
# to prevent.
initial_access_token:  jsonpath "$.access_token"
initial_refresh_token: jsonpath "$.refresh_token"
initial_csrf_token:    cookie "oxicloud_csrf"
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"
jsonpath "$.user.full.user.email"    == "oidc@example.com"
jsonpath "$.access_token"  isString
# Multiple Set-Cookie headers come back as a list of values, so
# `contains` only matches whole-element strings. Each cookie shows up
# as its own list entry; we use `cookie "<name>"` (Hurl's dedicated
# helper) which finds the cookie by name across all Set-Cookie headers.
cookie "oxicloud_access"   exists
cookie "oxicloud_refresh"  exists
cookie "oxicloud_csrf"     exists
cookie "oxicloud_access[HttpOnly]"  exists
cookie "oxicloud_refresh[HttpOnly]" exists


# ─────────────────────────────────────────────────────────────
# Step 6 — Same-jar follow-up GET proves the cookie session
#          actually authenticates. Hurl reuses the cookie jar
#          across requests in one file by default, so the
#          Set-Cookie from Step 5 carries forward.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me

HTTP 200
[Captures]
# Stash the user id for the re-login check in Step 10 below — a
# second OIDC flow with the same `sub` must resolve back to this
# exact user, not silently create a duplicate.
oidc_user_id: jsonpath "$.full.user.id"
[Asserts]
jsonpath "$.full.user.username" == "oidc_user"
jsonpath "$.full.user.email"    == "oidc@example.com"
# Post the federation-identity rename (docs/plan/ocm.md § Schema
# rename) UserDto exposes federation_kind + federation_issuer as
# separate nullable fields. Local users have both null; OIDC users
# get kind="oidc" and issuer=<the id_token iss claim URL>. For
# the fake IdP (tests/oidc/fake_idp/server.js) that URL is the
# issuer published in its discovery document, which matches
# `oidc_issuer` from test.env.
jsonpath "$.full.federation_kind"   == "oidc"
jsonpath "$.full.federation_issuer" == "{{oidc_issuer}}"
# Full claim round-trip — the fake IdP (tests/oidc/fake_idp/server.js)
# pins these values and OxiCloud must persist each one verbatim during
# JIT provisioning (see auth_application_service.rs around line 2257).
# A regression that drops, swaps, or truncates a claim trips here.
# Note the field name flip on the API side: OIDC `picture` becomes
# UserDto.image (a URL or data URI).
jsonpath "$.full.user.given_name"  == "OIDC"
jsonpath "$.full.user.family_name" == "Test"
jsonpath "$.full.user.image"       == "https://example.com/oidc-test-user.png"
# Group-to-role mapping. server-with-oidc.env sets
# OXICLOUD_OIDC_ADMIN_GROUPS=admin-users; the fake IdP's claims include
# `groups: ["admin-users"]`. The JIT path intersects the claim against
# the env and promotes the new user from `user` to `admin`. A
# regression here would silently strip (or wrongly grant) admin rights
# for every SSO deployment that uses group-based role mapping.
jsonpath "$.full.user.role" == "admin"


# ─────────────────────────────────────────────────────────────
# Step 7 — Refresh-token rotation.
#
#          POST /api/auth/refresh reads the refresh token from
#          the HttpOnly oxicloud_refresh cookie (the browser flow
#          OxiCloud's SPA uses; the JSON body shape is only a
#          backwards-compat path for non-browser clients) and
#          re-issues all three cookies. Token-family rotation:
#          the prior refresh token is invalidated server-side
#          and a reuse attempt would be caught as a theft signal.
#
#          CSRF middleware fires here because we have a cookie
#          session — we pass the captured oxicloud_csrf value as
#          the double-submit X-CSRF-Token header, matching what
#          the SvelteKit SPA does via getCsrfHeaders().
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/refresh
X-CSRF-Token: {{initial_csrf_token}}
Content-Type: application/json
{}

HTTP 200
[Captures]
refreshed_access_token:  jsonpath "$.access_token"
refreshed_refresh_token: jsonpath "$.refresh_token"
# Also capture the ROTATED csrf token so Step 8c (logout POST) can
# thread it into `X-CSRF-Token`. The refresh handler rotates all
# three cookies including csrf — using `initial_csrf_token` here
# would 403 at the CSRF middleware because it no longer matches
# the (freshly-rotated) `oxicloud_csrf` cookie on the browser.
refreshed_csrf_token:    cookie "oxicloud_csrf"
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"
jsonpath "$.access_token"  isString
jsonpath "$.refresh_token" isString
# All three cookies must rotate. If any value were re-used, a
# regression in cookie_auth::append_auth_cookies (or in the
# RefreshToken use case) would silently leave the old credential
# live — exactly the kind of bug that motivates rotation.
variable "refreshed_access_token"  != "{{initial_access_token}}"
variable "refreshed_refresh_token" != "{{initial_refresh_token}}"
cookie "oxicloud_access"   exists
cookie "oxicloud_refresh"  exists
cookie "oxicloud_csrf"     exists


# ─────────────────────────────────────────────────────────────
# Step 8 — The refreshed cookies authenticate too. Belt-and-braces:
#          rotation is only useful if the new tokens actually work.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me

HTTP 200
[Asserts]
jsonpath "$.full.user.username" == "oidc_user"


# ─────────────────────────────────────────────────────────────
# Step 8b — Admin sessions panel exposes `origin = "oidc"` and
#           NEVER leaks the raw IdP `sid`. The oidc_user was JIT-
#           provisioned admin by its `groups` claim (see Step 6),
#           so /api/admin/sessions is reachable with the current
#           cookies.
#
#           Regressions this pins:
#             * origin column drops back to "unknown" on refresh
#               (would break the panel filter for OIDC-only view);
#             * DTO reintroduces `oidc_sid` (the anti-leak fix from
#               dto_never_leaks_oidc_sid in session_dto.rs).
#
#           This step also used to pin `access_token_expiry_secs`,
#           which fed a "revoke takes effect within N seconds" notice
#           on the admin page. Both the notice and the field are gone:
#           per-session revocation made the lag it described untrue,
#           so the pin was protecting a promise the server had stopped
#           needing to make.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/admin/sessions?limit=25

HTTP 200
[Asserts]
# At least our own OIDC session is here. `body contains` rather than a
# jsonpath collection predicate because Hurl unwraps single-element
# `$.sessions[*].origin` results to a scalar, and the deprecated
# `includes` didn't handle that consistently either. Distinctive-enough
# substring — a false positive would need `"origin":"oidc"` to appear
# elsewhere in the SessionSummaryDto shape, which by construction it
# doesn't.
body contains "\"origin\":\"oidc\""
# And the field that fed the revoke-lag notice is GONE, not merely
# unused — a client that still reads it should find nothing rather
# than a number implying a delay that no longer exists.
body not contains "access_token_expiry_secs"
# The raw IdP sid must never appear in the wire shape — not the key,
# not even a prefix (see dto_never_leaks_oidc_sid unit test).
body not contains "oidc_sid"
# id_token is a JWT — three base64-url parts joined by `.`. A leak
# would materialise as a long dotted token in the response body.
# The fake IdP's issuer URL is a durable substring of every id_token
# claim payload, so absence of that URL is a cheap "no id_token
# leaked" proof.
body not contains "{{oidc_issuer}}"


# ─────────────────────────────────────────────────────────────
# Step 8c — RP-initiated logout. Server MUST return
#           `post_logout_url` on the /api/auth/logout response
#           because the session's `oidc_id_token` is populated
#           (both at OIDC-callback INSERT time AND — critically
#           — after the Step 7 refresh which used to drop it).
#           This is the regression that made "logout after OIDC
#           login → refresh → logout" go through the local-only
#           path, leaving the IdP session live.
#
#           The post_logout_url is the IdP's `end_session_endpoint`
#           carrying `id_token_hint` + `post_logout_redirect_uri`.
#           We assert its shape rather than following it (Step 9
#           does a fresh OIDC login anyway).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/logout
X-CSRF-Token: {{refreshed_csrf_token}}
Content-Type: application/json
{}

HTTP 200
[Asserts]
jsonpath "$.post_logout_url" exists
jsonpath "$.post_logout_url" matches "id_token_hint="
jsonpath "$.post_logout_url" matches "post_logout_redirect_uri="
# Cookie-clearing is covered by other tests
# (`auth_session_lifecycle.hurl`); the point of THIS step is the
# `post_logout_url` shape — proving the id_token carried across the
# Step 7 refresh, which the bug we fixed used to drop.


# ─────────────────────────────────────────────────────────────
# Step 9 — Existing-user re-login. A second pass through the same
#          OIDC `sub` MUST resolve back to the SAME local user
#          (`oidc_user_id` captured in Step 6) — silently creating
#          a duplicate account on every login would be the
#          regression. Exercises the existing-user branch in
#          auth_application_service.rs around line 2157, distinct
#          from the JIT-provisioning branch the earlier steps hit.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
relogin_idp_url: header "Location"


GET {{relogin_idp_url}}
[Options]
location: true
location-trusted: true

# Same contract as Step 4 — the SPA serves /login with 200 (the
# runner ensures static-dist/ is built before the server starts).
HTTP 200
[Captures]
relogin_oidc_code: url regex "oidc_code=([a-f0-9]+)"
[Asserts]
variable "landed_at" matches "^http://localhost:8087/login\\?oidc_code=[a-f0-9]+$"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{relogin_oidc_code}}" }

HTTP 200
[Asserts]
# Same local id — proves the existing-user resolver matched on `sub`
# (or `oidc_provider + oidc_subject`) instead of minting a new row.
jsonpath "$.user.full.user.id" == "{{oidc_user_id}}"
jsonpath "$.user.full.user.username" == "oidc_user"
# Role from the prior JIT-provisioned admin survives the re-login.
# Two regressions this catches: (a) the existing-user branch wiping
# the role to a default `user`; (b) the existing-user branch
# re-evaluating groups but missing the admin-group claim (the fake
# IdP still emits `groups: ["admin-users"]`, OXICLOUD_OIDC_ADMIN_GROUPS
# still resolves to "admin"). Either way, the role should remain
# `admin` — otherwise we have a silent admin demotion on every login.
jsonpath "$.user.full.user.role" == "admin"


# ─────────────────────────────────────────────────────────────
# Step 10 — Operator-override: with `OXICLOUD_REQUIRE_VERIFIED_EMAIL=false`
#           in `tests/common/server-with-oidc.env` (matching the
#           default test posture), an OIDC callback whose
#           `email_verified` claim is `false` MUST be accepted.
#           This is the "I trust my IdP end-to-end" posture — the
#           operator has told the server not to gate on the
#           verification signal.
#
#           This test used to be the anti-takeover check (assert
#           rejection) BEFORE commit 1801150a moved the OIDC email
#           check under the operator flag. Post-1801150a it flipped
#           to a positive test of the operator-override branch.
#
#           The rejection branch (`flag=true` + IdP `Some(false)` or
#           `None`) is proved OUT-OF-SUITE — this Hurl file runs one
#           server with one env config; asserting both branches
#           needs either a second `hurl` invocation with the flag
#           flipped, or a Rust unit test that exercises
#           `handle_oidc_callback_with_id_claims` directly. The
#           audit-log discriminator (`oidc.email_unverified_accepted`
#           with reason `idp_asserts_unverified_flag_off`) is the
#           operator-visible signal on the accept path here.
# ─────────────────────────────────────────────────────────────
POST http://localhost:1080/control/email-verified/false

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
unverified_idp_url: header "Location"


GET {{unverified_idp_url}}
[Options]
location: true
location-trusted: true

# Positive assertion of the operator-override: the redirect chain
# lands on `/login?oidc_code=` (successful OIDC callback), and
# the status is 2xx or 3xx (never 4xx/5xx). A regression that
# re-added an unconditional rejection would land on the login
# error page instead — either the URL negation or the status
# ceiling catches it.
HTTP *
[Asserts]
status < 400
url matches "^http://localhost:8087/login\\?oidc_code="


# Reset the IdP so this test doesn't poison anything that runs
# after it (defensive — there's nothing after right now, but a
# future test would silently fail with unexpected accept-paths
# if we forgot this).
POST http://localhost:1080/control/email-verified/true

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 11 — Replay protection: the one-time code is rejected on a
#          second attempt. Defense-in-depth check.
#
#          Hurl 4.x has no per-request cookie-jar clear, so this
#          request still carries the session cookies set in Step 5.
#          That means CSRF middleware rejects the unauthenticated
#          (no X-CSRF-Token header) POST with 403 BEFORE the OIDC
#          single-use-code check runs. Both are valid replay
#          defenses; in a real attack the attacker has the code but
#          not the session cookie, in which case the rejection
#          would come from the OIDC layer as 401.
#
#          The single-use-code path itself is covered by unit
#          tests in auth_application_service.rs (the
#          completed_oidc_logins moka cache + remove-on-use).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{oidc_code}}" }

HTTP 403


# ═════════════════════════════════════════════════════════════
# Step 12 — Nextcloud Login Flow v2 via OIDC — MULTI-DRIVE PATH
# ═════════════════════════════════════════════════════════════
# Regression coverage for the customer-reported bug where OIDC
# users were never shown the drive picker: the OIDC callback in
# `auth_handler.rs::oidc_callback` used to mint the app password
# inline and complete the flow with the bare username. Customers
# with ≥ 2 drives had no way to pick a non-home drive under SSO,
# and the deprecated `nc://` redirect broke NC clients that had
# already picked up credentials via the poll backchannel
# (`Impossible de valider la requête`).
#
# The fix routes the OIDC callback through the shared
# `handle_oidc_login_completion` in `login_v2_handler.rs`, which
# lists drives, renders the picker template on ≥ 2, and calls
# `complete_flow(...)` only after the picker submit. Same
# multi-drive fork the password path uses.
#
# What this section exercises (post-fix expected behaviour):
#
#   A. Local admin logs in with password to get a JWT for
#      administrative operations (creating the shared drive
#      below — the OIDC user has no local password).
#   B. Admin creates a NEW shared drive owned by `oidc_user`. That
#      makes the OIDC user's drive count = 2 (their JIT-provisioned
#      personal + this shared), which is the multi-drive branch
#      trigger.
#   C. NC LFv2 initiate — anonymous, returns { poll_token, login_url }.
#      login_url embeds the flow_token that identifies this flow.
#   D. Pre-completion poll — MUST return 404. Baseline regression:
#      if a future change ever accidentally auto-completes the flow
#      before the picker submit, this catches it.
#   E. Kick off the NC OIDC branch → GET /login/v2/flow/{token}/oidc.
#      Server sets `nc_flow_token` on the OIDC state and 307s to
#      the IdP.
#   F. Follow the entire IdP → callback chain with `location: true`.
#      Post-fix, the callback returns the PICKER HTML (200), NOT a
#      `nc://` redirect. Pre-fix it would have 307'd to nc://.
#   G. Poll AGAIN — still 404 (picker not yet submitted). Proves
#      the callback did NOT call `login_flow.complete(...)` — the
#      exact regression the fix prevents.
#   H. Submit the picker with the shared-drive folder id.
#   I. Post-picker poll — 200 with `loginName` matching
#      `oidc_user~<uuid>` (composite marker → chroot-bound app
#      password). This is the load-bearing assertion: pre-fix
#      loginName was the bare `oidc_user`.
# ═════════════════════════════════════════════════════════════


# ─────────────────────────────────────────────────────────────
# Step 12A — Local admin password login.
#            The OIDC-provisioned `oidc_user` (auto-promoted to
#            admin via the group claim) has NO local password;
#            only local admin (created in Step 1) can authenticate
#            with `username/password`. Use JWT (Bearer) instead of
#            cookies so we skip CSRF ceremony for the drive-create
#            call below.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 12B — Admin creates a shared drive owned by `oidc_user`.
#            After this, list_folders_with_perms(oidc_user) returns
#            2 rows (JIT-provisioned personal + this shared). The
#            picker template ties the composite `~<folder_id>`
#            marker to the FOLDER id (root of the drive), not the
#            drive id — that's the identifier the picker's radio
#            buttons carry and what `handle_drive_pick` looks up.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "oidc-user-shared",
  "owner": { "type": "user", "id": "{{oidc_user_id}}" }
}

HTTP 201
[Captures]
fixture_drive_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step 12C — NC client initiates LFv2. Public endpoint, no auth.
#            Response carries the flow token (embedded in the
#            login URL) and the poll token (used by the NC
#            client's backchannel).
#
#            Note: the initiate endpoint lives at
#            `/index.php/login/v2` (nc_routes.rs:50) — the bare
#            `/login/v2` variant only exists for the poll
#            surface, not for initiate. NC clients build the URL
#            from the `/index.php` convention.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
nc_poll_token: jsonpath "$.poll.token"
# Regex-extract the flow_token from the login URL. Shape is
# `http://localhost:8087/login/v2/flow/<hex>`. The trailing hex is
# what /login/v2/flow/{token}/... routes bind on.
nc_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


# ─────────────────────────────────────────────────────────────
# Step 12D — Baseline poll. No user has authenticated yet, so the
#            flow has no `completed` result. MUST be 404.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
Content-Type: application/x-www-form-urlencoded
`token={{nc_poll_token}}`

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 12E — Start SSO with the pairing attached.
#
#            `?flow=` on the ORDINARY authorize endpoint. The NC
#            specific `/login/v2/flow/{token}/oidc` route is gone
#            along with the rest of the NextCloud login form, so
#            this is where the association is made now — and
#            `prepare_oidc_authorize` stores the token against
#            the OIDC state rather than putting it in a redirect.
#
#            That placement is the security property: the browser
#            never carries the pairing to the IdP and back, so
#            nothing on the return leg can swap one pairing for
#            another.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize?flow={{nc_flow_token}}
[Options]
location: false

HTTP 307
[Captures]
nc_idp_url: header "Location"
[Asserts]
header "Location" matches "^{{oidc_authorize_endpoint}}\\?"
header "Location" contains "state="
# PKCE, same as the SPA path — one code path now serves both.
header "Location" contains "code_challenge="
# The pairing token must NOT appear in the URL the browser is
# sent to. It lives in the server-side state entry; a regression
# that appended it here would expose a live pairing handle to the
# IdP, its logs, and anything else on that redirect chain.
header "Location" not contains "{{nc_flow_token}}"


# ─────────────────────────────────────────────────────────────
# Step 12F — Follow the IdP → callback chain.
#
#            The fake IdP auto-approves (an earlier flow left a
#            session cookie, which is the realistic "already
#            signed into my IdP" case) and 302s back to the
#            callback.
#
#            **The callback now returns a LOGIN, not a
#            credential.** It used to route into a NextcloudLogin
#            arm that returned BEFORE the session was issued and
#            minted the app password itself — so an SSO pairing
#            never got a browser session, and a live IdP session
#            reached a credential with no consent, no POST and
#            nothing binding it to the browser that asked. Now it
#            lands on `/login?oidc_code=…&flow=…` like any other
#            SSO login, and the pairing continues from there.
# ─────────────────────────────────────────────────────────────
# The chain is FOLLOWED, and the assertions read the final effective
# URL rather than one `Location` header. The fake IdP auto-approves
# in more than one hop, so the first response's `Location` points at
# our callback and carries no code yet — asserting on it fails with
# "query didn't return any result", which is exactly what it did.
GET {{nc_idp_url}}
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
# The exchange code, from the URL the chain came to rest on. The SPA
# is what exchanges it, and this scenario stands in for the SPA.
nc_oidc_code: url regex "oidc_code=([a-f0-9]+)"
[Asserts]
# An ordinary web login landing on the SPA.
url contains "/login?"
url contains "oidc_code="
# **The load-bearing pin of this whole rewrite.** The pairing has
# to survive the IdP round trip, and nothing else would notice if
# it stopped: the user would simply land on /files, signed in,
# with the client still polling. Silent, and indistinguishable
# from a slow client.
url contains "flow={{nc_flow_token}}"
# No frontchannel handoff anywhere on the chain. NC clients collect
# credentials through the poll backchannel; `nc://` could never be
# followed by a browser and produced a stuck tab plus a spurious
# "could not validate the request" dialog on clients that had
# already polled.
url not contains "nc://login"


# ─────────────────────────────────────────────────────────────
# Step 12G — The callback did NOT complete the pairing.
#
#            Still 404. This is the pin that the OIDC path now
#            goes through consent like every other method: a
#            regression that minted in the callback would hand
#            the client a credential before the user saw its
#            scopes — which is exactly what the deleted arm did.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{nc_poll_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 12H — Exchange the code for a session, then grant.
#
#            The SPA's own two steps, which SSO now shares with
#            password, OPAQUE and email-link logins.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{nc_oidc_code}}" }

HTTP 200
[Captures]
# CSRF for the cookie-authenticated grant below. Safe methods are
# exempt, so the options GET needs none.
nc_csrf_token: cookie "oxicloud_csrf"


GET {{base_url}}/api/auth/pending-flow/{{nc_flow_token}}/options

HTTP 200
[Captures]
shared_folder_id: jsonpath "$.drives[1].id"
[Asserts]
jsonpath "$.drives" count >= 2
jsonpath "$.drives[0].is_home" == true
# `all` was the P0 — unparseable, failing closed to the empty
# set, so a paired client authenticated and was refused on every
# request. It must not reappear on the SSO path either.
jsonpath "$.suggested_scopes" not contains "all"


POST {{base_url}}/api/auth/pending-flow/{{nc_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{nc_csrf_token}}
{ "drive_id": "{{shared_folder_id}}" }

HTTP 200
[Asserts]
jsonpath "$.login_name" matches "^oidc_user~[0-9a-f-]{36}$"


# ─────────────────────────────────────────────────────────────
# Step 12I — Post-picker poll. NOW the credentials are ready.
#
#            The composite `oidc_user~<folder_id>` login name is
#            the whole point of this test — it proves the OIDC
#            path honoured the drive pick and produced a
#            chroot-bound app-password credential. Pre-fix,
#            loginName here was the bare `oidc_user`.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
Content-Type: application/x-www-form-urlencoded
`token={{nc_poll_token}}`

HTTP 200
[Captures]
# Captured so Step 12K can actually USE the credential — see the
# regression note there.
nc_app_password: jsonpath "$.appPassword"
nc_login_name:   jsonpath "$.loginName"
[Asserts]
# Loose host match — the server derives base_url from its bind
# config (which lands on `127.0.0.1` when neither
# OXICLOUD_BASE_URL nor the host env is set), while test.env
# uses `localhost` for its own variable. Both resolve to the
# same address for a client; pin the port, not the host.
jsonpath "$.server"      matches "^https?://[^/]+:8087$"
jsonpath "$.appPassword" isString
# Composite marker present — this is the load-bearing regression
# assertion. A pre-fix run would show `"oidc_user"` with no `~`.
jsonpath "$.loginName" matches "^oidc_user~[0-9a-f-]{36}$"
# Belt-and-braces: assert the folder id echoed back matches the
# picker's radio value we submitted (no accidental drive/folder
# swap in `handle_drive_pick`).
jsonpath "$.loginName" contains "{{shared_folder_id}}"


# ─────────────────────────────────────────────────────────────
# Step 12J — Poll again — MUST 404. The completed result is
#            single-use (poll() removes it from the map). A
#            regression that failed to remove would leak
#            credentials to any subsequent poll with the same
#            token.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
Content-Type: application/x-www-form-urlencoded
`token={{nc_poll_token}}`

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 12K — USE the minted credential.
#
# Regression: `create_nc` wrote the literal `"all"` into
# `app_passwords.scopes`. Once the credential-scope work made
# that column load-bearing, `"all"` failed to parse — no
# `oxicloud:` prefix, not a legacy alias — and
# `ScopeSet::from_credential` fails CLOSED, so the set resolved
# to empty and this PROPFIND returned 403.
#
# This is the OIDC door to that same mint (label `"Nextcloud
# (OIDC)"`); the password door is pinned in
# `tests/api/nc_login_flow_v2_drive_picker.hurl` Step J. Both
# needed a leg, because asserting `appPassword isString` is what
# let a credential that reached NOTHING ship green through two
# scenarios at once.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/remote.php/dav/files/{{nc_login_name}}/
Depth: 0
[BasicAuth]
{{nc_login_name}}: {{nc_app_password}}

HTTP 207


# ─────────────────────────────────────────────────────────────
# No teardown for the fixture drive.
#
# The drive was created with `oidc_user` as SOLE owner (Step
# 12B). Local `admin` created it via the admin-only
# `POST /api/drives` but isn't a grant-holder — deleting the
# drive requires `manage` on the drive resource, which admin's
# Bearer token doesn't carry. Cleanup would have to happen as
# `oidc_user`, but `oidc_user` has no local password and
# running a second OIDC dance mid-file would pollute the
# session cookies the earlier steps depend on.
#
# Safe to skip: `tests/oidc/run.sh` spawns a fresh DB per
# invocation (`bash "$COMMON/spawn-db.sh"`), so nothing
# downstream sees the leftover. The API-suite sibling
# (`tests/api/nc_login_flow_v2_drive_picker.hurl`) DOES clean
# up because that version creates the drive owned by admin —
# and its runner IS multi-file. See
# `feedback_hurl_teardown_shared_db` for the general rule.
# ─────────────────────────────────────────────────────────────


# =============================================================
# Steps 13* — OIDC Back-Channel Logout 1.0
# =============================================================
# Proves the /api/auth/oidc/backchannel-logout endpoint accepts a
# valid IdP-signed logout_token and evicts the corresponding
# OxiCloud session — the shared-computer / single-sign-out fix
# that RP-initiated logout alone doesn't cover (RPI needs the
# browser; BCL is server-to-server and works even when the user's
# device is offline).
#
# The fake IdP mints and posts the logout_token itself via its
# `/control/backchannel-logout` endpoint (server.js handleControl):
# it signs with the same RS256 keypair whose public half sits at
# /jwks.json, so OxiCloud's validator (identical code path to
# id_token verification) accepts the signature. The Node fetch()
# then POSTs the token as application/x-www-form-urlencoded to
# OxiCloud, matching BCL §2.5.
#
# We deliberately test the sub-only path here (no `sid`) so the
# service exercises revoke_user_sessions_by_oidc_subject (the
# fallback branch used when the IdP doesn't emit `sid`). Sid-based
# per-device revocation shares the same validator + audit shape;
# a unit test in session_pg_repository covers that branch.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 13a — Freshly log in as `oidc_user`. Cookies from Step 9's
#            re-login could still be usable, but the Nextcloud flow
#            in Steps 12* has interleaved admin login/logout since
#            then and the safest thing to prove BCL revoked
#            "something live" is to start with a session we JUST
#            minted. The [Options] block clears cookies so the
#            `Set-Cookie` from the exchange below is what we assert
#            on.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
bcl_idp_url: header "Location"


GET {{bcl_idp_url}}
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
bcl_oidc_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{bcl_oidc_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"


# ─────────────────────────────────────────────────────────────
# Step 13b — Confirm the cookie session is live before we knock
#            it down. If /me fails here the eviction assertion in
#            13d becomes meaningless (couldn't tell "was live,
#            got revoked" from "was never live").
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me

HTTP 200
[Asserts]
jsonpath "$.full.user.username" == "oidc_user"


# ═════════════════════════════════════════════════════════════
# Steps 13c-* — BCL SCOPING FIXTURE: three live sessions, so each
#            branch can be shown to revoke exactly its own set
#            rather than merely "something".
#
#            Every BCL step here used to post `{}`, which the
#            control endpoint defaults to sub-only — so only
#            `revoke_user_sessions_by_federation_subject` was ever
#            exercised, and only against the one cookie session.
#            Two things were therefore unproven: that the `sid`
#            branch (the shape Keycloak, Entra and Okta actually
#            send) revokes ONE session, and that a subject-wide
#            revoke does not reach ANOTHER USER.
#
#            The fixture:
#
#              bob_main_token   — Bob, session 1. Dies on the sid
#                                 logout that names it.
#              bob_second_token — Bob, session 2. MUST survive the
#                                 sid logout, then die on the
#                                 sub-only one.
#              admin_token      — a different user entirely
#                                 (Step 12A, password login, so
#                                 NOT federated). MUST survive
#                                 both: a BCL keyed on
#                                 federation_issuer +
#                                 federation_subject cannot match
#                                 a local account.
#
#            Probed by Bearer, not cookie: Hurl keeps ONE cookie
#            jar per file, so only the newest login is reachable
#            that way, and the middleware tries Bearer first
#            ("── 1. Try Bearer JWT ──") so an explicit header
#            wins over whatever the jar holds.
#
#            Bob's two sessions need DISTINCT `auth.sessions.oidc_sid`
#            values, or a sid-scoped revoke is indistinguishable
#            from a subject-wide one. The sid comes from the OP
#            session, so each login is preceded by `/control/set-sub`,
#            which clears the OP session cookies and thus forces a
#            fresh OP session. 13c-6 asserts the two sids actually
#            differ — without that the fixture could silently
#            collapse and the scoping assertions would prove
#            nothing.
# ═════════════════════════════════════════════════════════════
# Step 13c-1 — Pin the sub to Bob AND clear the OP session, so the
#            login below mints a brand-new `sid`.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{ "sub": "oidc-test-user" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 13c-2/3/4 — Bob's FIRST session. Same three-step dance as
#            Steps 3-5; only the captures differ.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
bob_main_idp_url: header "Location"


GET {{bob_main_idp_url}}
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
bob_main_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{bob_main_code}}" }

HTTP 200
[Captures]
bob_main_token: jsonpath "$.access_token"
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"


# ─────────────────────────────────────────────────────────────
# Step 13c-5 — The sid the IdP just put in Bob's id_token, which
#            OxiCloud persisted on `auth.sessions.oidc_sid`. The
#            fake IdP records it off the token-endpoint response
#            (an id_token is a plain JWT, so this reads the wire,
#            not a library internal). Captured NOW because the
#            next login overwrites it.
#
#            `isString` is load-bearing: it returns null before any
#            login, so a capture that silently failed would
#            otherwise send `sid: null` and quietly take the
#            sub-only branch — passing for the wrong reason.
# ─────────────────────────────────────────────────────────────
GET {{oidc_issuer}}/control/last-sid

HTTP 200
[Captures]
bob_main_sid: jsonpath "$.sid"
[Asserts]
jsonpath "$.sid" isString


# ─────────────────────────────────────────────────────────────
# Step 13c-6 — Clear the OP session again (same sub) so Bob's
#            SECOND login lands on a different OP session, hence a
#            different sid.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{ "sub": "oidc-test-user" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 13c-7/8/9 — Bob's SECOND session. A fresh login does not
#            revoke the first (nothing in the exchange path does),
#            so both are live from here.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
bob_second_idp_url: header "Location"


GET {{bob_second_idp_url}}
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
bob_second_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{bob_second_code}}" }

HTTP 200
[Captures]
bob_second_token: jsonpath "$.access_token"
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"


# ─────────────────────────────────────────────────────────────
# Step 13c-10 — The fixture's own self-check. If the OP reused its
#            session the two sids would be equal, both of Bob's
#            sessions would carry the same `oidc_sid`, and every
#            scoping assertion below would pass while proving
#            nothing. Fail here instead, where the cause is
#            obvious.
# ─────────────────────────────────────────────────────────────
GET {{oidc_issuer}}/control/last-sid

HTTP 200
[Asserts]
jsonpath "$.sid" isString
jsonpath "$.sid" != "{{bob_main_sid}}"


# ─────────────────────────────────────────────────────────────
# Step 13c-11 — All three sessions are live before anything is
#            revoked. Without this the assertions after the logout
#            cannot distinguish "was live, got revoked" from
#            "never worked".
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{bob_main_token}}

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{bob_second_token}}

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{admin_token}}

HTTP 200


# ═════════════════════════════════════════════════════════════
# Step 13c-12 — `sid` + `sub` logout token: the PER-SESSION branch,
#            naming Bob's FIRST session.
#
#            `backchannel_logout` branches on sid presence FIRST:
#
#              if let Some(sid) = claims.sid  → revoke_sessions_by_oidc_sid
#              else if let Some(sub)          → revoke_user_sessions_by_federation_subject
#
#            so with a sid present the subject arm must not run at
#            all. The three assertions that follow are what pin
#            that: if someone ever collapses these arms into a
#            fallback chain, a single-device logout silently
#            becomes a sign-out-everywhere, and 13c-14 turns red.
# ═════════════════════════════════════════════════════════════
POST {{oidc_issuer}}/control/backchannel-logout
Content-Type: application/json
{
  "sub": "oidc-test-user",
  "sid": "{{bob_main_sid}}"
}

HTTP 200
[Asserts]
jsonpath "$.oxicloud_status" == 200


# ─────────────────────────────────────────────────────────────
# Step 13c-13 — Bob's FIRST session is dead. The sid named it.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{bob_main_token}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# Step 13c-14 — Bob's SECOND session SURVIVES. Same user, same
#            federation subject, different sid — the one assertion
#            that separates per-session revocation from
#            subject-wide revocation.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{bob_second_token}}

HTTP 200
[Asserts]
jsonpath "$.full.user.username" == "oidc_user"


# ─────────────────────────────────────────────────────────────
# Step 13c-15 — Another user is untouched. The admin signed in
#            with a password, so it has no federation_subject for
#            a logout token to match.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{admin_token}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 13c-ter — IdP-driven logout, `sub` only: the revoke-ALL
#            branch. The fake IdP's control endpoint mints a
#            spec-compliant logout_token (RS256-signed, correct
#            iss/aud, events claim, sub, jti, fresh iat) and POSTs
#            it to OxiCloud as application/x-www-form-urlencoded
#            per BCL §2.5. Empty body `{}` → the control endpoint
#            defaults to sub-only (`parsed.sub ?? TEST_USER_SUB`),
#            so OxiCloud MUST now revoke what the sid logout
#            deliberately spared.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/backchannel-logout
Content-Type: application/json
{}

HTTP 200
[Asserts]
jsonpath "$.oxicloud_status" == 200


# ─────────────────────────────────────────────────────────────
# Step 13c-quater — Bob's SECOND session is NOW dead. It survived
#            the sid logout and fell to the subject one, which is
#            the whole difference between the two branches.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{bob_second_token}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# Step 13c-quinquies — The other user STILL survives. A
#            subject-wide revoke is wide across one subject's
#            sessions, not across users.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{admin_token}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 13d — The ACCESS token must stop working too, not just the
#            refresh path. Asserted before the refresh below so it
#            isolates what BCL itself did: Step 13e's 403 also
#            triggers reuse-detection and revokes the session
#            family, which would otherwise confound this.
#
#            This assertion was previously documented as
#            impossible, and the note is worth keeping because the
#            reasoning was sound at the time: "access tokens are
#            stateless JWTs — the auth middleware validates
#            signature + expiry in-memory and does NOT consult
#            `sessions.revoked` on every request … the still-valid
#            in-memory access token would let /me return 200 until
#            its natural expiry (~1 h default). That is the
#            standard JWT trade-off: BCL fully evicts within one
#            access-token TTL."
#
#            The middleware now DOES consult it. Per-session
#            revocation stamps `auth.sessions.revoked_at` and
#            carries the revoked sids on the cached `UserFlags`, so
#            `decide_live_role` refuses a revoked session's access
#            token on the next request — and `backchannel_logout`
#            drops the flags cache so "next request" means now
#            rather than within the 30 s TTL.
#
#            401, not 403: `LiveRole::Revoked` on the cookie branch
#            falls through to the unauthenticated arm so a browser
#            gets the login redirect.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me

HTTP 401


# ─────────────────────────────────────────────────────────────
# Step 13e — Refresh MUST fail. The original load-bearing "BCL
#            actually kicked the user" proof; still valuable
#            because it pins the renewal path independently of the
#            access-token check above.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/refresh
Content-Type: application/json
{}

# 403 (not 401): the JWT signature validates, but the session is
# revoked — that's an "access denied on a valid credential" outcome.
# The refresh handler maps DomainError::AccessDenied to StatusCode::
# FORBIDDEN. Also fires TokenReused audit + revokes the whole session
# family, which is the reuse-detection path (correctly identified: a
# call with a revoked refresh token is indistinguishable from theft
# from the server's viewpoint).
HTTP 403


# ─────────────────────────────────────────────────────────────
# Step 13f — Replay guard. Firing the exact same logout_token
#            twice in the freshness window must be a no-op —
#            OxiCloud's app service dedupes by `jti` (see
#            auth_application_service::backchannel_logout). The
#            IdP still returns 200 for the second call because
#            the control endpoint mints a NEW jti each time
#            (Math.random() salt), so this is really testing
#            "sending the same content twice is safe": second
#            call would find no live sessions and revoke 0 rows.
#            Either way the assertion is the same: HTTP 200 from
#            the control endpoint, oxicloud_status 200.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/backchannel-logout
Content-Type: application/json
{}

HTTP 200
[Asserts]
jsonpath "$.oxicloud_status" == 200


# ─────────────────────────────────────────────────────────────
# Step 14 — Failed callbacks name the right cause (#675). A code the
#           IdP refuses (400 on the token request) was shown as
#           "link expired", and an IdP `error=` callback was a raw 400.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
refused_state: header "Location" regex "[?&]state=([a-f0-9]+)"


GET {{base_url}}/api/auth/oidc/callback?code=not-a-real-code&state={{refused_state}}
[Options]
location: false

HTTP 307
[Asserts]
header "Location" == "http://localhost:8087/login?login_error=sso_refused"


GET {{base_url}}/api/auth/oidc/callback?error=access_denied&state={{refused_state}}
[Options]
location: false

HTTP 307
[Asserts]
header "Location" == "http://localhost:8087/login?login_error=sso_refused"
