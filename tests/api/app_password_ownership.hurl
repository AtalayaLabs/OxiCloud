# ─────────────────────────────────────────────────────────────
# OxiCloud — App-password ownership: a user owns their own
#            credentials and cannot touch anyone else's.
#
# `app_passwords.hurl` covers shape and lifecycle, but runs
# ENTIRELY as admin — so before this file there was no coverage
# at all that the five mutating endpoints are scoped to the
# owner. Every one of them takes an id straight from the path.
#
# Covered per endpoint, for the owner and then for a stranger:
#   create · PATCH enabled (both directions) · PATCH scopes ·
#   PATCH expires_at (set and clear) · rotate · DELETE
#
# A stranger must get **404, not 403.** 403 for "exists but is
# not yours" versus 404 for "does not exist" tells a caller
# which UUIDs are real — the enumeration leak AGENTS.md forbids.
# The real reason goes to the audit log as
# `app_password.access_rejected` / `reason = "not_owner"`.
#
# TWO LOGINS IN ONE FILE, so every request carries an explicit
# `Authorization: Bearer`. A login sets a cookie, so a request
# that forgot its header would be authenticated as whoever
# logged in LAST — which would make a refusal pin pass for the
# wrong reason, or an owner pin pass as the wrong user.
# ─────────────────────────────────────────────────────────────


# ─────────────────────────────────────────────────────────────
# 1 — Admin login, used only to create and remove the fixture.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 2 — Two fixture users. The "owner" acts on their own
#     credential; the "stranger" attacks it.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "ap-owner",
  "password": "ApOwnerFixture1!",
  "email":    "ap-owner@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
owner_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "ap-stranger",
  "password": "ApStrangerFixture1!",
  "email":    "ap-stranger@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
stranger_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ap-owner", "password": "ApOwnerFixture1!" }

HTTP 200
[Captures]
owner_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ap-stranger", "password": "ApStrangerFixture1!" }

HTTP 200
[Captures]
stranger_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 3 — The owner creates a credential. Pin `origin` and `status`
#     at the source: a REST create is `user`, never `nextcloud`
#     (which is what Login Flow v2 writes), and a fresh
#     credential is `active` rather than reported by a derived
#     boolean that used to call an expired-but-enabled one
#     "revoked".
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "label": "owner device" }

HTTP 200
[Captures]
ap_id:     jsonpath "$.id"
ap_secret: jsonpath "$.password"
[Asserts]
jsonpath "$.scopes" == "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro"


# ─────────────────────────────────────────────────────────────
# 4 — It works, which also WARMS the Basic-auth cache.
#
#     Load-bearing for every refusal below: the cache holds a
#     verified identity for its TTL, so a disable or a rotate
#     that forgot to invalidate would still pass a cold-cache
#     test. Use the credential first and the pins mean
#     something.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# 5 — A stranger cannot see it in their own list.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{stranger_token}}

HTTP 200
[Asserts]
jsonpath "$.app_passwords" count == 0


# ─────────────────────────────────────────────────────────────
# 6 — STRANGER: every mutating endpoint answers 404.
#
#     404 rather than 403 is the assertion, not an accident of
#     phrasing: see the header. A 403 here would confirm the id
#     exists.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{stranger_token}}
Content-Type: application/json
{ "enabled": false }

HTTP 404


PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{stranger_token}}
Content-Type: application/json
{ "scopes": "oxicloud:files:ro" }

HTTP 404


PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{stranger_token}}
Content-Type: application/json
{ "expires_at": "2030-01-01T00:00:00Z" }

HTTP 404


POST {{base_url}}/api/auth/app-passwords/{{ap_id}}/rotate
Authorization: Bearer {{stranger_token}}

HTTP 404


DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{stranger_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# 7 — CONTROL: after five refusals, the credential is UNCHANGED
#     and still works.
#
#     This is the pin that makes the five above worth having. A
#     handler that answered 404 and then applied the change
#     anyway would satisfy every refusal assertion — the status
#     code alone cannot tell "refused" from "refused loudly
#     while doing it". Asserting the credential still
#     authenticates, and its scopes were not narrowed, is what
#     proves nothing leaked through.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 200


GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.app_passwords" count == 1
jsonpath "$.app_passwords[0].status" == "active"
jsonpath "$.app_passwords[0].origin" == "user"
jsonpath "$.app_passwords[0].expires_at" == null
jsonpath "$.app_passwords[0].scopes" == "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro"


# ─────────────────────────────────────────────────────────────
# 8 — OWNER: disable. The credential stops authenticating
#     IMMEDIATELY, not within the cache TTL — which is only
#     meaningful because step 4 warmed it.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "enabled": false }

HTTP 200
[Asserts]
jsonpath "$.status" == "disabled"


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# 9 — OWNER: re-enable. The SAME secret works again, which is
#     the whole difference between disable and delete: pausing
#     a client does not force a re-pair.
#
#     It is also why disable is not a leak response — anyone
#     holding the old secret regains access here. Rotate and
#     delete are the leak responses.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "enabled": true }

HTTP 200
[Asserts]
jsonpath "$.status" == "active"


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# 10 — OWNER: narrow the scopes, and see the narrowing BITE on
#      the next request rather than within the TTL.
#
#      The cache carries the scope set. Its old justification
#      was that nothing could edit the column; this endpoint
#      makes that false, so the invalidation in
#      `update_scopes` is the only thing keeping it honest.
#      Without it this write would pass and the write-refusal
#      below would not.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "scopes": "oxicloud:files:ro" }

HTTP 200
[Asserts]
jsonpath "$.scopes" == "oxicloud:files:ro"


# Reading still works at `files:ro` …
GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 200


# … and writing is refused, by SCOPE rather than by permission:
# the owner may create folders, so a 403 here can only come
# from the credential's narrowed scope.
#
# No body, deliberately — the scope gate runs in middleware and
# refuses before the handler would parse one, which is also why
# `[BasicAuth]` is the last section here: Hurl needs headers
# before sections, so a `Content-Type` after it parses as a new
# request line.
#
# `credential_scopes.hurl` pins the same shape for a credential
# MINTED at `files:ro`. This one is minted wide and narrowed by
# PATCH, so what it actually pins is that the edit took effect
# on the next request instead of after the cache TTL.
POST {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 403


# ─────────────────────────────────────────────────────────────
# 11 — OWNER: the ceiling still applies to an EDIT, exactly as
#      at mint. Asking for `security` — the area that guards
#      these very endpoints — must come back narrowed, not
#      granted. Otherwise a credential could edit its way up to
#      minting more credentials.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "scopes": "oxicloud:security:rw,oxicloud:files:rw" }

HTTP 200
[Asserts]
jsonpath "$.scopes" == "oxicloud:files:rw"


# ─────────────────────────────────────────────────────────────
# 12 — OWNER: set an explicit deadline, then clear it.
#
#      `expires_at` is a double option on the wire: omitting
#      the field leaves the deadline alone, while sending
#      `null` removes it. One level could not tell those apart,
#      and "leave it" is the common case — so the clear is
#      pinned separately from the set.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "expires_at": "2030-06-01T12:00:00Z" }

HTTP 200
[Asserts]
jsonpath "$.expires_at" startsWith "2030-06-01T12:00:00"


# A PATCH that OMITS `expires_at` must not disturb it. This is
# the half a single `Option` would have got wrong.
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "enabled": true }

HTTP 200
[Asserts]
jsonpath "$.expires_at" startsWith "2030-06-01T12:00:00"


# Explicit `null` clears it.
PATCH {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "expires_at": null }

HTTP 200
[Asserts]
jsonpath "$.expires_at" == null


# ─────────────────────────────────────────────────────────────
# 13 — OWNER: rotate. The new secret works and the OLD one is
#      refused immediately — a rotate is the response to a leak
#      and cannot leave a window where the compromised secret
#      still authenticates.
#
#      The id, label and scopes survive, which is the point of
#      rotating rather than delete-plus-create.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords/{{ap_id}}/rotate
Authorization: Bearer {{owner_token}}

HTTP 200
[Captures]
ap_secret2: jsonpath "$.password"
[Asserts]
jsonpath "$.id" == "{{ap_id}}"
jsonpath "$.label" == "owner device"
jsonpath "$.scopes" == "oxicloud:files:rw"


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret2}}

HTTP 200


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret}}

HTTP 401


# ─────────────────────────────────────────────────────────────
# 14 — OWNER: delete. A HARD delete now, so the second call is
#      404 where the old soft revoke answered 200 forever.
#      `active = FALSE` means "the user paused this" and nothing
#      else.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.status" == "deleted"


DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{owner_token}}

HTTP 404


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{ap_secret2}}

HTTP 401


GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.app_passwords" count == 0


# ─────────────────────────────────────────────────────────────
# 15 — A PASSWORD CHANGE disables the user's app passwords.
#
#      They were surviving a password change entirely, so someone
#      changing their password because it leaked kept every
#      credential working — including any an attacker had minted
#      with the stolen password. `revoke_all_for_user` existed
#      for this and had ZERO callers.
#
#      Disable, not delete: label, scopes, expiry and device
#      history survive, so the user re-enables what they
#      recognise rather than re-creating and re-scoping each
#      client. The merged list showing device and prefix per row
#      is what makes that audit possible.
#
#      The credential is USED first, so the 401 below proves the
#      cache was invalidated rather than the row merely being
#      read fresh.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "label": "survives a password change?" }

HTTP 200
[Captures]
pw_change_secret: jsonpath "$.password"
pw_change_id:     jsonpath "$.id"


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{pw_change_secret}}

HTTP 200


PUT {{base_url}}/api/auth/change-password
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{
  "current_password": "ApOwnerFixture1!",
  "new_password": "ApOwnerFixture2!"
}

HTTP 200


# The credential no longer authenticates, immediately.
GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{pw_change_secret}}

HTTP 401


# And it is DISABLED rather than gone, with its scopes intact —
# a delete would have left the user nothing to re-enable.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ap-owner", "password": "ApOwnerFixture2!" }

HTTP 200
[Captures]
owner_token2: jsonpath "$.access_token"


GET {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token2}}

HTTP 200
[Asserts]
# Indexed, not filtered: this is the only credential the user holds
# at this point (step 14 deleted the other), and a Hurl JSONPath
# filter yields no value when it matches nothing — which would turn
# "the row vanished" into a filter error rather than a clear
# assertion failure.
jsonpath "$.app_passwords" count == 1
jsonpath "$.app_passwords[0].id" == "{{pw_change_id}}"
jsonpath "$.app_passwords[0].status" == "disabled"
jsonpath "$.app_passwords[0].scopes" == "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro"


# Re-enabling restores the SAME secret, which is the point of
# disable over delete — and also why this is containment rather
# than a guarantee: a credential that itself leaked needs rotate
# or delete, not re-enable.
PATCH {{base_url}}/api/auth/app-passwords/{{pw_change_id}}
Authorization: Bearer {{owner_token2}}
Content-Type: application/json
{ "enabled": true }

HTTP 200


GET {{base_url}}/api/folders
[BasicAuth]
ap-owner: {{pw_change_secret}}

HTTP 200


DELETE {{base_url}}/api/auth/app-passwords/{{pw_change_id}}
Authorization: Bearer {{owner_token2}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# 16 — Teardown. `run.sh` drops the DB between invocations, but
#      a leaked fixture makes step 2 fail on a hand-run repeat
#      instead of silently reusing a stale account.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{owner_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{stranger_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
