# =============================================================
# OxiCloud — DAV collection create honours the Request-URI
# =============================================================
# Regression pin: MKCALENDAR and CardDAV extended MKCOL took the
# last URI segment as a display name only and created the
# collection under a fresh server UUID. Every lookup parses the
# collection segment as a UUID, so the new collection was not at
# the URI the client created it at (RFC 4918 §9.3, RFC 4791
# §5.3.1):
#   * a PUT into the address book just made by MKCOL got 400;
#   * a retried MKCALENDAR silently made a second calendar
#     instead of 405.
# Fix: dav_paths::collection_id_for_create / resolve_collection_path
# map a named segment to an id derived from (caller, segment) and
# use a client-chosen UUID segment verbatim.
#
# Each section DELETEs its collection first and last so a re-run
# against the same database starts clean (the derived id is
# stable by design).
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
token: jsonpath "$.access_token"


# ─── CalDAV: named calendar ──────────────────────────────────
DELETE {{base_url}}/caldav/{{username}}/req-uri-cal
Authorization: Bearer {{token}}
HTTP *

MKCALENDAR {{base_url}}/caldav/{{username}}/req-uri-cal/
Authorization: Bearer {{token}}
HTTP 201

# Same URI again: the collection exists → 405, not a duplicate.
MKCALENDAR {{base_url}}/caldav/{{username}}/req-uri-cal/
Authorization: Bearer {{token}}
HTTP 405

# The calendar answers at the URI it was created at.
PROPFIND {{base_url}}/caldav/{{username}}/req-uri-cal/
Authorization: Bearer {{token}}
Depth: 0
HTTP 207
[Asserts]
body contains "/caldav/{{username}}/req-uri-cal/"

PUT {{base_url}}/caldav/{{username}}/req-uri-cal/req-uri-ev.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//OxiCloud//req-uri//EN
BEGIN:VEVENT
UID:req-uri-ev
DTSTAMP:20260101T000000Z
DTSTART:20260101T100000Z
DTEND:20260101T110000Z
SUMMARY:Request-URI pin
END:VEVENT
END:VCALENDAR
```
HTTP 201

GET {{base_url}}/caldav/{{username}}/req-uri-cal/req-uri-ev.ics
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body contains "SUMMARY:Request-URI pin"

# Exactly one calendar with that name exists. Body regex, not
# `jsonpath ... count` (see calendar_rest.hurl: Hurl >= 8.1 turns a
# one-element filter result into a scalar).
GET {{base_url}}/api/calendars
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body contains "\"name\":\"req-uri-cal\""
body not matches "(?s)\"name\":\"req-uri-cal\".*\"name\":\"req-uri-cal\""

DELETE {{base_url}}/caldav/{{username}}/req-uri-cal
Authorization: Bearer {{token}}
HTTP 204


# ─── CalDAV: client-chosen UUID (DAVx5 / Apple shape) ────────
DELETE {{base_url}}/caldav/{{username}}/0b7c1f4e-5d2a-4e6b-9c3d-8a1f2e3d4c5b
Authorization: Bearer {{token}}
HTTP *

MKCALENDAR {{base_url}}/caldav/{{username}}/0b7c1f4e-5d2a-4e6b-9c3d-8a1f2e3d4c5b/
Authorization: Bearer {{token}}
HTTP 201

GET {{base_url}}/api/calendars
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body contains "\"id\":\"0b7c1f4e-5d2a-4e6b-9c3d-8a1f2e3d4c5b\""

DELETE {{base_url}}/caldav/{{username}}/0b7c1f4e-5d2a-4e6b-9c3d-8a1f2e3d4c5b
Authorization: Bearer {{token}}
HTTP 204


# ─── CalDAV: targets that are not a calendar URI ─────────────
# The home already exists.
MKCALENDAR {{base_url}}/caldav/{{username}}/
Authorization: Bearer {{token}}
HTTP 405

# Calendars do not nest.
MKCALENDAR {{base_url}}/caldav/{{username}}/a/b/
Authorization: Bearer {{token}}
HTTP 409


# ─── CardDAV: named address book ─────────────────────────────
DELETE {{base_url}}/carddav/{{username}}/req-uri-ab
Authorization: Bearer {{token}}
HTTP *

MKCOL {{base_url}}/carddav/{{username}}/req-uri-ab/
Authorization: Bearer {{token}}
HTTP 201

MKCOL {{base_url}}/carddav/{{username}}/req-uri-ab/
Authorization: Bearer {{token}}
HTTP 405

# Was 400: the address book id "req-uri-ab" is not a UUID.
PUT {{base_url}}/carddav/{{username}}/req-uri-ab/req-uri-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:req-uri-card
FN:Request URI
N:URI;Request;;;
END:VCARD
```
HTTP 201

GET {{base_url}}/carddav/{{username}}/req-uri-ab/req-uri-card.vcf
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body contains "FN:Request URI"

DELETE {{base_url}}/carddav/{{username}}/req-uri-ab
Authorization: Bearer {{token}}
HTTP 204
