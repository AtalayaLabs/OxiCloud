# My Profile — four sections in the sidebar

**Status: IMPLEMENTED.** Shipped on `feat/my-profile` in six commits
(`c3afed75a` … `a7943bc42`, plus step 6). Every gate green, including
`spa/admin.spec.ts`, `spa/profile.spec.ts`, `spa/navigation.spec.ts`,
`tests/api/auth_own_sessions.hurl` and `tests/oidc/run.sh`.

The sections below describe the design as built. **What differed from it is
recorded at the end** — read that before trusting a detail here.

Give `/profile` the same shape the admin panel has: a sidebar listing the
sections, a `← Back to OxiCloud` escape hatch, one section on screen at a
time. Same UX as admin; the implementation differs where that buys
something, which Ed approved explicitly.

## The four sections

In menu order:

| section | what moves into it | route |
|---|---|---|
| **Account** | usage summary, account details, storage, profile edit (name, avatar) | `/profile` |
| **Authentication** | password change, SSO connect / disconnect | `/profile/authentication` |
| **Sessions** | the admin sessions view, limited to the caller | `/profile/sessions` |
| **App passwords** | the merged credential list, scope editing, rotate, delete | `/profile/app-passwords` |

Sessions before app passwords, per Ed. It also reads as narrowing: who is
signed in as me right now, then what long-lived credentials exist — and
the thing a user checks when something feels wrong is the session list,
not the credential list.

## Routes, not a tab parameter

Admin uses `admin/[[tab]]` and one 6938-line file. **The UX will match; the
file layout will not**, and the reason is that the tab parameter is not what
produces the UX.

- **The sidebar is URL-prefix driven.** `isAdminSection` is
  `appPath(page.url.pathname).startsWith('/admin')`, and the swap is
  `navGroups = isAdminSection ? [{label: null, links: ADMIN_LINKS}] :
  NAV_GROUPS` (`AppShell.svelte`). A prefix test works identically for real
  routes, so `PROFILE_LINKS` + `isProfileSection` gives the same menu, the
  same back link and the same collapse behaviour with no tab parameter
  anywhere.
- **The parameter in admin is a leftover.** That file says so: the
  horizontal tab-bar "was displaced into the shared AppShell sidebar",
  leaving `[[tab]]` behind as the thing the old bar used to set.
- **6938 lines is where one-file-four-sections ends up.** Profile is 1948
  today. Four routes are four files a person can read, and SvelteKit
  code-splits them, so the sessions table and the app-password dialogs stay
  out of the bundle someone loads to change their display name.
- **Testability.** A route per section gets a spec like
  `login/page.test.ts`. Reaching one section of a four-way switch means
  rendering the whole page and driving a parameter.

The counter-argument is keeping shared state in one file, and it does not
apply: `session` is already a global rune store, so there is nothing to
hoist. Anything genuinely shared goes in `profile/+layout.svelte`.

## Sidebar wiring

Mirror `ADMIN_LINKS` exactly:

```
PROFILE_LINKS = [
  { href: '/profile',                label: Account,        icon: 'id-card' },
  { href: '/profile/authentication', label: Authentication, icon: 'lock'    },
  { href: '/profile/sessions',       label: Sessions,       icon: 'desktop' },
  { href: '/profile/app-passwords',  label: App passwords,  icon: 'key'     },
]
```

Admin's Sessions icon was `key` and is now `desktop` — done already, so
step 4 inherits it rather than changing it. A session is a signed-in
BROWSER; `key` is a credential, and `key` is what the app-password
surfaces use. One glyph for both meanings was survivable while they lived
in separate menus, and stops being so the moment Sessions and App
passwords sit next to each other.

**`activeLink` needs the same exact-match carve-out `/admin` has.** It
reads:

```rust
if href === '/admin' return appPath(...) === '/admin';
```

Without the equivalent for `/profile`, Account stays lit on every
sub-section, because `active()` matches `href` plus any subpath. This is a
one-line change in an existing function and the single easiest thing to
miss.

The `← Back to OxiCloud` row already exists in `AppShell` and renders in
section mode; it needs its condition widened from admin to "either
section", not a second copy.

## Four redirect targets land on `/profile`, and three belong to Authentication

This is the constraint that most shapes the work, because external callers
aim at them and they must keep working:

| URL | set by | section it needs |
|---|---|---|
| `?forcePasswordChange=1&next=<path>` | `transport.ts` 403 interceptor (`window.location.href`) and the nav guard in `+layout.svelte` (`goto`) | Authentication |
| `?linked=1` | OIDC link success, server redirect (`auth_handler.rs`) | Authentication |
| `?link_error=<reason>` | OIDC link refused, server redirect | Authentication |
| `?next=<path>` | where to return after a forced change | Authentication |

Handled in `profile/+layout.svelte`, which redirects to
`/profile/authentication` preserving the query. Changing the emitters
instead would be the wrong order: a user mid-redirect from an older build,
or an operator's bookmark, still arrives at `/profile`.

**`mandatoryMode` then needs a deliberate landing.** Today it banners above
a single page, so the password form is always in view. With sections, a
forced change must land ON Authentication or the user reads "change your
password to continue" with the form one click away and no indication which
click. The obligation itself is not UI-enforced — the backend refuses every
non-allowlisted endpoint with 403 `PasswordChangeRequired` — so sections
cannot break it; this is only about not sending someone hunting.

## Seven conditionals must survive the split

Each currently sits in one file and will land in four. This is how one gets
dropped, so the mapping is written down rather than inferred:

| condition | derived from | section |
|---|---|---|
| `isOidc` | `me.full.federation_kind === 'oidc'` | Account (avatar), Authentication (SSO) |
| `isLocal` | `!me.full.federation_kind` | Account |
| `canEditImage` | `me.can_edit_image === true && isLocal` | Account |
| `usernameClaimed` | `!!user.username` | Account |
| `showPasswordCard` | `me.full.has_password && passwordLoginEnabled` | Authentication |
| `canConnectSso` | `oidcEnabled && !me.full.federation_kind` | Authentication |
| `mandatoryMode` | `session.mustChangePassword \|\| ?forcePasswordChange` | Authentication + layout |

`isAdmin` is also derived today and used for admin-only affordances; it
stays wherever those land.

Two of these are feature flags from `serverConfig.auth`
(`passwordLoginEnabled`, `oidcEnabled`) and must keep gating, or a
deployment with password login disabled grows a password form.

## The section chrome is a shared COMPONENT, not a copied class name

Ed's requirement, and the one that decides whether this ages well:
improving a section in one place must improve it in the other. Copying
markup or class names gives today's look and tomorrow's drift.

What is already shared, and needs nothing: `page-sticky-header` and
`actions-bar` live in global `content.css`, and the admin page says so —
"the same sticky toolbar as /files, /photos and /contacts". The header is
not an admin invention.

What is NOT shared: the page wrapper and the table. `admin.css` is
imported by the admin route alone, and every rule is written as a
descendant — `.admin-page .admin-table`, three times over. Profile cannot
reuse that without either rendering inside a class called `admin-page` or
copying the rules, and both are the drift this section exists to prevent.

So:

- **`ContentSection.svelte`** — the wrapper plus the sticky header, taking
  a title and an actions snippet. Admin's per-tab chrome becomes a call to
  it; each profile section calls it too. Markup improvements then reach
  both, which a shared stylesheet alone would not give.
- **The table rules move off the `admin-` prefix** to the shared class the
  component renders, with `.admin-page` kept working through the migration
  so the admin page can move tab by tab rather than in one edit.

This touches a working admin surface, so it is its own commit (step 2
below) and is verified by the admin e2e and Hurl scenarios before anything
profile-shaped is built on it. The name `admin-table` is also simply wrong
once two sections use it, and leaving it would have the next reader
believe profile is borrowing admin's internals.

## Sessions: one component, two callers

**The data layer is already DRY and nobody noticed**, which changes the
work: `list_own_sessions` returns `Vec<SessionSummaryDto>` — the same type
the admin listing returns. `GET /api/auth/sessions` and
`DELETE /api/auth/sessions/{id}` both exist and **no frontend code calls
them**, so this section adds no API surface.

What is not shared is the spec annotation: the self path declares
`body = Object`, so the TypeScript SDK types that response as
`{[key: string]: unknown}`. Fix the annotation and regenerate rather than
hand-writing an interface in the component — a hand-written copy of
`SessionSummary` is the drift this section is supposed to avoid. The
handler also returns an ad-hoc `json!({sessions, limit, offset})` envelope
where a DTO belongs.

The component takes the rows plus explicit props, NOT a
`mode: 'admin' | 'user'` flag. A mode flag hides what actually differs and
invites a second meaning later; props say it at the call site — and only
for things a caller genuinely varies, so a prop with one possible value
does not survive into the implementation.

- **always**: origin, created, expires, IP, user agent, status, the online
  dot (`is_online`, a request within 5 minutes), the current-session
  highlight (`is_current`), and revoke;
- **`showUser`** — the user column (`col_user`). Meaningless where every
  row is the caller's;
- **the binding column is shown to users too**, per Ed, so there is NO
  `showBound` prop: a parameter no caller ever turns off is speculative
  generality and would ship untested.

  But the original objection does not disappear by showing it — it moves
  into the WORDING. "Bound" plus a `dpop_jkt_prefix` thumbprint is admin
  vocabulary for proof-of-possession.

  **Ed's framing is the label: a browser's signature.** That is not an
  analogy bolted on for the UI — it is what DPoP does. The browser holds a
  key nobody else has and signs every request with it, so a stolen token
  replayed from somewhere else carries no valid signature and is refused.
  "Signed by this browser" is therefore both comprehensible and true,
  where "Bound" is neither to a user.

  The thumbprint prefix stays in the admin view: correlating two sessions
  to one key is a real admin task and meaningless on a page listing one
  person's own sessions. A column a user cannot interpret is still worse
  than no column, whoever asked for it — so the column ships with wording
  and a title that explain what it buys them;
- **`showUserFilter`** — the cross-user dropdown
  (`sessionsFilterUserId`), which has nothing to narrow on one user;
- **`showIncludeRevoked`** — on for both callers, decided. The control
  only governs its own visibility: the list is active-only by default
  either way, so showing it costs one control, while hiding it would mean
  a user can never see a revoked session — the one moment the list matters
  ("did someone else have access, and is it gone?"), visible to an admin
  but not to the person whose account it was. Unlike Bound, a user can
  read "revoked 2 days ago" and act on it.

  **Rendered as a toggle, not a checkbox**, per Ed — which makes admin's
  current checkbox change too, since the control is shared. That is the
  point of sharing, but it is a deliberate admin-visible change and so
  gets its own commit (step 6), not a free ride inside a refactor whose
  rule is that admin must not change.

  Two details worth settling before writing it:

  - **`toggle-on` and `toggle-off` are NOT in the icon registry.** The
    obvious choice is unavailable; `eye` / `eye-slash` are present and say
    "showing / not showing" directly.
  - **This is a STATE, not an opposed action**, which inverts the
    convention the credential list documents. There, icon names the ACTION
    and the label disambiguates, because `toggle-on` beside "Disable"
    would have "the icon describing what is and the label describing what
    happens, leaving the user to pick which to trust". A filter is the
    other case: the icon shows the current state and the label stays
    fixed ("Show revoked"), with `aria-pressed` carrying the state for a
    screen reader.

**Every prop defaults to the narrow view, and admin opts in.** A new
caller then gets the smaller, non-technical table unless it asks for more,
so forgetting a prop under-shows rather than leaking a cross-user column
or DPoP internals into a user-facing page. Same reasoning as defaulting an
enum to its safe end.

**`is_current` matters more on profile than in admin.** The admin view
escalates the confirmation for the caller's own row ("this will log YOU
out"); on a page listing only the caller's sessions, every row is theirs
and one of them is the browser they are reading in. The escalated wording
is not optional there.

## Sequencing

Six commits, each verifiable alone:

1. **Type the self-sessions response** — annotation, DTO for the envelope,
   `just gen-openapi`. No UI.
2. **Extract `ContentSection`** — the wrapper and sticky header, with the
   table rules moved off the `admin-` prefix, and admin migrated onto it.
   Chrome only; no behaviour.
3. **Extract `SessionsTable`** from the admin page and have admin use it.
   A refactor of a working surface, so it lands on its own with the admin
   behaviour unchanged — `tests/e2e/spa` and the admin Hurl scenarios are
   the check.
4. **Sidebar + routes** — `PROFILE_LINKS`, `isProfileSection`, the
   `activeLink` carve-out, the four routes, the layout with its redirect
   handling, and the existing sections moved across unchanged.
5. **Sessions section** — the second caller of both components.
6. **The include-revoked control becomes a toggle** — the one commit that
   deliberately changes what admin renders, kept separate so the diff
   shows exactly that and `admin.spec.ts` can be updated with it rather
   than around it. In the event `admin.spec.ts` needed no change at all:
   no spec selected the checkbox, and the shared component keeps admin's
   `admin-sessions-*` testid prefix.

Splitting 2 and 3 from 4 is the point: both refactor a surface that works
today, and if either breaks it breaks in a commit that touched nothing
else. The admin page is 6938 lines, so "it still looked fine" is not a
review anyone can perform on a combined diff.

## Tests

- **Per-route specs** for the four sections, each asserting its own
  conditionals: a deployment with password login disabled shows no password
  form; an OIDC-linked account shows disconnect and not connect; a local
  account the reverse.
- **The redirect params**, which is where this restructure can silently
  regress an external caller: `/profile?forcePasswordChange=1` must land on
  Authentication with the form focused, and `?linked=1` / `?link_error=`
  must land there showing their notice.
- **`activeLink`** — Account not lit while on a sub-section. Cheap, and the
  easiest thing to get wrong.
- **The shared components** once each, against both callers:
  `SessionsTable` with every prop off (the profile shape — no user column,
  no cross-user filter) and with them on (the admin shape), plus the
  escalated confirmation on the current session. Asserting the ABSENCE of
  the user column is the half that matters: a later default flipped to
  `true` would otherwise leak other people's sessions onto a user's page
  and no test would notice. The binding column is present for both, so it
  is asserted as present — including that the thumbprint prefix is NOT
  rendered in the user shape; and
  `ContentSection` rendering its title and actions, which is what stops a
  later "improve the section chrome" change reaching one caller only.

## Existing tests this will break

Counted, not guessed. Four specs and one unit file touch the two surfaces
being moved, and every `goto('/profile')` that lands on a section other
than Account breaks the moment the sections split.

| file | what it does | what happens |
|---|---|---|
| `tests/e2e/spa/profile.spec.ts` | four `goto('/profile')`, then the edit form, the avatar panel, and the app-password add/delete flow | the Account-shaped tests survive; the app-password test must move to `/profile/app-passwords` |
| `tests/e2e/spa/profile-password.spec.ts` | logs in, expects `toHaveURL(/\/profile/)`, changes the password | the URL regex still matches `/profile/authentication` by luck, not design. Make it explicit rather than leaving it to the regex |
| `tests/e2e/spa/navigation.spec.ts` | `{ path: '/profile', name: 'profile' }` in a route table | `/profile` keeps resolving, so this passes — but it is now one of four and only covers the first |
| `tests/e2e/spa/admin.spec.ts` | the admin tabs | the risk from steps 2 and 3, not from the profile work: both extractions change the chrome and the sessions table admin renders |
| `frontend/src/routes/profile/page.test.ts` | 7 unit tests against the single page | must split with the page, one file per section |

Rules for handling them, because the tempting shortcut is the wrong one:

- **Do not relax an assertion to make it pass.** `toHaveURL(/\/profile/)`
  matching a sub-route is exactly the kind of accidental green that hides a
  broken redirect. Where a test now lands on a specific section, assert
  THAT section.
- **The redirect params get a test each**, since they are the part a user
  meets after a 403 or an IdP round trip, and nothing currently covers
  them at all: `?forcePasswordChange=1` → Authentication with the form
  focused; `?linked=1` and `?link_error=` → Authentication showing the
  notice.
- **Steps 2 and 3 must leave `admin.spec.ts` untouched and green.** If
  either extraction needs that spec edited, the extraction changed admin's
  behaviour and the commit is wrong — that is the signal those steps are
  split out to catch.
- **Run the full frontend suite, not the moved files.** `page.test.ts`
  splitting into four is where a conditional gets silently dropped, and
  only the whole run shows a section that renders nothing.

The order also matters for the e2e suite: it reuses a prebuilt
`target/debug/oxicloud` and a built SPA, so a run against a stale bundle
tests the OLD routes and passes. `E2E_BUILD=cargo` and a fresh
`npm run build` before judging step 4.

## What differed from this design

Six things. Each is a decision taken while building, not a deviation to
tidy up later.

- **Both session listings were untyped, not just the self one.** Step 1
  grew from "fix the self annotation" to one `SessionsPageDto` serving
  `/api/admin/sessions` and `/api/auth/sessions`, because the admin path
  declared `body = Object` too and `types.ts` hand-wrote the envelope to
  compensate. `AdminSessionsPage` is now an alias of the generated type.
- **`GET /api/auth/sessions` declared no query parameters at all**, though
  its handler reads `include_revoked`, `limit` and `offset`. The generated
  client typed the query `never`, so no SDK caller could page or ask for
  revoked rows. Declared while building the Sessions section, which is what
  needed them.
- **Sessions shipped with the routes, not as its own commit.** The sidebar
  link and the route have to land together or the menu has a dead entry.
  Steps 2 and 3 still landed separately, which is what the sequencing was
  actually for.
- **The chrome rename needed a second pass.** Rewriting class attributes
  left the consumers' own scoped `<style>` blocks naming the old classes —
  ten rules silently broken, which `svelte-check` reported as "unused
  selector". Verified afterwards by comparing each file's class-token set
  against HEAD's, mapped back through the prefix.
- **`timeAgo` existed twice and in two flavours.** The admin page had a
  local one (four buckets then a date), the profile page another (a thin
  wrapper over `relativeTimeAgo`). Both moved to `utils/time.ts` as
  `coarseTimeAgo` and `lastSeenAgo`, and `coarseTimeAgo`'s keys moved from
  `admin.*` to a neutral `time.*` section across all 16 locales, per Ed:
  app passwords and anything else with a "last used" column render through
  it. NOT folded into `relativeTimeAgo`'s defaults — its `empty: ''` is a
  contract `time.test.ts` pins, and that pin is what caught the attempt.
- **The filter controls became their own component.** The plan had the
  table owning `showUserFilter` and `showIncludeRevoked`, but those
  controls live in the sticky header, not the table — so
  `SessionsFilters.svelte` carries them and `SessionsTable.svelte` carries
  the rows. Making the control shared is what turned admin's checkbox into
  the same toggle the profile section uses.

Two plan items were dropped as written, both because the thing they
described already existed:

- **`showBound` was never built.** Ed reversed it: the binding column is
  shown to users as well, since "signed by this browser" is what DPoP
  actually means and a user can act on it. A prop no caller turns off is
  speculative generality, so there is none — the thumbprint prefix stays
  admin-only.
- **The action-button alignment was already a rule in one place.** The
  app-password list's `.app-pw-create` was right-aligned with the rationale
  in a comment; it became `.section-card__actions` in the shared sheet and
  the norm now lives in `docs/architecture/ui-conventions.md`.

## Deliberately not in scope

- Rewriting the admin page beyond the sessions extraction. It is 6938
  lines and that is its own piece of work.
- Changing what any section DOES. This moves existing UI behind a sidebar
  and adds one new section; a behaviour change hidden in a restructure is
  a behaviour change nobody reviewed.
