# =============================================================
# OxiCloud — access rules under OXICLOUD_BASE_PATH
# =============================================================
# Route policies are declared without the deployment prefix but were looked up
# with it, so under a base path none matched: every operation fell back to "any
# signed-in user". Public share visitors were refused (#922) while other rules
# no longer applied.
#
# run.sh starts a server under /oxi for this file, so select it on its own.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_id: jsonpath "$.user.full.user.id"

GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
home_id: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "base-path-gates", "parent_id": "{{home_id}}" }

HTTP 201
[Captures]
folder_id: jsonpath "$.id"

# ── Public link visitors (#922): the share yes, the rest no ─
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{folder_id}}", "item_type": "folder" }

HTTP 201
[Captures]
share_token: jsonpath "$.token"

# Drops the login cookies, so that the next requests are anonymous.
POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}

HTTP 200

GET {{base_url}}/api/auth/me

HTTP 401

GET {{base_url}}/api/s/{{share_token}}

HTTP 200

GET {{base_url}}/api/folders/{{folder_id}}/resources

HTTP 200

GET {{base_url}}/api/users/{{admin_id}}

HTTP 403

GET {{base_url}}/api/admin/dashboard

HTTP 403

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

# ── Role rules: the admin passes, a plain user does not ─────
GET {{base_url}}/api/admin/dashboard
Authorization: Bearer {{admin_token}}

HTTP 200

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "base-path-user", "password": "OriginalPassword1!", "email": "base-path-user@example.com", "role": "user" }

HTTP 201
[Captures]
user_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "base-path-user", "password": "OriginalPassword1!" }

HTTP 200
[Captures]
user_token: jsonpath "$.access_token"

GET {{base_url}}/api/admin/dashboard
Authorization: Bearer {{user_token}}

HTTP 403

PUT {{base_url}}/api/admin/settings/registration
Authorization: Bearer {{user_token}}
Content-Type: application/json
{ "registration_enabled": true }

HTTP 403

GET {{base_url}}/api/folders
Authorization: Bearer {{user_token}}

HTTP 200

PROPFIND {{base_url}}/webdav/
Authorization: Bearer {{user_token}}
Depth: 0

HTTP 207

# ── Guests: the shared folder yes, the DAV trees no ─────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject":  { "type": "email", "email": "base-path-guest@externalcompany.com" },
  "resource": { "type": "folder", "id": "{{folder_id}}" },
  "role":     "viewer"
}

HTTP 201

GET {{base_url}}/api/admin/smtp/test/captured?to=base-path-guest@externalcompany.com
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
magic_token: jsonpath "$.text_body" regex "/magic/v1/([A-Za-z0-9_-]+)"

GET {{base_url}}/magic/v1/{{magic_token}}

HTTP 302
[Captures]
guest_token: cookie "oxicloud_access"

GET {{base_url}}/api/folders/{{folder_id}}
Authorization: Bearer {{guest_token}}

HTTP 200

PROPFIND {{base_url}}/webdav/
Authorization: Bearer {{guest_token}}
Depth: 0

HTTP 403

PROPFIND {{base_url}}/caldav/
Authorization: Bearer {{guest_token}}
Depth: 0

HTTP 403

PROPFIND {{base_url}}/carddav/
Authorization: Bearer {{guest_token}}
Depth: 0

HTTP 403

# ── A temporary password can still be changed ───────────────
PUT {{base_url}}/api/admin/users/{{user_id}}/password
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "new_password": "AdminResetPassword2!" }

HTTP 200

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "base-path-user", "password": "AdminResetPassword2!" }

HTTP 200
[Captures]
reset_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Authorization: Bearer {{reset_token}}

HTTP 403
[Asserts]
jsonpath "$.error_type" == "PasswordChangeRequired"

GET {{base_url}}/api/auth/me
Authorization: Bearer {{reset_token}}

HTTP 200

PUT {{base_url}}/api/auth/change-password
Authorization: Bearer {{reset_token}}
Content-Type: application/json
{ "current_password": "AdminResetPassword2!", "new_password": "UserPicked3!" }

HTTP 200
