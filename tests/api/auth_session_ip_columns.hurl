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
jsonpath "$.sessions[0].last_seen_ip" == null
# Feature-OFF shape: no database is configured here, so the
# enrichment pass must leave `country` ABSENT — not null, not "".
# The UI renders the address either way, so only the wire shows it.
jsonpath "$.sessions[0].created_ip.country" not exists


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


# ─────────────────────────────────────────────────────────────
# 6 — Teardown.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{fixture_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
