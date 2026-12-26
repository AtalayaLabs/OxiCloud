# The admin role of a returning SSO user whose groups come from UserInfo.
# Once UserInfo was down for one login, "no groups known" was read as "no
# groups", and the admin was demoted. Runs after oidc.hurl, which provisions
# oidc_user; server-with-oidc.env maps the group admin-users to admin.


POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}

HTTP 200


POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{ "status": 0 }

HTTP 200


# Groups from UserInfo: admin.
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
ok_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{ok_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "admin"


# Pin: an outage proves nothing, the role stays.
POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{ "status": 503 }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
outage_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{outage_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "admin"


# A refusal would come back at every login and must not keep a removed admin.
POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{ "status": 403 }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
refused_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{refused_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "user"


POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{ "status": 0 }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
back_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{back_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "admin"


# Removed from the group in the IdP: demoted.
POST {{oidc_issuer}}/control/set-groups
Content-Type: application/json
{ "groups": ["someone-else"] }

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
removed_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{removed_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "user"


# Reset the IdP for later files.
POST {{oidc_issuer}}/control/set-groups
Content-Type: application/json
{}

HTTP 200


POST {{oidc_issuer}}/control/userinfo-groups
Content-Type: application/json
{}

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true

HTTP 200
[Captures]
reset_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{reset_code}}" }

HTTP 200
[Asserts]
jsonpath "$.user.full.user.role" == "admin"
