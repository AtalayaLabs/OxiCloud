# =============================================================
# OxiCloud — NC Login Flow v2 — password path, multi-drive picker
# =============================================================
# Sibling to `nc_login_flow_v2.hurl` (protocol init + poll edge
# cases). Where that file exercises the wire shape, THIS file
# exercises the multi-drive fork — the branch in
# `handle_login_submit` (login_v2_handler.rs) that renders the
# drive picker template when `list_folders_with_perms` returns
# ≥ 2 rows, then defers completion until the user picks.
#
# The OIDC equivalent lives at `tests/oidc/oidc.hurl` Step 12 and
# regression-pins the customer-reported bug where OIDC callback
# skipped the picker. This file pins the SAME multi-drive fork
# for the classic password path so a refactor of the shared
# `resolve_drive_or_complete` helper can't silently regress
# either channel.
#
# Coverage (end-to-end simulation of the NC desktop client's
# browser leg + backchannel):
#
#   A. Admin password login → JWT for creating fixtures.
#   B. Create a shared drive owned by admin so admin has
#      exactly 2 drives (default personal + this shared).
#   C. NC LFv2 initiate → capture flow_token + poll_token.
#   D. Pre-completion poll → 404 baseline.
#   E. Anonymous grant → 401. Minting needs a session.
#   F. Sign in at the ONE login door, /api/auth/login. There
#      is no NextCloud login form any more.
#   G. GET the grant options → drives (home first), scopes to
#      preselect, the browser binding, the deadline.
#   G1. Poll AGAIN → still 404. Proves that signing in and
#      viewing the consent step did NOT complete the pairing.
#   G2. POST the grant with a drive and scopes.
#   H. Post-grant poll → 200 with composite `admin~<uuid>`
#      loginName. This is the load-bearing assertion: the
#      drive choice must round-trip into the app-password's
#      login name so NC uploads land on the chosen drive.
#   I. Poll again → 404 (single-use consumed).
#   J. USE the credential over WebDAV.
#   K. The HOME drive gets no chroot marker (bare login name).
#   L. Deny REVOKES: a refused flow cannot be granted.
#   M. RETRY after a refusal works, end to end.
#   N. The flow SURVIVES a logout and is completed by a DIFFERENT
#      account — the property behind "Use another account".
# =============================================================


# ─────────────────────────────────────────────────────────────
# Step A — Admin password login for fixture creation.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token:   jsonpath "$.access_token"
admin_user_id: jsonpath "$.user.full.user.id"


# ─────────────────────────────────────────────────────────────
# Step B — Create a shared drive owned by admin. The admin's
#          default personal drive is already there; this second
#          drive triggers the multi-drive picker branch on the
#          next login (`list_folders_with_perms` returns 2 rows).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "admin-picker-fixture",
  "owner": { "type": "user", "id": "{{admin_user_id}}" }
}

HTTP 201
[Captures]
fixture_drive_id: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# Step C — NC LFv2 initiate. Public endpoint at
#          `/index.php/login/v2` (the bare `/login/v2` alias
#          only exists for the poll surface, not initiate —
#          nc_routes.rs:50 vs :79).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
poll_token: jsonpath "$.poll.token"
# Regex-extract flow_token from the login URL.
# Shape: http://<host>/login/v2/flow/<hex>
flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


# ─────────────────────────────────────────────────────────────
# Step D — Baseline poll. No submission yet, so the flow has
#          no `completed` result. MUST 404.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step E — The grant endpoint REFUSES a request without CSRF.
#
#          **Not an anonymous caller, despite where it sits.**
#          Step A signed in, so the cookie jar already holds a
#          session here — this request carries it and omits
#          `X-CSRF-Token`, which is the CSRF gate refusing, not
#          an authorization one. Worth having either way:
#          completing a pairing mints a credential, so the
#          cookie-authenticated write must demand the
#          double-submit header like any other.
#
#          The genuinely credential-less case is Step N's canary,
#          where a logout has emptied the jar — and it answers
#          401, not 403. That difference is the rule: a missing
#          credential is a challenge to authenticate, a present
#          one failing a check is a refusal. The naming is still
#          a trap worth knowing — `ErrorKind::AccessDenied` and
#          `DomainError::unauthorized` both land on 403, while
#          `AppError::unauthorized` is the 401.
#
#          Not 404: the flow EXISTS and the caller simply has no
#          standing. What matters for this pin is only that it is
#          refused — a 2xx here would mean anyone holding a flow
#          token could mint against an account of the server's
#          choosing.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/pending-flow/{{flow_token}}/grant
Content-Type: application/json
{}

HTTP 403


# ─────────────────────────────────────────────────────────────
# Step F — Sign in at the ONE login door.
#
#          There is no NextCloud login form any more. The
#          pairing continues through `/login?flow=<token>`,
#          which means every method the operator enabled —
#          password, OPAQUE, email link, OIDC — now serves a
#          pairing, and the policies this door enforces
#          (`is_password_login_allowed`, rate limits, a pending
#          password change) apply to it. The deleted form
#          checked NONE of them.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
# The CSRF half of the double-submit pair, read from the cookie the
# login set. Needed because the grant below is a cookie-authenticated
# POST, and this suite deliberately uses that shape rather than a
# Bearer token: the SPA is the grant endpoint's only caller, so a
# Bearer request would pass a test the real client shape could still
# fail. Safe methods are exempt, which is why Step G needs nothing.
csrf_token: cookie "oxicloud_csrf"


# ─────────────────────────────────────────────────────────────
# Step G — What the grant step renders.
#
#          Drives, the scopes to preselect, and whether this
#          browser is the one that opened the flow.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/auth/pending-flow/{{flow_token}}/options

HTTP 200
[Captures]
# Index 1 is the non-home drive: the server puts home at 0, so
# submitting [1] makes the composite marker differ from the bare
# login name and actually exercises the `~<uuid>` path.
shared_folder_id: jsonpath "$.drives[1].id"
[Asserts]
jsonpath "$.drives" count >= 2
# Home FIRST. The deleted picker encoded this through Askama's
# `loop.first`, tying both the default-checked radio and the
# "Home" badge to position. The ordering moved into the handler
# when the template went, so it needs a pin of its own —
# nothing else would notice home drifting to the middle.
jsonpath "$.drives[0].is_home" == true
# This browser opened the flow, so it claims the binding. A
# `false` here would mean every pairing hit the cross-browser
# confirmation, which is the failure mode that makes the warning
# meaningless through habituation.
jsonpath "$.browser_matches" == true
# The binding cookie has to come BACK, or the server remembers a
# nonce the browser can never present and every later request
# looks like a different browser.
header "Set-Cookie" contains "oxicloud_flow_"
header "Set-Cookie" contains "HttpOnly"
# Scopes to preselect. `all` was the P0: an unparseable value
# that failed closed to the empty set, so every paired client
# authenticated and was then refused on every request. Neither
# that nor an empty string may ever appear here again.
jsonpath "$.suggested_scopes" matches "^oxicloud:"
jsonpath "$.suggested_scopes" not contains "all"
# The deadline the consent screen shows. The email path can
# easily outlive the flow, and an expired one cannot be
# recovered in the browser — the client polls the old token and
# nothing can tell it about a new one.
jsonpath "$.expires_in_secs" > 0


# ─────────────────────────────────────────────────────────────
# Step G1 — Poll AGAIN → still 404.
#
#           Signing in and LOOKING at the grant step must not
#           complete the pairing. This is the pin that keeps
#           consent meaningful: a regression that minted at
#           login would hand the client a credential before the
#           user had seen, let alone chosen, its scopes.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step G2 — Complete the pairing.
#
#           A POST, deliberately. The deleted path completed on
#           a GET for the OIDC case, which is prefetchable and
#           embeddable — most of what makes a one-click grant
#           dangerous.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/pending-flow/{{flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{
  "drive_id": "{{shared_folder_id}}",
  "scopes": "oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:contacts:rw,oxicloud:sharing:ro"
}

HTTP 200
[Asserts]
# The composite marker, echoed. `basic_auth_middleware` reads
# the `~<uuid>` suffix as a chroot marker, so without it a sync
# client targets the home drive whatever the user picked.
jsonpath "$.login_name" matches "^{{username}}~[0-9a-f-]{36}$"
jsonpath "$.login_name" contains "{{shared_folder_id}}"
# Scopes echoed AFTER the ceiling applied, so a narrowed request
# cannot leave the UI claiming the wider set.
jsonpath "$.scopes" contains "oxicloud:files:rw"
# No secret in this response: the client gets it through its own
# poll, server to server. Putting it here too would duplicate a
# show-once value into a browser response for a client that
# never reads it.
jsonpath "$.appPassword" not exists


# ─────────────────────────────────────────────────────────────
# Step H — Post-picker poll. NOW the credentials appear.
#
#          The composite `admin~<folder_id>` login name proves
#          the picker choice round-tripped into the app
#          password's login name (basic_auth_middleware.rs
#          treats the `~<uuid>` suffix as a chroot marker for
#          subsequent WebDAV / NC requests). Without the
#          composite, the sync client would target the home
#          drive regardless of what the user picked.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 200
[Captures]
# Captured so Step J can actually USE the credential. Asserting
# it `isString` was all this file did before, which is how a mint
# that produced a credential reaching NOTHING shipped green.
nc_app_password: jsonpath "$.appPassword"
nc_login_name:   jsonpath "$.loginName"
[Asserts]
# Loose host match — the server derives base_url from its bind
# config (which lands on `127.0.0.1` when neither
# OXICLOUD_BASE_URL nor the host env is set), while test.env
# uses `localhost` for its own variable. Both resolve to the
# same address for a client; pin the port, not the host.
jsonpath "$.server"      matches "^https?://[^/]+:8087$"
jsonpath "$.appPassword" isString
# Load-bearing composite-marker assertion. Pre-fix (or if a
# refactor ever drops the picker branch) this would show the
# bare `admin` with no `~`.
jsonpath "$.loginName" matches "^{{username}}~[0-9a-f-]{36}$"
# Belt-and-braces: the exact folder id we picked in Step G is
# what got wired into the login name. Catches a hypothetical
# drive/folder id swap in `handle_drive_pick`.
jsonpath "$.loginName" contains "{{shared_folder_id}}"


# ─────────────────────────────────────────────────────────────
# Step I — Poll again — MUST 404. The completed result is
#          single-use (poll() removes it from the state map
#          on read); a regression that failed to remove would
#          leak credentials to any subsequent poll with the
#          same token, effectively a replay window.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{poll_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# Step J — USE the minted credential, which is the whole point
#          of a login flow and was never tested.
#
# Regression: `create_nc` wrote the literal `"all"` into
# `app_passwords.scopes`. Once the credential-scope work made
# that column load-bearing, `"all"` failed to parse — no
# `oxicloud:` prefix, not one of the three legacy aliases — and
# `ScopeSet::from_credential` fails CLOSED, so the set resolved
# to empty and this PROPFIND returned 403. Every NextCloud
# client paired through a browser got a credential that could
# reach nothing, one per pairing.
#
# It shipped green because this file (and oidc.hurl) asserted
# only `jsonpath "$.appPassword" isString` and stopped there,
# while every other NC test mints through the REST endpoint,
# which narrows correctly via `create`. A mint is not covered by
# asserting that it returned a string.
#
# `loginName` is the composite `user~driveuuid` the picker
# produces, so this is byte-for-byte the first request a real
# client makes after pairing — and it must run BEFORE the
# teardown below, which deletes the drive it is chrooted to.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/remote.php/dav/files/{{nc_login_name}}/
Depth: 0
[BasicAuth]
{{nc_login_name}}: {{nc_app_password}}

HTTP 207


# ─────────────────────────────────────────────────────────────
# Step K — The HOME drive must NOT get a chroot marker.
#
#          **The case a real client actually produces, and the one
#          that broke in Ed's sandbox.** The grant page used to
#          send a drive id unconditionally, including for the
#          default drive. That put `~{uuid}` in the login name,
#          and `SharedNcSession` then requires the DAV path's user
#          segment to equal the whole composite — which a client
#          never sends. It asks for `/remote.php/dav/files/<user>/`
#          using the plain name: it is never told the composite
#          (OCS reports `user@drivename`), and an existing account
#          keeps whatever name it was configured with.
#
#          So the credential authenticated, resolved its chroot,
#          and was refused 403 on every request — "pairing
#          completed but credentials not working".
#
#          Steps E–J above could not catch it: they pick
#          `drives[1]`, the NON-home drive, where the composite is
#          correct and the test supplies it in the path itself.
#          Only the default-drive case distinguishes the two, which
#          is why this leg exists.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
home_poll_token: jsonpath "$.poll.token"
home_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


GET {{base_url}}/api/auth/pending-flow/{{home_flow_token}}/options

HTTP 200
[Asserts]
jsonpath "$.drives[0].is_home" == true


# No `drive_id`: what the grant page sends when the chosen drive is
# the default one.
POST {{base_url}}/api/auth/pending-flow/{{home_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{}

HTTP 200
[Asserts]
# BARE, no `~`. The assertion that would have caught the regression.
jsonpath "$.login_name" == "{{username}}"
jsonpath "$.login_name" not contains "~"


POST {{base_url}}/login/v2/poll
[FormParams]
token: {{home_poll_token}}

HTTP 200
[Captures]
home_app_password: jsonpath "$.appPassword"
home_login_name: jsonpath "$.loginName"
[Asserts]
jsonpath "$.loginName" not contains "~"


# The client's real first request: the plain user segment in the path,
# which is the shape that 403'd.
PROPFIND {{base_url}}/remote.php/dav/files/{{username}}/
Depth: 0
[BasicAuth]
{{home_login_name}}: {{home_app_password}}

HTTP 207


# ─────────────────────────────────────────────────────────────
# Step L — Deny REVOKES the flow.
#
#          The security half of the Deny button. Walking away from
#          the consent step would leave the token live for the rest
#          of its TTL, completable by anyone still holding it — a
#          second tab, a shared link, the crafted link the browser
#          binding exists for. Refusing has to close that window at
#          once, so this grants NOTHING and then proves the token is
#          dead.
#
#          A fresh flow, because every earlier one in this file has
#          been consumed.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
deny_poll_token: jsonpath "$.poll.token"
deny_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


POST {{base_url}}/api/auth/pending-flow/{{deny_flow_token}}/deny
X-CSRF-Token: {{csrf_token}}

HTTP 204


# The flow is GONE, not merely hidden: a grant must now fail. This is
# the assertion that distinguishes revoking from navigating away — a
# Deny that only redirected the browser would still pass the poll
# check below, because a pending flow and a removed one both answer
# 404 there.
POST {{base_url}}/api/auth/pending-flow/{{deny_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{}

HTTP 404


# And the client never gets credentials. 404 is also what it saw
# while the flow was pending — Login Flow v2 has no "denied" reply,
# so the client times out, exactly as it does when a user closes the
# tab.
POST {{base_url}}/login/v2/poll
[FormParams]
token: {{deny_poll_token}}

HTTP 404


# Refusing twice is not an error. The endpoint answers the same
# either way on purpose: telling a caller "there was nothing there"
# would tell a prober which tokens are live.
POST {{base_url}}/api/auth/pending-flow/{{deny_flow_token}}/deny
X-CSRF-Token: {{csrf_token}}

HTTP 204


# ─────────────────────────────────────────────────────────────
# Step M — RETRY after a refusal, end to end.
#
#          What a user actually does after denying: try again,
#          usually from the same client seconds later. A refusal
#          must leave nothing behind that breaks it, and there are
#          two ways it could.
#
#          **The browser binding.** Each flow's nonce lives in its
#          own cookie, `oxicloud_flow_<first16>`, precisely so a
#          previous flow cannot answer for this one. Were it a single
#          shared name, the stale nonce from the denied flow would
#          make this one look foreign and every retry would meet the
#          cross-browser confirmation — the habituation failure that
#          the Strict-cookie bug already caused once on the magic
#          link. `browser_matches` below is that assertion.
#
#          **The flow map.** `deny` must remove ONE entry. A
#          `clear()` where a `remove()` belonged would pass every
#          other leg in this file, because each works with a single
#          flow at a time. Reaching a fresh grant at all is what
#          catches it.
#
#          Ends with a real request, because a retry that mints an
#          unusable credential is the failure this whole file exists
#          to catch.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
retry_poll_token: jsonpath "$.poll.token"
retry_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


GET {{base_url}}/api/auth/pending-flow/{{retry_flow_token}}/options

HTTP 200
[Asserts]
# Not poisoned by the refused flow's binding.
jsonpath "$.browser_matches" == true
jsonpath "$.expires_in_secs" > 0
# The refusal did not narrow what a later pairing may be granted.
jsonpath "$.suggested_scopes" matches "^oxicloud:"


POST {{base_url}}/api/auth/pending-flow/{{retry_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{csrf_token}}
{}

HTTP 200
[Asserts]
# Home drive, so bare — the same invariant Step K pins, checked here
# on the path a user reaches by retrying.
jsonpath "$.login_name" == "{{username}}"


POST {{base_url}}/login/v2/poll
[FormParams]
token: {{retry_poll_token}}

HTTP 200
[Captures]
retry_app_password: jsonpath "$.appPassword"
retry_login_name: jsonpath "$.loginName"
[Asserts]
jsonpath "$.appPassword" isString


# The credential works. A retry that paired "successfully" and then
# 401'd would be indistinguishable, from the user's side, from the
# refusal having broken something.
PROPFIND {{base_url}}/remote.php/dav/files/{{retry_login_name}}/
Depth: 0
[BasicAuth]
{{retry_login_name}}: {{retry_app_password}}

HTTP 207


# ─────────────────────────────────────────────────────────────
# Step N — The flow SURVIVES a logout and a different account
#          completing it.
#
#          **The load-bearing property behind "Use another
#          account".** Already being signed in pauses the login on
#          "You are signed in as …", and the escape hatch signs out
#          and returns to `/login?flow=<token>`. If the flow did not
#          outlive the logout, the user would sign in as the RIGHT
#          account and find nothing waiting — the pairing silently
#          abandoned at the moment they were being careful.
#
#          Two things are asserted that nothing else covers:
#
#          - the flow is not bound to the SESSION that first viewed
#            it. `/options` claims a browser nonce on first sight, so
#            it would be easy to tie the flow to whoever got there
#            first; this grants as a DIFFERENT user than the one who
#            opened it.
#          - the browser binding still MATCHES afterwards. It binds
#            a browser, not an account, and its cookie is scoped to
#            `/api/auth/pending-flow` — untouched by logout. Were it
#            cleared, switching accounts would land every user on
#            the cross-browser confirmation, which is the warning
#            that stops meaning anything once it always fires.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "username": "nc-switch-user",
  "password": "NcSwitchPass1!",
  "email":    "nc-switch-user@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
# Captured for the teardown. `username` is UNIQUE, so leaving this
# user behind makes the NEXT run of this file fail at 409 on the
# create above — and `run.sh` resets the database per invocation, not
# per file.
switch_user_id: jsonpath "$.user.id"


POST {{base_url}}/index.php/login/v2

HTTP 200
[Captures]
switch_poll_token: jsonpath "$.poll.token"
switch_flow_token: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"


# Admin opens the consent step first — this is what claims the
# browser nonce, and what a session-bound implementation would latch
# onto.
GET {{base_url}}/api/auth/pending-flow/{{switch_flow_token}}/options

HTTP 200
[Asserts]
jsonpath "$.browser_matches" == true


# "Use another account": sign out without granting.
POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}

HTTP 200


# CANARY, and the file's only genuinely credential-less request: the
# logout above emptied the jar. 401 rather than the 403 of Step E,
# which carried a session and merely lacked CSRF — a missing
# credential is a challenge to authenticate, a present one failing a
# check is a refusal.
#
# Without this leg a surviving session cookie would make everything
# below re-test admin's own pairing and pass for the wrong reason.
GET {{base_url}}/api/auth/pending-flow/{{switch_flow_token}}/options

HTTP 401


# Back as somebody else, the way the login page returns with
# `?flow=` intact.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "nc-switch-user", "password": "NcSwitchPass1!" }

HTTP 200
[Captures]
switch_csrf: cookie "oxicloud_csrf"


GET {{base_url}}/api/auth/pending-flow/{{switch_flow_token}}/options

HTTP 200
[Asserts]
# The flow outlived the logout.
jsonpath "$.expires_in_secs" > 0
# Same BROWSER, different account — the binding is about the browser,
# so it must still match. A cleared nonce here would mean every
# account switch meets the cross-browser warning.
jsonpath "$.browser_matches" == true


POST {{base_url}}/api/auth/pending-flow/{{switch_flow_token}}/grant
Content-Type: application/json
X-CSRF-Token: {{switch_csrf}}
{}

HTTP 200
[Asserts]
# Minted for the SECOND user, not the one who opened the consent
# step. This is the assertion that a session-bound flow would fail.
jsonpath "$.login_name" == "nc-switch-user"


POST {{base_url}}/login/v2/poll
[FormParams]
token: {{switch_poll_token}}

HTTP 200
[Captures]
switch_app_password: jsonpath "$.appPassword"
[Asserts]
jsonpath "$.loginName" == "nc-switch-user"


# And it works — the client is paired to the account the user chose.
PROPFIND {{base_url}}/remote.php/dav/files/nc-switch-user/
Depth: 0
[BasicAuth]
nc-switch-user: {{switch_app_password}}

HTTP 207


# Back to admin, so the teardown below can delete the fixture drive.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# ─────────────────────────────────────────────────────────────
# Teardown — remove the fixture shared drive.
#
# CRITICAL: individual Hurl files inside `tests/api/run.sh`
# share DB state within a single run (postgres restarts once
# per run.sh, not per file). Leaving this drive around inflates
# admin's `list_folders_with_perms` result from 1 to 2, which
# breaks any downstream file that assumes admin has exactly one
# root folder (files-folders.hurl:43, favorites.hurl:59,
# recent.hurl:47, and any future test using `/api/folders`).
# Every hurl that creates a persistent drive/folder MUST clean
# it up here, not rely on the next run.sh invocation to reset.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/drives/{{fixture_drive_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# The account-switch fixture, for the same reason: its username is
# UNIQUE, so a leftover turns the next run's create into a 409.
DELETE {{base_url}}/api/admin/users/{{switch_user_id}}
Authorization: Bearer {{admin_token}}

HTTP *
[Asserts]
status >= 200
status <  300
