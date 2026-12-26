# =============================================================
# OxiCloud – Trash API end-to-end scenario
# =============================================================
# Depends on files-folders.hurl having run first (home folder
# with test1 and test2-renamed must exist).
#
# Run:
#   hurl --variables-file tests/api/test.env --test tests/api/trash.hurl
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 – Login and capture the JWT token
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{username}}",
  "password": "{{password}}"
}

HTTP 200
[Captures]
token: jsonpath "$.access_token"
[Asserts]
jsonpath "$.access_token" isString


# ─────────────────────────────────────────────────────────────
# Step 2 – Trash is empty at the start.
#
# Pre-flight DELETE /api/trash/empty first so residue from a prior
# session (fail-stopped test that never reached its teardown) can't
# flunk the `count == 0` assertion that follows. The endpoint is
# idempotent — a succeeded 200 on an already-empty trash is the
# usual case. This mirrors step 14 below, which uses the same
# endpoint for the test's own cleanup.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{token}}

HTTP 200


GET {{base_url}}/api/trash/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items" isCollection
jsonpath "$.items" count == 0


# ─────────────────────────────────────────────────────────────
# Step 3 – Capture the home folder ID
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders
Authorization: Bearer {{token}}

HTTP 200
[Captures]
home_folder_id: jsonpath "$[0].id"


# ─────────────────────────────────────────────────────────────
# Step 4 – Create "to-delete" folder inside the home folder
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{
  "name": "to-delete",
  "parent_id": "{{home_folder_id}}"
}

HTTP 201
[Captures]
to_delete_id: jsonpath "$.id"
[Asserts]
jsonpath "$.name" == "to-delete"
jsonpath "$.parent_id" == {{home_folder_id}}


# ─────────────────────────────────────────────────────────────
# Step 5 – Upload hello.txt into "to-delete"
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{to_delete_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Asserts]
jsonpath "$.name" == "hello.txt"
jsonpath "$.folder_id" == {{to_delete_id}}


# ─────────────────────────────────────────────────────────────
# Step 6 – Delete "to-delete" folder (moves it to trash)
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/folders/{{to_delete_id}}
Authorization: Bearer {{token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 7 – Trash contains exactly the "to-delete" folder.
#           In the soft-delete trash model, the trash entry id
#           equals the original resource id (see
#           `storage.trash_items` view + `row_to_trashed_item`),
#           so `resource.id` is what `POST /api/trash/{id}/restore`
#           and `DELETE /api/trash/{id}` accept.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/trash/resources
Authorization: Bearer {{token}}

HTTP 200
[Captures]
trash_id: jsonpath "$.items[0].resource.id"
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource_type" == "folder"
jsonpath "$.items[0].resource.name" == "to-delete"
jsonpath "$.items[0].resource.id" == {{to_delete_id}}


# ─────────────────────────────────────────────────────────────
# Step 8 – "to-delete" is no longer listed in the home folder
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders/{{home_folder_id}}/resources?resource_types=folder
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.name" not contains "to-delete"


# ─────────────────────────────────────────────────────────────
# Step 9 – Restore "to-delete" from trash
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/trash/{{trash_id}}/restore
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.success" == true


# ─────────────────────────────────────────────────────────────
# Step 10 – "to-delete" folder is back in the home folder
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders/{{home_folder_id}}/resources?resource_types=folder
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.name" contains "to-delete"


# ─────────────────────────────────────────────────────────────
# Step 11 – hello.txt is still inside the restored folder
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files?folder_id={{to_delete_id}}
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].name" == "hello.txt"


# ─────────────────────────────────────────────────────────────
# Step 12 – Trash is empty after restore
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/trash/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0


# ─────────────────────────────────────────────────────────────
# Step 13 – Delete "to-delete" folder again (moves to trash)
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/folders/{{to_delete_id}}
Authorization: Bearer {{token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 14 – Empty the trash
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.success" == true


# ─────────────────────────────────────────────────────────────
# Step 15 – Trash is empty after purge
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/trash/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0


# ─────────────────────────────────────────────────────────────
# Step 16 – "to-delete" folder no longer exists in home folder
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/folders/{{home_folder_id}}/resources?resource_types=folder
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.name" not contains "to-delete"


# ─────────────────────────────────────────────────────────────
# Step 17 – Nothing can be written into a trashed folder (#908)
#
# A REST upload with the `folder_id` of a trashed folder answered 201
# and left a live file nobody could reach. Every REST door that takes
# a target folder must answer 404, like WebDAV and NextCloud do.
# The statuses are captured first and asserted together, so one run
# names every open door.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "trashed-parent", "parent_id": "{{home_folder_id}}" }

HTTP 201
[Captures]
tp_work: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "bin", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_bin: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "late", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_late: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "live", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_live: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "dir-a", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_dir_a: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "dir-b", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_dir_b: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "dir-c", "parent_id": "{{tp_work}}" }

HTTP 201
[Captures]
tp_dir_c: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{tp_work}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP 201
[Captures]
tp_file_a: jsonpath "$.id"
tp_hash: jsonpath "$.content_hash"

POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "b.txt", "folder_id": "{{tp_work}}", "hash": "{{tp_hash}}" }

HTTP 201
[Captures]
tp_file_b: jsonpath "$.id"

POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "c.txt", "folder_id": "{{tp_work}}", "hash": "{{tp_hash}}" }

HTTP 201
[Captures]
tp_file_c: jsonpath "$.id"

# A chunked session opened while its folder is still live.
POST {{base_url}}/api/uploads
Authorization: Bearer {{token}}
Content-Type: application/json
{ "filename": "late.txt", "folder_id": "{{tp_late}}", "content_type": "text/plain", "total_size": 32, "chunk_size": 1048576 }

HTTP 201
[Captures]
tp_late_upload: jsonpath "$.upload_id"

PATCH {{base_url}}/api/uploads/{{tp_late_upload}}?chunk_index=0
Authorization: Bearer {{token}}
Content-Type: application/octet-stream
file,fixtures/hello.txt;

HTTP 200

DELETE {{base_url}}/api/folders/{{tp_bin}}
Authorization: Bearer {{token}}

HTTP 204

DELETE {{base_url}}/api/folders/{{tp_late}}
Authorization: Bearer {{token}}

HTTP 204

POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{tp_bin}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP *
[Captures]
s_upload: status

POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "hash.txt", "folder_id": "{{tp_bin}}", "hash": "{{tp_hash}}" }

HTTP *
[Captures]
s_by_hash: status

POST {{base_url}}/api/files/delta/commit
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_hash": "{{tp_hash}}", "chunks": [{ "h": "{{tp_hash}}", "s": 32 }], "name": "delta.txt", "folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_delta: status

POST {{base_url}}/api/uploads
Authorization: Bearer {{token}}
Content-Type: application/json
{ "filename": "chunked.txt", "folder_id": "{{tp_bin}}", "content_type": "text/plain", "total_size": 32, "chunk_size": 1048576 }

HTTP *
[Captures]
s_session: status

POST {{base_url}}/api/uploads/{{tp_late_upload}}/complete
Authorization: Bearer {{token}}

HTTP *
[Captures]
s_complete: status

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "made", "parent_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_mkdir: status

PUT {{base_url}}/api/files/{{tp_file_a}}/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_move_file: status

PUT {{base_url}}/api/folders/{{tp_dir_a}}/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "parent_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_move_folder: status

POST {{base_url}}/api/batch/files/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_ids": ["{{tp_file_b}}"], "target_folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_batch_move_files: status

POST {{base_url}}/api/batch/files/copy
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_ids": ["{{tp_file_c}}"], "target_folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_batch_copy_files: status

POST {{base_url}}/api/batch/folders/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_ids": ["{{tp_dir_b}}"], "target_folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_batch_move_folders: status

POST {{base_url}}/api/batch/folders/copy
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_ids": ["{{tp_dir_c}}"], "target_folder_id": "{{tp_bin}}" }

HTTP *
[Captures]
s_batch_copy_folders: status

POST {{base_url}}/api/batch/folders/create
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folders": [{ "name": "batch-made", "parent_id": "{{tp_bin}}" }] }

HTTP *
[Captures]
s_batch_mkdir: status

GET {{base_url}}/ready

HTTP 200
[Asserts]
variable "s_upload" == 404
variable "s_by_hash" == 404
variable "s_delta" == 404
variable "s_session" == 404
variable "s_complete" == 404
variable "s_mkdir" == 404
variable "s_move_file" == 404
variable "s_move_folder" == 404
variable "s_batch_move_files" == 404
variable "s_batch_copy_files" == 404
variable "s_batch_move_folders" == 404
variable "s_batch_copy_folders" == 404
variable "s_batch_mkdir" == 404

# Controls: the same requests into a live folder succeed.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{tp_live}}
file: file,fixtures/hello.txt; text/plain

HTTP 201

POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "hash.txt", "folder_id": "{{tp_live}}", "hash": "{{tp_hash}}" }

HTTP 201

POST {{base_url}}/api/files/delta/commit
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_hash": "{{tp_hash}}", "chunks": [{ "h": "{{tp_hash}}", "s": 32 }], "name": "delta.txt", "folder_id": "{{tp_live}}" }

HTTP 201

POST {{base_url}}/api/uploads
Authorization: Bearer {{token}}
Content-Type: application/json
{ "filename": "chunked.txt", "folder_id": "{{tp_live}}", "content_type": "text/plain", "total_size": 32, "chunk_size": 1048576 }

HTTP 201
[Captures]
tp_live_upload: jsonpath "$.upload_id"

PATCH {{base_url}}/api/uploads/{{tp_live_upload}}?chunk_index=0
Authorization: Bearer {{token}}
Content-Type: application/octet-stream
file,fixtures/hello.txt;

HTTP 200

POST {{base_url}}/api/uploads/{{tp_live_upload}}/complete
Authorization: Bearer {{token}}

HTTP 201

POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "made", "parent_id": "{{tp_live}}" }

HTTP 201

PUT {{base_url}}/api/files/{{tp_file_a}}/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_id": "{{tp_live}}" }

HTTP 200

PUT {{base_url}}/api/folders/{{tp_dir_a}}/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "parent_id": "{{tp_live}}" }

HTTP 200

POST {{base_url}}/api/batch/files/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_ids": ["{{tp_file_b}}"], "target_folder_id": "{{tp_live}}" }

HTTP 200

POST {{base_url}}/api/batch/files/copy
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_ids": ["{{tp_file_c}}"], "target_folder_id": "{{tp_live}}" }

HTTP 200

POST {{base_url}}/api/batch/folders/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_ids": ["{{tp_dir_b}}"], "target_folder_id": "{{tp_live}}" }

HTTP 200

POST {{base_url}}/api/batch/folders/copy
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_ids": ["{{tp_dir_c}}"], "target_folder_id": "{{tp_live}}" }

HTTP 200

POST {{base_url}}/api/batch/folders/create
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folders": [{ "name": "batch-made", "parent_id": "{{tp_live}}" }] }

HTTP 201

# Nothing reached the trashed folder: it comes back empty.
POST {{base_url}}/api/trash/{{tp_bin}}/restore
Authorization: Bearer {{token}}

HTTP 200

GET {{base_url}}/api/folders/{{tp_bin}}/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0

DELETE {{base_url}}/api/folders/{{tp_work}}
Authorization: Bearer {{token}}

HTTP 204

DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{token}}

HTTP 200
