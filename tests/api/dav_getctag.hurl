# `CS:getctag` was always empty, so a client listed the ETag of every object in
# every collection on each sync. It has to change with the content, stay the
# same without a change, and be there wherever collections are listed.

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{token}}
Content-Type: application/json
{ "username": "getctag_bob", "password": "GetctagBob1!", "email": "getctag_bob@example.com", "role": "user" }

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "getctag_bob", "password": "GetctagBob1!" }

HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


# ── caldav ──
POST {{base_url}}/api/calendars
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "getctag-cal", "description": "", "color": "#3366CC" }

HTTP 201
[Captures]
caldav_id: jsonpath "$.id"


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
caldav_tag_1: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_1}}"


PUT {{base_url}}/caldav/{{caldav_id}}/getctag-event.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:getctag-event
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:One
END:VEVENT
END:VCALENDAR
```

HTTP 201


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
caldav_tag_2: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" != "{{caldav_tag_1}}"


PUT {{base_url}}/caldav/{{caldav_id}}/getctag-event.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:getctag-event
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Two
END:VEVENT
END:VCALENDAR
```

HTTP 204


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
caldav_tag_3: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" != "{{caldav_tag_2}}"


# The root and the home of the user show the same tag.
PROPFIND {{base_url}}/caldav/
Authorization: Bearer {{token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_3}}"


PROPFIND {{base_url}}/caldav/{{username}}/
Authorization: Bearer {{token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_3}}"


# A stranger gets nothing, a viewer the same tag but no write.
PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{bob_token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 404


POST {{base_url}}/api/grants
Authorization: Bearer {{token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bob_id}}" }, "resource": { "type": "calendar", "id": "{{caldav_id}}" }, "role": "viewer" }

HTTP 201


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{bob_token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_3}}"


PROPFIND {{base_url}}/caldav/
Authorization: Bearer {{bob_token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_3}}"


PUT {{base_url}}/caldav/{{caldav_id}}/getctag-event.ics
Authorization: Bearer {{bob_token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Hurl//EN
BEGIN:VEVENT
UID:getctag-event
DTSTAMP:20270101T080000Z
DTSTART:20270101T090000Z
DTEND:20270101T100000Z
SUMMARY:Three
END:VEVENT
END:VCALENDAR
```

HTTP 403


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" == "{{caldav_tag_3}}"


DELETE {{base_url}}/caldav/{{caldav_id}}/getctag-event.ics
Authorization: Bearer {{token}}

HTTP 204


PROPFIND {{base_url}}/caldav/{{caldav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{caldav_id}}')]//*[local-name()='getctag'])" != "{{caldav_tag_3}}"


DELETE {{base_url}}/api/calendars/{{caldav_id}}
Authorization: Bearer {{token}}

HTTP 204


# ── carddav ──
POST {{base_url}}/api/address-books
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "getctag-book", "description": "" }

HTTP 201
[Captures]
carddav_id: jsonpath "$.id"


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
carddav_tag_1: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_1}}"


PUT {{base_url}}/carddav/{{carddav_id}}/getctag-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:getctag-card
FN:One
N:;One;;;
END:VCARD
```

HTTP 201


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
carddav_tag_2: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" != "{{carddav_tag_1}}"


PUT {{base_url}}/carddav/{{carddav_id}}/getctag-card.vcf
Authorization: Bearer {{token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:getctag-card
FN:Two
N:;Two;;;
END:VCARD
```

HTTP 204


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Captures]
carddav_tag_3: xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])"
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" != "{{carddav_tag_2}}"


# The root and the home of the user show the same tag.
PROPFIND {{base_url}}/carddav/
Authorization: Bearer {{token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_3}}"


PROPFIND {{base_url}}/carddav/{{username}}/
Authorization: Bearer {{token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_3}}"


# A stranger gets nothing, a viewer the same tag but no write.
PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{bob_token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 404


POST {{base_url}}/api/grants
Authorization: Bearer {{token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bob_id}}" }, "resource": { "type": "address_book", "id": "{{carddav_id}}" }, "role": "viewer" }

HTTP 201


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{bob_token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_3}}"


PROPFIND {{base_url}}/carddav/
Authorization: Bearer {{bob_token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_3}}"


PUT {{base_url}}/carddav/{{carddav_id}}/getctag-card.vcf
Authorization: Bearer {{bob_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:getctag-card
FN:Three
N:;Three;;;
END:VCARD
```

HTTP 403


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" == "{{carddav_tag_3}}"


DELETE {{base_url}}/carddav/{{carddav_id}}/getctag-card.vcf
Authorization: Bearer {{token}}

HTTP 204


PROPFIND {{base_url}}/carddav/{{carddav_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>
```

HTTP 207
[Asserts]
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" matches /^[0-9a-f]{32}$/
xpath "string(//*[local-name()='response'][contains(*[local-name()='href'],'{{carddav_id}}')]//*[local-name()='getctag'])" != "{{carddav_tag_3}}"


DELETE {{base_url}}/api/address-books/{{carddav_id}}
Authorization: Bearer {{token}}

HTTP 204
