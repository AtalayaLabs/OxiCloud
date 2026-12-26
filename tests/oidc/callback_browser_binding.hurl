# The OIDC callback only works in the browser that started the login.
#
# Regression: `state` alone was enough. A victim opening somebody else's
# callback URL was signed into that account, and replaying a used callback
# URL handed its live one-time login code to whoever sent it.
#
# The "other browser" is the server's second origin, 127.0.0.1: the jar holds
# the flow's cookie for localhost only.

GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false
HTTP 307
[Captures]
state: header "Location" regex "[?&]state=([a-f0-9]+)"
[Asserts]
header "Set-Cookie" contains "oxicloud_oidc_"
header "Set-Cookie" contains "HttpOnly"
header "Set-Cookie" contains "SameSite=Lax"
header "Set-Cookie" contains "Path=/api/auth/oidc;"

# 127.0.0.1 has no cookie for this flow: another browser, same server.
GET http://127.0.0.1:8087/api/auth/oidc/callback?code=anything&state={{state}}
[Options]
location: false
HTTP 307
[Asserts]
header "Location" == "http://127.0.0.1:8087/login?login_error=callback_denied"

# A complete login on the primary origin…
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false
HTTP 307
[Captures]
idp_url: header "Location"
used_state: header "Location" regex "[?&]state=([a-f0-9]+)"

GET {{idp_url}}
[Options]
location: true
location-trusted: true
HTTP 200
[Captures]
login_code: url regex "oidc_code=([a-f0-9]+)"

# …replayed from elsewhere gets no code…
GET http://127.0.0.1:8087/api/auth/oidc/callback?code=anything&state={{used_state}}
[Options]
location: false
HTTP 307
[Asserts]
header "Location" == "http://127.0.0.1:8087/login?login_error=callback_denied"

# …while the same browser's duplicate request still does (#510).
GET {{base_url}}/api/auth/oidc/callback?code=anything&state={{used_state}}
[Options]
location: false
HTTP 307
[Asserts]
header "Location" == "http://localhost:8087/login?oidc_code={{login_code}}"

# The login code is bound too: a planted /login?oidc_code=… link used to sign
# the victim into the attacker's account. Same answer as for an unknown code…
POST http://127.0.0.1:8087/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "unknown" }
HTTP 403
[Captures]
unknown_code_message: jsonpath "$.message"

POST http://127.0.0.1:8087/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{login_code}}" }
HTTP 403
[Asserts]
jsonpath "$.message" == {{unknown_code_message}}
header "Set-Cookie" not exists

# …and the refusal does not use the code up for the browser that earned it.
POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{login_code}}" }
HTTP 200
[Asserts]
jsonpath "$.access_token" exists
