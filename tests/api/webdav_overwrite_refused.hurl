# =============================================================
# OxiCloud — a refused MOVE/COPY must leave the destination alone (#1015)
# =============================================================
# `Overwrite: T` deleted the destination before the move or copy was
# authorised, so a 4xx/507 answer still cost the destination. Every pin
# reads the destination's bytes back after the refusal; the status alone
# was right before the fix too. Each pin has its own destination.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "ow_owner", "password": "OwOwnerPwd1!", "email": "ow_owner@example.com", "role": "user" }

HTTP 201

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ow_owner", "password": "OwOwnerPwd1!" }

HTTP 200
[Captures]
owner_token:   jsonpath "$.access_token"
owner_user_id: jsonpath "$.user.full.user.id"

GET {{base_url}}/api/drives
Authorization: Bearer {{owner_token}}

HTTP 200
[Captures]
personal_drive_id: jsonpath "$[0].id"
[Asserts]
jsonpath "$[0].kind" == "personal"

# 20-byte cap: the quota pin below needs a copy that does not fit.
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "ow-shared",
  "owner": { "type": "user", "id": "{{owner_user_id}}" },
  "quota_bytes": 20
}

HTTP 201
[Captures]
shared_drive_id: jsonpath "$.id"

PUT {{base_url}}/webdav/ow-src.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`new`

HTTP 201

PUT {{base_url}}/webdav/ow-big.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`more than twenty bytes of content`

HTTP 201

MKCOL {{base_url}}/webdav/ow-dir/
Authorization: Bearer {{owner_token}}

HTTP 201

PUT {{base_url}}/webdav/ow-dir/in.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`new`

HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/
Authorization: Bearer {{owner_token}}

HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/in.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-copy.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

# ── Refused up front: drive policy (file, then folder)
PATCH {{base_url}}/api/drives/{{personal_drive_id}}/policies
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "forbid_cross_drive_move": true }

HTTP 200

MOVE {{base_url}}/webdav/ow-src.txt
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Overwrite: T

HTTP 405

GET {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "old"

GET {{base_url}}/webdav/ow-src.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "new"

MOVE {{base_url}}/webdav/ow-dir/
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/
Overwrite: T

HTTP 405

GET {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/in.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "old"

# ── Refused up front: COPY over the drive quota
COPY {{base_url}}/webdav/ow-big.txt
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-copy.txt
Overwrite: T

HTTP 507

GET {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-copy.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "old"

# ── Refused late: the checks pass, the move itself conflicts
# The move lands under the source's own name first; `b/x` is in the way.
# The destination was already hidden by then and has to come back.
MKCOL {{base_url}}/webdav/a/
Authorization: Bearer {{owner_token}}

HTTP 201

MKCOL {{base_url}}/webdav/b/
Authorization: Bearer {{owner_token}}

HTTP 201

PUT {{base_url}}/webdav/a/x.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`new`

HTTP 201

PUT {{base_url}}/webdav/b/x.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`other`

HTTP 201

PUT {{base_url}}/webdav/b/y.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

MOVE {{base_url}}/webdav/a/x.txt
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/b/y.txt
Overwrite: T

HTTP 409

GET {{base_url}}/webdav/b/y.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "old"

MKCOL {{base_url}}/webdav/a/d/
Authorization: Bearer {{owner_token}}

HTTP 201

MKCOL {{base_url}}/webdav/b/d/
Authorization: Bearer {{owner_token}}

HTTP 201

MKCOL {{base_url}}/webdav/b/e/
Authorization: Bearer {{owner_token}}

HTTP 201

MKCOL {{base_url}}/webdav/b/e/deep/
Authorization: Bearer {{owner_token}}

HTTP 201

PUT {{base_url}}/webdav/b/e/deep/in.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

MOVE {{base_url}}/webdav/a/d/
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/b/e/
Overwrite: T

HTTP 409

GET {{base_url}}/webdav/b/e/deep/in.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "old"

# ── Same on the NextCloud door
PUT {{base_url}}/webdav/b/nc-y.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

MKCOL {{base_url}}/webdav/b/nc-e/
Authorization: Bearer {{owner_token}}

HTTP 201

MKCOL {{base_url}}/webdav/b/nc-e/deep/
Authorization: Bearer {{owner_token}}

HTTP 201

PUT {{base_url}}/webdav/b/nc-e/deep/in.txt
Authorization: Bearer {{owner_token}}
Content-Type: text/plain
`old`

HTTP 201

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "label": "webdav_overwrite_refused" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"

MOVE {{base_url}}/remote.php/dav/files/{{nc_username}}/a/x.txt
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/b/nc-y.txt
Overwrite: T
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 409

GET {{base_url}}/remote.php/dav/files/{{nc_username}}/b/nc-y.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "old"

MOVE {{base_url}}/remote.php/dav/files/{{nc_username}}/a/d
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/b/nc-e
Overwrite: T
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 409

GET {{base_url}}/remote.php/dav/files/{{nc_username}}/b/nc-e/deep/in.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "old"

# ── Nothing of the above may linger in the trash
GET {{base_url}}/api/trash/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0

# ── Allowed: the same overwrites replace the destination
PATCH {{base_url}}/api/drives/{{personal_drive_id}}/policies
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "forbid_cross_drive_move": false }

HTTP 200

MOVE {{base_url}}/webdav/ow-src.txt
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Overwrite: T

HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "new"

MOVE {{base_url}}/webdav/ow-dir/
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/
Overwrite: T

HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/in.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "new"

COPY {{base_url}}/webdav/a/x.txt
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/b/y.txt
Overwrite: T

HTTP 204

GET {{base_url}}/webdav/b/y.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "new"

COPY {{base_url}}/webdav/a/
Authorization: Bearer {{owner_token}}
Destination: {{base_url}}/webdav/b/e/
Overwrite: T

HTTP 204

GET {{base_url}}/webdav/b/e/x.txt
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
body == "new"

# Folder over file, on the NextCloud door; the replaced file goes to the trash.
MOVE {{base_url}}/remote.php/dav/files/{{nc_username}}/a
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/b/y.txt
Overwrite: T
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204

GET {{base_url}}/remote.php/dav/files/{{nc_username}}/b/y.txt/x.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "new"

GET {{base_url}}/api/trash/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "y.txt"

# ── Cleanup
DELETE {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim.txt
Authorization: Bearer {{owner_token}}

HTTP 204

DELETE {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-copy.txt
Authorization: Bearer {{owner_token}}

HTTP 204

DELETE {{base_url}}/webdav/@drive/{{shared_drive_id}}/victim-dir/
Authorization: Bearer {{owner_token}}

HTTP 204

DELETE {{base_url}}/api/drives/{{shared_drive_id}}
Authorization: Bearer {{owner_token}}

HTTP 204

DELETE {{base_url}}/api/admin/users/{{owner_user_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
