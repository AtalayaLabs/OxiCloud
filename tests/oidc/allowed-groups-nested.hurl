# Phase E of run-sso-only.sh (#1001): OXICLOUD_OIDC_GROUPS_CLAIM=roles[].group_name,
# OXICLOUD_OIDC_ALLOWED_GROUPS=nested-members. The fake IdP's flat `groups`
# claim is ["admin-users"]; only the nested `roles[].group_name` carries
# nested-members, so a successful login proves the configured path was read.

POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
nested_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{nested_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"
