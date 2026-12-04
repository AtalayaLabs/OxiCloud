# ─────────────────────────────────────────────────────────────────────
# Avatar ownership for a federated account — "the IdP owns it only when
# the IdP actually sends one".
#
# Rule under test (`image_source`, migration 20261130140000):
#
#   * `picture` claim PRESENT → the IdP is the source of truth. The user
#     cannot change the avatar; `can_edit_image` is false and
#     `PUT /me/image` is refused.
#   * `picture` claim ABSENT  → the user owns it. They may set one, and
#     **a later sign-in must not wipe it.**
#
# That last clause is the reason this file exists. The OIDC login path
# wrote `image = claims.picture` unconditionally, so before the
# provenance column existed, letting an OIDC user set an avatar meant
# their next sign-in silently deleted it — a data-loss bug a unit test
# cannot see, because the loss happens on the SECOND login.
#
# Two identities, not one mutated identity: the fake IdP sends a picture
# for every sub except `sub-user-without-picture` (see
# `fake_idp/server.js`). Each is JIT-provisioned as its own OxiCloud
# account, so neither case depends on the order they run in.
#
# Run: bash tests/oidc/run.sh avatar_idp_picture_absent
# ─────────────────────────────────────────────────────────────────────


# ─────────────────────────────────────────────────────────────
# 1 — Become the identity the IdP has no picture for.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{ "sub": "sub-user-without-picture" }

HTTP 200


# ─────────────────────────────────────────────────────────────
# 2 — Sign in. JIT provisioning creates the account with no avatar,
#     because the claim it would have come from is absent.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
nopic_idp_url: header "Location"


GET {{nopic_idp_url}}
[Options]
location: true
# `location-trusted` as well, exactly as the dance in oidc.hurl does it:
# the chain crosses from the OP back to OxiCloud, and without it the
# credentials are dropped on the hop, so it never lands on the SPA URL
# that carries `oidc_code`. Omitting it is why the first version of this
# file failed with "a filter didn't return any result".
location-trusted: true

HTTP 200
[Captures]
nopic_landed_at: url
nopic_code: url regex "oidc_code=([a-f0-9]+)"
[Asserts]
variable "nopic_landed_at" matches "^{{base_url}}/login\\?oidc_code=[a-f0-9]+$"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{nopic_code}}" }

HTTP 200
[Captures]
nopic_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# 3 — The account owns its avatar: editable, and empty for now.
#
#     `can_edit_image` is the whole point. It used to be
#     `!is_oidc_user()`, which refused every federated account
#     regardless of whether the IdP had anything to say about the
#     avatar.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/me
Authorization: Bearer {{nopic_token}}

HTTP 200
[Asserts]
jsonpath "$.full.federation_kind" == "oidc"
jsonpath "$.can_edit_image" == true
jsonpath "$.full.user.image" == null


# ─────────────────────────────────────────────────────────────
# 4 — So the user sets one, and the server accepts it.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/auth/me/image
Authorization: Bearer {{nopic_token}}
Content-Type: application/json
{ "image": "https://example.com/chosen-by-the-user.png" }

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{nopic_token}}

HTTP 200
[Asserts]
jsonpath "$.full.user.image" == "https://example.com/chosen-by-the-user.png"
# Still editable after setting one. Keying the rule off `image IS NULL`
# instead of the provenance column would flip this to false here and
# lock the user out of ever changing it again.
jsonpath "$.can_edit_image" == true


# ─────────────────────────────────────────────────────────────
# 5 — THE PIN. Sign in again, same identity, claim still absent.
#     The avatar the user chose must survive.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
nopic_idp_url_2: header "Location"


GET {{nopic_idp_url_2}}
[Options]
location: true
# `location-trusted` as well, exactly as the dance in oidc.hurl does it:
# the chain crosses from the OP back to OxiCloud, and without it the
# credentials are dropped on the hop, so it never lands on the SPA URL
# that carries `oidc_code`. Omitting it is why the first version of this
# file failed with "a filter didn't return any result".
location-trusted: true

HTTP 200
[Captures]
nopic_code_2: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{nopic_code_2}}" }

HTTP 200
[Captures]
nopic_token_2: jsonpath "$.access_token"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{nopic_token_2}}

HTTP 200
[Asserts]
# Before `image_source`, this read `null` — the login sync had just
# overwritten the user's avatar with the absent claim.
jsonpath "$.full.user.image" == "https://example.com/chosen-by-the-user.png"
jsonpath "$.can_edit_image" == true


# ─────────────────────────────────────────────────────────────
# 6 — The other side of the rule: back to the identity the IdP DOES
#     have a picture for. The IdP owns that avatar.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}

HTTP 200


GET {{base_url}}/api/auth/oidc/authorize
[Options]
location: false

HTTP 307
[Captures]
pic_idp_url: header "Location"


GET {{pic_idp_url}}
[Options]
location: true
# `location-trusted` as well, exactly as the dance in oidc.hurl does it:
# the chain crosses from the OP back to OxiCloud, and without it the
# credentials are dropped on the hop, so it never lands on the SPA URL
# that carries `oidc_code`. Omitting it is why the first version of this
# file failed with "a filter didn't return any result".
location-trusted: true

HTTP 200
[Captures]
pic_code: url regex "oidc_code=([a-f0-9]+)"


POST {{base_url}}/api/auth/oidc/exchange
Content-Type: application/json
{ "code": "{{pic_code}}" }

HTTP 200
[Captures]
pic_token: jsonpath "$.access_token"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{pic_token}}

HTTP 200
[Asserts]
jsonpath "$.full.user.image" == "https://example.com/oidc-test-user.png"
jsonpath "$.can_edit_image" == false


# ─────────────────────────────────────────────────────────────
# 7 — And the refusal is the SERVER's, not the UI's. A client that
#     ignores `can_edit_image` gets 403 — AccessDenied, not 401: the
#     caller is authenticated, the action is not permitted.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/auth/me/image
Authorization: Bearer {{pic_token}}
Content-Type: application/json
{ "image": "https://example.com/not-allowed.png" }

HTTP 403


GET {{base_url}}/api/auth/me
Authorization: Bearer {{pic_token}}

HTTP 200
[Asserts]
# Unchanged — the refusal did not half-apply.
jsonpath "$.full.user.image" == "https://example.com/oidc-test-user.png"


# ─────────────────────────────────────────────────────────────
# 8 — Teardown. The sub override is process state on the fake IdP, so
#     leaving it set would hand the next file an identity it did not
#     ask for. Reset even though step 6 already did: a failure between
#     1 and 6 is exactly when this matters.
# ─────────────────────────────────────────────────────────────
POST {{oidc_issuer}}/control/set-sub
Content-Type: application/json
{}

HTTP 200
