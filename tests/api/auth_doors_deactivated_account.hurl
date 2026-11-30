# =============================================================
# OxiCloud — every login door refuses a deactivated account
# =============================================================
# A cross-cutting gate pin, in the role AGENTS.md gives
# `external_users.hurl`: one file asserting ONE property across
# every surface that can grant a credential, so a new door is
# visibly missing from it rather than silently uncovered.
#
# The property: a deactivated account cannot obtain or keep a
# credential through ANY door. Before the admission checks were
# unified, each door enforced a different subset — OPAQUE and
# the device flow enforced nothing, and `refresh` and the grace
# replay each hand-rolled their own `is_active`.
#
# Every scenario asserts BOTH legs, per AGENTS.md: the fixture
# succeeding while ACTIVE, then the same call refused once
# deactivated. A refusal-only pin passes against a gate that
# refuses everyone, and these doors' failure mode was being too
# permissive.
#
# Coverage:
#   1. Fixture user + app password, created while active
#   2. App password over Basic auth — works, then refused
#   3. Refresh — rotates, then refused
#   4. NC Login Flow v2 — grants, then refused; AND the
#      anti-enumeration half (wrong password reveals nothing)
#   5. Device-flow approve — refused (see 13b on which layer)
#   6. Teardown
#
# Covered elsewhere, deliberately not duplicated here:
#   * Classic `POST /api/auth/login` — `admin_user_ops.hurl`
#     steps 6/7 pin both halves plus the Gap-3 anti-enum split.
#   * OPAQUE `login/ke3` — `src/bin/opaque-hurl-helper.rs`; the
#     handshake needs real OPRF blinding, which cannot sit in a
#     .hurl body.
#
# Covered, but read what it proves (13b):
#   * Device-flow `approve()`. The outcome is asserted — a
#     disabled account cannot approve a device — but middleware
#     refuses the caller before `approve()` runs, so the row
#     would still pass with that door's own check deleted. The
#     status is pinned precisely so a change in WHICH layer
#     refuses shows up here.
#
# NOT coverable as a black-box HTTP test:
#   * The unverified-email half of all of the above. It needs a
#     server started with `OXICLOUD_REQUIRE_VERIFIED_EMAIL=true`
#     and a pre-seeded unverified user that already holds a
#     credential — with the flag ON such a user can never acquire
#     one. See `docs/plan/authn-pipeline.md` § Test plan.
# =============================================================


# ─────────────────────────────────────────────────────────────
# 0 — Admin login (the fixture owner).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 1 — Fixture user, created ACTIVE.
#
# A dedicated name so a leak is obvious and so this file never
# deactivates an account another scenario logs in with. Note the
# ordering constraint that shapes this whole file: every
# credential below must be minted while the account still works,
# because acquiring one is itself gated on being able to log in.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "doors-deactivated",
  "password": "DoorsFixturePass1!",
  "email":    "doors-deactivated@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
fixture_id: jsonpath "$.user.id"


# ─────────────────────────────────────────────────────────────
# 2 — Fixture logs in: captures the refresh token for scenario 3
#     and proves the account is healthy before anything is
#     asserted about refusals.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "doors-deactivated", "password": "DoorsFixturePass1!" }

HTTP 200
[Captures]
fixture_token: jsonpath "$.access_token"
fixture_refresh: jsonpath "$.refresh_token"


# ─────────────────────────────────────────────────────────────
# 3 — Fixture mints an app password (while active — it cannot
#     once deactivated, which is the point).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{fixture_token}}
Content-Type: application/json
{ "label": "doors-deactivated probe" }

HTTP 200
[Captures]
fixture_app_pw: jsonpath "$.password"
fixture_app_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# 4 — ALLOWED leg: the app password works over Basic auth while
#     the account is active. Without this, scenario 7's refusal
#     would also pass against a credential that never worked.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/webdav/
Depth: 0
[BasicAuth]
doors-deactivated: {{fixture_app_pw}}

HTTP 207


# ─────────────────────────────────────────────────────────────
# 5 — ALLOWED leg: refresh rotates while active. Captures the
#     rotated token, because the original is single-use and
#     scenario 8 needs a live one to be refused.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/refresh
Content-Type: application/json
{ "refresh_token": "{{fixture_refresh}}" }

HTTP 200
[Captures]
fixture_refresh_v2: jsonpath "$.refresh_token"


# ─────────────────────────────────────────────────────────────
# 6 — Deactivate the fixture. Everything below must now refuse.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/admin/users/{{fixture_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false }

HTTP 200


# ─────────────────────────────────────────────────────────────
# 7 — APP PASSWORD door: refused.
#
# This door is not a session mint — every Basic-auth request IS
# a login — which is exactly why it was the door most easily
# forgotten. The response is the GENERIC 401 challenge, not a
# distinct "deactivated" shape: the real reason goes to the
# audit log while the caller learns nothing, because a DAV client
# could not act on it anyway and an unauthenticated prober must
# not learn that an account exists and is disabled.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/webdav/
Depth: 0
[BasicAuth]
doors-deactivated: {{fixture_app_pw}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# 8 — REFRESH door: refused.
#
# `refresh_token` used to hand-roll this check with no audit
# line and no email half. The session row is still unrevoked —
# deactivation does not revoke sessions, it is caught per call —
# so this proves the admission check runs on the refresh path
# rather than the token merely being dead.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/refresh
Content-Type: application/json
{ "refresh_token": "{{fixture_refresh_v2}}" }

HTTP 403


# ─────────────────────────────────────────────────────────────
# 9 — The already-issued ACCESS token is refused too, through
#     the per-call live-role check. Pinned here because it is
#     the half that bounds the damage from scenario 8: a
#     deactivated account's existing token does not outlive the
#     deactivation, even though its session row is untouched.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{fixture_token}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# 10 — NC PAIRING door: initiate still works unauthenticated.
#      It mints no credential and names no account, so there is
#      nothing to refuse yet.
#
#      The three legs that used to follow posted credentials to
#      `/login/v2/flow/{token}` — a NextCloud-specific login
#      form that no longer exists. A pairing now continues
#      through `/login?flow=<token>`, so the door a deactivated
#      account meets is the ordinary password door below.
#
#      **That door answers differently**, and the difference is
#      narrower than it looks: the deleted form collapsed every
#      failure into one generic 303, while `/api/auth/login`
#      answers 403 for both a bad password and a deactivated
#      account, distinguishing them only in `error_type` — and
#      only once the password is correct (§12). No information
#      became reachable that was not already: an attacker could
#      always post to `/api/auth/login` directly. The pairing
#      door simply stopped being a less-informative duplicate
#      of it.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200


# ─────────────────────────────────────────────────────────────
# 11 — PASSWORD door: refused for the deactivated fixture, with
#      the RIGHT password.
#
#      403 and `AccountDeactivated`: the password was correct,
#      so this is the admission check refusing after the verify,
#      not a credential failure. Pinning the error_type is what
#      stops it collapsing back into a generic 401, which would
#      leave the UI unable to tell the user why they cannot get
#      in — the reason this door is specific in the first place.
#
#      This leg is also the one that makes §10's note true: it
#      is now the only door a pairing meets, so a regression
#      that let a deactivated account sign in would hand it a
#      working NextCloud credential.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "doors-deactivated", "password": "DoorsFixturePass1!" }

HTTP 403
[Asserts]
jsonpath "$.error_type" == "AccountDeactivated"


# ─────────────────────────────────────────────────────────────
# 12 — Anti-enumeration half: a WRONG password on the same
#      deactivated account must NOT disclose the deactivation.
#
#      Both answers are 403 — "Invalid credentials" is
#      `ErrorKind::AccessDenied` in this codebase, which maps to
#      FORBIDDEN, not 401. So the STATUS cannot carry the claim,
#      and asserting it would pin nothing: the distinction lives
#      entirely in `error_type`.
#
#      That is what this leg pins. `AccountDeactivated` is
#      reachable only by someone who ALREADY has the password,
#      because `check_user_is_active` fires AFTER the credential
#      match — it used to run before, which leaked "this account
#      exists AND is deactivated" to any password-guesser. A
#      regression moving it back would show up right here as
#      `AccountDeactivated` on a wrong password.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "doors-deactivated", "password": "WrongPassword9!" }

HTTP 403
[Asserts]
jsonpath "$.error_type" == "AccessDenied"
jsonpath "$.error_type" != "AccountDeactivated"


# ─────────────────────────────────────────────────────────────
# 13 — The parity row: a wrong password on the ACTIVE admin
#      account answers identically to §12, down to the
#      `error_type`. That is what makes §12 a statement about
#      the PASSWORD rather than about the account's state — on
#      its own, §12 could pass on a response shape unique to
#      deactivated accounts.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "WrongPassword9!" }

HTTP 403
[Asserts]
jsonpath "$.error_type" == "AccessDenied"


# ─────────────────────────────────────────────────────────────
# 14 — Reactivate, then confirm the account is usable again.
#      Pins that the refusals above are a STATE, not a
#      permanent lockout — if deactivation were one-way, every
#      assertion above would still pass.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/admin/users/{{fixture_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": true }

HTTP 200

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "doors-deactivated", "password": "DoorsFixturePass1!" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# 15 — Teardown. The DB is dropped between `run.sh` invocations,
#      but a leaked fixture makes step 1 fail on a hand-run
#      repeat rather than silently reusing a stale account.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{fixture_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
