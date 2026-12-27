# =============================================================
# OxiCloud — External file mounts over BOTH WebDAV surfaces
# =============================================================
# Regression pins for #792 and #794 (reported 2026-10-06):
#
#   #792  PROPFIND Depth:1 on a mount directory listed the files but
#         no subdirectories — the keyset folder listing
#         (`FolderService::list_folders_batch_with_perms`) had lost
#         its external-mount branch in the keyset refactor while the
#         file half kept it.
#   #794  Every path BELOW a mount root 404'd on `/webdav/…` and on
#         `/remote.php/dav/files/{user}/…`: the handlers resolved
#         paths through the DB-only PathResolver without the
#         mount-aware fallback, and then ran `Uuid::parse_str` on the
#         resolved `ext:` id before the permission check.
#
# Shape: create a writable local_fs mount on /tmp (present on every
# runner), mkdir a subdirectory THROUGH the mount (REST, mount root is
# a real UUID so this path always worked), upload a file into the
# mount root, then pin — per surface — Depth:1 on the mount root lists
# the subdirectory, PROPFIND on the subdirectory is 207, GET/HEAD of
# the file return the bytes, and a Range GET is honoured (206). Cleanup
# deletes the created entries (mount deletes are permanent — no trash)
# and the mount itself.
#
# DAV surfaces refuse the account password; an app password is minted
# first. Requires OXICLOUD_ENABLE_EXTERNAL_MOUNTS=true (server.env).
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


GET {{base_url}}/api/drives
Authorization: Bearer {{token}}

HTTP 200
[Captures]
drive_id: jsonpath "$[0].id"
[Asserts]
jsonpath "$[0].kind" == "personal"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{token}}
Content-Type: application/json
{ "label": "external_mounts_webdav hurl" }

HTTP 200
[Captures]
ap_id: jsonpath "$.id"
ap_pw: jsonpath "$.password"


# ─────────────────────────────────────────────────────────────
# Setup — writable mount on /tmp, a subdirectory and a file in it.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/external-mounts
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "hurl-dav-mount", "host_path": "{{mount_webdav_root}}", "read_only": false, "drive_id": "{{drive_id}}" }

HTTP 201
[Captures]
mount_id: jsonpath "$.mount_folder_id"


# Leftovers from an aborted earlier run would make the mkdir below fail;
# /tmp outlives the test DB, so sweep first (404 when clean).
DELETE {{base_url}}/webdav/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP *


DELETE {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP *


POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "hurl-dav-sub", "parent_id": "{{mount_id}}" }

HTTP 201
[Captures]
sub_id: jsonpath "$.id"
[Asserts]
jsonpath "$.id" startsWith "ext:"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{mount_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"
[Asserts]
jsonpath "$.id" startsWith "ext:"
jsonpath "$.size" == 32


# ─────────────────────────────────────────────────────────────
# #792 — native WebDAV: Depth:1 on the mount root lists the subdir.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/webdav/hurl-dav-mount/
Depth: 1
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 207
[Asserts]
body contains "hurl-dav-sub"
body contains "hello.txt"
body contains "<D:collection/>"
# content_modified_at over an external mount — WebDAV half of the pair
# whose REST half lives in `external_mounts_rest.hurl`.
#
# `hello-mtime.txt` is seeded by `run.sh::seed_mount_fixtures` with a
# FIXED mtime of 2021-01-01T12:00:00Z (`TZ=UTC touch -t`), which no API
# call could set: the local provider only READS `meta.modified()`
# (`local_fs_mount_provider.rs:163,258`) and has no write path for file
# times. So this pins that a mount file's `getlastmodified` is the FILE's
# date off the host filesystem, not the date the server first saw it —
# and that it matches the instant REST reports for the same bytes.
#
# The href predicate scopes to the one response among several in the
# Depth:1 multistatus; same shape as the `displayname` predicate in
# `caldav_shared_roles.hurl`, with `contains()` because the href is a
# full path.
#
# The ` GMT` / ` +0000` alternation matches the other DAV date assertions
# in this suite — both are valid RFC 1123 and the emitter has used each.
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{mount_mtime_file}}')]//*[local-name()='getlastmodified'])" matches "^Fri, 0?1 Jan 2021 12:00:00 (GMT|\\+0000)$"


# ─────────────────────────────────────────────────────────────
# #794 — native WebDAV: the subdirectory and the file resolve.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/
Depth: 0
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 207
[Asserts]
body contains "hurl-dav-sub"


PROPFIND {{base_url}}/webdav/hurl-dav-mount/hello.txt
Depth: 0
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 207
[Asserts]
body contains "hello.txt"
body contains "<D:getcontentlength>32</D:getcontentlength>"


HEAD {{base_url}}/webdav/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
header "Content-Length" == "32"
header "ETag" exists


GET {{base_url}}/webdav/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
header "Content-Length" == "32"
header "Accept-Ranges" == "bytes"
body == "Hello from OxiCloud Hurl tests.\n"


# Range reads go through the provider (206), the same way REST does.
GET {{base_url}}/webdav/hurl-dav-mount/hello.txt
Range: bytes=0-4
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 206
[Asserts]
header "Content-Length" == "5"
header "Content-Range" == "bytes 0-4/32"
body == "Hello"


# ─────────────────────────────────────────────────────────────
# Same pins on the NextCloud-compatible surface (the sync clients).
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/
Depth: 1
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 207
[Asserts]
body contains "hurl-dav-sub"
body contains "hello.txt"


PROPFIND {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/hurl-dav-sub/
Depth: 1
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 207


GET {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
header "Content-Length" == "32"
body contains "Hello"


HEAD {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# #919 — writes below a mount go to the provider. PUT used to answer 201
# and store a native `storage.files` row under the mount root: GET found
# it, no listing did, and nothing reached the disk.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/webdav/hurl-dav-mount/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
v1
```

HTTP 201
[Asserts]
header "ETag" exists


# Listed by the mount under an `ext:` id: the provider has it.
GET {{base_url}}/api/folders/{{mount_id}}/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name=='put.txt')].resource.id" startsWith "ext:"


GET {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "v1\n"


PUT {{base_url}}/webdav/hurl-dav-mount/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
v2
```

HTTP 204


GET {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "v2\n"


PUT {{base_url}}/webdav/hurl-dav-mount/put.txt
If-None-Match: *
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
v3
```

HTTP 412


# Below a subdirectory, and below a missing one.
PUT {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
sub
```

HTTP 201


PUT {{base_url}}/webdav/hurl-dav-mount/no-such-dir/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
x
```

HTTP 409


MKCOL {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/deep/
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 201


# MOVE: `Overwrite: F` keeps both files, `T` replaces the file, and a
# directory is never replaced.
MOVE {{base_url}}/webdav/hurl-dav-mount/put.txt
Destination: {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Overwrite: F
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 412


GET {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "sub\n"


MOVE {{base_url}}/webdav/hurl-dav-mount/put.txt
Destination: {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/deep
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 409


MOVE {{base_url}}/webdav/hurl-dav-mount/put.txt
Destination: {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


GET {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "v2\n"


GET {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 404


# Across the mount boundary: refused BEFORE the `Overwrite: T` delete, so
# the destination survives.
PUT {{base_url}}/webdav/hurl-919-native.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
native
```

HTTP 201


MOVE {{base_url}}/webdav/hurl-919-native.txt
Destination: {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 405


COPY {{base_url}}/webdav/hurl-919-native.txt
Destination: {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 405


GET {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "v2\n"


COPY {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
Destination: {{base_url}}/webdav/hurl-919-native.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 405


GET {{base_url}}/webdav/hurl-919-native.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "native\n"


DELETE {{base_url}}/webdav/hurl-919-native.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


# The same on the NextCloud surface.
PUT {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
nc1
```

HTTP 201


GET {{base_url}}/api/folders/{{mount_id}}/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name=='put.txt')].resource.id" startsWith "ext:"


PUT {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/put.txt
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
nc2
```

HTTP 204


GET {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "nc2\n"


MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/put.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/hurl-dav-sub/put.txt
Overwrite: F
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 412


MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/put.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/hurl-dav-sub/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


GET {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "nc2\n"


# Chunked upload: the assembling MOVE lands on the provider too.
MKCOL {{base_url}}/remote.php/dav/uploads/{{username}}/hurl-919
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{username}}/hurl-919/00001
Content-Type: text/plain
[BasicAuth]
{{username}}: {{ap_pw}}
```
chunked
```

HTTP 201


MOVE {{base_url}}/remote.php/dav/uploads/{{username}}/hurl-919/.file
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 201


GET {{base_url}}/api/folders/{{mount_id}}/resources
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name=='put.txt')].resource.id" startsWith "ext:"


GET {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body == "chunked\n"


DELETE {{base_url}}/webdav/hurl-dav-mount/put.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


# Clients that lock before they write (Windows, macOS, Office): a new name
# is reserved, an existing file is locked. Below a mount both used to be a 500.
LOCK {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
Content-Type: application/xml; charset=utf-8
[BasicAuth]
{{username}}: {{ap_pw}}
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>hurl-919</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
lock_token: header "Lock-Token"


PUT {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
[BasicAuth]
{{username}}: {{ap_pw}}
```
no token
```

HTTP 423


PUT {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
If: ({{lock_token}})
[BasicAuth]
{{username}}: {{ap_pw}}
```
with token
```

HTTP 201
[Captures]
locked_etag: header "ETag"


UNLOCK {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
Lock-Token: {{lock_token}}
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


LOCK {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
Content-Type: application/xml; charset=utf-8
[BasicAuth]
{{username}}: {{ap_pw}}
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>hurl-919</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
lock_token: header "Lock-Token"


UNLOCK {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
Lock-Token: {{lock_token}}
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


# An outdated `If-Match` changes nothing, the current one replaces the file.
PUT {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
If-Match: "outdated"
[BasicAuth]
{{username}}: {{ap_pw}}
```
stale
```

HTTP 412


PUT {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
If-Match: {{locked_etag}}
[BasicAuth]
{{username}}: {{ap_pw}}
```
matching
```

HTTP 204


GET {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 200
[Asserts]
body contains "matching"


DELETE {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/locked.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


LOCK {{base_url}}/webdav/hurl-dav-mount/locked-root.txt
Content-Type: application/xml; charset=utf-8
[BasicAuth]
{{username}}: {{ap_pw}}
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>hurl-919</D:owner>
</D:lockinfo>
```

HTTP 200
[Captures]
lock_token: header "Lock-Token"


UNLOCK {{base_url}}/webdav/hurl-dav-mount/locked-root.txt
Lock-Token: {{lock_token}}
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


LOCK {{base_url}}/webdav/hurl-dav-mount/no-such-dir/locked.txt
Content-Type: application/xml; charset=utf-8
[BasicAuth]
{{username}}: {{ap_pw}}
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>hurl-919</D:owner>
</D:lockinfo>
```

HTTP 409


# A path that does not exist below the mount is still a clean 404.
PROPFIND {{base_url}}/webdav/hurl-dav-mount/does-not-exist/
Depth: 0
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Cleanup — mount content first, through native WebDAV DELETE
# (`resolve_or_legacy` + `delete_*_with_perms`, mount-aware; mounts
# have no trash, so this is permanent), then the mount and the app
# password.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/webdav/hurl-dav-mount/hello.txt
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


DELETE {{base_url}}/webdav/hurl-dav-mount/hurl-dav-sub/
[BasicAuth]
{{username}}: {{ap_pw}}

HTTP 204


DELETE {{base_url}}/api/admin/external-mounts/{{mount_id}}
Authorization: Bearer {{token}}

HTTP 204


DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{token}}

HTTP *
