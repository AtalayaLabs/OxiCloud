# =============================================================
# OxiCloud – the NC chunk assembly MOVE enforces the quota
# =============================================================
# The MOVE wrote the assembled file without any quota check, so several
# sessions that each fit on their own ended up far over the envelope.
# Three sessions of 60 B are staged under a 100 B quota:
#   1. first MOVE (new file)            → 201
#   2. second MOVE (another new file)   → 507, nothing visible
#   3. third MOVE (overwrites file 1)   → 201, an overwrite pays its delta
# and a fourth one, with the chunk of 60 B sent again in several ways:
#   4. the MOVE stores exactly the chunks that were accepted
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "nc_chunk_quota",
  "password": "NcChunkQuotaPwd1!",
  "email":    "nc_chunk_quota@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
user_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nc_chunk_quota", "password": "NcChunkQuotaPwd1!" }

HTTP 200
[Captures]
user_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{user_token}}
Content-Type: application/json
{ "label": "nc_chunked_quota hurl test" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"


PUT {{base_url}}/api/admin/users/{{user_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 100 }

HTTP 200


# Stage all three sessions while the envelope is still empty.
MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-a
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-a/00001
[BasicAuth]
{{nc_username}}: {{nc_password}}
`aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa`

HTTP 201


MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-b
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-b/00001
[BasicAuth]
{{nc_username}}: {{nc_password}}
`bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb`

HTTP 201


MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-c
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-c/00001
[BasicAuth]
{{nc_username}}: {{nc_password}}
`cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc`

HTTP 201


# A reserved marker name is skipped by the listing, so it may not hold bytes.
PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-c/.assembled
[BasicAuth]
{{nc_username}}: {{nc_password}}
`x`

HTTP 400


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-c/.part-1
[BasicAuth]
{{nc_username}}: {{nc_password}}
`x`

HTTP 400


# 1 — fits.
MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-a/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-1.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


# The usage delta is applied in the background; the sweep makes it certain.
POST {{base_url}}/api/admin/jobs/usage_reconcile/trigger
Authorization: Bearer {{admin_token}}
[Options]
delay: 200ms

HTTP 200


# 2 — the pin: 60 used + 60 new > 100. This answered 201.
MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-b/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-2.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 507


GET {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-2.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 404


# 3 — same size over the existing file: no growth, still allowed.
MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-c/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-1.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


GET {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-1.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body contains "cccccccccc"


# Cleanup: a refused assembly keeps its chunks for a retry.
DELETE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-b
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


DELETE {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-1.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{user_token}}

HTTP 200


POST {{base_url}}/api/admin/jobs/usage_reconcile/trigger
Authorization: Bearer {{admin_token}}
[Options]
delay: 200ms

HTTP 200


# 4 — a refused resend leaves the chunk that was accepted before. It was
# deleted, and the MOVE stored the file without it and answered 201.
MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00001
Transfer-Encoding: chunked
[BasicAuth]
{{nc_username}}: {{nc_password}}
`dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd`

HTTP 201


# The same chunk again (a lost answer) replaces its bytes, it adds none.
PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00001
Transfer-Encoding: chunked
[BasicAuth]
{{nc_username}}: {{nc_password}}
`dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd`

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00001
[BasicAuth]
{{nc_username}}: {{nc_password}}
`dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd`

HTTP 201


# Without a Content-Length the size is only known after the transfer.
PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00002
Transfer-Encoding: chunked
[BasicAuth]
{{nc_username}}: {{nc_password}}
`eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee`

HTTP 507


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00001
Transfer-Encoding: chunked
[BasicAuth]
{{nc_username}}: {{nc_password}}
`xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`

HTTP 507


PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00002
[BasicAuth]
{{nc_username}}: {{nc_password}}
`eeeeeeeeeeeeeeeeeeeeeeeeeeeeee`

HTTP 201


# The chunks do not add up to the announced size: refused, and still there.
MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
OC-Total-Length: 120
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 400


MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
OC-Total-Length: ninety
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 400


# A session that exists is not created again, it would keep its chunks.
MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 405


# Deleting one chunk deleted the whole session.
PUT {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00003
[BasicAuth]
{{nc_username}}: {{nc_password}}
`x`

HTTP 201


DELETE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00003
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


DELETE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/00003
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 404


MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
OC-Total-Length: 90
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 201


# Finished, so there is nothing to finish again.
MOVE {{base_url}}/remote.php/dav/uploads/{{nc_username}}/quota-d/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
OC-Total-Length: 90
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 404


GET {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
body == "ddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"


DELETE {{base_url}}/remote.php/dav/files/{{nc_username}}/nc-quota-4.txt
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 204


DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{user_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{user_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
