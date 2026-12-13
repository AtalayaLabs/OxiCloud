# =============================================================
# OxiCloud — conditional PUT header parsing (RFC 7232 / RFC 9110 §5.3)
# =============================================================
# Regression pin: both WebDAV PUT handlers read If-Match and
# If-None-Match with `headers().get(..).to_str().ok()`, which
#   * saw only the FIRST header line, although a list header may be
#     split over several (RFC 9110 §5.3), and
#   * turned a value that is not visible ASCII into "no header", so
#     the PUT went through as an unconditional overwrite. With the
#     atomic If-Match CAS (#920 / #940) that also skipped the CAS.
# Both now parse through `DavPreconditions` (dav_preconditions.rs),
# shared with DELETE and the CalDAV / CardDAV writes.
#
# The concurrent-writer race itself is pinned by
# tests/webdav/test_if_match_atomic_put.sh.
#
# Self-contained: own paths, own app password, all removed by the
# scenario itself.
# =============================================================


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{token}}
Content-Type: application/json
{ "label": "webdav_put_preconditions" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"
ap_id:       jsonpath "$.id"


# =============================================================
# /webdav
# =============================================================

PUT {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
`version-1`

HTTP *
[Captures]
dav_etag_v1: header "ETag"


# If-Match split over two lines, the second naming the current ETag:
# the precondition holds → 204. Reading only the first line gave 412.
PUT {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
If-Match: "not-the-current-etag"
If-Match: {{dav_etag_v1}}
`version-2`

HTTP 204
[Captures]
dav_etag_v2: header "ETag"


# If-None-Match split the same way, second line current → 412.
# Reading only the first line overwrote the file.
PUT {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
If-None-Match: "not-the-current-etag"
If-None-Match: {{dav_etag_v2}}
`overwritten-by-if-none-match`

HTTP 412


# A non-ASCII If-Match can never match an ETag → 412.
# Treated as absent, it overwrote the file unconditionally.
PUT {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
If-Match: "café"
`overwritten-by-non-ascii`

HTTP 412


GET {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body == "version-2"


DELETE {{base_url}}/webdav/put-precond-probe.txt
Authorization: Bearer {{token}}

HTTP 204


# =============================================================
# /remote.php/dav/files — separate handler, same parsing
# =============================================================

PUT {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-version-1`

HTTP *
[Captures]
nc_etag_v1: header "ETag"


PUT {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
Content-Type: text/plain
If-Match: "not-the-current-etag"
If-Match: {{nc_etag_v1}}
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-version-2`

HTTP 204
[Captures]
nc_etag_v2: header "ETag"


PUT {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
Content-Type: text/plain
If-None-Match: "not-the-current-etag"
If-None-Match: {{nc_etag_v2}}
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-overwritten-by-if-none-match`

HTTP 412


PUT {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
Content-Type: text/plain
If-Match: "café"
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-overwritten-by-non-ascii`

HTTP 412


GET {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "nc-version-2"


DELETE {{base_url}}/remote.php/dav/files/{{username}}/put-precond-nc.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Teardown
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{token}}

HTTP 200
