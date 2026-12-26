# The ETag of a series was the id of its master row. An edited occurrence did
# not change it, so another client kept the old version and could overwrite the
# new one with If-Match.

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/calendars
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "etag-cal", "description": "", "color": "#3366CC" }

HTTP 201
[Captures]
cal_id: jsonpath "$.id"


# An object with one row keeps the row id: no client fetches it again after the
# upgrade.
PUT {{base_url}}/caldav/{{cal_id}}/etag-single.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-single
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Single
END:VEVENT
END:VCALENDAR
```

HTTP 201
[Captures]
single_etag: header "ETag"
[Asserts]
header "ETag" matches /^"[0-9a-f-]{36}"$/


GET {{base_url}}/caldav/{{cal_id}}/etag-single.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
header "ETag" == "{{single_etag}}"


# The same ETag everywhere. The time range holds only one exception, but the
# answer is the whole object (RFC 4791, 7.8).
PUT {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series
RRULE:FREQ=DAILY;COUNT=9
END:VEVENT
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270103T090000Z
DTEND:20270103T100000Z
SUMMARY:Third
RECURRENCE-ID:20270103T090000Z
END:VEVENT
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270105T090000Z
DTEND:20270105T100000Z
SUMMARY:Fifth
RECURRENCE-ID:20270105T090000Z
END:VEVENT
END:VCALENDAR
```

HTTP 201
[Captures]
etag_1: header "ETag"


GET {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
header "ETag" == "{{etag_1}}"


PROPFIND {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Depth: 1

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_1}}"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270103T000000Z" end="20270104T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_1}}"
body contains "RRULE"
body contains "RECURRENCE-ID:20270103T090000Z"
body contains "RECURRENCE-ID:20270105T090000Z"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/></D:prop><D:href>/caldav/{{cal_id}}/etag-series.ics</D:href></C:calendar-multiget>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_1}}"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token/><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_1}}"


# The time range still decides which objects are in the answer.
REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270103T000000Z" end="20270104T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 207
[Asserts]
body not contains "etag-single"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270101T000000Z" end="20270102T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-single.ics')]//*[local-name()='getetag'])" == "{{single_etag}}"
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_1}}"


# One occurrence is edited: the ETag of the object changes, the old one is stale.
PUT {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270103T090000Z
DTEND:20270103T100000Z
SUMMARY:Third, edited
RECURRENCE-ID:20270103T090000Z
END:VEVENT
END:VCALENDAR
```

HTTP 204
[Asserts]
header "ETag" not exists


GET {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Captures]
etag_2: header "ETag"
[Asserts]
header "ETag" != "{{etag_1}}"
body contains "Third, edited"


PROPFIND {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Depth: 1

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_2}}"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270103T000000Z" end="20270104T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_2}}"
body contains "RRULE"
body contains "RECURRENCE-ID:20270103T090000Z"
body contains "RECURRENCE-ID:20270105T090000Z"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/></D:prop><D:href>/caldav/{{cal_id}}/etag-series.ics</D:href></C:calendar-multiget>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_2}}"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:"><D:sync-token/><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'etag-series.ics')]//*[local-name()='getetag'])" == "{{etag_2}}"


PUT {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
If-Match: {{etag_1}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Stale
RRULE:FREQ=DAILY;COUNT=9
END:VEVENT
END:VCALENDAR
```

HTTP 412


DELETE {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
If-Match: {{etag_1}}

HTTP 412


# RFC 4791, 5.3.4: an ETag in the answer to a PUT says "stored as sent". Above
# the body was only a part of the object, so there was none. The client gets it
# with GET and goes on with it; a full body gets one again.
PUT {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
If-Match: {{etag_2}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series 2
RRULE:FREQ=DAILY;COUNT=9
END:VEVENT
END:VCALENDAR
```

HTTP 204
[Asserts]
header "ETag" not exists


GET {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Captures]
etag_3: header "ETag"
[Asserts]
body contains "Third, edited"


PUT {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}
If-Match: {{etag_3}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Series 3
RRULE:FREQ=DAILY;COUNT=9
END:VEVENT
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270103T090000Z
DTEND:20270103T100000Z
SUMMARY:Third 3
RECURRENCE-ID:20270103T090000Z
END:VEVENT
BEGIN:VEVENT
UID:etag-series
DTSTAMP:20270101T080000Z
DTSTART:20270105T090000Z
DTEND:20270105T100000Z
SUMMARY:Fifth 3
RECURRENCE-ID:20270105T090000Z
END:VEVENT
END:VCALENDAR
```

HTTP 204
[Captures]
etag_4: header "ETag"


GET {{base_url}}/caldav/{{cal_id}}/etag-series.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
header "ETag" == "{{etag_4}}"


# Tasks and another user: a viewer sees the same ETag, a stranger nothing.
PUT {{base_url}}/caldav/{{cal_id}}/etag-task.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VTODO
UID:etag-task
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DUE:20270101T100000Z
SUMMARY:Task
RRULE:FREQ=DAILY;COUNT=5
END:VTODO
BEGIN:VTODO
UID:etag-task
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DUE:20270101T100000Z
SUMMARY:Task 2
RECURRENCE-ID:20270102T090000Z
END:VTODO
END:VCALENDAR
```

HTTP 201
[Captures]
task_1: header "ETag"


GET {{base_url}}/caldav/{{cal_id}}/etag-task.ics
Authorization: Bearer {{token}}

HTTP 200
[Asserts]
header "ETag" == "{{task_1}}"


PUT {{base_url}}/caldav/{{cal_id}}/etag-task.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar; charset=utf-8
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VTODO
UID:etag-task
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DUE:20270101T100000Z
SUMMARY:Task 2, edited
RECURRENCE-ID:20270102T090000Z
END:VTODO
END:VCALENDAR
```

HTTP 204


GET {{base_url}}/caldav/{{cal_id}}/etag-task.ics
Authorization: Bearer {{token}}

HTTP 200
[Captures]
task_2: header "ETag"
[Asserts]
header "ETag" != "{{task_1}}"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{token}}
Content-Type: application/json
{ "username": "etag_bob", "password": "EtagBob1!", "email": "etag_bob@example.com", "role": "user" }

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "etag_bob", "password": "EtagBob1!" }

HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{bob_token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270103T000000Z" end="20270104T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 404


POST {{base_url}}/api/grants
Authorization: Bearer {{token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bob_id}}" }, "resource": { "type": "calendar", "id": "{{cal_id}}" }, "role": "viewer" }

HTTP 201


GET {{base_url}}/caldav/{{cal_id}}/etag-task.ics
Authorization: Bearer {{bob_token}}

HTTP 200
[Asserts]
header "ETag" == "{{task_2}}"


REPORT {{base_url}}/caldav/{{cal_id}}/
Authorization: Bearer {{bob_token}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20270103T000000Z" end="20270104T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>
```

HTTP 207
[Asserts]
body contains "Third 3"


DELETE {{base_url}}/api/calendars/{{cal_id}}
Authorization: Bearer {{token}}

HTTP 204
