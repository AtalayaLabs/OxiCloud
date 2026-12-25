# =============================================================
# OxiCloud — NC trashbin "empty trash" stays inside the chroot (#908)
# =============================================================
# `DELETE /remote.php/dav/trashbin/<user>/trash` used to call
# `empty_trash(user.id)`, which permanently deletes every trashed
# item in every drive the caller holds Delete on. The NC session is
# chrooted to ONE drive (`user~<root_folder_id>`), and its trashbin
# PROPFIND only lists that drive's items — so a NextCloud client
# emptying "its" trash silently destroyed shared-drive trash it
# never saw. The handler now calls `empty_trash_for_drive` with the
# chroot's drive.
#
# Shape: one owner, a personal and a shared drive, one trashed file
# in each. An NC session bound to the personal drive empties its
# trash; the shared drive's trashed file must survive (and vice
# versa for a session bound to the shared drive).
#
# Self-contained: provisions its own user (`ncte_*` prefix).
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
{
  "username": "ncte_owner",
  "password": "NcteOwnerPwd1!",
  "email":    "ncte_owner@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
owner_user_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ncte_owner", "password": "NcteOwnerPwd1!" }

HTTP 200
[Captures]
owner_token: jsonpath "$.access_token"


GET {{base_url}}/api/drives
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
[Captures]
personal_drive_id: jsonpath "$[0].id"
personal_root_id:  jsonpath "$[0].root_folder_id"


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "ncte-shared",
  "owner": { "type": "user", "id": "{{owner_user_id}}" }
}

HTTP 201
[Captures]
shared_drive_id: jsonpath "$.id"
shared_root_id:  jsonpath "$.root_folder_id"


# One trashed file per drive.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{owner_token}}
[MultipartFormData]
folder_id: {{personal_root_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
personal_file_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{owner_token}}
[MultipartFormData]
folder_id: {{shared_root_id}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP 201
[Captures]
shared_file_id: jsonpath "$.id"


DELETE {{base_url}}/api/files/{{personal_file_id}}
Authorization: Bearer {{owner_token}}

HTTP 204


DELETE {{base_url}}/api/files/{{shared_file_id}}
Authorization: Bearer {{owner_token}}

HTTP 204


GET {{base_url}}/api/trash/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].drive_id" contains "{{personal_drive_id}}"
jsonpath "$.items[*].drive_id" contains "{{shared_drive_id}}"


# App password; the composite usernames bind NC sessions to one drive
# each (see nc_multidrive_move_regression.hurl for the `[Options]`
# aliasing that keeps `~` away from the `[BasicAuth]` parser).
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "label": "nc_trashbin_empty_scope hurl test" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"


GET {{base_url}}/ready
[Options]
variable: nc_personal_user={{nc_username}}~{{personal_root_id}}
variable: nc_shared_user={{nc_username}}~{{shared_root_id}}

HTTP 200


# The personal-drive session only lists the personal-drive item.
PROPFIND {{base_url}}/remote.php/dav/trashbin/{{nc_personal_user}}/trash/
Depth: 1
[BasicAuth]
{{nc_personal_user}}: {{nc_password}}

HTTP 207
[Asserts]
body contains "hello.txt"
body not contains "hello-copy.txt"


# Empty the personal-drive session's trash.
DELETE {{base_url}}/remote.php/dav/trashbin/{{nc_personal_user}}/trash
[BasicAuth]
{{nc_personal_user}}: {{nc_password}}

HTTP 204


# The regression: pre-fix the shared drive's trashed file was purged
# too and this listing came back empty.
GET {{base_url}}/api/trash/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].drive_id" not contains "{{personal_drive_id}}"
jsonpath "$.items[*].drive_id" contains "{{shared_drive_id}}"


# The session bound to the shared drive empties that drive's trash.
DELETE {{base_url}}/remote.php/dav/trashbin/{{nc_shared_user}}/trash
[BasicAuth]
{{nc_shared_user}}: {{nc_password}}

HTTP 204


GET {{base_url}}/api/trash/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0


# Teardown: the shared drive is empty now, so it can be deleted.
DELETE {{base_url}}/api/drives/{{shared_drive_id}}
Authorization: Bearer {{owner_token}}

HTTP 204
