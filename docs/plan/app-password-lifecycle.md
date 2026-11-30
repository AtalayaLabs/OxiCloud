# App-password lifecycle

**Status: IMPLEMENTED, including the NextCloud login flow.** The
NC-specific login form is deleted and pairing runs through the single SPA
login, then drive selection plus scope consent (§ The NextCloud login flow
folds into the single SPA login). That section absorbs the separate
NC-login-unification plan rather than duplicating it.

Shipped on `feat/app-password-lifecycle`: idle expiry enforced in the
Basic-auth queries, `origin`, `last_used_ip`/`last_used_ua`, hard delete,
enable/disable, scope editing, secret rotation, the daily janitor, the OCS
logout fix (now served under both OCS versions), the published scope
catalogue, the merged credential list with its shared scope and device
components, and app-password disabling on a password change.

The pairing flow grew past its design while being used, and these shipped
with it:

- **a consent step that can be refused.** `Deny` revokes the flow server
  side rather than navigating away — walking off leaves a token completable
  by anyone still holding it — and the client is told nothing because Login
  Flow v2 has no reply for it;
- **an identity confirmation.** Already being signed in used to go straight
  to consent, so a user could grant as an account they never chose on that
  page: a shared machine, a second account, a colleague's browser. The
  login now pauses on who is about to grant, with the pairing and its
  deadline shown, and `Use another account` keeps the flow across the
  logout — including an identity provider's, which leaves the SPA
  entirely;
- **a live deadline** on both screens, because "expires in 10 minutes" is
  true for one instant and misleading for the next ten;
- **429 with `Retry-After` for a client failing auth in a loop**
  (§ Backing off a looping client), which is the only thing that stops a
  disconnected NextCloud client retrying ten times a second;
- **scope suggestions derived from what the surfaces require**, after a
  narrower guess shipped a credential that synced files and failed every
  share operation.

Several things were learned by building it that the plan above did not
predict, each recorded at its own section — these three first:

- **the OCS logout endpoint declared `security:rw`**, which made it
  unreachable by the only caller it exists for — a client authenticates with
  an app password, and that ceiling withholds `security`. It is scopeless
  now: authorization is by possession, since the endpoint takes no id and can
  only delete the credential whose secret was presented;
- **cross-user mutations answered 403**, distinguishing "exists but is not
  yours" from "does not exist". Now 404 with an audit line, per the
  anti-enumeration rule;
- **`revoke_all_for_user` had zero callers** — app passwords survived a
  password change entirely. Both real doors call it now, disabling rather
  than deleting so scopes and device history survive for the user to audit.

An app password today has one lifecycle verb — `DELETE`, which is a soft
revoke — and no way back. Nothing ever collects the rows, nothing expires by
default, and the one credential property a user might want to change (its
scopes) is immutable by construction. This plan makes the lifecycle explicit:
a user enables, disables or deletes; a janitor collects what is provably
dead; and scopes become editable through one component that later serves
device-flow consent and any future API-key kind.

## Decisions

1. **`DELETE` is a true delete**, with an audit line. No more `active =
   FALSE` masquerading as removal.
2. **Enable / disable is a user-facing state.** Pausing a client and
   discarding it are different intents and get different controls.
3. **A janitor deletes what is provably dead**, on the `grant_cleanup`
   pattern:
   - expired more than 15 days ago (grace);
   - created more than 15 days ago and **never used**.
4. **One credential list.** The "App Passwords" table and the "Client
   Sessions" table merge.
5. **Scopes are visible and editable** from that list, behind one button.
6. **One scope component**, reused by the credential list, the device-flow
   consent screen, and any future API-key UI.
7. **`last_used_ip` and `last_used_ua` are recorded**, throttled by the
   existing auth cache.
8. **Expiry is by IDLENESS, not by deadline.** A credential dies when it has
   not been *used* for a configured window. An absolute `expires_at` stays
   **optional and user-defined, defaulting to none**.
9. **A secret can be rotated** — the credential keeps its identity, label,
   scopes and history, and gets a new secret. This is the leak response.
10. **Provenance is stored, not guessed.** A column records whether a
    credential was created by the user or minted automatically by a client
    protocol.

## Why each one, where it is not obvious

**A disabled row must never be collected.** `delete_expired` already exists
(`WHERE (active = FALSE) OR (expires_at < NOW())`) and has **zero callers**.
Wiring it as-is would delete every credential a user deliberately paused, so
decision 2 forces decision 3's predicate to change: *disabled* and *garbage*
stop sharing a column. The janitor keys on expiry and on never-having-been-used,
never on `active`.

**Age alone is not garbage.** On the reference instance 17 of ~21 credentials
are older than a month, and most are presumably live sync clients. A janitor
keyed on `created_at` would unpair working devices. `created_at` only becomes
evidence when paired with `last_used_at IS NULL` — a credential minted and
never once used is a pairing abandoned mid-flow, which is the only
unambiguous garbage in the table.

**Decision 8 is idle expiry, and a deadline was the wrong tool.** Today
nothing expires at all: `create_nc` passes `expires_at = None` and the REST
path derives it from an `Option` the SPA never sends, so only a Hurl test
ever sets one. The obvious fix — always set `expires_at`, default one year —
was considered and rejected:

- a sync client is meant to run for years, so an anniversary deadline breaks
  **every client in the deployment** on a rolling basis, silently (sync just
  stops), with re-pairing each device as the only remedy. That is an annual
  support burden on a product whose operator is not an SRE team;
- it would need a whole renewal apparatus to be usable — an extend action,
  expiry warnings in the UI, a countdown — all of which exists only to undo
  the deadline it just imposed;
- and it buys little. Bounding a leaked credential at 365 days is weak
  protection, and decisions 1 and 9 already give the real leak response:
  delete, or rotate the secret.

**The row that actually needs collecting is the one on a laptop that was
thrown away**, and no deadline catches it reliably — that credential *was*
used, so a never-used rule never sees it, and with no expiry it stays valid
forever. Idleness catches exactly it:

```sql
COALESCE(last_used_at, created_at) < NOW() - <idle window>
```

Four properties follow, and together they are why this is the better design:

- **a working client renews itself by being used.** No anniversary, no
  breakage, no extend action, no expiry warnings — the entire renewal problem
  a deadline creates simply does not exist;
- **an abandoned device dies on its own**, which is the liability worth
  removing;
- **`COALESCE` unifies "never used since creation" with "used then
  abandoned"** into one predicate — though two *windows*, since a pairing
  abandoned mid-flow deserves a short one while a laptop that went quiet
  deserves a long one;
- **nothing needs backfilling.** Existing rows keep `expires_at IS NULL` and
  are governed by `created_at`, so no migration can accidentally expire a
  live credential on deploy.

**An absolute `expires_at` stays, optional and defaulting to none.** It is
genuinely right for what it fits — a script's credential, or a contractor's,
that should die on a known date. It is wrong only as a default for a sync
client.

**Idleness must be enforced at auth, not merely collected.** Otherwise a
credential dormant for seven months still works right up until the janitor
happens to run. The `COALESCE` condition joins the two auth queries
(`get_active_by_user_prefix`, `get_active_by_user_id`), which already carry
an `expires_at` check in the same `WHERE` — so this is one more conjunct in a
predicate that already exists, not a new code path.

Two consequences to accept deliberately:

- **a returning device must re-pair.** A laptop opened after eight months is
  refused and the user pairs again. That is the correct outcome — it is
  indistinguishable from the thrown-away laptop we are trying to kill — but
  it should be said out loud rather than discovered.
- **`last_used_at` is only accurate to 300 s**, because `touch_last_used`
  fires on a cache miss. Against a window measured in months that is noise,
  but the idle window must never be configured near the cache TTL.

**Rotate keeps the credential's identity, which is the whole point of having
it rather than delete-plus-create.** The row id, label, scopes, `created_at`
and position in the list survive; only the secret changes. A user rotating a
leaked phone credential does not want their list to gain a row, lose the
history, and need its scopes set up again.

Four things it must get right, each of which is a way to break it silently:

- **`password_hash` and `prefix` are rewritten together.** The auth path
  looks up candidates *by prefix* and only then verifies the hash, so a hash
  written without its prefix is simply unreachable — the credential would
  fail with no error anywhere.
- **`last_used_at`, `last_used_ip` and `last_used_ua` are cleared.** They
  describe the *old* secret's use, and leaving them makes a freshly rotated
  credential look like it was used from wherever the compromised one was.
- **The cache is invalidated for the user.** Otherwise the old secret keeps
  authenticating for up to 300 s after a rotate — which is precisely the
  window a leak response cannot have.
- **Prefix collisions are tolerated, not prevented.** There is no UNIQUE
  constraint on `prefix`, which is why the verify path already loops Argon2
  over every candidate sharing one. A rotate that happens to generate a
  colliding prefix is therefore correct, but the loop is the reason — it is
  not an accident to be "fixed" by adding uniqueness without reading that
  path.

The UI also has to warn before the deadline rather than after. A client that
stopped syncing three weeks ago because nobody saw an expiry date is a worse
outcome than no expiry at all.

**Decision 10 is what makes the merge safe, and it must be stored rather
than derived.** The provenance is a fact about how the row was created, known
only at the mint, and nothing in the row records it today. Three reasons a
column beats a derivation:

- **The current derivation is a string guess.** `isAutoAppPassword()` does an
  exact `AUTO_LABELS.includes(pw.label)` match on
  `['Nextcloud', 'Nextcloud (OIDC)']`, so a user who names a credential
  exactly `Nextcloud` is misfiled, and the rule lives in the frontend where
  the backend cannot enforce it.
- **A derived flag and a better label are mutually exclusive.** The moment
  `create_nc` writes `Nextcloud (macOS)` (open question 3), exact matching
  stops working. A column makes the label free to improve.
- **Policy may legitimately differ by provenance.** Whether an OCS logout
  deletes, what default lifetime applies, and whether a credential is
  user-renewable are all questions whose answer may depend on who minted it.
  A guess cannot carry policy.

**Name it `origin`, not `kind`.** `CredentialKind` already exists and means a
different axis entirely — app-password vs device-flow vs interactive-session,
which is what selects the scope *ceiling*. A second `kind` on the same entity
would collide with it in every conversation and every grep.

**Merging the two tables removes a label guess, not just a heading.**
"Client Sessions" is not a server concept: `isAutoAppPassword()` does an exact
`AUTO_LABELS.includes(pw.label)` match on `['Nextcloud', 'Nextcloud (OIDC)']`.
A user who names a credential exactly `Nextcloud` lands in that section today.
After the merge the distinction needs a real signal — a field on the DTO — or
it must disappear. **The merge also fixes a hole:** the auto section has no
Status column, and it is where credentials accumulate one per pairing, so
today a disabled or expired client session is indistinguishable from a working
one in exactly the place that matters most.

**Editing scopes invalidates an invariant we documented.**
`CachedBasicAuthResult` carries `scopes` *because* nothing could edit them —
the comment says so, and `nextcloud/basic_auth_middleware.rs` repeats it
verbatim. Decision 5 makes that false, so every scope write must call
`invalidate_auth_cache_for_user` and both comments must be rewritten. Without
that, a narrowing would not take effect for up to 300 s, which is precisely
the staleness the same comment rejects for `role`.

**`last_used_ip` is free of write amplification, and is a sample.**
`verify_basic_auth` wraps the slow path in moka's `try_get_with`, and
`touch_last_used` sits inside `verify_basic_auth_uncached`, so it already
fires only on a cache miss — at most once per 300 s per credential. The IP
inherits that for nothing. Two consequences to respect:

- the IP must come from `trusted_proxy::client_ip`, never the raw socket
  address, or every row behind a reverse proxy records the proxy — and an
  untrusted `X-Forwarded-For` must not be believed, or a user forges it;
- the IP must **not** join the cache key. Keying on it fragments the cache
  per source address, destroying the 300 s throttle and handing an attacker
  cheap evictions. It is passed through to the uncached path only.

So `last_used_ip` answers "roughly where was this credential last seen",
labelled as such. It is not an access log: two IPs inside one TTL window
leave one unrecorded. Real coverage is an audit-log concern, not a column.

**`last_used_ua` is the more useful of the two**, and the reason to record
both. Every device in a household sits behind one NAT address, so the IP
column will read identically on every row and answers nothing; the user agent
names the device. NextCloud clients are distinctive — `mirall/3.13.0
(Nextcloud, macos-23.5.0 …)`, `Nextcloud-android/3.27.1`,
`Nextcloud-iOS/5.0.3` — so it directly answers "which of these five identical
`Nextcloud` rows is my old phone?", which is the question a user must answer
before safely disabling or deleting one.

It is **client-controlled input**, so three rules follow: truncate at write
to a bounded length (mirall's is ~130 characters, and a UA has no upper
bound), never reject a long one — the touch is fire-and-forget (`let _ = …`),
so a failed write would silently record nothing; and treat it as untrusted
text on display. Svelte escapes by default, so the risk is low, but it must
not be interpolated into anything that parses.

Both columns are visible only to the credential's owner on their own profile,
which is the same thing NextCloud's and Google's "your devices" screens do.
They are a self-service disambiguation aid, not a surveillance surface.

## Shape

### Database

One migration:

- `ADD COLUMN last_used_ip INET` and `ADD COLUMN last_used_ua VARCHAR(256)`
  — both nullable, as a credential has neither before first use.
  (Deliberately not following the NOT-NULL provenance convention, which is
  for columns written at creation.) The UA is bounded and **truncated at
  write**, not rejected.
- `ADD COLUMN origin` — decision 10. **Follow `auth.sessions.origin`
  exactly** (`20261013000000_sessions_origin.sql`), which already means "how
  this row was minted" on the sibling entity. That makes `origin` the house
  vocabulary for this concept rather than a new word, and fixes the shape:

  ```sql
  ALTER TABLE auth.app_passwords
      ADD COLUMN IF NOT EXISTS origin TEXT NOT NULL DEFAULT 'unknown';
  ALTER TABLE auth.app_passwords
      ADD CONSTRAINT app_passwords_origin_known
      CHECK (origin IN ('user', 'nextcloud', 'unknown'));
  COMMENT ON COLUMN auth.app_passwords.origin IS '…';
  ```

  `TEXT` with a `CHECK` and a `COMMENT`, not `VARCHAR(n)` — the constraint is
  what documents the vocabulary, and it fails a bad write loudly instead of
  truncating it. Room for `api_key` later by extending the `CHECK`.

  `'unknown'` as the default, again matching the sibling: it is more honest
  than defaulting to `'user'`, which would have a forgetful writer silently
  assert a provenance it does not know. After the backfill no existing row is
  `unknown`, so the value means "written by a path that did not say", which
  is exactly the signal worth keeping. The UI renders it as a third case
  rather than guessing.

  Backed by a Rust enum rather than loose strings:

  ```rust
  pub enum AppPasswordOrigin { User, Nextcloud, Unknown }
  ```

  **The backfill is the one legitimate use of the label match.** Existing
  rows are classified once, in the migration, from the two historical labels
  (`Nextcloud`, `Nextcloud (OIDC)`); after that the column is authoritative
  and the frontend's `AUTO_LABELS` constant is deleted. A one-shot
  classification of historical data is a migration's job; a permanent
  heuristic in the UI is not.
- a partial index supporting the janitor's second predicate:
  `(created_at) WHERE last_used_at IS NULL`.

`active BOOLEAN` **stays as it is**: it and `expires_at` are two orthogonal
facts, and the three-state value belongs at the API boundary, not in storage
— see below.

`expires_at` **needs no migration at all** under decision 8, which is one of
the reasons to prefer idleness: it stays nullable, keeps meaning "an explicit
deadline the user asked for", and the 21 existing `NULL` rows remain correct
rather than needing a backfill that could expire a live credential on deploy.

The idle windows live in config, not in the schema — a default duplicated
between a Rust literal and a SQL default is exactly how the `scopes` default
ended up stated in four places:

| setting | default | governs |
|---|---|---|
| `OXICLOUD_APP_PASSWORD_IDLE_EXPIRY_DAYS` | `180` | a used credential goes quiet |
| `OXICLOUD_APP_PASSWORD_UNUSED_EXPIRY_DAYS` | `15` | a credential never used since creation |
| `grace_days` (janitor) | `15` | how long an expired row survives before deletion |

Names spelled out in full, per the project's env-var convention. Boot must
reject an idle window below the 300 s auth-cache TTL rather than silently
accepting a value that `last_used_at` cannot resolve.

### Repository

New methods; none of these exist today, and note that **no `UPDATE … SET
scopes` statement exists anywhere** in the codebase:

| method | note |
|---|---|
| `delete_by_id(user_id, id) -> bool` | hard delete, scoped to the owner; `false` when no row matched, so the service can 404 rather than claim success |
| `set_active(user_id, id, bool) -> bool` | nothing in `src/` currently writes `active = TRUE` |
| `update_scopes(user_id, id, &str) -> bool` | |
| `rotate_secret(user_id, id, hash, prefix) -> bool` | **must** rewrite `password_hash` AND `prefix` together, and reset `last_used_at` / `last_used_ip` / `last_used_ua` — the auth lookup keys on `prefix`, so a hash written without it is unreachable |
| `set_expires_at(user_id, id, Option<ts>) -> bool` | the user-defined deadline; `None` clears it |

The **two auth queries change too**, and this is the part easiest to miss:
`get_active_by_user_prefix` and `get_active_by_user_id` each gain the
idleness conjunct beside the `expires_at` check they already carry. Without
it, idleness is only a janitor policy and a dormant credential keeps working
until the job happens to run.
| `delete_dead(grace, unused) -> u64` | the janitor's two predicates; returns the count per reason |
| `touch_last_used(id, ip, ua)` | extends the existing method; both may be `None` |

`delete_expired` is **deleted**, not repurposed: its predicate is wrong under
decision 2 and it has no callers to preserve.

### Service

Each mutation emits an audit line before returning, per the convention in
`AGENTS.md`:

| operation | event | reason / fields |
|---|---|---|
| delete | `app_password.deleted` | `caller_id`, `target_id`, `prefix` |
| enable / disable | `app_password.status_changed` | `enabled`, `caller_id`, `target_id` |
| scope edit | `app_password.scopes_changed` | `from`, `to`, `narrowed` |
| rotate | `app_password.secret_rotated` | `caller_id`, `target_id`, `old_prefix`, `new_prefix` |
| janitor | `app_password.collected` | `reason = "expired_grace"` \| `"never_used"`, `count` |

Delete, disable and scope-edit all call `invalidate_auth_cache_for_user`, so
the change takes effect on the next request rather than within 300 s.

A scope edit runs the value through `CredentialKind::AppPassword.effective(…)`,
so the ceiling applies exactly as at mint: a user cannot widen their own
credential into `admin` or `security`, and a narrowing request that asks for
more than the ceiling is reported narrowed, as at mint.

### API

- `DELETE /api/auth/app-passwords/{id}` → hard delete. **Breaking:** a second
  call now answers 404 where it answered 200. `tests/api/app_passwords.hurl`
  step 6 currently pins that idempotency and must flip.
- `PATCH /api/auth/app-passwords/{id}` → `{ enabled?: bool, scopes?: string,
  expires_at?: timestamp }`, declaring `security:rw` like its siblings.
- `POST /api/auth/app-passwords/{id}/rotate` → returns the new plain-text
  secret **once**, exactly as create does. A separate verb rather than a
  `PATCH` field, because it is the one operation whose response contains a
  secret, and because it is not idempotent.
- a scope catalogue, so the picker is not a hardcoded list — see § Open.

`AppPasswordSummaryDto` gains `scopes` (already present), `prefix` (already
present, shown nowhere), `last_used_ip`, `last_used_ua`, and replaces
`active: bool` with a total state:

```rust
pub enum AppPasswordStatus { Active, Disabled, Expired }
```

Three named states rather than `active` + `expired` bools, which would admit
a meaningless pair and push ranking logic into the UI. Today's `active` field
is already *derived* (`ap.active && !ap.is_expired()`), so an expired-but-active
credential currently renders as "Revoked" — the enum fixes a live
misstatement, not only a shape.

and gains `origin: AppPasswordOrigin` (decision 10), set by `create_nc`
versus `create` and serialised as `"user"` / `"nextcloud"`. The SPA reads it
instead of matching labels, and the `AUTO_LABELS` constant goes away.

Both new enums are registered in the OpenAPI component list — an enum that
is not registered in `mod.rs` silently serialises as a bare `string` in the
spec, so the TS SDK gets no union type and the drift is invisible.

The **scope area enum** is generated the same way, from `Scope::ALL`, giving
the SDK a union type over exactly the eight areas — and **no `all` variant**,
for the reason in § Resolved. `/api/config` additionally publishes which of
them an app password may hold, so the picker cannot offer what the ceiling
will drop.

### Janitor

A job on the `grant_cleanup` pattern — `GrantCleanupConfig::grace_days`
already defaults to 15 (`src/common/config.rs:3430`), and
`src/infrastructure/services/grant_cleanup_service.rs` is the shape to copy:
a service, a `JobDefinition`, registration in `di.rs`, and a cadence in
`OXICLOUD_SCHEDULED_JOBS` rather than hardcoded.

It reports what it deleted and why, per reason. It must never report success
for work it skipped.

Two deletion rules, and they are deliberately not the same as the two expiry
rules above — expiry decides what is *refused*, deletion decides what is
*removed*:

```sql
-- expired (by deadline OR by idleness) and past the grace period
WHERE  expired_at < NOW() - grace
-- never used since creation
WHERE  last_used_at IS NULL AND created_at < NOW() - unused_window
```

**Neither rule may mention `active`.** That is the whole reason
`delete_expired` is deleted rather than reused: a disabled credential is a
user's deliberate choice, and collecting it would silently discard something
they meant to keep paused. A disabled row leaves only when it also becomes
expired or was never used — the same rules as everything else.

The never-used rule deletes a row that is still *valid* — created 16 days
ago, never authenticated, not yet idle-expired. That matches the intent (an
abandoned mid-flow pairing should go quickly) but it has an edge: a user who
creates a credential and takes three weeks to configure their client loses
it. The UI should therefore show the countdown on an unused credential
("never used — removed in 4 days"), so the deletion is predicted rather than
discovered.

### Frontend

- **One table**, replacing the two, with the auto/user distinction coming
  from `origin` rather than a label match. Columns: label, status, scopes,
  created, last used, device, actions — where **device** is the user agent
  rendered as a recognisable name ("Nextcloud desktop, macOS") rather than
  the raw string, with the IP and the full UA available on hover or in a
  detail row.

  **"Last used" carries the expiry**, since under decision 8 that is what
  decides it: the cell reads "3 days ago" normally and warns as the idle
  window approaches ("not used for 5 months — expires in 23 days"). A row
  that was never used shows its own countdown instead, because the janitor
  removes it at 15 days. An explicit `expires_at`, when a user set one, is
  shown next to it. No separate deadline column, because for almost every
  credential there is no deadline.
  That column plus `prefix` is what makes the list actionable at all: every
  NextCloud row carries an identical label, so without them a user cannot
  tell which of five rows is their old phone — and disable or delete is not
  a safe choice until they can.
- **A scope component**, the one deliverable with no existing counterpart:
  there is no multi-select, checkbox-group, toggle-group or permission picker
  in `lib/components/`. The pattern to follow is the
  `drivePolicies.ts` + `PolicyList.svelte` + `AdminDrivePoliciesPanel.svelte`
  triad — a defs module whose labels are `() => t(…)` thunks so a locale
  switch re-renders, a dumb row renderer, and a matrix renderer that is
  already a capability grid. A scope × access grid is the same shape.
- It is used in three places, which is what makes it worth building once: the
  credential list's scope button, the **device consent screen**, and a future
  API-key UI.
- **The device cell and the row affordances are components too**, for the same
  reason and a nearer one: per-user session management is planned next, and a
  session list needs the identical UA→"Nextcloud desktop, macOS" rendering,
  last-seen formatting, IP display and revoke affordance over a different
  entity (`auth.sessions`). Built inline here, that work rebuilds them; built
  as components, it imports them. The scope picker is the deliberate shared
  piece — these are the incidental ones, and they cost nothing to extract now.
  `docs/plan/authn-pipeline.md` part B is the backend half of that work and
  is already designed; read it, and the existing session-revocation UX notes,
  before designing the session list's affordances. The consent screen is the urgent one — it currently renders
  `{info?.scopes || 'all'}`, printing a raw machine string, and that `|| 'all'`
  now states a falsehood on the one screen whose job is to say truthfully what
  is being granted.

### The NextCloud login flow folds into the single SPA login

**IMPLEMENTED** (`2066414e3`…`d5d4d09da`). The duplicate form is deleted;
the design below is kept as the rationale, and the deltas found while
building it are recorded under *What differed from this design*.

The pairing flow used to keep its own login form —
`templates/nextcloud/login.html`, rendered by `handle_login_page` /
`handle_login_submit`. That form offered **username and password only**: no
OIDC, no magic link, no OPAQUE, no passkey. So a NextCloud client could pair
by password and nothing else, except through a separately bolted-on OIDC
route (`handle_login_oidc`, `handle_oidc_login_completion`) — which is why
there were two and a half login paths rather than one.

The flow is now:

```
client → POST /index.php/login/v2        (captures the CLIENT's user agent)
       → browser opens the SPA login with ?flow=<token>
       → any auth method completes       (password, OPAQUE, OIDC, magic link, …)
       → drive selection + scope consent (one page)
       → app password minted, client's poll succeeds
```

**And the duplicate form did not merely lag the operator's configuration —
it ignored it.** `is_password_login_allowed()` is enforced in
`auth_handler.rs` (the SPA login and register paths) and **nowhere** under
`interfaces/nextcloud/`: the NC form called `verify_credentials` directly,
which is the raw primitive and checks no policy. So an operator who
disabled password login still had a working password login, on the pairing
form. Deleting the form closed it — there is no second door left to gate.

Severity depends on the deployment. An instance that was always OIDC-only
has no password hashes, so the attempt fails regardless. One that MIGRATED
to OIDC-only still has them — and the operator believes passwords are off
while a password login remains reachable at `/login/v2/flow/{token}`. That
is a policy bypass rather than a missing feature, and it is the kind of
exception to a gate that nobody remembers exists.

Unifying removed the surface and the bypass together, so the stopgap gate
this section once called for is moot.

Four things make this worth doing rather than tidying:

- **Every auth method reaches pairing for free.** The duplicate form is what
  limited clients to passwords.
- **An existing session skips straight to the grant step**, because the SPA
  already knows who the caller is. The current flow asks for a password even
  when one was typed minutes ago.
- **The operator's `AUTH_METHODS` finally applies to pairing**, and the
  `is_password_login_allowed` gate stops having an exception.
- **It finished a migration already under way**: the grant page was already a
  Svelte route, so only the login form was server-rendered.

#### The continuation, and why the email case works

A flow token identifies a pending pairing, and login must resume at the
grant step holding it.

**It travels as a dedicated `?flow=<token>`, NOT inside a general
`?redirect=` path**, and that distinction is the security property rather
than a style choice. The attacker controls only WHICH FLOW, never WHERE the
browser lands.

An earlier draft had `?redirect=/nextcloud/grant?flow=<token>`, which makes
the destination user-supplied and needs a validator to stay safe — and it
carries an encoding trap, since an unencoded `?` inside a query parameter is
read by the outer parser as a separate parameter, losing the continuation
with no error.

**`?flow=` is generic, and must stay so.** A pending flow is not
necessarily a NextCloud pairing — a future one might issue an API key, or
authorise something else entirely — so the login page must not hardcode
`/nextcloud/grant`. The flow carries a KIND, and the SPA maps kind to
destination:

```
/login?flow=T
  → GET /api/auth/pending-flow/T      → { kind, expires_in_secs }
  → on login success: FLOW_DESTINATIONS[kind](T)
```

`FLOW_DESTINATIONS` is a closed map in frontend code, so the destination
set is enumerable and nothing the caller sends can aim the browser. Adding a
flow kind is one Rust variant plus one entry — no change to the login page
and no new redirect surface.

That lookup also carries `expires_in_secs`, which is what the deadline copy
needs (see the email path above), so one endpoint serves the generic
continuation, the closed destination set and the deadline.

The handle also already exists: the flow token is server-side state with a
TTL, single-use semantics and pruning. Nothing new has to be stored to make
the continuation opaque.

**The general `?redirect=` stays a validated path**, for ordinary deep
links. Minting a handle there would mean a POST before every bounce, plus
server state, a TTL, pruning and a size cap — on the most common path in the
app, for a risk `safeRedirectTarget` already closes by resolving the
candidate against our origin. Handles are worth it where a handle already
exists; they are not worth inventing for the case that does not need one.

| case | mechanism | why |
|---|---|---|
| deep link (`/drive/abc?view=grid`) | validated path in `?redirect=` | no round trip, no server state; the validator closes the hole |
| any pending flow (pairing today, more later) | `?flow=<token>` + a KIND resolved server-side, destination from a closed map | the handle already exists; nothing user-supplied can aim the browser |

What still has to survive a round trip is that one token: an OIDC exchange
(stored against `state`, never embedded in it) and a magic-link click.

**A magic link clicked on another device still completes the pairing**, and
that is a capability the current flow lacks entirely. The reason is that the
pending flow is SERVER-side state keyed by the token, and it is the *client*
that polls `/login/v2/poll` — so whichever browser performs the grant, the
desktop client receives its password. Click the link on a phone, grant on
the phone, and the desktop client pairs.

**There is no front-channel callback, which is what makes the cross-device
case work rather than merely survive.** We implement v2 only — no
`/index.php/login/flow` — and `login_v2_handler.rs:491` already refuses a
`nc://login/…` redirect on purpose: a plain browser cannot follow it so the
tab looks stuck, and a client that picks it up after its poll succeeded
tries to complete the flow twice and shows a spurious error. So the app
needs NOTHING from the browser, and it genuinely does not matter which
device grants.

That comment also carries a constraint worth preserving through this
rewrite, because it is exactly the kind of note a refactor loses and
relearns expensively: if a `nc://` hand-off is ever reintroduced for older
or mobile clients, it must be a client-side FRAGMENT (`#target=…`), never a
query string — the query string reaches server access logs and would put
credentials there.

Three constraints follow:

- **the magic link's own redirect must stay allowlist-validated.** The
  pairing continuation no longer rides in a redirect path — see above — but
  the magic-link machinery has its own target, and an unvalidated one is an
  open redirect regardless. The allowlist already exists
  (`auth_application_service.rs:163`);
- **a flow token in an email is bearer authority over one pairing.** That is
  the same authority as logging in, so it is acceptable — but the flow TTL
  bounds it, and the grant page must still show what is being granted
  rather than completing silently;
- **the flow TTL is the binding constraint on the email path, and it is
  600 s.** `login_flow_ttl_secs` defaults to 10 minutes while a magic link
  stays valid for hours, so the email has to arrive, be noticed and be
  clicked inside that window. Miss it and the user authenticates
  successfully with nothing left to grant — a dead end that reads as a bug
  and explains nothing.

  **Decided: show the deadline.** The "check your email" screen states how
  long the pairing request is valid. Lengthening the TTL was rejected: it
  weakens a bearer token's bound for EVERY flow, including the common
  same-browser case that gains nothing from it, to fix a problem only the
  email path has.

  **An expired flow cannot be recovered in the browser, and an earlier
  draft of this plan wrongly said it could.** "Let the grant page
  re-initiate" does not work: the CLIENT is polling the old token, a new
  flow carries a new token, and nothing can tell the client about it — there
  is no front-channel (see above). So the only recovery is to start again
  from the client. The expiry page must therefore say exactly that
  ("this pairing request expired — start again from your Nextcloud client")
  rather than offering a button that appears to fix it and cannot.

#### What is NOT lost on the email path

Worth stating explicitly, because the question is natural and the answer is
reassuring: nothing that matters is browser-resident.

| context | lives in | survives |
|---|---|---|
| flow token | flow store, plus the URL | yes |
| **client user agent** | flow store, once captured at initiate | yes — the reason capturing it there matters |
| pending user, drive choice, minted secret | flow store | yes |
| the client's poll | server lookup by token | yes |

The only casualty is FEEDBACK, not context: grant on a phone and the
desktop browser sits on a stale login page, never showing the success page,
while the client has already paired. Cosmetic, since no front-channel
hand-off exists — a later polish is to have the originating page poll the
flow too and switch to "paired on another device". The stale tab also still
holds a now-consumed `?flow=`, so logging in there afterwards should land on
the re-initiate path above rather than a raw error.

#### The finding that changes the scope-consent design

Scopes were to be preselected from the client's user agent — `mirall` to
`files:rw`, `DAVx5` to files+calendar+contacts, anything unrecognised to the
full ceiling — and the credential's label derived from it too.

**The grant page never sees the client's user agent.** It sees the
BROWSER's: Safari, Firefox, whatever opened the login URL. `mirall` touches
only the first request, `POST /index.php/login/v2`, and
`handle_login_initiate` takes no headers at all today — the UA is not merely
unstored, it is unavailable.

So the client UA must be **captured at initiate and stored on the pending
flow**, beside `pending_user_id` and `pending_app_password_label` in
`NextcloudLoginFlowService`. Without that, every pairing reads as
unrecognised, falls back to the ceiling, and the feature appears to work
while doing nothing — the worst failure shape, because nothing errors.

This is also why the UA table and the label derivation belong in one place:
both read the same stored value, at the same point, for the same flow.

#### What it costs

- **Embedded webviews.** NC clients open the login URL in an embedded
  browser, where OIDC and passkeys can misbehave. Upstream NextCloud has
  the same problem and recommends the system browser; worth a note in the
  docs rather than a blocker, and password/magic-link are unaffected.
- **Anything scraping the old form breaks.** Clients are supposed to open
  the URL and poll, not parse the HTML, so the risk is low — but it is a
  behaviour change for a public surface and belongs in the release notes.

#### Shape of the consent step

Shown for EVERY pairing, which is a change: the drive picker appears today
only when `drives.len() >= 2` (`login_v2_handler.rs:249`), so a single-drive
user is minted directly and would never see a consent page. That path
becomes a grant step with the drive pre-selected — closer to upstream, whose
Login Flow v2 ends on an explicit "Grant access" button that our
single-drive path skips.

It reuses the **same** `ScopePicker` as the credential list and the
device-code screen, with `grantable` from `/api/config`. Preselection comes
from the stored client UA; an unrecognised agent gets the full ceiling, so a
new client is never silently narrowed. A forged UA gains nothing, because
the ceiling still applies after the choice.

The UA table will rot as client names change, so: it lives beside the label
derivation, an unrecognised client falls back to the ceiling rather than a
guess, and the pins assert the FALLBACK as well as the matches — a table
that recognised nothing would still pass a test that only checks known
agents.

#### The success page, and the session the flow now leaves behind

**The continuation is the feature.** Everything else in this section is
polish on top of one requirement: the SPA login must resume at the grant
step holding the flow token, for every auth method. If that works, the rest
follows; if it does not, nothing else matters.

One consequence is worth building on. **The current flow mints no browser
session**: `handle_login_submit` verifies credentials and stashes
`pending_user_id` on the flow — a one-shot check, never a login. After the
unification the user logs in through the real SPA login, so the browser
genuinely holds a full session once pairing completes.

So the terminal page stops being a dead end. Today it says the equivalent of
"you can close this page" and discards a live session; it can instead offer:

```
Your client is connected.

[Continue to OxiCloud]        [Sign out of this browser]
```

**Both affordances, deliberately.** Pairing previously left NO session
behind, and after this change it leaves one — on whatever browser the client
happened to launch, which may be borrowed or shared. Offering only
"continue" silently changes that posture; offering only "close" wastes a
session the user legitimately owns. Naming both makes it the user's choice,
and "sign out of this browser" is the honest label because it says what it
affects and what it does not: the client stays paired either way, since the
app password is independent of the browser session.

That independence is the detail to get right in the copy. A user who signs
out here must not wonder whether they have just broken the sync they came to
set up.

#### A one-click grant existed on the OIDC path

**Closed** — the route in the sketch below is deleted, SSO now lands on the
POST-only grant step, and the flow is bound to the browser that first loads
it. Kept because it is the reason the grant is a POST and the binding
exists at all, and because the shape recurs: any GET that mints a
credential behind a live IdP session is this bug again.

Worth stating before the mitigation, because it changes what the fix is
for. `handle_login_page` takes no authenticated caller, so the password path
forces credential entry on every pairing — a real barrier. **The OIDC path
has no such barrier and never did:**

```
GET /login/v2/flow/{token}/oidc      ← a link, an image tag, anything
  → IdP, which has an active SSO session, returns with no prompt
  → drive picker → one click → the app password reaches whoever is polling
```

So an attacker who initiates a flow and gets a victim to open that URL
receives a credential on the victim's account — files, calendar and
contacts at the ceiling. The underlying property is upstream's: in Login
Flow v2 whoever holds the token can be granted, which is why the login URL
is meant to be opened BY the client and never shared.

This is an argument for fixing it HERE rather than accepting it. The hole is
already open, so closing it is a net improvement; and session reuse — the
part of this work that lets an existing session skip to the grant step —
would otherwise widen it from OIDC-only deployments to every deployment,
turning a configuration-dependent hole into a universal one.

**Mitigation: bind the flow to the browser the client launched**, and when a
grant arrives from a different browser, interpose one confirmation saying
the request was started elsewhere. Exactly the posture `redeem_magic_link`
already takes with `cross_browser_confirmed`, for the same reason. That
keeps the one-click case for the browser that actually opened the URL, costs
the cross-device magic-link path one honest screen, and closes the
pre-existing OIDC hole.

Two cheap hardenings alongside it:

- **the grant must be a POST**, never reachable by GET — a GET grant is
  prefetchable and embeddable;
- **the flow token should not ride only in the path** for the step that
  mints a credential, since paths reach referrers and access logs.

#### Note: pending flows are in-process, and that is pre-existing

`NextcloudLoginFlowService` holds `Arc<Mutex<HashMap>>` — not moka, not the
database. Two consequences, both already true of this deployment:

- **a restart loses pending flows.** The client's next poll 404s, the user
  retries from the client, a new flow is created. Benign and self-healing,
  and indistinguishable from an expiry — so the expiry copy decided above
  covers it with the same sentence. The 10-minute TTL keeps the window
  small.
- **multi-instance breaks pairing.** A flow created on instance A is
  invisible to instance B, so a round-robin load balancer would fail
  pairings at random. **This is not new:** the OPAQUE login exchange (moka)
  and the WS ticket store (`DashMap`) are in-process too, so the deployment
  already requires a single instance or sticky sessions. Recorded so nobody
  meets it while scaling out rather than while reading this.

Magic-link tokens are the one auth handshake that IS persisted
(`auth.magic_link_tokens`), and for a reason that does not apply here: they
are long-lived and arrive cold from an email, the opposite of a handshake.
Persisting flows would mean a table, a migration and a cleanup job for a
ten-minute user-retryable exchange — cost without a benefit.

#### Note: token comparison is not constant-time

Flow and poll tokens are looked up through `HashMap`, so the comparison is
ordinary string equality rather than constant-time. **Not considered
exploitable:** the tokens are 48 and 64 hex characters of CSPRNG output
(192 and 256 bits), and a hash-map lookup hashes the whole key before any
comparison, so it does not leak the prefix-at-a-time feedback a linear scan
with `memcmp` would.

Recorded anyway, because the flow token now authorises a credential MINT and
that raises what a weakness here would be worth. If it is ever tightened,
the places are `flow_exists`, `client_user_agent`, `take_pending_user` and
the `poll_to_flow` lookup — and the honest cheaper win is keeping the TTL
short, which bounds the window regardless of comparison timing.

Related and separate: the Basic-auth verify path loops Argon2 over every
credential sharing a prefix, so its duration leaks how many share one. There
is no UNIQUE constraint on `prefix` precisely because that loop exists, and
the count is not sensitive.

#### Every authentication surface, after this change

Checked before starting, because "did we get them all?" is the first
question a reader will ask. Interactive login becomes **the SPA plus the
device grant**, and nothing else:

| surface | path | SPA |
|---|---|---|
| password | `POST /api/auth/login` | yes |
| OPAQUE | `/api/auth/opaque/login/{lookup,ke1,ke3}` | yes — the same form |
| OIDC | `/api/auth/oidc/{authorize,callback,exchange}` | yes — the SPA initiates |
| magic link, request | `POST /api/auth/magic-link/send` | yes |
| device grant | `/api/auth/device/*` | yes (`/device`) |
| NextCloud pairing | `/index.php/login/v2`, `/login/v2/flow/{token}` | **removed by this work** |

Two things are deliberately NOT counted as login surfaces:

- **`POST /api/auth/register` mints no session.** Verified: it creates the
  account and the user then logs in. So it is not a way in.
- **`GET /magic/v1/{token}` is a COLD redemption**, not a login UI. It lands
  a credential that was already issued, with no prior page state, and its
  four Askama pages (`page_cross_browser_confirm`,
  `page_expired_or_used`, `page_generic_error`,
  `page_resend_confirmation`) are the outcomes of that redemption — the
  cross-browser one is a guard ON it, not a credential prompt.

  **It stays server-rendered, on purpose.** It is reached by clicking a link
  in an email, in an arbitrary browser and sometimes a mail client's
  embedded webview, and it must work on first paint: an SPA shell there puts
  the token in the URL while a bundle loads, and a failed load turns a valid
  login link into a blank page. The NC form has none of those constraints —
  we generate its URL, the user is already there to interact, and the
  browser is a real one the client launched — which is why that one is worth
  deleting and this one is not.

  The consequence for the email path above: because redemption lands cold,
  `?flow=` cannot come from browser state. It has to be carried by the link
  itself, server-side — which is the concrete reason the continuation is new
  work rather than reuse of something the SPA already holds.

#### What differed from this design

Five things the design above did not anticipate, each found while building
rather than while planning.

**A magic-link sign-in dropped the pairing entirely.** The design assumed
the email path worked and only needed a continuation; it did not.
`SendMagicLinkDto` took an email and nothing else, and redemption
hard-coded its destination to `/files/{id}` or `/files`. The user clicked
the link, got a session, landed on their files, and the client went on
polling a pairing nobody would ever complete — no error, indistinguishable
from a slow user. Found by writing the test for it.

The flow token now lives on `auth.magic_link_tokens.pending_flow`, set at
send time, and redemption lands on `/login?flow=`. **Stored rather than
put in the emailed URL**, which is the security property: a flow token in
the URL would let anyone who learned a victim's flow redeem their OWN link
against it and complete the pairing as themselves, handing the victim's
client a credential for the attacker's account. Associating it with the row
that already names the recipient leaves nothing for a crafted URL to carry.
A DB CHECK keeps one link to one destination, so redemption never chooses
between a resource deep-link and a flow.

**The OIDC arm returned before session issuance**, which is the mechanism
behind the one-click grant the next subsection describes. It is not merely
that the OIDC path skipped a prompt — it never established a browser
session at all, and minted the credential itself. Collapsing it into the
ordinary `WebLogin` result fixed both halves and is what makes the success
page's "Continue to OxiCloud" possible under SSO.

**`prepare_oidc_authorize_for_nextcloud` was a 28-line copy** of
`prepare_oidc_authorize` differing only by passing `Some(token)` instead of
`None`. Unified; the flow rides in the OIDC state, never in a redirect
parameter, so the browser cannot swap one pairing for another on the return
leg.

**The grant is a POST, and that costs a CSRF header.** Cookie-authenticated
writes require the double-submit `X-CSRF-Token`; safe methods are exempt.
The scenarios send cookie + header rather than a Bearer token (which is
CSRF-exempt) because the SPA is this endpoint's only caller — a Bearer
request would pass a test the real client shape could still fail.

**Statuses are 403 where 401 reads more naturally.** A credential-less
request to the grant endpoint is a policy denial, not a challenge to
authenticate. `ErrorKind::AccessDenied` and `DomainError::unauthorized`
both map to 403; only `AppError::unauthorized` is the 401. Consequently a
wrong password and a deactivated account answer the SAME status at
`/api/auth/login`, and the anti-enumeration property lives entirely in
`error_type` — which is what `auth_doors_deactivated_account.hurl` now
asserts, a stronger pin than the status check it replaced.

#### Open: no login lockout on the REST Basic-auth door (#900)

The last item from issue #900, deferred to its own work. Measured, not
assumed: `login_lockout` appears THREE times in
`interfaces/nextcloud/basic_auth_middleware.rs` and ZERO times in
`interfaces/middleware/auth.rs`. So the NextCloud door refuses a
guesser per `(account, IP)` and the REST door — which serves `/webdav`,
`/caldav`, `/carddav` and `/api/*` — does not. The NC door is the
template; `tests/api/auth_doors_deactivated_account.hurl` is where it
belongs, beside the other per-door refusals.

**The 429 backoff is not this, and must not be mistaken for it.** It keys
on address plus user agent, so it stops ONE client flooding; a lockout
keys on the ACCOUNT, so it stops distributed guessing against one user.
Different threats, and the backoff only makes the gap quieter.

**The external-user half of that side finding is already closed**, and the
issue's wording predates the change that closed it.
`require_internal_user_layer` is gone, folded into
`[Condition::role(MinRole::Internal)]` on the six DAV operations
(`policy_declarations.rs`, `INTERNAL_ONLY`; `main.rs` says so at each of
the three former nests). So externals are refused on the DAV surfaces by
declaration rather than by a check inside either door. What is left there
is not a door-level test at all: whether a given `/api` operation admits
an external is a per-operation policy decision, which the engine already
expresses.

Ed's alternative — express "external" as a narrower SCOPE set rather than
a role condition, so the Basic door refuses them through the mechanism it
already enforces — is kept for when `authn-pipeline.md` part B is built,
and recorded there under § Stage 2 with the three things to settle first.
It belongs to that plan because the derivation is a login-phase decision,
not a credential-lifecycle one.

#### Open: Basic auth resolves usernames only

An account registered by email alone has `users.username = NULL`. It can
sign in to the SPA — `LoginDto` dispatches on `@` and looks such a user up
by email — but **Basic auth cannot resolve it at all**:
`verify_basic_auth` calls `get_user_by_username` and nothing else, and the
JWT claim is built with `unwrap_or("")`, so the identifier arrives empty.

So that account cannot use WebDAV, CalDAV, CardDAV or the NextCloud API,
whatever credential it holds. Pairing one used to complete and hand over a
password that answered 401 on every request — the `all`-scope shape again,
a credential that looks healthy in the list and works nowhere. The mint now
refuses with `nc_login_flow.mint_refused` /
`reason = "account_has_no_username"`, which is honest but still a dead end
for the user.

**The fix is to let Basic auth accept an email**, exactly as `LoginDto`
already documents: dispatch on `@`, the two namespaces being provably
disjoint because `@` is forbidden in usernames. It is deliberately not done
here — `verify_basic_auth` is on the hot path AGENTS.md names, its cache
key is `blake3("identifier:password")`, and widening what an identifier may
be deserves its own change rather than riding along with a pairing flow.

Found by `tests/oidc/nc_pairing_via_magic_link.hurl`, whose email-only
fixture is the first thing in the suite to pair such an account.

#### Open: the mint is not capped by the minting session

`effective()` intersects a request with the credential KIND's ceiling and
nothing else, so a session can mint a credential holding scopes the session
itself does not have. Harmless today — a browser session's `scope` claim is
normally absent, which `from_credential` reads as every scope — and an
escalation the moment `authn-pipeline.md` § Stage 3 starts narrowing
sessions, because the force-password-change narrowing leaves a session
holding exactly the `security:rw` that minting requires.

**The rule and the four mints that need it are in
`docs/plan/authn-pipeline.md` § Stage 5 — delegation**, which owns a
session's scope set. Not restated here: this plan owns a credential's
lifecycle, and a fact in two plans drifts.

#### Sequencing

This overlapped a separate plan Ed wanted: reviewing the NC login page to
unify it with the main login flow. They were the same change seen from two
sides, so this section IS that work — a separate plan would have duplicated
it.
### Backing off a looping client

**IMPLEMENTED.** A NextCloud client whose pairing was refused or expired
retries at roughly ten requests a second, indefinitely, and nothing it
receives tells it to stop: Login Flow v2's poll answers 404 for pending
and for gone alike, so there is no protocol signal to send, and a 401
carrying a Basic challenge it cannot answer changes nothing. 429 with
`Retry-After` is the only thing that makes it back off.

Not NextCloud-specific, so `AuthFailureBackoff` lives in the shared
rate-limit module and hangs off `CoreServices`: `/webdav`, `/caldav`,
`/carddav` and `/remote.php/dav` all flood the same way, and native DAV
must stay protected when NextCloud is disabled.

**An address that is AUTHENTICATING is never backed off**, and that
exemption is the design rather than a refinement. Thunderbird, DAVx⁵,
Apple Calendar and file managers do not send credentials preemptively —
they probe, take the challenge, retry authenticated — so one FAILURE per
request is what correct behaviour looks like there. Counting failures
alone would throttle a healthy sync, and a throttled sync costs a user
their files where a noisy log costs an operator attention.

Keyed on address AND user agent, which the first version was not. On one
host every client is `127.0.0.1`, so keying by address alone let a healthy
client's success exempt a broken one beside it — and since every success
refreshes the exemption, it did so for as long as anything kept syncing.
A minute of flooding produced no 429 at all, which is how this was found.

The agent is client-controlled, so this is a politeness and noise control,
not a security boundary: anything wanting to evade it could vary the
header. Password guessing stays bounded by the account lockout, which keys
on the account rather than the connection.

Tuned by `OXICLOUD_RATE_LIMIT_AUTH_FAILURE_MAX` and its window, named
generically on purpose so another auth surface can adopt the same limit
instead of growing a second one beside it. `example.env` says to raise it
rather than lower it if a legitimate client is ever affected.

### Also in scope: the OCS logout path

`DELETE /ocs/v2.php/core/apppassword` — now also served under
`/ocs/v1.php`, as upstream does and as `cloud/user` already did here — is
the only lifecycle action a client can trigger. It is broken in two ways
that this plan's decisions touch directly:

- **it can only revoke NextCloud-format tokens.** `nc_normalize_password`
  uppercases and strips dashes, so an `oxicloud-`-prefixed credential resolves
  to prefix `OXICLOUD` while those rows store a 17-char lowercase prefix. No
  candidate matches, nothing is revoked. (Side finding from #900.)
- **it reports success unconditionally.** Three layers: `nc_token_prefix`
  failure returns `Ok(())`, a no-match loop falls through to `Ok(())`, and the
  handler swallows any error and returns `ocs_ok(200)`. So a logout that
  revoked nothing tells the client it succeeded — the dangerous direction for
  a logout, and a violation of the rule that skipped work must not report
  success. The existing `tracing::warn!` is not an audit line and carries no
  `event`/`reason`.

Under decision 1 this path becomes a **delete** — settled, not proposed: a
client discarding its own credential has nothing to reuse it for, since
`create_nc` mints afresh on every login flow. And it must stop claiming
success when it matched nothing: a 404, or at minimum an audit line with
`event = "app_password.revoke_missed"`, so an operator can see logouts that
revoked nothing.

The format limitation must be fixed in the same change, or "delete" is still
a lie for half the credentials: the lookup needs to try the `oxicloud-`
prefix form as well as the NextCloud one, rather than normalising everything
through `nc_normalize_password`.

## Tests

Every item below is a regression pin, in the lowest layer that would fail.
Note that `AppPasswordService` holds a **concrete** repository and hasher
rather than ports, so mint and lifecycle behaviour is not unit-testable —
these belong in Hurl or a DB integration test until that seam exists.

Hurl, extending `tests/api/app_passwords.hurl`:

- delete → 200, then the same delete → **404** (the flipped pin, commented
  with why it changed);
- delete → the credential's next Basic request is **401 immediately**, not
  within 300 s (this is the cache-invalidation pin, and it only bites if a
  prior request warmed the cache — so the leg must use the credential first);
- disable → 401; re-enable → 200 again, same secret;
- scope edit narrowing `files:rw` → `files:ro` → a write refused **on the next
  request**, same cache-warming requirement;
- a scope edit asking for `admin` → narrowed, not granted;
- **rotate** → the new secret works and the **old secret is 401 on the next
  request**, again only meaningful if the old one was used first to warm the
  cache. Same leg asserts the id, label and scopes survived and that
  `last_used_at` / `last_used_ip` / `last_used_ua` were cleared — a rotate
  that silently preserved them would misattribute the compromised secret's
  last use to the new one;
- **create** → `expires_at` is `null` unless the caller asked for one, and a
  caller that does ask gets it back on the DTO;
- an **already-expired** credential → 401, which has no test at any layer
  today even though the SQL predicate has always enforced it;
- an **idle** credential → 401. This is decision 8's load-bearing pin and it
  needs a fixture whose `last_used_at` is set directly in the DB, since no
  test can wait out the window. It belongs in the integration suite rather
  than Hurl for that reason;
- **`origin`** → `"user"` from the REST create, `"nextcloud"` from the login
  flow. The second leg belongs in `nc_login_flow_v2_drive_picker.hurl`, which
  already mints through that path;
- **the generated label** → a login flow sending a recognisable user agent
  produces a label naming the device, not a bare `"Nextcloud"`. Pin the
  shape, not the exact string, or every future UA table change breaks the
  test;
- **`all` is still rejected** everywhere a scope is accepted — create,
  `PATCH`, and the device-grant path. `tests/api/credential_scopes.hurl`
  already pins the create case; the enum work adds a surface and must not
  quietly add a wildcard. This is the pin that would catch an `all` variant
  being introduced into the generated enum;
- `PATCH` reached with a `files:rw` credential → 403 (it declares
  `security:rw`, which no app password holds).

DB integration tests for the janitor, each asserting on **its own fixtures
only** — these run concurrently against one shared database, so a count over
every row is a claim about every other test's data:

- a row expired 16 days ago → collected; expired 14 days ago → kept;
- created 16 days ago, `last_used_at IS NULL` → collected;
- created 16 days ago **and used** → kept;
- **disabled, created 16 days ago, used** → kept. This is the regression that
  `delete_expired`'s predicate would have caused, and the most important pin
  in the set.

- **idle beyond the window, then used again before the janitor runs** → the
  row is already refused at auth, so `last_used_at` cannot move and the
  deletion still happens. Pins that enforcement and collection agree; if
  idleness were checked only in the janitor, a dormant credential would
  resurrect itself on use and never be collected.

Plus a config test: an idle window below the 300 s auth-cache TTL must be
**rejected at boot**, not silently accepted. `last_used_at` cannot resolve
finer than the cache, so such a window would expire credentials that are in
active use — a fail-fast case rather than a clamp.

Vitest for the scope component: the label thunks resolve under a locale
change, and the ceiling is respected — an area the credential kind cannot
hold is not offerable.

## Resolved

The four questions this plan opened are answered. Recorded with their
reasoning, because each one is a choice a later reader could reasonably make
differently:

1. **OCS logout deletes.** A NextCloud client discards its own credential on
   logout, and **nothing reuses it on the next login** — `create_nc` mints a
   fresh credential per flow, with no lookup. So there is nothing a disabled
   row could be reused *for*, and keeping it would accumulate forever: a
   disabled-and-previously-used row matches neither janitor rule.
2. **Idle windows: 180 days used, 15 days never used.** The second matches
   the janitor's grace, so an abandoned pairing and an expired credential
   leave on the same timescale.
3. **`create_nc` derives its label from the user agent** — "Nextcloud desktop
   (macOS)", "Nextcloud iPhone app" rather than a bare `"Nextcloud"` on every
   row. This is the fix for the problem at its source: today five pairings
   produce five identically named rows, and a user cannot safely disable or
   delete one without knowing which device it is. Lands **with or after** the
   `origin` column, never before — the label is what `AUTO_LABELS` currently
   matches on, so improving it while the frontend still sniffs labels would
   misfile every new NextCloud credential as user-created.
4. **The scope areas are generated into the spec as an enum**, from
   `Scope::ALL`, so the TS SDK gets a union type and the vocabulary cannot
   drift from the Rust one.

   **There is no `all` scope, and the enum must not invent one.** It carries
   exactly the eight areas. `all` was never a valid scope — it was an
   unparseable legacy value that `create_nc` wrote for every NextCloud
   pairing, resolving to `ScopeSet::empty()` and refusing everything, which
   is the bug this work followed on from. A wildcard variant would make that
   string legal and re-open the hole it came from; "unrestricted" is already
   expressible as the full set of areas, which is what an app-password
   ceiling grants.

   The same resolution kills the last place `all` is treated as a scope: the
   device consent screen's `{info?.scopes || 'all'}`. With a union type, the
   literal is not even assignable — so the enum landing is the moment that
   fallback is deleted rather than a separate cleanup to remember.

   **"Everything" does exist, as a SET rather than a token, and it belongs to
   sessions.** An interactive session holds every area — that is correct,
   since a password login *is* the full credential — but it is expressed two
   ways, neither of them a wire value:

   - `ScopeSet::full()`, hardcoded at the `CurrentCaller` construction sites
     (`middleware/auth.rs`, `nextcloud/login_v2_handler.rs`,
     `auth_application_service.rs`);
   - an **absent** `scope` claim, which `from_credential(None)` resolves to
     `full()`. Browser session JWTs carry no scope string at all.

   So the enum needs no wildcard to describe a session: eight areas, or no
   claim. That is also why this plan's statement is specifically that there
   is no `all` *scope* — not that there is no notion of unrestricted access.

   **Session scope narrowing is already designed, and not here:**
   `docs/plan/authn-pipeline.md` **part B** owns it — § Stage 2 ("scope,
   forced not requested", `ScopeSet` from `(method, credential) ∩
   type_ceiling`) and § Stage 3 (admission may *narrow*: `{account}` when
   email is unverified, `{security}` under a forced password change). It is
   marked not started because it needed `scope-gates.md` PR 2, which has
   since merged — so it is unblocked, and it is where
   `CredentialKind::InteractiveSession` finally gets constructed. Today that
   variant exists only in the enum and its `default_scopes()` / `ceiling()`
   arms while the live paths hardcode `full()`; part B is what wires it.

   **Two consequences for the session-management UI**, which must not be
   designed against today's behaviour:

   - **a session will not always be full-scope.** Once part B lands, a
     session in a restricted admission state holds `{account}` or
     `{security}`, so the list has to render a *narrowed* session and say why
     — not assume sessions are the unrestricted case;
   - **"every area" is still shown as the full set, never an `all` chip.** A
     component that invents a token for it reintroduces exactly the
     falsehood being deleted from the consent screen, one entity over. This
     is the third consumer of the scope component, which is the argument for
     extracting it properly here.

One sub-question of 4 is decided here rather than left implicit: **the
per-kind ceiling rides on `/api/config`**, which is already the client
discovery surface, rather than a new endpoint. The picker needs to know which
of the eight areas an app password may actually hold — without it the UI
offers `admin`, the user ticks it, and the mint silently drops it. Exposing
the enum alone would push that list into a hardcoded frontend constant, which
is the `AUTO_LABELS` mistake in a different file.

Two further questions were closed by the decisions themselves rather than
answered: **an extend action is not needed**, because a working client renews
itself by being used; and **a scope edit does not rotate the secret**, because
narrowing takes effect immediately via cache invalidation, widening is bounded
by the ceiling, and decision 9 provides rotate as a deliberate action for the
case that genuinely needs it.

## Related documents

| document | owns |
|---|---|
| `scope-gates.md` | the per-call axes — Gate / Scope / Grant, the area vocabulary, the per-kind ceilings. This plan consumes them; it does not change them. |
| `authn-pipeline.md` | the **login phase**: how a session's scope set is derived and narrowed (part B, designed, unblocked since `scope-gates.md` PR 2 merged). The counterpart to this document — same axes, different entity. |
| `docs/architecture/authorization-axes.md` | the engine's concepts, for a reader who needs them before either plan. |

The split is by entity and phase, not by feature: this plan owns a *credential's*
lifecycle, `authn-pipeline.md` owns a *session's* admission, and `scope-gates.md`
owns what either one is permitted to do per call. Per-user session management and
the profile-navigation restructure are separate plans again — different entity and
pure frontend respectively — and both are better sequenced after this one, which
carries the security weight.

#### Observed: the desktop client does not call it on disconnect

Measured on a live instance, 2026-11-30, with `mirall/35.0.3`. Clicking
disconnect does NOT delete the app password. The client issues a fresh
`POST /index.php/login/v2` instead — it re-pairs rather than tearing down,
and never touches `core/apppassword`. Neither version was requested: no
404 for the v1 path before the alias existed, and the credential still
present after it did.

So **every disconnect-and-reconnect cycle leaves one credential behind**,
and nothing the server exposes can change that — the delete is the
client's call to make and it does not make it. Account REMOVAL in the
client is reportedly different from log out; that was not what was tested.

Two consequences worth keeping straight:

- the janitor's idle expiry is not a tidy-up, it is the ONLY thing that
  reaps these. A credential whose client disconnected stops being used and
  ages out (never-used after 15 days, idle after 180);
- **"one credential per client" cannot be built.** Login Flow v2's
  initiate is an empty POST, so the only thing the client identifies
  itself with is a `User-Agent` naming a build and platform — client
  version, OS version, architecture — never an installation. Two machines
  of the same model are byte-identical, and the old credential is not
  presented on the initiate request, so there is nothing to correlate
  against either. Replacing on re-pair would mean guessing, and a wrong
  guess silently deletes a credential that is working somewhere else.
  Upstream has the same limitation, which is why its list accumulates too.
