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
# Fix: the segment is stored as `dav_uri` (unique per owner); named
# requests resolve through it, a UUID segment is also the id, and the
# owner's home listing emits it as the href, so a URL-keyed client
# (vdirsyncer, DAVx5) finds the collection it created.
#
# Each section DELETEs its collection first and last so a re-run
# against the same database starts clean.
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

# The home listing (Depth 1) lists it at the URI it was created at,
# not under its id: a URL-keyed client would otherwise see "work"
# vanish and an unknown collection appear.
PROPFIND {{base_url}}/caldav/{{username}}/
Authorization: Bearer {{token}}
Depth: 1
HTTP 207
[Asserts]
body contains "/caldav/{{username}}/req-uri-cal/</D:href>"

# Exactly one calendar with that name exists. Body regex, not
# `jsonpath ... count` (see calendar_rest.hurl: Hurl >= 8.1 turns a
# one-element filter result into a scalar).
GET {{base_url}}/api/calendars
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body contains "\"name\":\"req-uri-cal\""
body not matches "(?s)\"name\":\"req-uri-cal\".*\"name\":\"req-uri-cal\""

# PROPPATCH answers with the URI the client sent. Regression (review of
# #987): the href was built from the path after the named segment had been
# rewritten to the collection id, so `PROPPATCH .../req-uri-cal/` answered for
# `.../<uuid>`, a resource the client does not know.
PROPPATCH {{base_url}}/caldav/{{username}}/req-uri-cal/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:">
  <D:set><D:prop><D:displayname>Renamed calendar</D:displayname></D:prop></D:set>
</D:propertyupdate>
```
HTTP 207
[Asserts]
xpath "string(//*[local-name()='href'])" endsWith "/caldav/{{username}}/req-uri-cal/"

DELETE {{base_url}}/caldav/{{username}}/req-uri-cal
Authorization: Bearer {{token}}
HTTP 204


# ─── CalDAV: client-chosen UUID (DAVx5 / Apple shape) ────────
# Apple sends it uppercase; the id is the parsed UUID, the listing
# echoes the segment exactly as sent.
DELETE {{base_url}}/caldav/{{username}}/0B7C1F4E-5D2A-4E6B-9C3D-8A1F2E3D4C5B
Authorization: Bearer {{token}}
HTTP *

MKCALENDAR {{base_url}}/caldav/{{username}}/0B7C1F4E-5D2A-4E6B-9C3D-8A1F2E3D4C5B/
Authorization: Bearer {{token}}
HTTP 201

PROPFIND {{base_url}}/caldav/{{username}}/
Authorization: Bearer {{token}}
Depth: 1
HTTP 207
[Asserts]
body contains "/caldav/{{username}}/0B7C1F4E-5D2A-4E6B-9C3D-8A1F2E3D4C5B/</D:href>"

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

PROPFIND {{base_url}}/carddav/{{username}}/
Authorization: Bearer {{token}}
Depth: 1
HTTP 207
[Asserts]
body contains "/carddav/{{username}}/req-uri-ab/</D:href>"

# PROPPATCH answers with the URI the client sent. Regression (review of
# #987): the href was built from the path after the named segment had been
# rewritten to the collection id, so `PROPPATCH .../req-uri-ab/` answered for
# `.../<uuid>`, a resource the client does not know.
PROPPATCH {{base_url}}/carddav/{{username}}/req-uri-ab/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:">
  <D:set><D:prop><D:displayname>Renamed book</D:displayname></D:prop></D:set>
</D:propertyupdate>
```
HTTP 207
[Asserts]
xpath "string(//*[local-name()='href'])" endsWith "/carddav/{{username}}/req-uri-ab/"

DELETE {{base_url}}/carddav/{{username}}/req-uri-ab
Authorization: Bearer {{token}}
HTTP 204


# ─── Recreated at the UUID of a deleted calendar ─────────────
# Regression (review of #987): MKCALENDAR can now name the UUID of a
# deleted calendar. Deleting a whole calendar writes no per-event
# tombstones (its URL used to 404 for good), so a token minted for the
# old calendar passed every check against the new one: its client got
# the new events only and kept the deleted ones forever. Deleting a
# collection now raises its sync watermark, so the old token is refused
# with DAV:valid-sync-token and the client resyncs.
DELETE {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5
Authorization: Bearer {{token}}
HTTP *

MKCALENDAR {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
HTTP 201

PUT {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/old-ev.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//OxiCloud//req-uri//EN
BEGIN:VEVENT
UID:old-ev
DTSTAMP:20260101T000000Z
DTSTART:20260101T100000Z
DTEND:20260101T110000Z
SUMMARY:Before the delete
END:VEVENT
END:VCALENDAR
```
HTTP 201

REPORT {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:">
  <D:sync-token/><D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/></D:prop>
</D:sync-collection>
```
HTTP 207
[Captures]
old_sync_token: xpath "string(//*[local-name()='sync-token'])"

DELETE {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5
Authorization: Bearer {{token}}
HTTP 204

MKCALENDAR {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
HTTP 201

REPORT {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:">
  <D:sync-token>{{old_sync_token}}</D:sync-token><D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/></D:prop>
</D:sync-collection>
```
HTTP 403
[Asserts]
xpath "count(//*[local-name()='error']/*[local-name()='valid-sync-token'])" == 1

# A fresh sync of the new calendar is not caught by the raised watermark,
# and neither is the token it hands out.
REPORT {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:">
  <D:sync-token/><D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/></D:prop>
</D:sync-collection>
```
HTTP 207
[Asserts]
body not contains "old-ev"
[Captures]
new_sync_token: xpath "string(//*[local-name()='sync-token'])"

REPORT {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5/
Authorization: Bearer {{token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:">
  <D:sync-token>{{new_sync_token}}</D:sync-token><D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/></D:prop>
</D:sync-collection>
```
HTTP 207

DELETE {{base_url}}/caldav/{{username}}/7E2D9C41-3B8A-4F6E-A1D5-C0B9E8F7A6D5
Authorization: Bearer {{token}}
HTTP 204


# ─── Another user's home ─────────────────────────────────────
# Regression (review of #987): the username segment was ignored for
# named collections, and names are per owner. So the second user's
# `PUT /caldav/{{username}}/req-uri-other/x.ics` landed in THEIR OWN
# `req-uri-other`, and `MKCALENDAR /caldav/{{username}}/x/` answered
# 201 while creating `x` in their own home. Now: 404 for a named path
# under a foreign home (a UUID path still works, for shared calendars),
# 403 for a create there.
POST {{base_url}}/api/admin/users
Authorization: Bearer {{token}}
Content-Type: application/json
{
  "username": "requri_other",
  "password": "RequriOtherPassword1!",
  "email":    "requri_other@example.com",
  "role":     "user"
}
HTTP *

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "requri_other", "password": "RequriOtherPassword1!" }
HTTP 200
[Captures]
other_token: jsonpath "$.access_token"

DELETE {{base_url}}/caldav/requri_other/req-uri-other
Authorization: Bearer {{other_token}}
HTTP *

MKCALENDAR {{base_url}}/caldav/requri_other/req-uri-other/
Authorization: Bearer {{other_token}}
HTTP 201

PUT {{base_url}}/caldav/{{username}}/req-uri-other/x.ics
Authorization: Bearer {{other_token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//OxiCloud//req-uri//EN
BEGIN:VEVENT
UID:foreign-home-ev
DTSTAMP:20260101T000000Z
DTSTART:20260101T100000Z
DTEND:20260101T110000Z
SUMMARY:Foreign home
END:VEVENT
END:VCALENDAR
```
HTTP 404

# Nothing reached the caller's own calendar of the same name.
GET {{base_url}}/caldav/requri_other/req-uri-other/x.ics
Authorization: Bearer {{other_token}}
HTTP 404

MKCALENDAR {{base_url}}/caldav/{{username}}/req-uri-foreign/
Authorization: Bearer {{other_token}}
HTTP 403

MKCOL {{base_url}}/carddav/{{username}}/req-uri-foreign/
Authorization: Bearer {{other_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:mkcol xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
  <D:set><D:prop>
    <D:resourcetype><D:collection/><C:addressbook/></D:resourcetype>
  </D:prop></D:set>
</D:mkcol>
```
HTTP 403

DELETE {{base_url}}/caldav/requri_other/req-uri-other
Authorization: Bearer {{other_token}}
HTTP 204
