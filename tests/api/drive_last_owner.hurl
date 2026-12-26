# =============================================================
# Every shared drive keeps an owner, whoever is deleted, and only
# somebody who can act may become one. A link is granted only by the
# user who made it.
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
{ "username": "lo_ann", "password": "LastOwnerann1!", "email": "lo_ann@example.com", "role": "user" }

HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lo_ann", "password": "LastOwnerann1!" }

HTTP 200
[Captures]
ann_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lo_ben", "password": "LastOwnerben1!", "email": "lo_ben@example.com", "role": "user" }

HTTP 201
[Captures]
ben_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lo_ben", "password": "LastOwnerben1!" }

HTTP 200
[Captures]
ben_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lo_cat", "password": "LastOwnercat1!", "email": "lo_cat@example.com", "role": "user" }

HTTP 201
[Captures]
cat_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lo_dan", "password": "LastOwnerdan1!", "email": "lo_dan@example.com", "role": "user" }

HTTP 201
[Captures]
dan_id: jsonpath "$.user.id"


# -- Deleting a group ----------------------------------------
# An owner whose grant ends does not replace the group.

POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lo-crew" }

HTTP 201
[Captures]
crew_id: jsonpath "$.id"


POST {{base_url}}/api/groups/{{crew_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "user_id": "{{ann_id}}" }

HTTP 201


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "lo-crew_drive", "owner": { "type": "group", "id": "{{crew_id}}" } }

HTTP 201
[Captures]
crew_drive_id: jsonpath "$.id"


POST {{base_url}}/api/admin/drives/{{crew_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{ben_id}}" }, "role": "owner", "expires_at": "2099-01-01T00:00:00Z" }

HTTP 201


DELETE {{base_url}}/api/groups/{{crew_id}}
Authorization: Bearer {{admin_token}}

HTTP 409
[Asserts]
jsonpath "$.message" contains "lo-crew_drive"


GET {{base_url}}/api/admin/drives/{{crew_drive_id}}/members
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$[?(@.subject.type=='group')]" exists


# Nor may a nested group go that brings all the users of the owner.

POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lo-inner" }

HTTP 201
[Captures]
inner_id: jsonpath "$.id"


POST {{base_url}}/api/groups/{{inner_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "user_id": "{{ann_id}}" }

HTTP 201


POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lo-outer" }

HTTP 201
[Captures]
outer_id: jsonpath "$.id"


POST {{base_url}}/api/groups/{{outer_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "group_id": "{{inner_id}}" }

HTTP 201


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "lo-nested_drive", "owner": { "type": "group", "id": "{{outer_id}}" } }

HTTP 201
[Captures]
nested_drive_id: jsonpath "$.id"


DELETE {{base_url}}/api/groups/{{inner_id}}
Authorization: Bearer {{admin_token}}

HTTP 409


# With another permanent owner both can go.

POST {{base_url}}/api/admin/drives/{{crew_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{ben_id}}" }, "role": "owner" }

HTTP 201


POST {{base_url}}/api/admin/drives/{{nested_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{ben_id}}" }, "role": "owner" }

HTTP 201


DELETE {{base_url}}/api/groups/{{crew_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/api/groups/{{inner_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# The outer group is empty now: still an owner on paper, nobody behind it.
DELETE {{base_url}}/api/admin/drives/{{nested_drive_id}}/members/user/{{ben_id}}
Authorization: Bearer {{admin_token}}

HTTP 400


PATCH {{base_url}}/api/admin/drives/{{nested_drive_id}}/members/user/{{ben_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "role": "editor" }

HTTP 400


# -- Deleting a user -----------------------------------------
# The answer names the drives, so that the admin knows what to transfer.

POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "lo-cat_drive", "owner": { "type": "user", "id": "{{cat_id}}" } }

HTTP 201
[Captures]
cat_drive_id: jsonpath "$.id"


POST {{base_url}}/api/admin/drives/{{cat_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{ben_id}}" }, "role": "owner", "expires_at": "2099-01-01T00:00:00Z" }

HTTP 201


DELETE {{base_url}}/api/admin/users/{{cat_id}}
Authorization: Bearer {{admin_token}}

HTTP 409
[Asserts]
jsonpath "$.message" contains "lo-cat_drive"
jsonpath "$.message" not contains "Personal"


GET {{base_url}}/api/admin/drives/{{cat_drive_id}}/members
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$[?(@.subject.id=='{{cat_id}}')]" exists


# The last user of a group that owns a drive counts as well.

POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lo-solo" }

HTTP 201
[Captures]
solo_id: jsonpath "$.id"


POST {{base_url}}/api/groups/{{solo_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "user_id": "{{dan_id}}" }

HTTP 201


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "lo-solo_drive", "owner": { "type": "group", "id": "{{solo_id}}" } }

HTTP 201
[Captures]
solo_drive_id: jsonpath "$.id"


# Internal inside the group changes nothing: its members get no access that way.
POST {{base_url}}/api/groups/{{solo_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "group_id": "00000000-0000-0000-0000-000000000001" }

HTTP 201


DELETE {{base_url}}/api/admin/users/{{dan_id}}
Authorization: Bearer {{admin_token}}

HTTP 409
[Asserts]
jsonpath "$.message" contains "lo-solo_drive"


# The Internal group has no member rows, but every internal user is in it.
POST {{base_url}}/api/admin/drives/{{solo_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "group", "id": "00000000-0000-0000-0000-000000000001" }, "role": "owner" }

HTTP 201


DELETE {{base_url}}/api/admin/users/{{dan_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


# Every later test would see it.
DELETE {{base_url}}/api/admin/drives/{{solo_drive_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/api/groups/{{solo_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# After the transfer the user goes, and the personal drive with them.

POST {{base_url}}/api/admin/drives/{{cat_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{ben_id}}" }, "role": "owner" }

HTTP 201


DELETE {{base_url}}/api/admin/users/{{cat_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


GET {{base_url}}/api/admin/drives
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$[?(@.default_for_user=='{{cat_id}}')]" not exists
jsonpath "$[?(@.id=='{{cat_drive_id}}')]" exists


# -- Who may own a drive -------------------------------------
# A link, an unknown user and an empty group cannot manage anything.

POST {{base_url}}/api/groups
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lo-empty" }

HTTP 201
[Captures]
empty_id: jsonpath "$.id"


GET {{base_url}}/api/folders
Authorization: Bearer {{ann_token}}

HTTP 200
[Captures]
ann_root: jsonpath "$[0].id"


GET {{base_url}}/api/folders
Authorization: Bearer {{ben_token}}

HTTP 200
[Captures]
ben_root: jsonpath "$[0].id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{ann_root}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
ann_file: jsonpath "$.id"


POST {{base_url}}/api/shares
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{ "item_id": "{{ann_file}}", "item_type": "file" }

HTTP 201
[Captures]
link_token: jsonpath "$.token"


# The id of a link is in its public answer.

GET {{base_url}}/api/s/{{link_token}}

HTTP 200
[Captures]
link_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{ben_token}}
[MultipartFormData]
folder_id: {{ben_root}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
ben_file: jsonpath "$.id"


POST {{base_url}}/api/shares
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "item_id": "{{ben_file}}", "item_type": "file" }

HTTP 201
[Captures]
ben_link_id: jsonpath "$.id"


POST {{base_url}}/api/drives/{{cat_drive_id}}/members
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "token", "id": "{{ben_link_id}}" }, "role": "owner" }

HTTP 400


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "token", "id": "{{ben_link_id}}" }, "resource": { "type": "drive", "id": "{{cat_drive_id}}" }, "role": "owner" }

HTTP 400


POST {{base_url}}/api/drives/{{cat_drive_id}}/members
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "00000000-0000-4000-8000-000000000bad" }, "role": "owner" }

HTTP 400


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "00000000-0000-4000-8000-000000000bad" }, "resource": { "type": "drive", "id": "{{cat_drive_id}}" }, "role": "owner" }

HTTP 400


POST {{base_url}}/api/drives/{{cat_drive_id}}/members
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "group", "id": "{{empty_id}}" }, "role": "owner" }

HTTP 400


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "group", "id": "{{empty_id}}" }, "resource": { "type": "drive", "id": "{{cat_drive_id}}" }, "role": "owner" }

HTTP 400


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "lo-nobody", "owner": { "type": "user", "id": "00000000-0000-4000-8000-000000000bad" } }

HTTP 400


# -- Granting somebody else's link ---------------------------
# The grant tied the link to the rules and the end date of a stranger.

POST {{base_url}}/api/grants
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "token", "id": "{{link_id}}" }, "resource": { "type": "folder", "id": "{{ben_root}}" }, "role": "viewer" }

HTTP 404


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{ben_token}}
Content-Type: application/json
{ "subject": { "type": "token", "id": "{{link_id}}" }, "resource": { "type": "folder", "id": "{{ben_root}}" }, "role": "viewer" }

HTTP 404


POST {{base_url}}/api/grants
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{ "subject": { "type": "token", "id": "{{link_id}}" }, "resource": { "type": "folder", "id": "{{ann_root}}" }, "role": "viewer" }

HTTP 201

