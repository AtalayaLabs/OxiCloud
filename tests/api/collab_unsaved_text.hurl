# Text of a collaborative session that never reached its file (collab.unsaved_texts).
# It is somebody's typing, so asking for it and dropping it need write access to
# the file. The happy path needs a WebSocket and is covered by the Rust tests.

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
admin_home_id: jsonpath "$[0].id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "unsavedreader", "password": "UnsavedPassword1!", "email": "unsavedreader@example.com", "role": "user" }

HTTP 201
[Captures]
reader_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "unsavedreader", "password": "UnsavedPassword1!" }

HTTP 200
[Captures]
reader_token: jsonpath "$.access_token"

POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "collab-unsaved-text", "parent_id": "{{admin_home_id}}" }

HTTP 201
[Captures]
folder_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"

# The owner: nothing waiting, and nothing to confirm.
GET {{base_url}}/api/files/{{file_id}}/unsaved-text
Authorization: Bearer {{admin_token}}

HTTP 204

DELETE {{base_url}}/api/files/{{file_id}}/unsaved-text?hash=0000
Authorization: Bearer {{admin_token}}

HTTP 404

DELETE {{base_url}}/api/files/{{file_id}}/unsaved-text
Authorization: Bearer {{admin_token}}

HTTP 400

# A stranger cannot tell whether the file exists.
GET {{base_url}}/api/files/{{file_id}}/unsaved-text
Authorization: Bearer {{reader_token}}

HTTP 404

DELETE {{base_url}}/api/files/{{file_id}}/unsaved-text?hash=0000
Authorization: Bearer {{reader_token}}

HTTP 404

GET {{base_url}}/api/files/not-a-uuid/unsaved-text
Authorization: Bearer {{admin_token}}

HTTP 404

# Read access is not enough.
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{reader_id}}" }, "resource": { "type": "file", "id": "{{file_id}}" }, "role": "viewer" }

HTTP 201

GET {{base_url}}/api/files/{{file_id}}/unsaved-text
Authorization: Bearer {{reader_token}}

HTTP 403

DELETE {{base_url}}/api/files/{{file_id}}/unsaved-text?hash=0000
Authorization: Bearer {{reader_token}}

HTTP 403

# Write access is.
PUT {{base_url}}/api/grants/role
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{reader_id}}" }, "resource": { "type": "file", "id": "{{file_id}}" }, "role": "editor" }

HTTP 200

GET {{base_url}}/api/files/{{file_id}}/unsaved-text
Authorization: Bearer {{reader_token}}

HTTP 204

# A read-only credential of the owner cannot store a copy, so it is not told.
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "label": "unsaved text read-only", "scopes": "oxicloud:files:ro" }

HTTP 200
[Captures]
ro_id: jsonpath "$.id"
ro_pw: jsonpath "$.password"
ro_user: jsonpath "$.username"

GET {{base_url}}/api/files/{{file_id}}/unsaved-text
[BasicAuth]
{{ro_user}}: {{ro_pw}}

HTTP 403

DELETE {{base_url}}/api/auth/app-passwords/{{ro_id}}
Authorization: Bearer {{admin_token}}

HTTP *
[Asserts]
status < 300

DELETE {{base_url}}/api/folders/{{folder_id}}
Authorization: Bearer {{admin_token}}

HTTP 204

DELETE {{base_url}}/api/admin/users/{{reader_id}}
Authorization: Bearer {{admin_token}}

HTTP *
[Asserts]
status < 300
