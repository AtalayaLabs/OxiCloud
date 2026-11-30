# =============================================================
# OxiCloud — a NextCloud pairing survives a magic-link sign-in
# =============================================================
# **The one path where the continuation is most easily lost.** A
# pairing starts in the NextCloud client, the browser opens the
# unified login, the user picks "email me a link" — and then leaves.
# They come back minutes later from their mail client, through a URL
# this server issued and the login page never saw.
#
# Before the work this pins, that case silently dropped the pairing:
# `SendMagicLinkDto` took only an email, and redemption hard-coded its
# destination to `/files`. The user got a session, landed on their
# files, and the client went on polling a flow nobody would ever
# complete — indistinguishable, from the client's side, from a slow
# user.
#
# Why it belongs in the `oidc` suite rather than `api`: this needs a
# deployment with SMTP configured and `magic_link` in
# `OXICLOUD_AUTH_METHODS`, which is what `server-with-oidc.env`
# provides. The mail stub (`/api/admin/smtp/test/captured`) is how the
# emailed link is read back.
#
# The decisive assertion is Step E: the redemption's `Location` must
# carry `flow=<token>`. Nothing else in the system would notice if it
# stopped — there is no error, no log, just a user on the wrong page.
#
#   A. Admin login — needed to read the mail stub.
#   B. NC client initiates LFv2 → flow token + poll token.
#   C. Register a magic-link-eligible external user.
#   D. Request a login link WITH the pairing attached.
#   E. Redeem it → 3xx to `/login?flow=<token>`. THE PIN.
#   F. The redemption did not complete the pairing (poll still 404).
#   G. The grant step is reachable, on a real session.
#   H. The mint REFUSES: this fixture has no username, and Basic
#      auth resolves usernames only, so a credential minted here
#      would authenticate nowhere. Refusing beats handing over one
#      that 401s on every request.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step A — Admin login, for the mail stub.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Step B — The NC client initiates a pairing. Public endpoint,
#          no credentials yet.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
ml_poll_token: jsonpath "$.poll.token"
ml_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


# ─────────────────────────────────────────────────────────────
# Step C — A magic-link-eligible user. An external account on
#          this deployment: strict policy forbids magic links for
#          password and OIDC users, so an external one is the row
#          that is actually allowed to receive a login link.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/register
Content-Type: application/json
{ "email": "nc-pairing-mail@oxicloud.local" }

# Anti-enumeration: register answers 200 regardless.
HTTP 200


# ─────────────────────────────────────────────────────────────
# Step D — Request the login link, WITH the pairing attached.
#
#          `flow` on the send request is what associates the two.
#          The server stores it on the token row — never in the
#          emailed URL — so a crafted redemption cannot aim at
#          somebody else's pairing.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/magic-link/send
Content-Type: application/json
{ "email": "nc-pairing-mail@oxicloud.local", "flow": "{{ml_flow_token}}" }

HTTP 200


GET {{base_url}}/api/admin/smtp/test/captured?to=nc-pairing-mail@oxicloud.local
Authorization: Bearer {{admin_token}}

HTTP 200
[Captures]
magic_token: jsonpath "$.text_body" regex "/magic/v1/([A-Za-z0-9_-]+)"
[Asserts]
jsonpath "$.subject" == "Sign in to OxiCloud"
jsonpath "$.text_body" contains "/magic/v1/"
# The pairing token must NOT be in the email. It is associated
# server-side; putting it here would let anyone who could read OR
# guess the URL aim a redemption at a flow of their choosing.
jsonpath "$.text_body" not contains "{{ml_flow_token}}"


# ─────────────────────────────────────────────────────────────
# Step E — Redeem the link. **The pin.**
#
#          `location: false` so the redirect itself is asserted
#          rather than followed. The destination must carry the
#          pairing; a regression here is silent — the user lands
#          signed in on the wrong page and the client keeps
#          polling.
#
#          `/login?flow=`, not the grant page directly: the login
#          page already maps a flow's KIND to a destination and
#          redirects straight through when a session exists, so
#          the server reuses that one table instead of keeping a
#          second copy of it.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/magic/v1/{{magic_token}}
[Options]
location: false

HTTP *
[Asserts]
status >= 300
status <  400
header "Location" contains "/login?flow="
header "Location" contains "{{ml_flow_token}}"
# NOT the default landing. That is what it used to be, for every
# magic-link redemption including this one.
header "Location" not contains "/shared-with-me"
[Captures]
# The CSRF half of the double-submit pair. The redemption mints a real
# session — `append_csrf_cookie`, the same as a password login — and
# this capture is what proves it: without a usable CSRF cookie the
# grant below could not be made from a browser at all.
csrf_token: cookie "oxicloud_csrf"


# ─────────────────────────────────────────────────────────────
# Step F — The redemption did NOT complete the pairing.
#
#          Signing in is not granting. A regression that minted
#          here would hand the client a credential before the user
#          had seen its scopes — and on this path the user has not
#          even reached the consent screen yet.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{ml_poll_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step G — The grant step is reachable, and the session is real.
#
#          The session from the redemption is what authorises this,
#          which is the other half of the claim: the email path
#          produces a REAL session, not a one-off minting right.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/pending-flow/{{ml_flow_token}}/options

HTTP 200
[Asserts]
jsonpath "$.expires_in_secs" > 0
# `all` was the P0: unparseable, failing closed to the empty set,
# so a paired client authenticated and was then refused on every
# request. It must not reappear on this path either.
jsonpath "$.suggested_scopes" not contains "all"


# ─────────────────────────────────────────────────────────────
# Step H — The mint REFUSES an account with no username.
#
#          This fixture registered with an email and nothing else,
#          so `users.username` is NULL — the JWT claim is built with
#          `unwrap_or("")` and arrives empty. Basic auth resolves an
#          identifier with `get_user_by_username` and nothing else,
#          so a credential minted for this account would
#          authenticate nowhere: the pairing completes, the client
#          collects a password, every request answers 401.
#
#          **That is the `all`-scope shape again** — a credential
#          that looks healthy and works nowhere — so the mint
#          refuses rather than handing one over. This leg is what
#          found it: the scenario used to end with a PROPFIND, which
#          returned 401 and looked like a pairing bug rather than a
#          missing identifier.
#
#          The flow's own claim — that a pairing survives the email
#          round trip — is already proven by Step E's redirect. A
#          minted credential actually WORKING is covered by
#          `tests/api/nc_login_flow_v2_drive_picker.hurl`, whose
#          fixture has a username.
#
#          The real fix is for Basic auth to accept an email the way
#          `LoginDto` already documents (dispatch on `@`, namespaces
#          provably disjoint). Until then, refusing is honest.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/pending-flow/{{ml_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{}

HTTP 400


# The client gets nothing, which is the point: a refused mint must
# not leave credentials behind for the poll to hand over.
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{ml_poll_token}}

HTTP 404
