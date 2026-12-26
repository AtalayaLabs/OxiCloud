# Phase D of run-sso-only.sh (#1001): OXICLOUD_OIDC_ALLOWED_GROUPS=admin-users,
# default groups claim. Same DB as Phase B, so oidc_user (admin) exists.
# Drives the fake IdP's groups via /control/set-groups.


# Allowed: the fake IdP emits groups ["admin-users"].
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
allowed_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{allowed_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.username" == "oidc_user"


# Existing user dropped from the group in the IdP: refused even though the
# account exists, so the gate runs before the user lookup. Also pins the
# /login loop-guard for login_error= under auto_redirect (else this loops).
POST {{oidc_issuer}}/control/set-groups
Content-Type: application/json
{ "groups": ["someone-else"] }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Asserts]
url matches "^{{base_url}}/login\\?login_error=group_not_allowed$"


# Unknown user outside the group: refused, and no account is created.
# sub-user-without-picture has its own email/username, so it would JIT.
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{ "sub": "sub-user-without-picture" }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Asserts]
url matches "^{{base_url}}/login\\?login_error=group_not_allowed$"


# Still signed in as oidc_user from the first login (a refused callback
# leaves cookies alone).
GET {{base_url}}/api/admin/users?limit=500

HTTP 200
[Asserts]
jsonpath "$.users[*].user.username" contains "oidc_user"
jsonpath "$.users[*].user.username" not contains "oidcnopicture"


# Control: the same user in the allowed group is provisioned, so the
# refusal above was the gate and not a broken fixture.
POST {{oidc_issuer}}/control/set-groups
Content-Type: application/json
{}

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
jit_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{jit_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.username" == "oidcnopicture"


# Groups that could not be fetched are not an allowed group: refused.
POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{ "status": 503 }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Asserts]
url matches "^{{base_url}}/login\\?login_error=groups_claim_missing$"


POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{}

HTTP 200


# Reset the IdP for later phases (set-sub also clears the OP session).
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}

HTTP 200
