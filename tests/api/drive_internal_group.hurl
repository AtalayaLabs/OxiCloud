# =============================================================
# OxiCloud — grants to the implicit Internal group show up in listings
# =============================================================
# Regression: storage.caller_group_ids (SQL) did not include the
# Internal group that PgAclEngine adds in Rust, so a drive shared with
# Internal was readable but missing from GET /api/drives for every
# internal user. Pinned at the wire because the SQL function backs every
# listing surface. External negative: external_users.hurl step 11p.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_user_id: jsonpath "$.user.full.user.id"

# Plain internal user, no group memberships.
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "int_grp_dave", "password": "IntGrpDavePassword1!", "email": "int_grp_dave@example.com", "role": "user" }

HTTP *
[Asserts]
status toString matches /^(201|409)$/

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "int_grp_dave", "password": "IntGrpDavePassword1!" }

HTTP 200
[Captures]
dave_token: jsonpath "$.access_token"

POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "internal-everyone",
  "owner": { "type": "user", "id": "{{admin_user_id}}" }
}

HTTP 201
[Captures]
internal_drive_id: jsonpath "$.id"

# Before the grant: dave does not see it.
GET {{base_url}}/api/drives
Authorization: Bearer {{dave_token}}

HTTP 200
[Asserts]
jsonpath "$[*].id" not contains "{{internal_drive_id}}"

# Grant Viewer to the Internal group (well-known id).
POST {{base_url}}/api/drives/{{internal_drive_id}}/members
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "group", "id": "00000000-0000-0000-0000-000000000001" },
  "role": "viewer"
}

HTTP 201

# Regression pin: listed for an internal user via the Internal group.
GET {{base_url}}/api/drives
Authorization: Bearer {{dave_token}}

HTTP 200
[Asserts]
jsonpath "$[*].id" contains "{{internal_drive_id}}"
jsonpath "$[?(@.id == '{{internal_drive_id}}')].caller_role" == "viewer"

# Cleanup: an Internal grant is visible to every later test's users.
DELETE {{base_url}}/api/drives/{{internal_drive_id}}
Authorization: Bearer {{admin_token}}

HTTP 204
