# Links — NC Login Flow v2 pairing in auto mode
#
# Links replace `user~<drive>` logins, which Basic auth refuses in auto mode. The
# grant page offered every drive and minted `admin~<uuid>` for a non-home one: a
# credential that paired fine and then got 401 on every request.


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_user_id: jsonpath "$.user.full.user.id"
csrf_token: cookie "oxicloud_csrf"


POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "lk-pairing-fixture",
  "owner": { "type": "user", "id": "{{admin_user_id}}" }
}

HTTP 201
[Captures]
other_drive_id: jsonpath "$.id"


POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
poll_token: jsonpath "$.poll.token"
flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


# Only the home drive is offered, so the grant page shows no drive choice.
GET {{base_url}}/api/auth/pending-flow/{{flow_token}}/options

HTTP 200
[Asserts]
jsonpath "$.drives" count == 1
jsonpath "$.drives[0].is_home" == true
jsonpath "$.drives[*].id" not contains "{{other_drive_id}}"


# A drive the page never offered is refused, not minted into a dead credential.
POST {{base_url}}/api/auth/pending-flow/{{flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{ "drive_id": "{{other_drive_id}}" }

HTTP 400
[Asserts]
jsonpath "$.error_type" == "PendingFlowDriveNotOffered"


POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 404


# The default grant still pairs, with the bare login name.
POST {{base_url}}/api/auth/pending-flow/{{flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{}

HTTP 200
[Asserts]
jsonpath "$.login_name" == "{{username}}"


POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 200
[Captures]
app_password: jsonpath "$.appPassword"
[Asserts]
jsonpath "$.loginName" == "{{username}}"


PROPFIND {{base_url}}/remote.php/dav/files/{{username}}/
Depth: 0
[BasicAuth]
{{username}}: {{app_password}}

HTTP 207
