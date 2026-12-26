# =============================================================
# OxiCloud — created_ip vs last_seen_ip
#
#     created_at    created_ip    where the session was made
#     last_seen_at  last_seen_ip  where it is being used
#
# **The mismatch is the signal**: a session authorised from one
# address and now used from another is the shape of a stolen
# refresh token, and neither field shows that alone. Both are
# `{ ip, country? }` objects, so the asserts reach through `.ip`.
#
# Also the end-to-end cover for IP→country. `run.sh` points the
# server at `tests/fixtures/geoip-country-test.mmdb`, which holds
# 198.51.100.0/24 as FR and deliberately OMITS 203.0.113.0/24 —
# so the two addresses below pin both branches of the enrichment
# pass. Documentation ranges, so no vendor publishes them and the
# expected country cannot drift with a monthly release.
#
# Depends on `OXICLOUD_TRUST_PROXY_CIDR=0.0.0.0/0` in
# `tests/common/server.env` — without it every request looks like
# the loopback peer and this file can assert nothing.
#
# Not covered: that a refresh INHERITS `created_ip` rather than
# re-capturing it. The rotation happens inside one request, so no
# black-box test can tell the two apart; the `refresh_token` unit
# tests assert it where it is decided.
# =============================================================


# ─────────────────────────────────────────────────────────────
# 0 — Admin, for fixture setup and for reading the session list.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 1 — Fixture user, so the assertions below can filter the
#     session list to exactly one row rather than guessing which
#     of the admin's sessions is theirs.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "ip-columns-probe",
  "password": "IpColumnsPass1!",
  "email":    "ip-columns-probe@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
fixture_id: jsonpath "$.user.id"


# ─────────────────────────────────────────────────────────────
# 2 — Log in FROM 198.51.100.7 (RFC 5737 documentation range, so
#     it can never collide with a real address in a CI log).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
X-Forwarded-For: 198.51.100.7
Content-Type: application/json
{ "username": "ip-columns-probe", "password": "IpColumnsPass1!" }

HTTP 200
[Captures]
fixture_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 3 — created_ip is the login address.
#
# Also asserts last_seen_ip is still null: the session has made
# no request of its own yet, and NULL says that honestly rather
# than being backfilled from created_ip. A backfill would erase
# the mismatch signal on exactly the sessions where it matters.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/admin/sessions?user_id={{fixture_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.sessions" count == 1
jsonpath "$.sessions[0].created_ip.ip" == "198.51.100.7"
# ABSENT, not null. The field is omitted when there is no observation,
# which is what lets the spec declare it as `IpGeoLocDto` directly instead
# of a `oneOf` union with null — a union OpenAPI 3.1 reads correctly and a
# diff tool can only call `any`, telling a consumer nothing about the shape.
jsonpath "$.sessions[0].last_seen_ip" not exists
# The RESOLVED branch, end to end: the fixture maps
# 198.51.100.0/24 to FR, so this proves the whole path — proxy
# header, login stamp, lookup, enrichment pass, wire.
jsonpath "$.sessions[0].created_ip.country" == "FR"


# ─────────────────────────────────────────────────────────────
# 4 — Use the session FROM a different address.
#
# One ordinary authenticated call. The address is observed by
# the per-request stamp, which is an in-memory DashMap upsert —
# no SQL here, which is the point of the design.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{fixture_token}}
X-Forwarded-For: 203.0.113.9

HTTP 200


# ─────────────────────────────────────────────────────────────
# 5 — last_seen_ip becomes the USED-from address, and created_ip
#     does NOT move.
#
# Retries because the write is batched: `LastSeenTracker` flushes
# every `FLUSH_INTERVAL` (30 s) for every session stamped in the
# window, in one UNNEST'd UPDATE. Polling rather than sleeping
# means this passes as soon as the flush lands instead of always
# paying the worst case — and 40 s of budget covers a 30 s
# interval plus scheduling slack.
#
# The second assertion is the load-bearing one. If `created_ip`
# ever tracked the latest request instead of the session's
# origin, both columns would show 203.0.113.9, the mismatch would
# always be empty, and the signal this pair exists for would be
# silently dead while every other test still passed.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/admin/sessions?user_id={{fixture_id}}
Authorization: Bearer {{admin_token}}
[Options]
retry: 40
retry-interval: 1000ms

HTTP 200
[Asserts]
jsonpath "$.sessions" count == 1
jsonpath "$.sessions[0].last_seen_ip.ip" == "203.0.113.9"
jsonpath "$.sessions[0].created_ip.ip" == "198.51.100.7"
# Both enrichment branches, from the two addresses already here:
# 198.51.100.0/24 is in the fixture, 203.0.113.0/24 is left out of
# it on purpose. So a country resolves on one field and is ABSENT
# on the other — absent, not null and not "", which only the wire
# can show since the UI renders the address either way.
jsonpath "$.sessions[0].created_ip.country" == "FR"
jsonpath "$.sessions[0].last_seen_ip.country" not exists


# ─────────────────────────────────────────────────────────────
# 5b — the same observation, rolled up onto the USER.
#
# `auth.users.last_seen_at` / `last_seen_ip` feed the admin users
# list's "last connection" column. The same flush writes them, but
# in a second statement after the one for the session columns, so
# the user can still lag behind what the previous request saw.
# Hence the retry.
#
# Why a column at all rather than max() over the user's sessions:
# `delete_expired_sessions` REMOVES expired rows, so a derived
# value would blank out exactly for the users who have been away
# longest.
#
# **The ADDRESS is asserted by pattern, not by value, and that is
# not laziness.** The rollup only moves a user's row when the new
# observation is more than five minutes newer — a cap on write
# amplification, since otherwise every active user's row is
# rewritten every 30 s. A consequence is that WHICH of this
# scenario's two addresses lands here depends on whether both
# stamps fell in one flush window or two, which is timing, not
# behaviour. Pinning one of them would buy a flaky test. What is
# deterministic — and what a regression would actually break — is
# that the rollup ran at all and that the field is an OBJECT.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/admin/users/{{fixture_id}}
Authorization: Bearer {{admin_token}}
[Options]
retry: 40
retry-interval: 1000ms

HTTP 200
[Asserts]
jsonpath "$.last_seen_at" exists
jsonpath "$.last_seen_ip.ip" matches "^(198[.]51[.]100[.]7|203[.]0[.]113[.]9)$"


# ─────────────────────────────────────────────────────────────
# 6 — Teardown.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{fixture_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
