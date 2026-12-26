# =============================================================
# OxiCloud — CardDAV vCard property round-trip regression
# =============================================================
# Regression pin for fix/carddav-parser-tel-adr.
#
# `contact_service.rs::parse_vcard` had two independent gaps
# and one case-sensitivity issue on the TYPE parameter:
#
#   1. TEL used `split(':').nth(1)` — a URI-form value like
#      `TEL;TYPE=cell;VALUE=uri:tel:+15551234567` was sliced
#      down to `"tel"`, losing the phone number entirely.
#   2. ADR had no parser branch at all — every address was
#      silently dropped at PUT time.
#   3. TYPE param matching was case-sensitive; real clients
#      (Apple Contacts, DAVx⁵, python-caldav) mix cases so
#      `TYPE=cell` fell through to "other" instead of "mobile".
#
# Post-fix: `splitn(2, ':')` + `tel:` scheme strip, an ADR
# branch parsing the 7-part structured value into (street,
# city, state, postal_code, country), and case-insensitive
# TYPE matching (uppercased once, checked against upper).
#
# Test shape: PUT a vCard exercising all three fixes; GET it
# back; assert the emitter surfaces the parsed fields.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step 1 — Admin login.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step 2 — Discover admin's default address book.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/address-books
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
# See dav_error_mapping.hurl for why body regex vs jsonpath
# filter — same rationale (Hurl's scalar-vs-list handling on
# single-match jsonpath filters is brittle).
default_book_id: body regex "\"id\":\"([a-f0-9-]{36})\",\"name\":\"Contacts\""


# ─────────────────────────────────────────────────────────────
# Step 3 — PUT a vCard exercising all three fixes:
#   * TEL URI form with lowercase TYPE=cell (URI-scheme + case
#     insensitivity).
#   * ADR with a full 7-field structured value and TYPE=HOME
#     (parser branch existence + type detection).
#   * EMAIL as a sanity anchor — the pre-existing path we did
#     NOT change; must still round-trip cleanly.
#
# `dav-err-` UID prefix so a re-run inside the same DB (this
# file runs BEFORE contacts.hurl in run.sh, so its state
# doesn't collide with that suite).
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-props.vcf
Authorization: Bearer {{admin_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:dav-err-vcard-props
FN:Regression VCard
N:VCard;Regression;;;
EMAIL;TYPE=work:regression@example.com
TEL;TYPE=cell;VALUE=uri:tel:+15551234567
ADR;TYPE=HOME:;;42 Rue de Rivoli;Paris;Île-de-France;75001;France
END:VCARD
```

HTTP *
[Asserts]
status >= 200
status < 300


# ─────────────────────────────────────────────────────────────
# Step 4 — Assert the parser extracted each property into the
# structured fields. Read them through the REST API: CardDAV GET
# serves the stored vCard verbatim (see step 4b), so the GET body
# no longer goes through the field-based emitter and is not proof
# of what the parser stored.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/address-books/{{default_book_id}}/contacts?search=Regression
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
# The bare number, with URI scheme stripped and unchanged
# through the parser's first-colon split. Pre-fix the DB would
# store `"tel"` instead.
jsonpath "$[?(@.uid=='dav-err-vcard-props')].phone[0].number" contains "+15551234567"
# Case-insensitive TYPE detection: lowercase `TYPE=cell` on
# input → mapped to "mobile". Pre-fix (case-sensitive) this fell
# through to "other".
jsonpath "$[?(@.uid=='dav-err-vcard-props')].phone[0].type" contains "mobile"
# Address components — proves the ADR parser branch runs.
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].street" contains "42 Rue de Rivoli"
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].city" contains "Paris"
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].state" contains "Île-de-France"
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].postal_code" contains "75001"
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].country" contains "France"
jsonpath "$[?(@.uid=='dav-err-vcard-props')].address[0].type" contains "home"
# Sanity: pre-existing EMAIL path.
jsonpath "$[?(@.uid=='dav-err-vcard-props')].email[0].email" contains "regression@example.com"


# ─────────────────────────────────────────────────────────────
# Step 4b — CardDAV GET returns the client's vCard unchanged
# (RFC 6352 §6.3.2.3), including the original TEL URI form and
# the client's TYPE casing.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-props.vcf
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body contains "TEL;TYPE=cell;VALUE=uri:tel:+15551234567"
body contains "ADR;TYPE=HOME:;;42 Rue de Rivoli;Paris;Île-de-France;75001;France"
body contains "EMAIL;TYPE=work:regression@example.com"


# ─────────────────────────────────────────────────────────────
# Step 4c — Regression pin: editing the contact over REST
# replaced the stored vCard with the few properties REST models,
# so one phone edit in the web UI deleted the photo. Only the
# edited line may change.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:dav-err-vcard-merge
FN:Mergepin VCard
N:VCard;Mergepin;Middle;;
BDAY;VALUE=date:1980-02-29
CATEGORIES:Friends,Club
TEL;TYPE=cell,pref;VALUE=uri:tel:+15551234567
TEL;TYPE=Work:+15550000000
item1.URL:https://example.org
item1.X-ABLabel:Blog
PHOTO;ENCODING=b;TYPE=JPEG:AAAA
 BBBB
X-CUSTOM:kept
END:VCARD
```

HTTP *
[Asserts]
status >= 200
status < 300


GET {{base_url}}/api/address-books/{{default_book_id}}/contacts?search=Mergepin
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
merge_contact_id: jsonpath "$[0].id"
merge_etag: jsonpath "$[0].etag"
[Asserts]
jsonpath "$" count == 1


PUT {{base_url}}/api/address-books/{{default_book_id}}/contacts/{{merge_contact_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "phone": [
    { "number": "+15559999999", "type": "mobile", "is_primary": true },
    { "number": "+15550000000", "type": "work", "is_primary": false }
  ]
}

HTTP 200
[Asserts]
jsonpath "$.etag" != {{merge_etag}}


GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body contains "N:VCard;Mergepin;Middle;;"
body contains "BDAY;VALUE=date:1980-02-29"
body contains "CATEGORIES:Friends,Club"
body contains "TEL;TYPE=cell,pref:+15559999999"
body contains "TEL;TYPE=Work:+15550000000"
body contains "item1.X-ABLabel:Blog"
body matches "PHOTO;ENCODING=b;TYPE=JPEG:AAAA\\r?\\n BBBB"
body contains "X-CUSTOM:kept"
body not contains "+15551234567"


# What a CardDAV client deletes stays deleted: a later edit of another field
# must not write it again.
PUT {{base_url}}/api/address-books/{{default_book_id}}/contacts/{{merge_contact_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "nickname": "Pin", "notes": "Old note" }

HTTP 200


GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body contains "NICKNAME:Pin"
body contains "NOTE:Old note"


PUT {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}
Content-Type: text/vcard
```
BEGIN:VCARD
VERSION:3.0
UID:dav-err-vcard-merge
FN:Mergepin VCard
N:VCard;Mergepin;;;
X-NEW:kept
END:VCARD
```

HTTP 204


# The fields follow the client's card. The migration that rebuilds incomplete
# cards relies on it: a nickname that is set but not in the card is never a
# client's doing.
GET {{base_url}}/api/address-books/{{default_book_id}}/contacts?search=Mergepin
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].nickname" == null
jsonpath "$[0].notes" == null


GET {{base_url}}/api/address-books/{{default_book_id}}/contacts?search=Mergepin
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
merge_contact_id: jsonpath "$[0].id"


PUT {{base_url}}/api/address-books/{{default_book_id}}/contacts/{{merge_contact_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "title": "Boss" }

HTTP 200


GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body contains "TITLE:Boss"
body contains "X-NEW:kept"
body not contains "NICKNAME"
body not contains "NOTE"


# Another user: a stranger sees nothing, a viewer reads the stored vCard, and
# neither may edit.
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "vcard_bob", "password": "AccessBob1!", "email": "vcard_bob@example.com", "role": "user" }

HTTP 201
[Captures]
vcard_bob_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "vcard_bob", "password": "AccessBob1!" }

HTTP 200
[Captures]
vcard_bob_token: jsonpath "$.access_token"

GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{vcard_bob_token}}

HTTP 404

PUT {{base_url}}/api/address-books/{{default_book_id}}/contacts/{{merge_contact_id}}
Authorization: Bearer {{vcard_bob_token}}
Content-Type: application/json
{ "title": "Stranger" }

HTTP 404

POST {{base_url}}/api/grants
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{vcard_bob_id}}" }, "resource": { "type": "address_book", "id": "{{default_book_id}}" }, "role": "viewer" }

HTTP 201

GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{vcard_bob_token}}

HTTP 200
[Asserts]
body contains "TITLE:Boss"

PUT {{base_url}}/api/address-books/{{default_book_id}}/contacts/{{merge_contact_id}}
Authorization: Bearer {{vcard_bob_token}}
Content-Type: application/json
{ "title": "Viewer" }

HTTP 403

GET {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
body contains "TITLE:Boss"


DELETE {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-merge.vcf
Authorization: Bearer {{admin_token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step 5 — Cleanup: delete the vCard so downstream files
# (contacts.hurl in particular) don't inherit the fixture.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/carddav/{{default_book_id}}/dav-err-vcard-props.vcf
Authorization: Bearer {{admin_token}}

HTTP 204
