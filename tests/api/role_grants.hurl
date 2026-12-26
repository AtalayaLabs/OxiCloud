# =============================================================
# OxiCloud — D-Prep: role_grants dual-write + new wire format
# =============================================================
# Pins the D-Prep refactor behaviours that don't fit naturally into
# the existing `grants.hurl` (which is API-shape-focused). Specifically:
#
#   1. Wire-format role names:
#        - "owner" is accepted on POST and emitted on response
#        - "admin" is REJECTED with 422 (compat alias retired in the
#          cleanup PR — see Step 6a)
#
#   2. Role-keyed write proof: granting a role and then exercising a
#      permission from its bundle works → proves the row landed in
#      `storage.role_grants` and the engine read path expands the
#      bundle correctly (see `folder_cascade_grant_exists`).
#
#   3. Atomic role updates via PUT /api/grants/role — the role flips
#      in a single SQL update (no DELETE+INSERT race window).
#
#   4. Clean revoke: DELETE /api/grants/{id} clears role_grants too.
#
# Self-contained: creates its own users, folders, and files so it
# can run in any position relative to other test files.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — admin login + home folder lookup
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"
admin_user_id: jsonpath "$.user.full.user.id"

GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
admin_home_id: jsonpath "$[0].id"


# ─────────────────────────────────────────────────────────────
# Step 2 — Create two fresh test users (renee, sam) so this file
#           doesn't depend on cross-file fixtures. Use the
#           legacy-compat path that POSTs to /api/admin/users.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "renee", "password": "ReneePassword1!", "email": "renee@example.com", "role": "user" }

HTTP 201
[Captures]
renee_user_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "sam", "password": "SamPassword1!", "email": "sam@example.com", "role": "user" }

HTTP 201
[Captures]
sam_user_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "renee", "password": "ReneePassword1!" }

HTTP 200
[Captures]
renee_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "sam", "password": "SamPassword1!" }

HTTP 200
[Captures]
sam_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 3 — admin creates a folder "role-grants-test" + a file
#          inside it to use as the authz target throughout the file.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "role-grants-test", "parent_id": "{{admin_home_id}}" }

HTTP 201
[Captures]
test_folder_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{test_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
test_file_id: jsonpath "$.id"

# Rename immediately so subsequent throwaway uploads of `hello.txt`
# to the same folder don't 409. Each throwaway upload below applies
# the same pattern (upload → rename → use) to keep the namespace
# clean for the next one.
PUT {{base_url}}/api/files/{{test_file_id}}/rename
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "step3-anchor.txt" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 4 — Grant renee role="owner" on the folder. New wire format.
#          Response should echo back the canonical name.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{renee_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "owner"
}

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 5 — Dual-write proof: renee (now Owner of the folder) can
#          DELETE a file inside it. Owner's bundle includes Delete;
#          the engine reads from role_grants → if dual-write didn't
#          land the row, the cascade query returns empty and the
#          delete is refused.
#
#          We upload + delete a throwaway file to avoid removing the
#          test_file we'll need for later steps.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{test_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
throwaway_file_id: jsonpath "$.id"

# Rename so subsequent uploads in this folder don't 409 on "hello.txt".
PUT {{base_url}}/api/files/{{throwaway_file_id}}/rename
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "renee-throwaway.txt" }

HTTP 200


DELETE {{base_url}}/api/files/{{throwaway_file_id}}
Authorization: Bearer {{renee_token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 6a — Reject the legacy "admin" string. The cleanup PR
#          retired the `#[serde(alias = "admin")]` compat shim on
#          `RoleDto::Owner`; the deserialiser now refuses it with 422.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{sam_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "admin"
}

HTTP 422


# ─────────────────────────────────────────────────────────────
# Step 6b — Grant sam Owner with the canonical role string.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{sam_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "owner"
}

HTTP 201
[Captures]
# The single role-keyed Grant returned in `.grants[0]` is the
# `storage.role_grants` row id. Step 10's revoke uses it to
# `clear_role` and wipe the row.
sam_grant_id: jsonpath "$.grants[0].id"


# Sam should now have Owner-equivalent access — Delete works.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{test_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
sam_throwaway_id: jsonpath "$.id"

PUT {{base_url}}/api/files/{{sam_throwaway_id}}/rename
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "sam-throwaway.txt" }

HTTP 200


DELETE {{base_url}}/api/files/{{sam_throwaway_id}}
Authorization: Bearer {{sam_token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 7 — Atomic role update: demote renee from Owner to Viewer
#          via PUT /api/grants/role. Single SQL UPDATE on
#          role_grants — no DELETE+INSERT race.
#
#          After: renee can still Read but should be refused Delete.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/grants/role
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{renee_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "viewer"
}

HTTP 200


# Renee can still read the file (Viewer's bundle includes Read).
GET {{base_url}}/api/files/{{test_file_id}}
Authorization: Bearer {{renee_token}}

HTTP 200


# Renee CANNOT delete — Viewer's bundle excludes Delete; the
# folder_cascade_grant_exists query for Delete returns empty.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{test_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
post_demote_file_id: jsonpath "$.id"

PUT {{base_url}}/api/files/{{post_demote_file_id}}/rename
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "post-demote.txt" }

HTTP 200


DELETE {{base_url}}/api/files/{{post_demote_file_id}}
Authorization: Bearer {{renee_token}}

HTTP *
[Asserts]
status >= 400
status <  500


# ─────────────────────────────────────────────────────────────
# Step 8 — Promote renee back to Editor (one role change, atomic)
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/grants/role
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{renee_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "editor"
}

HTTP 200


# Editor's bundle includes Update — renaming a file should work.
PUT {{base_url}}/api/files/{{post_demote_file_id}}/rename
Authorization: Bearer {{renee_token}}
Content-Type: application/json
{ "name": "renamed-by-renee.txt" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 8b — #640: a past expiry is refused on both grant doors.
#           It used to answer 201/200 and cut renee off at once.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{renee_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "editor",
  "expires_at": "2020-01-01T00:00:00Z"
}

HTTP 400


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{renee_user_id}}" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "editor",
  "expires_at": "2020-01-01T00:00:00Z"
}

HTTP 400


GET {{base_url}}/api/files/{{test_file_id}}
Authorization: Bearer {{renee_token}}

HTTP 200


# A lapsed grant keeps the expiry it has when only its role changes; any
# other past date is refused.
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{sam_user_id}}" },
  "resource": { "type": "file", "id": "{{test_file_id}}" },
  "role": "viewer",
  "expires_at": "{{newDate}}"
}

HTTP 201
[Captures]
lapsed_expiry: jsonpath "$.grants[0].expires_at"


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "user", "id": "{{sam_user_id}}" },
  "resource": { "type": "file", "id": "{{test_file_id}}" },
  "role": "editor",
  "expires_at": "{{lapsed_expiry}}"
}

HTTP 200


# An email invitation is refused before the account is provisioned.
POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "subject": { "type": "email", "email": "past-expiry@externalcompany.com" },
  "resource": { "type": "folder", "id": "{{test_folder_id}}" },
  "role": "viewer",
  "expires_at": "2020-01-01T00:00:00Z"
}

HTTP 400


GET {{base_url}}/api/admin/users?limit=500
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body not contains "past-expiry@externalcompany.com"


# ─────────────────────────────────────────────────────────────
# Step 9 — My Shares response shape: the outgoing-resources endpoint
#          must emit role strings from the new roster ("viewer" /
#          "editor" / "owner"), never the legacy "admin".
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/grants/outgoing/resources
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
# The response body MUST contain "owner" (sam's role) and "editor"
# (renee's current role after the promote). It MUST NOT contain the
# legacy "admin" role string for any grant emitted by the server.
body contains "\"role\":\"owner\""
body contains "\"role\":\"editor\""
body not contains "\"role\":\"admin\""


# ─────────────────────────────────────────────────────────────
# Step 9b — §7: the sort parameter is `order_by`, not `sort_by`.
# ─────────────────────────────────────────────────────────────
# These two grant listings were the ONLY paged endpoints that had
# reached the wire calling it `sort_by`; every other one (folders,
# trash, recent, favorites, search, photos) already said `order_by`.
# Renamed with no deprecation window — same call as §6, since the API
# is recent and the SPA is its only consumer.
#
# `/shared` ("My Shares", `fetchMyShares`) is this outgoing endpoint;
# `/shared-with-me` is the incoming one below. They accept DIFFERENT
# value sets, which is why each handler validates its own.
GET {{base_url}}/api/grants/outgoing/resources?order_by=first_shared_at
Authorization: Bearer {{admin_token}}

HTTP 200


# An unknown value is refused, and the error names what is accepted —
# so a client that sends a retired value learns which ones exist rather
# than silently getting the default order.
GET {{base_url}}/api/grants/outgoing/resources?order_by=definitely-not-an-axis
Authorization: Bearer {{admin_token}}

HTTP 400
[Asserts]
body contains "first_shared_at"


# THE regression pin for the rename. `sort_by` must now be an unknown
# query parameter, which serde ignores — so even a garbage value is
# accepted and the endpoint falls back to its default order. If someone
# ever re-adds `sort_by` as an alias, this starts returning 400 and
# fails here, which is exactly the signal we want: the old name must be
# gone, not quietly tolerated alongside the new one.
GET {{base_url}}/api/grants/outgoing/resources?sort_by=definitely-not-an-axis
Authorization: Bearer {{admin_token}}

HTTP 200


# Same contract on the incoming endpoint (`/shared-with-me`), whose
# accepted set differs — `granted_at` is its default, and `granted_by`
# drives swimlane grouping.
GET {{base_url}}/api/grants/incoming/resources?order_by=granted_by
Authorization: Bearer {{admin_token}}

HTTP 200


GET {{base_url}}/api/grants/incoming/resources?order_by=definitely-not-an-axis
Authorization: Bearer {{admin_token}}

HTTP 400
[Asserts]
body contains "granted_at"


# ─────────────────────────────────────────────────────────────
# Step 9c — §7 part 3f: the two sets are DISJOINT and enforced.
# ─────────────────────────────────────────────────────────────
# This is the property the old shared `SharedWithMeQuery` could not
# express. Both endpoints extracted ONE struct with
# `order_by: Option<String>`, and each handler validated its own set by
# hand — so the sets existed only as `matches!` guards in prose, which
# is how the plan's spec came to list two of the four values the
# incoming endpoint actually accepts.
#
# Each endpoint now has its own query type and its own enum, so an axis
# that is valid on the SIBLING endpoint is refused here. Neither of the
# four requests below could have been written against the old shape:
# every one of these values was "valid" to the shared struct and only
# the handler's guard distinguished them.

# `first_shared_at` / `subject` / `role` are OUTGOING-only.
GET {{base_url}}/api/grants/incoming/resources?order_by=first_shared_at
Authorization: Bearer {{admin_token}}

HTTP 400


GET {{base_url}}/api/grants/incoming/resources?order_by=subject
Authorization: Bearer {{admin_token}}

HTTP 400


# `granted_at` / `granted_by` are INCOMING-only — `granted_at` being
# the sharper case, since it is the incoming DEFAULT and so the value
# most likely to be sent to the wrong endpoint by a copy-paste.
GET {{base_url}}/api/grants/outgoing/resources?order_by=granted_at
Authorization: Bearer {{admin_token}}

HTTP 400


GET {{base_url}}/api/grants/outgoing/resources?order_by=granted_by
Authorization: Bearer {{admin_token}}

HTTP 400


# `name` and `type` are the only overlap, and must still work on BOTH.
GET {{base_url}}/api/grants/incoming/resources?order_by=type
Authorization: Bearer {{admin_token}}

HTTP 200


GET {{base_url}}/api/grants/outgoing/resources?order_by=type
Authorization: Bearer {{admin_token}}

HTTP 200


# The outgoing-only axes still serve pages on their own endpoint, so the
# 400s above are the enum rejecting a cross-set value rather than those
# axes being broken.
GET {{base_url}}/api/grants/outgoing/resources?order_by=role
Authorization: Bearer {{admin_token}}

HTTP 200


GET {{base_url}}/api/grants/outgoing/resources?order_by=subject
Authorization: Bearer {{admin_token}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# Step 10 — Revoke: removing sam's grant. `engine.revoke()` DELETEs
#           the single `storage.role_grants` row by id.
#
#           After: sam's Delete attempt should be refused (proof
#           the role_grants row is gone — the cascade query for
#           Delete returns empty because sam has no row pointing
#           at this folder).
# ─────────────────────────────────────────────────────────────

# sam_grant_id was captured at Step 6b from the create response.
DELETE {{base_url}}/api/grants/{{sam_grant_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# Post-revoke: sam can no longer Delete in this folder.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{test_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
post_revoke_file_id: jsonpath "$.id"

PUT {{base_url}}/api/files/{{post_revoke_file_id}}/rename
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "post-revoke.txt" }

HTTP 200


DELETE {{base_url}}/api/files/{{post_revoke_file_id}}
Authorization: Bearer {{sam_token}}

HTTP *
[Asserts]
status >= 400
status <  500


# ─────────────────────────────────────────────────────────────
# Step 11 — Teardown: clean up users + folder so this file
#            leaves no residue for the storage_cleanup_check.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/folders/{{test_folder_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

DELETE {{base_url}}/api/admin/users/{{renee_user_id}}
Authorization: Bearer {{admin_token}}
HTTP 200

DELETE {{base_url}}/api/admin/users/{{sam_user_id}}
Authorization: Bearer {{admin_token}}
HTTP 200
