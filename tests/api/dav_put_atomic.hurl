# A PUT on an existing contact, event or task deleted the stored row first and
# then inserted the new one. When the database refused the new row, the old one
# was gone for good. A client can cause that: a NUL byte in any text, or a task
# STATUS longer than 32 characters.

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{token}}
Content-Type: application/json
{ "username": "atomic_bob", "password": "AtomicBob1!", "email": "atomic_bob@example.com", "role": "user" }

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "atomic_bob", "password": "AtomicBob1!" }

HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


# ── Contact ──────────────────────────────────────────────────
POST {{base_url}}/api/address-books
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "atomic-book", "description": "" }

HTTP 201
[Captures]
book_id: jsonpath "$.id"


PUT {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:atomic-card
FN:Card Version 1
N:Atomic;Card;;;
END:VCARD
```

HTTP 201


GET {{base_url}}/api/address-books/{{book_id}}/contacts
Authorization: Bearer {{token}}

HTTP 200
[Captures]
contact_id: jsonpath "$[0].id"


POST {{base_url}}/api/address-books/{{book_id}}/groups
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "atomic-group" }

HTTP 201
[Captures]
group_id: jsonpath "$.id"


POST {{base_url}}/api/address-books/{{book_id}}/groups/{{group_id}}/contacts
Authorization: Bearer {{token}}
Content-Type: application/json
{ "contact_id": "{{contact_id}}" }

HTTP 204


POST {{base_url}}/api/address-books/{{book_id}}/groups
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "atomic-group-2" }

HTTP 201
[Captures]
group2_id: jsonpath "$.id"


POST {{base_url}}/api/address-books/{{book_id}}/groups/{{group2_id}}/contacts
Authorization: Bearer {{token}}
Content-Type: application/json
{ "contact_id": "{{contact_id}}" }

HTTP 204


GET {{base_url}}/api/address-books/{{book_id}}/contacts/{{contact_id}}
Authorization: Bearer {{token}}

HTTP 200
[Captures]
created_at: jsonpath "$.created_at"
etag_1: jsonpath "$.etag"


REPORT {{base_url}}/carddav/{{book_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token></D:sync-token><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Captures]
sync_1: xpath "string(//*[local-name()='sync-token'])"


# The new version keeps its row, so it stays in its groups. It used to leave
# them on every sync.
PUT {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:atomic-card
FN:Card Version 2
N:Atomic;Card;;;
END:VCARD
```

HTTP 204
[Captures]
card_etag: header "ETag"


GET {{base_url}}/api/address-books/{{book_id}}/groups/{{group_id}}/contacts
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].id" == "{{contact_id}}"
jsonpath "$[0].full_name" == "Card Version 2"


GET {{base_url}}/api/address-books/{{book_id}}/groups/{{group2_id}}/contacts
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1


GET {{base_url}}/api/address-books/{{book_id}}/contacts/{{contact_id}}
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$.created_at" == "{{created_at}}"
jsonpath "$.uid" == "atomic-card"
jsonpath "$.etag" != "{{etag_1}}"


# Other clients hear about it: the edit is in the change log, once and under
# the same address.
REPORT {{base_url}}/carddav/{{book_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token>{{sync_1}}</D:sync-token><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Asserts]
xpath "count(//*[local-name()='response'])" == 1
xpath "string(//*[local-name()='response']/*[local-name()='href'])" endsWith "/atomic-card.vcf"
xpath "string(//*[local-name()='getetag'])" == "{{card_etag}}"


# The UID decides which contact is meant, not the file name: a PUT under
# another name replaces the same contact and creates no second one.
PUT {{base_url}}/carddav/{{book_id}}/other-name.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:atomic-card
FN:Card Version 2
N:Atomic;Card;;;
END:VCARD
```

HTTP 204
[Captures]
card_etag: header "ETag"


GET {{base_url}}/carddav/{{book_id}}/other-name.vcf
Authorization: Bearer {{token}}

HTTP 404


GET {{base_url}}/api/address-books/{{book_id}}/contacts
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].id" == "{{contact_id}}"


# Refused by the database: NUL byte in NOTE.
PUT {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
base64,QkVHSU46VkNBUkQNClZFUlNJT046My4wDQpVSUQ6YXRvbWljLWNhcmQNCkZOOkNhcmQgVmVyc2lvbiAzDQpOOkF0b21pYztDYXJkOzs7DQpOT1RFOmEAYg0KRU5EOlZDQVJEDQo=;

HTTP 400
[Asserts]
jsonpath "$.error_type" == "InvalidInput"


GET {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
header "ETag" == "{{card_etag}}"
body contains "Card Version 2"


# Someone else: a Contributor may add, not replace. An Editor may replace, as
# over REST.
POST {{base_url}}/api/grants
Authorization: Bearer {{token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bob_id}}" }, "resource": { "type": "address_book", "id": "{{book_id}}" }, "role": "contributor" }

HTTP 201


PUT {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{bob_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:atomic-card
FN:Card Version 4
N:Atomic;Card;;;
END:VCARD
```

HTTP 403


GET {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "Card Version 2"


PUT {{base_url}}/api/grants/role
Authorization: Bearer {{token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bob_id}}" }, "resource": { "type": "address_book", "id": "{{book_id}}" }, "role": "editor" }

HTTP 200


PUT {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{bob_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:atomic-card
FN:Card Version 5
N:Atomic;Card;;;
END:VCARD
```

HTTP 204


GET {{base_url}}/carddav/{{book_id}}/atomic-card.vcf
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "Card Version 5"


# ── Task ─────────────────────────────────────────────────────
POST {{base_url}}/api/calendars
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "atomic-cal", "description": "", "color": "#3366CC" }

HTTP 201
[Captures]
cal_id: jsonpath "$.id"


PUT {{base_url}}/caldav/{{cal_id}}/atomic-task.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VTODO
UID:atomic-task
DTSTAMP:20270101T080000Z
SUMMARY:Task 1
STATUS:NEEDS-ACTION
END:VTODO
END:VCALENDAR
```

HTTP 201


PUT {{base_url}}/caldav/{{cal_id}}/atomic-task.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VTODO
UID:atomic-task
DTSTAMP:20270101T080000Z
SUMMARY:Task 2
STATUS:X-LONGLONGLONGLONGLONGLONGLONGLONGLONGLONG
END:VTODO
END:VCALENDAR
```

HTTP 400
[Asserts]
jsonpath "$.error_type" == "InvalidInput"


GET {{base_url}}/caldav/{{cal_id}}/atomic-task.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "SUMMARY:Task 1"


# ── Series: the master is replaced, then a new exception is refused.
# Nothing of it may stay ──
PUT {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:atomic-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series 1
RRULE:FREQ=DAILY;COUNT=5
END:VEVENT
BEGIN:VEVENT
UID:atomic-series
DTSTAMP:20270101T080000Z
DTSTART:20270102T090000Z
DTEND:20270102T100000Z
SUMMARY:Moved 1
RECURRENCE-ID:20270102T090000Z
END:VEVENT
END:VCALENDAR
```

HTTP 201
[Captures]
series_etag: header "ETag"


PUT {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
base64,QkVHSU46VkNBTEVOREFSDQpWRVJTSU9OOjIuMA0KUFJPRElEOi0vL0h1cmwvL0VODQpCRUdJTjpWRVZFTlQNClVJRDphdG9taWMtc2VyaWVzDQpEVFNUQU1QOjIwMjcwMTAxVDA4MDAwMFoNCkRUU1RBUlQ6MjAyNzAxMDFUMDkwMDAwWg0KRFRFTkQ6MjAyNzAxMDFUMTAwMDAwWg0KU1VNTUFSWTpTZXJpZXMgMg0KUlJVTEU6RlJFUT1EQUlMWTtDT1VOVD01DQpFTkQ6VkVWRU5UDQpCRUdJTjpWRVZFTlQNClVJRDphdG9taWMtc2VyaWVzDQpEVFNUQU1QOjIwMjcwMTAxVDA4MDAwMFoNCkRUU1RBUlQ6MjAyNzAxMDNUMDkwMDAwWg0KRFRFTkQ6MjAyNzAxMDNUMTAwMDAwWg0KU1VNTUFSWTpNb3ZlZCAyDQpSRUNVUlJFTkNFLUlEOjIwMjcwMTAzVDA5MDAwMFoNCkRFU0NSSVBUSU9OOmEAYg0KRU5EOlZFVkVOVA0KRU5EOlZDQUxFTkRBUg0K;

HTTP 400
[Asserts]
jsonpath "$.error_type" == "InvalidInput"


GET {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "SUMMARY:Series 1"
body contains "SUMMARY:Moved 1"
body not contains "Series 2"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token></D:sync-token><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Captures]
cal_sync: xpath "string(//*[local-name()='sync-token'])"


# Replacing works, and a component that is there twice counts once.
PUT {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:atomic-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series 3a
RRULE:FREQ=DAILY;COUNT=5
END:VEVENT
BEGIN:VEVENT
UID:atomic-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series 3
RRULE:FREQ=DAILY;COUNT=5
END:VEVENT
END:VCALENDAR
```

HTTP 204


GET {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "SUMMARY:Series 3\r\n"
body contains "SUMMARY:Moved 1"
body not contains "Series 3a"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token>{{cal_sync}}</D:sync-token><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Asserts]
xpath "count(//*[local-name()='response'])" == 1
xpath "string(//*[local-name()='response']/*[local-name()='href'])" endsWith "/atomic-series.ics"
xpath "string(//*[local-name()='getetag'])" != ""


# A master that is no series any more drops its exceptions.
PUT {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:atomic-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Single
END:VEVENT
END:VCALENDAR
```

HTTP 204


GET {{base_url}}/caldav/{{cal_id}}/atomic-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "SUMMARY:Single"
body not contains "RECURRENCE-ID"


# ── The REST edit goes through the same write ────────────────
POST {{base_url}}/api/calendars/{{cal_id}}/events
Authorization: Bearer {{token}}
Content-Type: application/json
{ "summary": "Rest 1", "description": null, "start_time": "2027-02-01T09:00:00Z", "end_time": "2027-02-01T10:00:00Z", "all_day": false, "rrule": null, "timezone": "Europe/Paris", "location": null }

HTTP 201
[Captures]
event_id: jsonpath "$.id"
event_uid: jsonpath "$.ical_uid"


PUT {{base_url}}/api/calendars/{{cal_id}}/events/{{event_id}}
Authorization: Bearer {{token}}
Content-Type: application/json
{ "summary": "Rest 2", "description": "a\u0000b", "start_time": "2027-02-01T09:00:00Z", "end_time": "2027-02-01T10:00:00Z", "all_day": false, "rrule": null, "timezone": "Europe/Paris", "location": null }

HTTP 400
[Asserts]
jsonpath "$.error_type" == "InvalidInput"


GET {{base_url}}/caldav/{{cal_id}}/{{event_uid}}.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
body contains "SUMMARY:Rest 1"


DELETE {{base_url}}/api/calendars/{{cal_id}}
Authorization: Bearer {{token}}

HTTP 204


DELETE {{base_url}}/api/address-books/{{book_id}}
Authorization: Bearer {{token}}

HTTP 204
