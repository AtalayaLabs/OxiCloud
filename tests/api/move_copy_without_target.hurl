# =============================================================
# OxiCloud — file and folder move/copy without a target folder
# =============================================================
# Leaving the target out skipped every check on the receiving side: an Editor
# (no Delete) could take a file out of its folder, a Viewer (no Create) could
# copy into it. Folders need a target: that was a 500 from the database.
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
{ "username": "nt_owner", "password": "NoTarget1!", "email": "nt_owner@example.com", "role": "user" }

HTTP 201

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nt_owner", "password": "NoTarget1!" }

HTTP 200
[Captures]
owner_token: jsonpath "$.access_token"
owner_id: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "nt_editor", "password": "NoTarget1!", "email": "nt_editor@example.com", "role": "user" }

HTTP 201

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nt_editor", "password": "NoTarget1!" }

HTTP 200
[Captures]
editor_token: jsonpath "$.access_token"
editor_id: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "nt_viewer", "password": "NoTarget1!", "email": "nt_viewer@example.com", "role": "user" }

HTTP 201

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nt_viewer", "password": "NoTarget1!" }

HTTP 200
[Captures]
viewer_token: jsonpath "$.access_token"
viewer_id: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "nt-shared", "owner": { "type": "user", "id": "{{owner_id}}" } }

HTTP 201
[Captures]
drive_id: jsonpath "$.id"
root_id: jsonpath "$.root_folder_id"

POST {{base_url}}/api/drives/{{drive_id}}/members
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{editor_id}}" }, "role": "editor" }

HTTP 201

POST {{base_url}}/api/drives/{{drive_id}}/members
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{viewer_id}}" }, "role": "viewer" }

HTTP 201

POST {{base_url}}/api/files/upload
Authorization: Bearer {{owner_token}}
[MultipartFormData]
folder_id: {{root_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "name": "dir", "parent_id": "{{root_id}}" }

HTTP 201
[Captures]
dir_id: jsonpath "$.id"


# ── Viewer: Read but no Create ──────────────────────────────
POST {{base_url}}/api/batch/files/copy
Authorization: Bearer {{viewer_token}}
Content-Type: application/json
{ "file_ids": ["{{file_id}}"] }

HTTP 403

POST {{base_url}}/api/batch/folders/copy
Authorization: Bearer {{viewer_token}}
Content-Type: application/json
{ "folder_ids": ["{{dir_id}}"] }

HTTP 400


# ── Editor: Update but no Delete ────────────────────────────
PUT {{base_url}}/api/files/{{file_id}}/move
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "folder_id": null }

HTTP 400

POST {{base_url}}/api/batch/files/move
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "file_ids": ["{{file_id}}"] }

HTTP 400

PUT {{base_url}}/api/folders/{{dir_id}}/move
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "parent_id": null }

HTTP 400

POST {{base_url}}/api/batch/folders/move
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "folder_ids": ["{{dir_id}}"] }

HTTP 400


# Everything is where it was, and nothing was added.
GET {{base_url}}/api/folders/{{root_id}}/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 2
jsonpath "$.items[*].resource.id" contains {{file_id}}
jsonpath "$.items[*].resource.id" contains {{dir_id}}


# ── Allowed ─────────────────────────────────────────────────
# Without a target the copy goes next to the file, where the name is taken.
POST {{base_url}}/api/batch/files/copy
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "file_ids": ["{{file_id}}"] }

HTTP 409

PUT {{base_url}}/api/files/{{file_id}}/move
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "folder_id": "{{dir_id}}" }

HTTP 200

# Not even the owner: the file would show up in no listing.
PUT {{base_url}}/api/files/{{file_id}}/move
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "folder_id": null }

HTTP 400

GET {{base_url}}/api/folders/{{dir_id}}/resources
Authorization: Bearer {{owner_token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.id" contains {{file_id}}

POST {{base_url}}/api/batch/files/copy
Authorization: Bearer {{editor_token}}
Content-Type: application/json
{ "file_ids": ["{{file_id}}"], "target_folder_id": "{{root_id}}" }

HTTP 200
[Asserts]
jsonpath "$.successful[0].folder_id" == {{root_id}}
