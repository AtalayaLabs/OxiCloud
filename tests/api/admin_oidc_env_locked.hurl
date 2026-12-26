# =============================================================
# OxiCloud — admin-panel OIDC: env-locked fields + login offer (#251)
# =============================================================
# #251: with OXICLOUD_OIDC_ENABLED=false in the env (example.env), an
# admin save of `enabled` returned 200 and changed nothing; with the
# env unset, OIDC enabled in the panel was served but /api/config still
# hid it (boot allowlist). `tests/common/server.env` pins only
# OXICLOUD_OIDC_PROVIDER_NAME and lists no `oidc` in AUTH_METHODS.
#
# Prerequisites: setup.hurl must have run (admin user exists).
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{
  "username": "{{username}}",
  "password": "{{password}}"
}
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


GET {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == false
jsonpath "$.env_overrides" contains "provider_name"


# Pin: changing an env-locked field is refused, not silently dropped.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": false,
  "issuer_url": "",
  "client_id": "",
  "provider_name": "Other"
}
HTTP 409
[Asserts]
jsonpath "$.error_type" == "Conflict"
jsonpath "$.message" contains "OXICLOUD_OIDC_PROVIDER_NAME"


# Pin: without a client secret nothing is reloaded either, so this is refused.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": true,
  "issuer_url": "http://127.0.0.1:9101",
  "client_id": "oxicloud-251"
}
HTTP 400


# Pin: OIDC switched on in the panel is offered by /api/config.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": true,
  "issuer_url": "http://127.0.0.1:9101",
  "client_id": "oxicloud-251",
  "client_secret": "secret-251"
}
HTTP 200


GET {{base_url}}/api/config
HTTP 200
[Asserts]
jsonpath "$.auth.oidc.enabled" == true


# Pin: enabled without an issuer or client ID answered 200, saved the rest and
# kept the old provider running, so a new allowed group was not enforced.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": true,
  "issuer_url": " ",
  "client_id": "oxicloud-251",
  "allowed_groups": "staff"
}
HTTP 400


PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": true,
  "issuer_url": "http://127.0.0.1:9101",
  "client_id": "",
  "allowed_groups": "staff"
}
HTTP 400


# Nothing of a refused save is stored.
GET {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.issuer_url" == "http://127.0.0.1:9101"
jsonpath "$.client_id" == "oxicloud-251"
jsonpath "$.allowed_groups" == ""


# Teardown (and allowed pin): switching it off again goes through.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": false,
  "issuer_url": "",
  "client_id": ""
}
HTTP 200


GET {{base_url}}/api/config
HTTP 200
[Asserts]
jsonpath "$.auth.oidc.enabled" == false


# Pin: a cleared field is really cleared. The panel sent null, which means
# "keep", so an emptied group restriction stayed in force after a 200.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": false,
  "issuer_url": "",
  "client_id": "",
  "scopes": "openid groups",
  "admin_groups": "ops",
  "groups_claim": "realm_access.roles",
  "allowed_groups": "staff"
}
HTTP 200


# null keeps the stored value.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": false,
  "issuer_url": "",
  "client_id": "",
  "scopes": null,
  "admin_groups": null,
  "groups_claim": null,
  "allowed_groups": null
}
HTTP 200


GET {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.scopes" == "openid groups"
jsonpath "$.admin_groups" == "ops"
jsonpath "$.groups_claim" == "realm_access.roles"
jsonpath "$.allowed_groups" == "staff"


# "" clears. The env-locked provider_name is echoed back, as the form does.
PUT {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "enabled": false,
  "issuer_url": "",
  "client_id": "",
  "scopes": "",
  "admin_groups": "",
  "groups_claim": "",
  "allowed_groups": "",
  "provider_name": "EnvSSO"
}
HTTP 200


# Group lists are empty; scopes and claim path are back to their defaults.
GET {{base_url}}/api/admin/settings/oidc
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.scopes" == "openid profile email"
jsonpath "$.admin_groups" == ""
jsonpath "$.groups_claim" == "groups"
jsonpath "$.allowed_groups" == ""
