# =============================================================
# OxiCloud — WebDAV drive-scoped lock isolation & unmapped LOCK
# =============================================================
# Regression pin for #915:
#
#   1. Drive isolation: WebDAV locks used to be keyed by bare DB path
#      (`"Personal/<name>"`) with no `drive_id`. Because every user's
#      personal drive shares the `"Personal"` root prefix, a lock held
#      by one user caused `423 Locked` on PUT/DELETE for the same
#      relative path in every other user's drive. Locks are now keyed
#      by `(drive_id, db_path)`, and bare `/webdav/` resolves through
#      `resolve_webdav_scope_or_405` so a `Depth: infinity` root lock
#      protects the caller's own drive without affecting anyone else.
#
#   2. Cross-drive refresh guard: `LOCK` refresh (`If: (<token>)`)
#      rejects a token belonging to another drive with `412`.
#
#   3. Unmapped URL `LOCK` (RFC 4918 §9.10.4): locking a non-existent
#      file now creates an empty 0-byte resource and returns `201`
#      (previously returned `200` and left `GET` answering `404`).
#
# Self-contained: creates `wlock_bob`, cleans up all files, locks,
# trash, and the fixture user before exiting.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — Admin login + provision fixture user `wlock_bob`
# ─────────────────────────────────────────────────────────────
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
  "username": "wlock_bob",
  "password": "WlockBobPassword1!",
  "email":    "wlock_bob@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "wlock_bob", "password": "WlockBobPassword1!" }

HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 2 — Both users PUT `/webdav/lk-iso.txt` (same relative
#          DB path `"Personal/lk-iso.txt"`, two different drives)
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{admin_token}}
Content-Type: text/plain
`admin initial`

HTTP 201


PUT {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}
Content-Type: text/plain
`bob initial`

HTTP 201


# ─────────────────────────────────────────────────────────────
# Step 3 — Bob locks `/webdav/lk-iso.txt`. Bob's own drive MUST
#          enforce the lock (423), while admin's identical path
#          MUST stay completely unaffected (PUT → 204, DELETE → 204).
# ─────────────────────────────────────────────────────────────
LOCK {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>wlock_bob</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
bob_file_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"


# Sanity: Bob's own unlocked PUT is rejected with 423.
PUT {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}
Content-Type: text/plain
`bob blocked`

HTTP 423


# Regression pin (#915): Admin's PUT to the same relative path
# succeeds instead of returning 423 Locked.
PUT {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{admin_token}}
Content-Type: text/plain
`admin updated while bob locked`

HTTP 204


# Cross-drive lock refresh with Bob's token → 412 Precondition Failed.
LOCK {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{admin_token}}
If: (<{{bob_file_lock}}>)
Timeout: Second-120

HTTP 412


# Admin UNLOCK of Bob's token → 404 anti-enum (owner-only rule preserved).
UNLOCK {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{admin_token}}
Lock-Token: <{{bob_file_lock}}>

HTTP 404


# Regression pin (#915): Admin's DELETE succeeds instead of 423 Locked.
DELETE {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{admin_token}}

HTTP 204


# Release Bob's file lock.
UNLOCK {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}
Lock-Token: <{{bob_file_lock}}>

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 4 — Depth: infinity lock on `/webdav/` root is scoped to
#          the caller's own default drive (protects Bob, never
#          blocks Admin).
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/webdav/lk-root-check.txt
Authorization: Bearer {{admin_token}}
Content-Type: text/plain
`admin root check`

HTTP 201


LOCK {{base_url}}/webdav/
Authorization: Bearer {{bob_token}}
Depth: infinity
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>wlock_bob</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
bob_root_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"


# Bob's own child PUT without token is blocked by Bob's root lock.
PUT {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}
Content-Type: text/plain
`blocked by own root lock`

HTTP 423


# Admin's child PUT is untouched by Bob's root lock.
PUT {{base_url}}/webdav/lk-root-check.txt
Authorization: Bearer {{admin_token}}
Content-Type: text/plain
`admin unaffected by bob root lock`

HTTP 204


UNLOCK {{base_url}}/webdav/
Authorization: Bearer {{bob_token}}
Lock-Token: <{{bob_root_lock}}>

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 5 — RFC 4918 §9.10.4: LOCK on an unmapped URL returns
#          201 Created and materialises an empty locked resource.
# ─────────────────────────────────────────────────────────────
LOCK {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>admin</D:owner>
</D:lockinfo>
```

HTTP 201
[Asserts]
header "Lock-Token" exists
[Captures]
unmapped_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"


# GET immediately sees the empty 0-byte resource (pre-fix returned 404).
GET {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
bytes count == 0


# Writing without the lock token is rejected with 423.
PUT {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}
Content-Type: text/plain
`missing lock token`

HTTP 423


# Writing with the lock token populates the resource (204 on existing file).
PUT {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}
If: (<{{unmapped_lock}}>)
Content-Type: text/plain
`populated via lock`

HTTP 204


GET {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body == "populated via lock"


UNLOCK {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}
Lock-Token: <{{unmapped_lock}}>

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 5b — Extensionless unmapped LOCK followed by PNG PUT must
#           refresh mime_type from application/octet-stream to
#           image/png (rather than freezing the empty placeholder's
#           fallback type).
# ─────────────────────────────────────────────────────────────
LOCK {{base_url}}/webdav/lk-scan
Authorization: Bearer {{admin_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>admin</D:owner>
</D:lockinfo>
```

HTTP 201
[Captures]
scan_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"


PUT {{base_url}}/webdav/lk-scan
Authorization: Bearer {{admin_token}}
If: (<{{scan_lock}}>)
Content-Type: image/png
file,fixtures/green-image.png;

HTTP 204


HEAD {{base_url}}/webdav/lk-scan
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
header "Content-Type" contains "image/png"


UNLOCK {{base_url}}/webdav/lk-scan
Authorization: Bearer {{admin_token}}
Lock-Token: <{{scan_lock}}>

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 5c — LOCK on an existing NFC folder via its NFD URL must
#           match the folder (200 OK, collection href) instead of
#           treating it as unmapped and creating an empty file.
# ─────────────────────────────────────────────────────────────
MKCOL {{base_url}}/webdav/lk-%C3%A0
Authorization: Bearer {{admin_token}}

HTTP 201


LOCK {{base_url}}/webdav/lk-a%CC%80
Authorization: Bearer {{admin_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>admin</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
nfd_folder_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"


UNLOCK {{base_url}}/webdav/lk-a%CC%80
Authorization: Bearer {{admin_token}}
Lock-Token: <{{nfd_folder_lock}}>

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 6 — Cleanup
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/webdav/lk-root-check.txt
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/webdav/lk-unmapped.txt
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/webdav/lk-scan
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/webdav/lk-%C3%A0
Authorization: Bearer {{admin_token}}

HTTP 204


DELETE {{base_url}}/webdav/lk-iso.txt
Authorization: Bearer {{bob_token}}

HTTP 204


DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/trash/empty
Authorization: Bearer {{bob_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{bob_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
