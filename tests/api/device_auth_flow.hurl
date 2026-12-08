# =============================================================
# OxiCloud — Device-authorization grant (RFC 8628) end-to-end
# =============================================================
# The device-auth endpoints had ZERO Hurl coverage before Phase 4
# because the Rust handlers lacked `#[utoipa::path]` annotations
# and therefore no generated SDK existed — the FE wrapper was the
# only consumer, and even that only exercised the two verify paths.
#
# This file closes the gap by driving two chains that together cover
# all 6 handlers:
#
#   Chain A — client picks up the tokens (the happy path):
#       authorize → poll(pending) → verify(info) → verify(approve) → poll(success)
#
#   Chain B — admin manages the list / revokes (device code is never
#   polled, so the row stays in the DB for list/revoke to see — a
#   successful poll deletes the row, by design, to avoid lingering
#   plaintext tokens in storage):
#       authorize → verify(approve) → list_devices → revoke → revoke(404)
#
# The two chains use separate device codes so chain A's `delete after
# poll` doesn't leave chain B with nothing to list.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Setup — owner login (acts as the human approving the device).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
owner_token: jsonpath "$.access_token"


# ═════════════════════════════════════════════════════════════
# CHAIN A — full authorize → approve → poll(success) handshake.
#            The successful poll DELETES the row from the DB, so
#            this chain cannot be followed by list_devices on the
#            same device_code.
# ═════════════════════════════════════════════════════════════


# ─────────────────────────────────────────────────────────────
# A1 — Client initiates the device flow (public, no auth needed).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/authorize
Content-Type: application/json
{
  "client_name": "hurl-device-flow-A",
  "scope":       "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw"
}

HTTP 200
[Captures]
device_code_a: jsonpath "$.device_code"
user_code_a: jsonpath "$.user_code"
[Asserts]
jsonpath "$.verification_uri" exists
jsonpath "$.expires_in" > 0
jsonpath "$.interval" > 0


# ─────────────────────────────────────────────────────────────
# A2 — Client polls /token before approval → RFC 8628
#      `authorization_pending`, HTTP 400 with the error code in
#      the JSON body.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/token
Content-Type: application/json
{
  "device_code": "{{device_code_a}}",
  "grant_type":  "urn:ietf:params:oauth:grant-type:device_code"
}

HTTP 400
[Asserts]
jsonpath "$.error" == "authorization_pending"


# ─────────────────────────────────────────────────────────────
# A3 — Human opens /verify?code=... — the FE's lookup endpoint.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/device/verify?code={{user_code_a}}
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.valid" == true
jsonpath "$.client_name" == "hurl-device-flow-A"
jsonpath "$.scopes" exists


# ─────────────────────────────────────────────────────────────
# A4 — Human approves. The typed response echoes `"approved"`.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/verify
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "user_code": "{{user_code_a}}", "action": "approve" }

HTTP 200
[Asserts]
jsonpath "$.status" == "approved"


# ─────────────────────────────────────────────────────────────
# A5 — Client re-polls → tokens issued. The service DELETES the
#      device-code row as part of this response (prevents
#      plaintext tokens lingering in auth.device_codes), so this
#      is the last operation chain A can run against this code.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/token
Content-Type: application/json
{
  "device_code": "{{device_code_a}}",
  "grant_type":  "urn:ietf:params:oauth:grant-type:device_code"
}

HTTP 200
[Asserts]
jsonpath "$.access_token" exists
jsonpath "$.refresh_token" exists
jsonpath "$.token_type" exists
jsonpath "$.expires_in" > 0
# The AREA vocabulary, and the value is the EFFECTIVE set rather than
# an echo of the request: the device-flow ceiling is intersected at
# mint, so a request for more than it allows comes back narrowed.
# RFC 6749 §5.1 requires the response to say so when it differs from
# what was asked. This read `webdav,caldav,carddav` before the rename.
jsonpath "$.scope" == "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw"


# ─────────────────────────────────────────────────────────────
# A6 — COMPATIBILITY: the pre-area vocabulary still authorizes.
#
# A device-flow client is the genuinely third-party caller on this
# axis — it sends whatever scope string it was coded with, and a
# client written against the pre-area API sends `webdav`. It is
# aliased to `files:rw` rather than refused, and the consent screen
# shows the AREA it resolved to, so the human approves what will
# actually be granted rather than the word the client happened to
# send.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/authorize
Content-Type: application/json
{
  "client_name": "hurl-device-flow-legacy",
  "scope":       "webdav,caldav"
}

HTTP 200
[Captures]
legacy_user_code: jsonpath "$.user_code"


GET {{base_url}}/api/auth/device/verify?code={{legacy_user_code}}

HTTP 200
[Asserts]
jsonpath "$.scopes" == "oxicloud:files:rw,oxicloud:calendar:rw"


# ═════════════════════════════════════════════════════════════
# CHAIN B — fresh device code, approved but never polled, so the
#            row stays in the DB for list/revoke to see.
# ═════════════════════════════════════════════════════════════


# ─────────────────────────────────────────────────────────────
# B1 — Second authorize, giving us a device code with a
#      recognisable client_name we can filter on in list_devices.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/authorize
Content-Type: application/json
{
  "client_name": "hurl-device-flow-B",
  "scope":       "oxicloud:files:rw"
}

HTTP 200
[Captures]
user_code_b: jsonpath "$.user_code"


# ─────────────────────────────────────────────────────────────
# B2 — Human approves. list_user_devices filters by `user_id`
#      which is only set on approve, so without this step the
#      next request would see an empty list.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/device/verify
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "user_code": "{{user_code_b}}", "action": "approve" }

HTTP 200
[Asserts]
jsonpath "$.status" == "approved"


# ─────────────────────────────────────────────────────────────
# B3 — Owner lists their CONNECTED devices.
#
#      This endpoint used to read `auth.device_codes`, which
#      `poll()` deletes once the tokens are collected — so it
#      listed authorizations nobody had picked up and omitted
#      every device that had actually connected. It now reads
#      `auth.sessions WHERE origin = 'device'`, and the id it
#      returns is a SESSION id, which is what B4 revokes.
#
#      `client_name` survives the change because `approve()`
#      stamps it into `user_agent` as `device:{name}`; the
#      filter below is the same one that worked before, which is
#      how this capture still resolves.
#
#      The three new fields are asserted because they are the
#      point of the rewrite — the old shape could not answer "is
#      this device still talking to me, and from where":
#        * last_seen_at — genuine liveness, per request
#        * created_ip   — where the human approved it
#        * is_bound     — device sessions are unbound by design
#          (no WebCrypto on a CLI or TV), so `true` would be a
#          surprise worth seeing
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/device/devices
Authorization: Bearer {{owner_token}}

HTTP 200
[Captures]
device_id_b: jsonpath "$[?(@.client_name=='hurl-device-flow-B')].id"
[Asserts]
jsonpath "$[?(@.client_name=='hurl-device-flow-B')].status" == "active"
jsonpath "$[?(@.client_name=='hurl-device-flow-B')].last_seen_at" exists
# `{ ip, country? }`, like every other surface that carries an address.
# This endpoint answers `DeviceInfoDto`, which was the LAST field left as a
# bare string — the same concept with two wire shapes, so a client had to
# know which door it came through. The first attempt at this assertion
# failed for exactly that reason (dc3af72a7 reverted it); it stands now
# because the shape was unified rather than because the pin was weakened.
jsonpath "$[?(@.client_name=='hurl-device-flow-B')].created_ip.ip" exists
jsonpath "$[?(@.client_name=='hurl-device-flow-B')].is_bound" == false
# Chain A collected its tokens, so its `device_codes` row is gone
# — and it is STILL listed, because its session is not. That row's
# absence from the old implementation is the defect this closes.
jsonpath "$[?(@.client_name=='hurl-device-flow-A')].id" exists


# ─────────────────────────────────────────────────────────────
# B4 — Owner revokes the device, which now revokes its SESSION
#      rather than deleting a `device_codes` row. The old path
#      could only cancel an authorization the device had not
#      collected yet — the one case where there is nothing to
#      revoke. Per-session revocation means the access token the
#      device already holds is refused on its next request.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/device/devices/{{device_id_b}}
Authorization: Bearer {{owner_token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# B5 — Idempotency check: a second revoke of the same id finds
#      nothing. A revoked session is no longer a CONNECTED
#      device, so it drops out of the ownership list and the
#      service maps "not found for this user" to 404 — the
#      behaviour sync clients rely on when retrying a revoke
#      after a flaky connection.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/device/devices/{{device_id_b}}
Authorization: Bearer {{owner_token}}

HTTP 404
