# =============================================================
# OxiCloud — App-password endpoints: shape + lifecycle contract
# =============================================================
# The three endpoints under /api/auth/app-passwords are exercised
# transitively by every NC-WebDAV Hurl flow — those use create+
# revoke as setup/teardown for the Basic-Auth operations they
# actually test. What they do NOT pin:
#
#   • The response SHAPE of `GET /api/auth/app-passwords`
#     (the list endpoint). NC flows never list — they POST, use,
#     then DELETE by captured id. A Phase-4 migration that
#     renamed/dropped a field in `AppPasswordSummaryDto` would
#     have no Hurl pin surfacing it.
#   • The full response SHAPE of `POST /api/auth/app-passwords`.
#     NC flows capture just `.password` + `.id`; a wire shift on
#     `instructions`, `scopes`, `expires_at`, `username` would
#     slip through.
#   • DELETE 404 (idempotency) and DELETE 400 (bad UUID).
#
# NOT COVERED HERE (intentional, scoped for follow-up):
#   • 403 for an external user creating an app-password. Needs
#     the invite-by-email + SMTP-mock + magic-link-redeem setup
#     (~60 lines, see external_users.hurl for the pattern). Not
#     a Phase-4 migration risk because `profile.ts::createApp
#     Password` is caller-local; the gate is validated by the
#     backend audit tests. Add in its own PR once the external-
#     user setup is reusable fixture-style.
#   • 409 "no username" — requires an internal user with
#     `username IS NULL`, a legitimately rare state that the
#     seed env doesn't easily produce.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — Admin login. All subsequent endpoints run as this
#          user, so every row created here belongs to the admin
#          and the teardown at the end is self-contained.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_username: jsonpath "$.user.full.user.username"


# ─────────────────────────────────────────────────────────────
# Step 2 — Create app-password #1. Pin the FULL response shape:
#          every field the FE wrapper and the generated-SDK type
#          both expect, including the nested `instructions` bag.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "label": "app-passwords hurl #1" }

HTTP 200
[Captures]
ap1_id: jsonpath "$.id"
# Captured so the credential can actually be USED below — the
# revocation pin needs a live Basic request, not just the row.
ap1_password: jsonpath "$.password"
ap1_username: jsonpath "$.username"
[Asserts]
# Identity / lifecycle fields.
jsonpath "$.id" exists
jsonpath "$.id" matches "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
jsonpath "$.label" == "app-passwords hurl #1"
# The plain-text secret — returned exactly ONCE. Format pinned by
# the handler's own docstring: `oxicloud-` prefix + 32 chars.
jsonpath "$.password" exists
jsonpath "$.password" matches "^oxicloud-[A-Za-z0-9]{20,}$"
# `username` is what NC Basic Auth expects for this account.
jsonpath "$.username" == "{{admin_username}}"
# `scopes` falls back to the handler's default when the request
# omits the field — pins the three-area default so a backend
# change to it surfaces here, not downstream.
#
# This assertion used to read `webdav,caldav,carddav`, and updating
# it is the whole point of having it: the AREA vocabulary replaced
# the protocol one, and a credential now names WHAT it reaches
# rather than which protocol it speaks. The SPA never sends this
# field (it relies on the default), so the rename reached clients
# only through this value.
jsonpath "$.scopes" == "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro"
# Request omitted `expires_in_days` → server stores NULL → wire
# emits the field as JSON null (no `skip_serializing_if` on the
# DTO). `null` is a legitimate "never expires" marker, so pin the
# value explicitly rather than key presence.
jsonpath "$.expires_at" == null
# The `instructions` bag — four hint strings the FE renders. If
# the backend ever drops one, every client reading `.instructions.X`
# gets `undefined` without a type error.
jsonpath "$.instructions.davx5" exists
jsonpath "$.instructions.thunderbird" exists
jsonpath "$.instructions.rclone" exists
jsonpath "$.instructions.curl_example" exists


# ─────────────────────────────────────────────────────────────
# Step 3 — Create app-password #2 WITH custom scopes + a 7-day
#          expiry, so the list endpoint has two differently-
#          shaped rows and the scopes-override path is pinned.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "label": "app-passwords hurl #2", "scopes": "oxicloud:files:rw", "expires_in_days": 7 }

HTTP 200
[Captures]
ap2_id: jsonpath "$.id"
# Captured so step 8 can log this credential out through the OCS
# endpoint a real client uses, and then prove it stopped working.
ap2_password: jsonpath "$.password"
[Asserts]
jsonpath "$.scopes" == "oxicloud:files:rw"
# Explicit `expires_in_days` → non-null wire field, ISO-8601 string.
jsonpath "$.expires_at" exists
jsonpath "$.expires_at" matches "^[0-9]{4}-[0-9]{2}-[0-9]{2}T"


# ─────────────────────────────────────────────────────────────
# Step 4 — GET list. The whole point of this file: pin the shape
#          of `AppPasswordListResponseDto` + the per-row
#          `AppPasswordSummaryDto` that NC flows never read.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.app_passwords" exists
jsonpath "$.total" exists
# Both rows we just minted are in the list — anchor on label
# because order is implementation-defined and both labels are
# unique within this file.
jsonpath "$.app_passwords[*].label" contains "app-passwords hurl #1"
jsonpath "$.app_passwords[*].label" contains "app-passwords hurl #2"
# Per-row shape: pin every field a Phase-4 FE swap would read.
# `prefix` is the identification signal (first 8 chars of the
# token) — never the full token — so a wire change here can
# silently break the admin "which row is this?" UI.
jsonpath "$.app_passwords[0].id" exists
jsonpath "$.app_passwords[0].label" exists
jsonpath "$.app_passwords[0].prefix" exists
# Shape per `AppPasswordService::list` + the storage-time prefix:
#   stored prefix = `oxicloud-` (9) + first 8 chars of the random body = 17 chars
#   list response then appends `"..."` → exactly 20 chars on the wire.
# Pinned here so a shift in TOKEN_PREFIX, prefix length, or the trailing
# ellipsis surfaces before the admin UI silently renders a wrong label.
jsonpath "$.app_passwords[0].prefix" matches "^oxicloud-[A-Za-z0-9]{8}\\.\\.\\.$"
jsonpath "$.app_passwords[0].scopes" exists
jsonpath "$.app_passwords[0].created_at" exists
# Was `.active == true`. The boolean was DERIVED as
# `active && !is_expired()`, so an expired-but-enabled credential
# reported as "revoked" — a state the user never chose. Three
# named states cannot express that.
jsonpath "$.app_passwords[0].status" == "active"
# Provenance is a stored column now, not a label guess: the
# frontend used to infer it by matching the label against
# ['Nextcloud', 'Nextcloud (OIDC)'], which misfiled a user who
# picked that name. A REST create is `user`.
jsonpath "$.app_passwords[0].origin" == "user"
# `last_used_at` is nullable (fresh rows have never been used);
# only pin that the key is addressable as a path, not a value.
# `expires_at` is nullable too (ap1 has none; ap2 has one).


# ─────────────────────────────────────────────────────────────
# Step 4b — The credential WORKS, which also warms the Basic-auth
#           cache. Required for the pin below: a cold cache would
#           reach the row and refuse correctly even with the bug.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
[BasicAuth]
{{ap1_username}}: {{ap1_password}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 5 — Revoke #1 → 200 with status/id echo.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/{{ap1_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.status" == "deleted"
jsonpath "$.id" == "{{ap1_id}}"


# ─────────────────────────────────────────────────────────────
# Step 5b — REGRESSION PIN: a deleted credential stops working
#           NOW, not in 300 seconds.
#
# `verify_basic_auth` caches successful verifications for
# `BASIC_AUTH_CACHE_TTL_SECS` (300 s) keyed on
# `blake3(username:password)`, and a cache HIT never reads the
# row at all — which is why a HARD delete needs the same
# invalidation a soft revoke did: the row being gone changes
# nothing for a warm cache entry. So before
# `invalidate_auth_cache()`, this request answered 200 for up to
# five minutes after the revoke above — and those are precisely
# the five minutes that matter, because revoking is what a user
# does when a credential leaks.
#
# Step 4b warming the cache is what makes this pin real: on a cold
# cache the refusal comes from the row and the bug is invisible.
#
# Targeted eviction is impossible — the key is derived from the
# PLAINTEXT, which the server never stores, and revoke holds only
# a row id — so the fix drops the whole cache. The cost is one
# Argon2id for each live Basic client; the alternative was serving
# a revoked credential.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
[BasicAuth]
{{ap1_username}}: {{ap1_password}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# Step 6 — Revoke the same id a second time → still 200.
#
# `AppPasswordPgRepository::revoke` is a SOFT delete
# (`UPDATE ... SET active = FALSE`), and Postgres' rows_affected
# **This pin was FLIPPED on purpose, and it is the pin that
# predicted the change.** It used to assert 200, with the note:
# "a future migration to HARD delete would silently flip this to
# 404, breaking that retry logic". That migration is here.
#
# DELETE is now a hard delete, because `active = FALSE` became
# the user-facing enable/disable toggle and one column cannot
# mean both "the user paused this" and "this is gone" — the
# janitor could not tell them apart and would collect
# credentials someone deliberately kept.
#
# So the retry concern the original note raised is now real
# rather than hypothetical: a client that retries DELETE after a
# network blip sees 404 on the second attempt. That is correct —
# the credential IS gone — and the frontend handles it by
# re-fetching the list, which shows the row absent either way.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/{{ap1_id}}
Authorization: Bearer {{admin_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 7 — Revoke a well-formed but non-existent UUID → 404.
#
# The actual not-found path: service's `get_by_id` fails because
# no row matches `id = $1`, and the error bubbles to a 404. Uses
# the all-zeros UUID — guaranteed never to collide with a real
# row and reads unambiguously as "placeholder, not a real id".
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/00000000-0000-0000-0000-000000000000
Authorization: Bearer {{admin_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step 8 — Revoke with a non-UUID id → 400 (bad request).
#
# The handler's own `Uuid::parse_str` rejection path. Pre-
# Phase-3 this would have crashed through to a 500; the typed
# UUID parse keeps it a clean 400.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/not-a-uuid
Authorization: Bearer {{admin_token}}

HTTP 400


# ─────────────────────────────────────────────────────────────
# Step 8 — OCS client logout: `DELETE /ocs/v2.php/core/apppassword`.
#
# This is what a NextCloud client calls when you log out, and
# the ONLY lifecycle action a client can trigger. It had NO test
# anywhere, which is how two bugs lived in it:
#
#   1. it resolved only the NextCloud token format, so an
#      `oxicloud-`-prefixed secret normalised to prefix
#      `OXICLOUD`, matched no row, and nothing was deleted;
#   2. it reported success unconditionally — prefix-resolution
#      failure, no-match, and a swallowed error all returned
#      `ocs_ok(200)`.
#
# Together those meant a logout told the client its token was
# dead while the token kept working. The assertion that catches
# it is NOT the 200 below — the broken version returned 200 too.
# It is the 401 after it: the credential must actually stop
# working.
#
# `ap2` is an `oxicloud-` credential, which is precisely the
# format that silently failed.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
[BasicAuth]
{{admin_username}}: {{ap2_password}}

HTTP 200


DELETE {{base_url}}/ocs/v2.php/core/apppassword
OCS-APIRequest: true
[BasicAuth]
{{admin_username}}: {{ap2_password}}

HTTP 200


# The load-bearing half: the credential is GONE, not merely
# reported gone. Pre-fix this answered 200.
GET {{base_url}}/api/folders
[BasicAuth]
{{admin_username}}: {{ap2_password}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# Step 8b — The SAME delete under OCS v1.
#
#           Upstream serves this route under both versions, and so do
#           `cloud/user` and `cloud/users/{userid}` here — only
#           `apppassword` was v2-only. A version we answer with 404 is
#           one the client will not retry, and the credential then
#           outlives the account that was removed: the leftover an
#           operator finds months later and cannot explain.
#
#           Added after a disconnect left a credential alive. That
#           turned out to be the client never asking at all, not a
#           missing route — but a route that exists under one version
#           and not the other is a trap regardless, and the janitor's
#           idle expiry is the backstop for clients that never ask.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "label": "app-passwords hurl ocs v1" }

HTTP 200
[Captures]
ap_v1_password: jsonpath "$.password"


# It works before the delete, so the 401 below means something.
GET {{base_url}}/api/folders
[BasicAuth]
{{admin_username}}: {{ap_v1_password}}

HTTP 200


DELETE {{base_url}}/ocs/v1.php/core/apppassword
OCS-APIRequest: true
[BasicAuth]
{{admin_username}}: {{ap_v1_password}}

HTTP 200


# Gone, not merely reported gone — the same claim Step 8 makes for v2.
GET {{base_url}}/api/folders
[BasicAuth]
{{admin_username}}: {{ap_v1_password}}

HTTP 401


# And it is a hard delete, so the row is absent from the list
# rather than sitting there disabled.
#
# A Hurl JSONPath FILTER that matches nothing yields "no value"
# rather than an empty collection, so `[?(@.id==…)] count == 0`
# fails with "missing value to apply filter" — the one assertion
# shape that cannot express absence.
#
# Recursive descent instead: `$..id` returns a flat list that is
# genuinely EMPTY when there are no matches, so `not contains`
# evaluates correctly. Preferred over asserting the whole list is
# empty, because this stays true if a later step adds a credential
# — it names the row that must be gone rather than relying on
# nothing else existing.
GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$..id" not contains "{{ap2_id}}"


# ─────────────────────────────────────────────────────────────
# Teardown — nothing left to remove: ap1 was deleted in step 6
# and ap2 by the client logout above. Per
# `feedback_hurl_teardown_shared_db`, every row this file
# creates is accounted for.
#
# Asserting the list is empty IS the teardown check: a row that
# escaped would show up here rather than breaking a later file
# with a confusing count.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.app_passwords" count == 0
