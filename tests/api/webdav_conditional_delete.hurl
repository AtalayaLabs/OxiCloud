# =============================================================
# OxiCloud — conditional DELETE (RFC 7232 §3.1 / §3.2)
# =============================================================
# Regression pin: DELETE ignored `If-Match` / `If-None-Match` on both
# WebDAV surfaces. A client holding a stale ETag (it last saw v1, another
# writer has since stored v2) deleted v2 anyway — a lost update, i.e.
# silent data loss. PUT and PATCH already honoured the headers; DELETE
# never read them. Both handlers now call the shared
# `webdav_handler::delete_preconditions_fail`, which parses the headers
# with the CalDAV/CardDAV `DavPreconditions` (dav_preconditions.hurl).
#
# Coverage, on /webdav and on /remote.php/dav/files:
#   1. Stale If-Match on a file → 412, and the newer content survives.
#   2. If-None-Match: * on an existing file → 412; a list split over
#      two header lines is read whole.
#   3. Current If-Match → 204, the file is gone.
#   4. If-Match on a MISSING resource → 404, not 412: RFC 7232 §5 says
#      preconditions are ignored when the unconditional response would
#      not be 2xx. The first draft of this fix returned 412 here.
#   5. Stale If-Match on a folder → 412, the folder survives;
#      If-Match: * then deletes it.
#
# Self-contained: own paths, own app password, all removed by the
# scenario itself.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Setup — JWT for /webdav, an app password for /remote.php.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{token}}
Content-Type: application/json
{ "label": "webdav_conditional_delete" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"
ap_id:       jsonpath "$.id"


# =============================================================
# /webdav
# =============================================================

# v1, then v2 by "another writer": the v1 ETag is now stale.
PUT {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
`version-1`

HTTP 201
[Captures]
dav_etag_v1: header "ETag"


PUT {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
`version-2`

HTTP 204
[Captures]
dav_etag_v2: header "ETag"
[Asserts]
variable "dav_etag_v2" != "{{dav_etag_v1}}"


# 1. Stale If-Match → 412, v2 survives.
DELETE {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
If-Match: {{dav_etag_v1}}

HTTP 412


GET {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body == "version-2"


# 2. If-None-Match: * on an existing file → 412.
DELETE {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
If-None-Match: *

HTTP 412


# 2b. If-None-Match split over two header lines, the second naming the
#     current ETag → 412. The first draft read only the first line
#     (`headers.get`), saw no match, and deleted v2. Both surfaces share
#     the helper, so /webdav alone pins it.
DELETE {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
If-None-Match: "not-the-current-etag"
If-None-Match: {{dav_etag_v2}}

HTTP 412


# 3. Current If-Match → 204, gone.
DELETE {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
If-Match: {{dav_etag_v2}}

HTTP 204


GET {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}

HTTP 404


# 4. If-Match on a missing resource → 404 (preconditions ignored).
DELETE {{base_url}}/webdav/cond-delete-probe.txt
Authorization: Bearer {{token}}
If-Match: *

HTTP 404


# 5. Folder: stale If-Match → 412 and the folder survives; * deletes it.
MKCOL {{base_url}}/webdav/cond-delete-folder
Authorization: Bearer {{token}}

HTTP 201


DELETE {{base_url}}/webdav/cond-delete-folder
Authorization: Bearer {{token}}
If-Match: "stale-folder-etag"

HTTP 412


PROPFIND {{base_url}}/webdav/cond-delete-folder
Authorization: Bearer {{token}}
Depth: 0

HTTP 207


DELETE {{base_url}}/webdav/cond-delete-folder
Authorization: Bearer {{token}}
If-Match: *

HTTP 204


# =============================================================
# /remote.php/dav/files — the NextCloud desktop/mobile door
# =============================================================

PUT {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-version-1`

HTTP 201
[Captures]
nc_etag_v1: header "ETag"


PUT {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
`nc-version-2`

HTTP 204
[Captures]
nc_etag_v2: header "ETag"


# 1. Stale If-Match → 412, v2 survives.
DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
If-Match: {{nc_etag_v1}}
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 412


GET {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "nc-version-2"


# 2. If-None-Match: * on an existing file → 412.
DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
If-None-Match: *
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 412


# 3. Current If-Match → 204.
DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
If-Match: {{nc_etag_v2}}
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


# 4. If-Match on a missing resource → 404.
DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc.txt
If-Match: *
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 404


# 5. Folder: stale If-Match → 412; * deletes it.
MKCOL {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc-folder
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc-folder
If-Match: "stale-folder-etag"
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 412


DELETE {{base_url}}/remote.php/dav/files/{{username}}/cond-delete-nc-folder
If-Match: *
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Teardown
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{token}}

HTTP 200
