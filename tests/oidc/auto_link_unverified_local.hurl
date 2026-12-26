# SSO auto-link must not trust an address nobody confirmed.
#
# Regression: anyone could register the victim's address with their own
# password and wait. The victim's first SSO login was linked to that account
# by email (inheriting the group-mapped role) while the attacker's password
# kept working. The allowed counterpart, a verified local account that still
# auto-links, is pinned in link_unlink.hurl Step 9.

POST {{base_url}}/api/auth/register
Content-Type: application/json
{
  "email": "squatted@oxicloud.local",
  "username": "squatter",
  "password": "TestPassword1!"
}
HTTP 200

POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{ "sub": "sub-squatted-victim" }
HTTP 200

POST {{oidc_issuer}}/control/set-email
Content-Type: application/json
{ "email": "squatted@oxicloud.local" }
HTTP 200

# The victim signs in with SSO: a clear refusal, no session.
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: true
location-trusted: true
HTTP 200
[Asserts]
url matches "/login\\?login_error=auto_link_local_email_unverified$"

# The squatted account is still a plain, unlinked user.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "squatter", "password": "TestPassword1!" }
HTTP 200
[Captures]
squatter_token: jsonpath "$.access_token"

GET {{base_url}}/api/auth/me
Authorization: Bearer {{squatter_token}}
HTTP 200
[Asserts]
jsonpath "$.full.user.username" == "squatter"
jsonpath "$.full.user.role" == "user"
jsonpath "$.full.federation_kind" not exists

# Back to the default identity for the files that follow.
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}
HTTP 200

POST {{oidc_issuer}}/control/set-email
Content-Type: application/json
{}
HTTP 200
