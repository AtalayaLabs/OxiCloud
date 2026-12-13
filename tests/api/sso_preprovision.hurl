# Assign a canonical identity before first SSO login, then add a fallback password.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin}}
Content-Type: application/json
{ "username": "pending-sso-test", "email": "pending-sso@example.invalid", "sso_pending": true }
HTTP 201
[Captures]
id: jsonpath "$.user.id"
[Asserts]
jsonpath "$.sso_pending" == true
jsonpath "$.has_password" == false

PUT {{base_url}}/api/admin/users/{{id}}/password
Authorization: Bearer {{admin}}
Content-Type: application/json
{ "new_password": "PendingFallbackPassword42!" }
HTTP 200

GET {{base_url}}/api/admin/users/{{id}}
Authorization: Bearer {{admin}}
HTTP 200
[Asserts]
jsonpath "$.user.id" == "{{id}}"
jsonpath "$.sso_pending" == true
jsonpath "$.has_password" == true

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "pending-sso-test", "password": "PendingFallbackPassword42!" }
HTTP 200
[Asserts]
jsonpath "$.user.full.user.id" == "{{id}}"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin}}
Content-Type: application/json
{ "username": "pending-no-email", "sso_pending": true }
HTTP 400

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin}}
Content-Type: application/json
{ "username": "pending-elevated", "email": "pending-elevated@example.invalid", "role": "admin", "sso_pending": true }
HTTP 400

DELETE {{base_url}}/api/admin/users/{{id}}
Authorization: Bearer {{admin}}
HTTP 200
