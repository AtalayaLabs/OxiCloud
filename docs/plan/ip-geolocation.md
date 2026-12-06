# Plan — country for an IP address

**Status: IMPLEMENTED.** Shipped on `feat/ip-geolocalisation` and verified on a live
instance — a session created through `X-Forwarded-For: 8.8.8.8` renders
`8.8.8.8 États-Unis` from a wire that carried only `US`.

What landed, in build order:

| | |
|---|---|
| the wire shape | an address and its country are one value, `{ ip, country? }` |
| the lookup service | mmap + `ArcSwap`, boot fail-fast, reload fails safe, vendor-neutral |
| four surfaces | profile sessions, admin sessions, app passwords, admin users |
| `<IPGeoLoc>` | one renderer for all four |
| `oxicloud geoip update` | download, verify by OPENING it, atomic swap, one generation kept |
| attribution | a folded credits list in About, from a machine-checked record |

Four things the implementation decided that this plan did not, each
recorded where the code is rather than only here: the staleness TTL is five
minutes; `auth.users.last_seen_at` is written by the batched rollup AND by
the app-password touch (two clocks, documented at both); the admin cell
shows the later of `last_seen_at` and `last_login_at`, because the rollup's
write-rate guard can leave the former behind the latter; and the test
fixture is ours, built by `scripts/helpers/make-geoip-fixture.py` from RFC
5737 documentation ranges so the expected country cannot drift with a
monthly release.

Still open, and none of it blocking:

- **Retention.** `auth.users.last_seen_ip` has none. A session's address
  disappears when `delete_expired_sessions` prunes the row; this one lives
  as long as the account. An IP is personal data (CJEU *Breyer*,
  C-582/14), and storage limitation is the one GDPR principle this feature
  does not yet satisfy — the lawful basis and the local-only lookup cover
  the rest. Nulling it past N days in the existing janitor is the cheap fix;
  truncating to a /24 keeps the country while dropping the identification.
- **Two paths nobody has exercised end to end.** The scheduled job firing
  on its timer (Ed's live test used the `/trigger` endpoint, which skips
  the scheduler), and a FRESH volume bootstrapping itself — his instance
  already had the database, so the defer-then-pick-up sequence has only
  been proven by unit test.
- **Recording the deliberate break.** `check-openapi-breaking` reports the
  `string` → object change against `origin/main`, correctly. Whether this
  repo has a mechanism for an intended break is unknown to the author of
  this line.

Show which country a session's address belongs to, so "do I recognise
this?" is answerable from the sessions list. **Country only.** City is not
in scope and does not need to be: it is the question nobody asked, it is
the half that is unreliable, and the upgrade path costs nothing later
(below).

## Decisions taken

- **Country only to start.** Ed's call.
- **A local database, never an API.** A lookup service would receive every
  session address of every user on every render of that column. Resolving
  locally means nothing leaves the instance, which is the privacy direction
  `AGENTS.md` already commits to — and it is why this is worth building
  rather than wiring to a free API tier.
- **DB-IP Lite, read as MMDB.** CC BY 4.0, no account to download, and
  `maxminddb` (MIT) reads it. Attribution goes in the About dialog, which
  Ed has accepted.
- **No mirror.** We do not host the data. See *Why not mirror it*.
- **Off by default, operator supplies the file.** No bundled data, no
  download at boot, no network call at runtime.

## The shape

```
OXICLOUD_GEOIP_DATABASE_PATH=/var/lib/oxicloud/dbip-country-lite.mmdb
```

Absent → the feature is off and nothing in the UI mentions location.
Present but unreadable → **boot panic**, per the fail-fast rule: an
operator who configured a path and silently got no locations has no way to
tell that from "no match for this address".

Read through the `maxminddb` crate, memory-mapped, so a lookup is
microseconds and the sessions page does one per row — bounded by page size,
no concern at the 10k target.

**Depend on the FORMAT, not the vendor.** Any MMDB works, so an operator
already running MaxMind's `geoipupdate` with their own licence key points
at their file and it behaves identically. That is also what makes city a
non-event later: the city file is the same format read by the same code,
so "upgrade" means pointing at a different file, and the only work is
rendering a second line.

## Who downloads it: `oxicloud geoip update`

A subcommand, not a flag and not the server. It joins the existing
`opaque | migrate | storage | user` nouns dispatched at `src/main.rs:234`
— **and that `matches!` list is the line everyone forgets**: without
`"geoip"` in it, `oxicloud geoip update` falls through and tries to boot a
server.

```
oxicloud geoip update    # fetch, verify, swap in; keeps one previous copy
```

**One command, because verification is part of updating rather than a thing
you can forget to do.** Ed's sequence, which is also what makes a separate
`verify` redundant:

1. download to `$OXICLOUD_GEOIP_DATABASE_PATH.tmp` — *beside* the target,
   not in `/tmp`, so the swap below is a rename within one filesystem and
   therefore atomic;
2. open the `.tmp` with `maxminddb` and check it (below) — a half-downloaded
   file never reaches the configured path at all;
3. swap it in, keeping the previous file as `…​.old`;
4. report the file's build date, so a cron log says what it got.

A `geoip verify` would only answer "is the file at the path good?", and
after an update the answer is yes by construction. The one case it would
have covered is a file the operator placed BY HAND — the air-gapped route.
That is already covered, by the fail-fast rule above: the server refuses to
boot on an unreadable database, naming the path. A panic is a blunt way to
learn, but it is the project's existing convention for broken config, and a
second command that an operator has to know to run is not better than an
error they cannot miss.

Not `--download-ip-db`: the v0.9.0 help text shows flags were deliberately
migrated to `<noun> <action>` (`--select-storage` → `storage select`,
`--fingerprint` → `storage fingerprint`), so a new top-level flag would be
going backwards.

Four reasons this beats documenting a URL for the operator to `curl`:

- **The URL is month-stamped.** DB-IP's free files carry the month
  (`dbip-country-lite-YYYY-MM.mmdb.gz`), so a documented URL rots every
  month and an operator's cron silently 404s. The subcommand computes the
  current month and falls back to the previous one — the new month's file
  is not published at 00:00 on the 1st.
- **It can be atomic.** The `.tmp` → verify → swap sequence above. A
  truncated file at the configured path is a boot panic under the fail-fast
  rule, so verify-before-swap is not optional.
- **The operator owns the schedule.** `oxicloud geoip update` in their own
  cron or systemd timer gives refresh with no mirror of ours and no
  in-server timer phoning db-ip.com.
- **It refuses to clobber.** A file the operator placed by hand is theirs;
  overwriting it needs `--force`.

`verify` exists because the failure it catches is otherwise invisible: a
stale or wrong-variant file resolves nothing and looks exactly like "no
match for this address".

### Why not a job that downloads it periodically

Three reasons, the first of which is the one that actually decides it.

**Because the operator may be using their own database.** Per Ed. The whole
design is "you supply the file": DB-IP Lite, or GeoLite2 refreshed by
MaxMind's own `geoipupdate` with the operator's licence key, or a copy
carried onto an air-gapped host. A server that downloads on a timer
contradicts that contract — and in the MaxMind case it would literally
fight the operator's own tool over the same path, each replacing the
other's file on its own schedule. The subcommand can refuse to clobber a
hand-placed file (`--force`); a background job cannot ask.

**Because `AGENTS.md` says nothing may silently depend on a cloud
service.** A server that quietly reaches out to db-ip.com every month is
exactly that, and "off by default" only narrows the problem rather than
removing it.

**Because their scheduler is better at scheduling than ours.** cron and
systemd timers already give logging, failure mail, retry and `systemctl
list-timers` visibility, aligned with db-ip's monthly publish. An in-server
job would have to reimplement the parts an operator actually needs when a
download fails at 3am.

**What a job COULD usefully do is notice staleness, not fix it.** The
reload check (above) already knows the live `build_epoch`. A
`geoip_staleness` job that logs — and fires the existing alert sinks —
when the live database is older than N days answers the real risk, which
is an operator who sets the cron up once and never looks again. It needs
no egress, cannot clobber anything, and tells them the one thing they
cannot see for themselves. That is the shape to add later, if anything.

### The swap, and the four things that make it correct

**Hardlink the old file, then rename over the target.** The obvious
sequence — rename `path` to `path.old`, then rename `path.tmp` to `path` —
leaves a window with nothing at `path`, and a server starting in that window
fails to boot. Instead:

```
unlink(path.old)        # link() refuses an existing target; nothing reads .old
link(path, path.old)    # instant, no second copy on disk
rename(path.tmp, path)  # atomic, replaces in place
```

`path` is never absent, and `.old` costs no space until the next update
breaks the link.

**Verify the TYPE, not just a lookup.** A sample lookup does not catch the
realistic mistake, because a City database answers a country query
perfectly well — so downloading the wrong variant would pass. MMDB metadata
carries `database_type` and `build_epoch`. **Do not gate on the type's
value** — log it, and refuse to replace a file with an OLDER build than the
one in place. What the check should actually require is that a known
routable address resolves to an ISO code; see below.

**Use a published checksum when the source has one.** Per Ed. MaxMind
publishes a `.sha256` beside each download (NetBird fetches exactly that);
whether db-ip publishes one for the free Lite files has to be confirmed
against the live endpoint at implementation time, not from a comparison
article. Where one exists: fetch it, fetch the archive, compare before
gunzip. Where none exists, the layers below still stand.

Worth being exact about what each layer actually catches, because they are
not interchangeable:

| layer | catches |
|---|---|
| gzip's own CRC32 + length trailer | **an unterminated download** — a truncated `.mmdb.gz` cannot decompress cleanly, so this one is already covered even with no published checksum |
| published checksum | a *well-formed but wrong* body: a proxy's error page served as 200, a captive-portal interception, a corrupted-in-transit file that still gunzips |
| `maxminddb` open + a known-address lookup | a structurally valid file with no usable country data. NOT the vendor or the variant — see *Nothing may be provider-specific* |
| `build_epoch` not older than the file in place | a mirror that served last month's file, or a rollback dressed as an update |

So the checksum is not what protects against a half-finished download —
gzip does that. It protects against a body that is intact and wrong, which
is the failure no amount of parsing can see.

**On a checksum mismatch, retry once before failing.** The likeliest cause
is not corruption but the source rotating between the two requests — the new
month published while the archive was in flight. A second attempt pairs a
matching checksum and archive; a second mismatch is a real problem and
should say so.

**A running server keeps serving the old data until it reopens.** The
database is memory-mapped, so a rename leaves the previous inode alive for
the process holding it — nothing about the swap reaches a running server by
itself.

### Reloading: a staleness check, not a signal

**Check the file's identity behind a TTL, and reopen when it changes.** Not
SIGHUP as the mechanism, for one decisive reason: the design already hands
the operator the schedule — their cron runs `geoip update`. If reload needed
a signal, that cron becomes `oxicloud geoip update && systemctl reload
oxicloud`, and the first time someone forgets the second half the server
runs a year-old database and says nothing. A staleness check makes the
update command sufficient on its own, which is the property worth paying
for.

The cost is one `stat()` per window against a file that changes monthly, so
the TTL can be generous — minutes, not seconds — and the check belongs on
the reader handle rather than per lookup, or a 500-row session page would
stat 500 times.

**Compare the INODE, not just the mtime.** The swap is a rename, so the
inode changes for certain; an mtime can be preserved by `cp -p` or rounded
by a coarse-timestamp filesystem. Inode plus size plus mtime together, and
a changed inode alone is enough to act on.

**The concurrency shape already exists in this codebase.**
`application/services/mount_registry.rs` holds an `ArcSwap` and reloads by
`.store(Arc::new(…))`; the geo reader is the same shape. In-flight lookups
keep the old reader, new ones get the new, and the previous mapping is
released when the last reference drops.

**SIGHUP as a bonus, never the only path.** `src/main.rs:1774` already wires
SIGTERM through `tokio::signal::unix`, so adding SIGHUP is a few lines and
gives an operator an immediate reload when they want one. It must not be
load-bearing.

**Boot fail-fasts; reload fails SAFE.** This asymmetry is deliberate and is
the one thing not to get wrong. At boot, an unreadable or wrong-variant
database is a panic — the project's convention for broken config, and
nothing is serving yet. On reload the server IS serving: a bad file must
leave the current reader in place and log loudly, never panic. Turning a
bad download into an outage would be strictly worse than continuing with
country data a month out of date, which is a hint on a session list. The
verification is the same as the update command's (type, then `build_epoch`
not older than what is live), and a failed check needs no backoff of its
own — the TTL already spaces the retries. Log the live `build_epoch` on
every successful swap, so an operator can see which generation is serving.

**Two updates at once must not interleave.** Both would write the same
`.tmp`. Create it with `O_EXCL` and exit with a clear message if it already
exists, rather than inventing a lock file: a stale `.tmp` from a killed run
is itself the signal, and deleting it is an obvious remedy.

`…​.old` exists for one purpose: a human rolling back by renaming it over
the target. One generation only — more would need a retention policy, and
the file is re-downloadable in a single command.

## Why not mirror it

NetBird does mirror, and the reason not to copy them is instructive.
Their management server has four hardcoded URLs
(`management/server/geolocation/database.go`):

```go
geoLiteCityTarGZURL = "https://pkgs.netbird.io/geolocation-dbs/GeoLite2-City/download?suffix=tar.gz"
geoLiteCitySha256TarURL = ".../GeoLite2-City/download?suffix=tar.gz.sha256"
```

No MaxMind credential exists anywhere in their tree — `grep -rln
'MM_LICENSE_KEY\|MM_ACCOUNT_ID'` finds nothing. The key lives in their
pipeline, which pulls from MaxMind and republishes; the commit *"Update
download-geolite2.sh to use packages URLs (#1624)"* is the moment
self-hosters stopped needing one.

That works because they already operate `pkgs.netbird.io` for their
packages. For us it would mean becoming the redistributor of someone
else's data under their terms, plus hosting, plus a refresh job — on a
project that currently depends on no service we run. The operator-supplied
path gets the same result with none of it.

**Worth stealing from them:** they fetch a `.sha256` separately and verify
before use, because the mirror is their own infrastructure rather than the
data's origin. If we ever add an optional fetch helper, it does that.

## Attribution — bigger than this feature

CC BY 4.0 requires crediting db-ip.com, and Ed's answer is the About
dialog. Checking it first surfaced that **OxiCloud makes no user-visible
third-party attribution today**, and already owes some:

- **Font Awesome Free** icon paths in `lib/icons/registry.ts` are CC BY
  4.0 — credited in a source comment, which is not attribution to a user.
- `frontend/static/vendors/` holds maplibre-gl, pmtiles, pdf.js and
  hash-wasm with **no recorded licence**, which `AGENTS.md` asks for when
  vendoring.
- There is no `THIRD-PARTY` or `NOTICE` file.

So the work is an **attributions section in `AboutDialog.svelte`** that
lists what we actually use, with db-ip as one entry. Adding it for db-ip
alone would leave the existing obligations unmet while demonstrating we
know how to meet them.

### A fourth address field, left out of scope

`GET /api/auth/device/devices` answers `DeviceInfoDto`
(`application/services/device_auth_service.rs`), a parallel listing of
device-flow SESSIONS — its `id` is a session id — with its own
`created_ip: Option<String>`. Step 1 converted the three fields on
`SessionSummaryDto` and `AppPasswordSummaryDto` and left this one a bare
string, which a Hurl assertion found immediately.

Deliberately out of scope rather than forgotten: no frontend code reads
that endpoint, so it has no surface to show a country on. But it leaves
**two shapes for "an address on the wire"**, which is the kind of
inconsistency someone later copies. Worth converting for that reason alone
— it is the same three-line change, and the device list is a session list,
so the argument for the shape is identical. Decide before the resolver
lands, because afterwards the asymmetry becomes "one listing shows the
country and the other cannot".

## Nothing in the reader may be provider-specific

Per Ed, and it corrects an earlier draft of this plan that said to verify
`database_type == "DBIP-Country-Lite"`. That would have rejected every
MaxMind file on a feature whose whole premise is that the operator supplies
the database.

Three rules follow:

- **Read through the GeoIP2 shape, not a vendor's.** DB-IP Lite and
  MaxMind's GeoLite2-Country both publish `{ continent: { code, … },
  country: { iso_code, … } }`, which is what the `maxminddb` crate's
  `geoip2::Country` models. Taking `country.iso_code` works for both, and
  the crate's `Option` fields absorb the fields DB-IP omits.
- **Never gate on `database_type`.** It is `DBIP-Country-Lite` here,
  `GeoLite2-Country` or `GeoIP2-Country` elsewhere, and whatever a future
  vendor chooses. Log it so an operator can see which file is live; branch
  on nothing.
- **A City database is not an error.** `DBIP-City-Lite` and
  `GeoLite2-City` answer a country query perfectly well — they just cost
  more disk. An operator who already maintains a City file for something
  else should be able to point us at it. The earlier draft treated "wrong
  variant" as a failure to detect; it is not a failure at all.

What replaces all of that is one check that cannot be vendor-specific:
**a known routable address must resolve to a two-letter code.** It proves
the file is readable, that its data section is populated, and that we can
get a country out of it — which is the only property the feature needs.

`oxicloud geoip update` stays DB-IP-specific by nature, since it is the
DB-IP downloader: it knows that vendor's URL pattern and month-stamped
filename. The READER must know none of it, so an operator running MaxMind's
own `geoipupdate` on their own schedule is a first-class path rather than a
tolerated one.

## Present it as a hint, never a fact

Country from an address is an inference. A VPN exit, CGNAT, or a
multinational ISP's address block will mislead, and the UI must not state
it as though it were a location.

- The flag or country name sits beside the address as a secondary line, in
  the `when / where / what` grammar the sessions cells already use
  (`docs/architecture/ui-conventions.md`).
- No match renders the address alone, not "Unknown".
- Never used for a decision — not in authz, not in alerting, not in a
  posture check. It answers one question for a human reading their own
  session list.

## The alternative, recorded because it is better on one axis

**RIR delegated-extended statistics** (ARIN/RIPE/APNIC/LACNIC/AFRINIC):
daily, free, no account, no attribution, **no third-party data licence at
all** — because it is registry allocation data rather than inferred
geolocation. For a country-only feature it is arguably the more honest
claim: it says where a block is *registered*.

Rejected for now because it means parsing five files and building our own
range→country index, where MMDB is a crate and a file; and because it
forecloses the city upgrade. If the db-ip attribution ever becomes
unwelcome, this is the escape hatch, and the lookup interface should be
narrow enough to swap behind.

## Verification

- `maxminddb` against a real downloaded file, pinning that a known address
  resolves and an RFC 1918 address does not.
- The config: absent → feature off and no UI mention; present-but-bad →
  boot panic with a message naming the path.
- `tests/api/auth_own_sessions.hurl` — the envelope must be unchanged when
  the feature is off, since the DTO gains an optional field.
- The About dialog's attributions render, including db-ip, with a Vitest
  pin — the one thing here with a legal obligation attached is the one
  thing worth a test.

## Where the country appears, and in what field

Decided. Every IP already on the wire gains a sibling country field, and the
server resolves it — the database never leaves the instance, which is the
whole reason this is a local lookup rather than an API.

| surface | IP field | new field |
|---|---|---|
| profile → sessions, Created cell | `created_ip` | becomes `IpGeoLocDto` |
| profile → sessions, Last Used cell | `last_seen_ip` | becomes `IpGeoLocDto` |
| profile → app passwords, Last Used | `last_used_ip` | becomes `IpGeoLocDto` |
| admin → users | **neither exists** — see below | new `last_login_ip`, already an `IpGeoLocDto` |
| admin → sessions | — | nothing: it renders `SessionsTable`, so it inherits both |

That last row is the payoff from sharing the component: the admin sessions
view needs no work at all.

### The address field BECOMES the object

Ed's shape, and it is the right one:

```json
"created_ip": { "ip": "10.0.0.1", "country": "FR" }
```

Not a sibling field (`created_country`) and not a sibling object
(`created_geoloc`) — the existing `created_ip` changes from a string to an
`IpGeoLocDto`. One field, one concept: the address, and what we know about
it.

```rust
/// An address and what resolving it yielded. Absent when no address was
/// recorded; `country` absent when the lookup had no answer or the feature
/// is off — the two are deliberately indistinguishable, because neither is
/// a fact about the address.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IpGeoLocDto {
    pub ip: String,
    /// ISO 3166-1 alpha-2, uppercase.
    pub country: Option<String>,
}
```

**It makes an impossible state unrepresentable, which the sibling shapes do
not.** With two optional fields, `created_country: "FR"` beside
`created_ip: null` is a thing the type permits and nothing forbids — a
country for an address we never recorded. Nested, the country cannot exist
without its address. That is worth more than the tidiness, and it is the
argument that settles it:

| | `created_ip` null | `created_ip` present |
|---|---|---|
| sibling fields | `created_country` may still be set — nonsense, representable | fine |
| nested | field absent; nothing to contradict | `country` present or not |

**The wire break costs nothing here, which is why it can be taken at all.**
`created_ip` is a string today, and changing a published field's type is
normally a decision rather than a refactor. Not in this case: **Ed confirms
there is no external API consumer — only our own app reads this**, so the
whole blast radius is in this repository, and grouping later would be the
one genuinely breaking move in the design. Taking it now, while every
caller is ours and we are already touching these surfaces, is strictly
cheaper than taking it later:

| | references |
|---|---|
| `tests/api/auth_session_ip_columns.hurl` | 16 — its whole subject is `created_ip` vs `last_seen_ip` |
| `tests/api/device_auth_flow.hurl` | 2 |
| `SessionsTable.svelte` | 7 |
| `profile/app-passwords/+page.svelte` | 2 |
| `lib/api/types.ts` | 1 |

The generated SDK turns the type change into a **compile error** rather
than a runtime surprise, so every one of those callsites announces itself.
The spec's field type does move, so `just gen-openapi` will show it — worth
a line in the commit, but not a contract negotiation.

The three fields that change: `SessionSummaryDto.created_ip`,
`SessionSummaryDto.last_seen_ip`, `AppPasswordSummaryDto.last_used_ip`.
`FullUserDto.last_login_ip` is new, so it is born in the right shape and
breaks nothing.

**ISO 3166-1 alpha-2 on the wire, two characters, nothing else.** The client
turns `FR` into a localised name with `Intl.DisplayNames`:

```ts
new Intl.DisplayNames([i18n.locale], { type: 'region' }).of('FR')
// "France" · "Francia" · "フランス" · "فرنسا"
```

So localisation is free and the server stays out of it. The alternative —
sending a country NAME — would mean either English everywhere or ~250 names
across 16 locale files, and it is the reason city support is a different
proposition: city names have no `Intl` equivalent and would need the
geonames database that NetBird carries alongside its MMDB.

A flag emoji is derivable from the same two letters (regional-indicator
arithmetic, no asset), but it must stay decorative with the name as the
accessible text: Windows renders no flag emoji, only the letters.

### `admin → users` needs a column, not just a projection

`last_login_ip` exists nowhere — not on `FullUserDto`, not in
`auth.users`, not in any migration. Two ways to get it:

- **a new `auth.users.last_login_ip`**, written wherever `last_login_at` is
  already stamped. **Recommended.** It pairs with the `Last login` column
  the table already shows, so "the IP of that login" needs no new concept;
  it is one read with no join; and it survives session pruning, where a
  derived value would blank out for exactly the dormant accounts an admin
  is most likely to be looking at.
- a `LATERAL` join onto the newest session, reading its `last_seen_ip`. No
  schema change, and it reflects last ACTIVITY rather than last login —
  but it goes empty once sessions are cleaned up, and "newest of several
  sessions" is a fuzzier claim than the column's.

## `<IPGeoLoc>`, one component for every one of them

Per Ed, and it earns a component for the same reason `DataTable` did: five
places render the same pair, and consistency by convention lasts until the
sixth.

```svelte
<IPGeoLoc value={s.created_ip} />
<IPGeoLoc value={s.last_seen_ip} tone="warn" />
```

It owns the whole shape, including the cases that otherwise get decided
differently each time:

- **no country** → the address alone. Never "Unknown": a lookup that misses
  is not a fact about the address, and the plan already says the country is
  a hint rather than a claim;
- **no IP** → renders nothing, not an em dash, so an empty cell stays empty
  rather than gaining a character the caller has to think about;
- **`tone="warn"`** → the roam emphasis the sessions table needs when the
  last-used address differs from the created-from one. A prop rather than a
  class the caller passes, because the `<td>` belongs to `DataTable` and a
  caller's scoped rule cannot reach into it (see
  `docs/architecture/ui-conventions.md`);
- the address is monospaced and the country is not, which is the existing
  `section-mono` / sub-line grammar rather than a new one.

## Settled by downloading one (2026-12-05)

The one blocking question, closed by inspection rather than by reading
comparisons. All of this is from the December 2026 file.

**URL pattern.** `https://download.db-ip.com/free/dbip-country-lite-YYYY-MM.mmdb.gz`
— both the current and the previous month answer 200, so the fallback is
available. 4,166,653 bytes gzipped, 8,412,283 unpacked.

**It is country-only, which settles the dispute in the sources.** The data
section contains `country`, `continent` and `is_in_european_union`, and the
keys `city`, `subdivisions`, `location` and `postal` are *entirely absent*.
The repository that shipped it as country-level was right.

**The literals the implementation needs:**

| | |
|---|---|
| `database_type` | `DBIP-Country-Lite` — recorded for the log line, **never gated on** |
| `build_epoch` | `1796092673` = **2026-12-01T02:37:53Z** |
| `ip_version` | **6** — one tree serves IPv4 (as `::ffff:/96`) and IPv6; no second database to ship |
| `record_size` / `node_count` | 24 / 1,393,730 (711,243 records per the page) |

**The previous-month fallback is load-bearing, now with evidence.** The
December file was built at 02:37Z on the 1st and its `Last-Modified` is
06:48Z — so a cron firing at midnight on the 1st finds last month's file,
exactly as the plan assumed.

**Two bonus fields are already in the file**: `continent` and
`is_in_european_union`. That is post-hoc justification for the nested
`IpGeoLocDto` — the "more information later" that made the object the right
shape is not hypothetical, it is sitting in the database we are already
shipping, and `is_in_european_union` is the kind of flag a self-hosted
operator has real use for.

**The file also carries country names in ten languages** (en, de, es, fr,
ja, pt-BR, ru, zh-CN, fa, ko). We still do not use them:
`Intl.DisplayNames` covers all sixteen of our locales, needs no server
work, and keeps names off the wire entirely. Ten of sixteen would be the
worse deal.

### Which address to test with — measured, not assumed

Looked up in the December file directly:

| address | resolves to |
|---|---|
| `8.8.8.8` Google DNS | `US` |
| `1.1.1.1` Cloudflare DNS | **`AU`** — anycast, APNIC-registered |
| `9.9.9.9` Quad9 | `US` |
| `192.0.32.8` iana.org / ICANN | `US` |
| `199.7.83.42` l.root-servers.net | `US` |
| `2001:4860:4860::8888` Google DNS v6 | **`CA`** — while its v4 sibling is `US` |
| `192.0.2.1`, `198.51.100.7` (RFC 5737) | **nothing** |
| `10.0.0.1` (RFC 1918) | **nothing** |

**IANA's documentation ranges resolve to nothing**, which makes them the
right fixture for the NEGATIVE case and useless for the positive one. IANA's
own hosting (`192.0.32.8`) does resolve — the two are easy to conflate.

**So no test asserts a specific country.** Anycast makes that unstable in
two directions at once: Cloudflare's resolver is `AU` rather than the `US`
most people would guess, and Google's v6 resolver is `CA` while its v4 is
`US`. On top of that the operator chooses the file, so DB-IP and MaxMind
need not agree. Assert the SHAPE instead:

- a routable public address yields `^[A-Z]{2}$`;
- a documentation or private address yields nothing at all.

Both hold across monthly releases and across vendors.

**The existing unit fixtures already use `192.0.2.x` / `198.51.100.x`**,
which is convenient rather than accidental: they resolve to nothing, so
"feature on, database has no answer" is deterministically testable, and
`country` being absent in those tests stays correct once the resolver
lands.

**`geoip update`'s own check** should require that at least one of a small
set of known-routable addresses resolves — enough to prove the data section
is populated, without pinning a country that a later release may revise.

### Checksums: published, but only as HTML

The page shows MD5 and SHA1 per format, and **they cover the UNCOMPRESSED
`.mmdb`** — verified: the unpacked file's hashes match the page
(`7e1ded68…` / `4b021e5c…`) while the `.gz`'s do not. So a check happens
after gunzip, not before.

There is no machine-readable copy. Fourteen standard conventions were
probed and every one 404s — `.sum`, `.chk`, `.hash`, `.sha`, `.sha1`,
`.md5`, `.sha256`, `.sha512` on both the `.gz` and the `.mmdb`, plus
`SHA1SUMS`, `MD5SUMS` and `CHECKSUMS` at the directory root, which itself
302s rather than listing. `…/ip-to-country-lite.json` answers **200 with
the literal body `error`**, which is its own argument for parsing what you
fetch rather than trusting a status code.

**So: no scraping, and an optional operator-supplied hash.**

- the default path verifies without it — `Content-Length` against bytes
  received, gzip's CRC, the MMDB parse, a known-address lookup,
  `build_epoch`;
- `oxicloud geoip update --sha1 <hex>` (or `--md5`) lets an operator paste
  the value from the page when they want that assurance, and fails closed
  when it does not match.

Scraping the page was considered and rejected: it breaks on any markup
change, and the failure mode is the worst kind — either the update refuses
to proceed because a regex missed, or it proceeds unverified while
appearing to have checked.

## Open

Superseded by the status block at the top of this file, which lists what
shipped and what remains. The three questions this section used to hold are
all answered: the staleness TTL is five minutes; the user's address is
written by the rollup and the app-password touch rather than at
`register_login`; and `<IPGeoLoc>` renders the address with the localised
country beside it, no flag — for reasons recorded in the component.
