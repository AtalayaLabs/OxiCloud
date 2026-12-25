# Dates and Timestamps

A single uploaded file carries up to four different notions of "when", and
every surface that touches it expects a different one. A NextCloud sync client
asks "did the bytes change?"; the Photos timeline asks "when was this taken?";
an audit query asks "when did this row last move?". Answering all of them from
one column is how a file that was merely renamed gets re-downloaded by every
client that had it.

This document defines which column means what, which wire slot each one feeds,
which of them a client actually *acts* on, and how far a client-supplied value
is trusted.

> **Status.** Re-checked against the tree 2026-10-25. Every column described
> here is shipped. Two things changed shape since the 2026-10-11 design and are
> corrected throughout:
>
> - **`source_created_at` has never been created**, and a server-extracted
>   column took the role it was meant to fill, so every COALESCE chain here is
>   two-arm. It stays RESERVED for one case — a client that actually sends
>   `X-OC-CTime`, which would be a client-asserted birthtime in its own trust
>   class. See
>   [§ There is no `source_created_at`](#there-is-no-source_created_at--and-whether-there-ever-is-depends-on-one-test).
> - **The extraction table is content-keyed**: `storage.file_metadata` became
>   `storage.content_metadata`, `captured_at` became `created_at`, and the row's
>   own bookkeeping is `extracted_at`.
>
> Re-checked 2026-10-27: **document creation dates are now extracted** —
> OOXML `docProps/core.xml`, ODF `meta.xml` and a PDF `/CreationDate`,
> including one inside a compressed object stream. Existing files need a
> `content_rescan` with `rederive=always` to pick them up, since extraction
> fires on upload and an extractor change does not move the sniffed type.
>
> Nothing from §0–§9 is open. The one remaining QUESTION is empirical, not
> work: whether a client-asserted `source_created_at` is ever needed depends
> on the `X-OC-CTime` observation described above.
> `PhotoResourceItemDto.captured_at` is **not** a gap — it differs from the
> generic endpoint's `created_at` by decision, see
> [§ And one column has two wire names](#and-one-column-has-two-wire-names-on-purpose).

---

## The four clocks

| Meaning | Column | Trust | Written by |
|---|---|---|---|
| Server received it (`btime`-ish) | `storage.files.created_at` | server-stamped, immutable | row insert |
| Bytes last changed (`mtime`) | `storage.files.content_modified_at` | client-asserted, bounded | content-mutation paths only |
| The date the bytes claim | `storage.content_metadata.created_at` | server-extracted | EXIF `DateTimeOriginal` today; document creation dates once the extractor widens |
| When extraction last ran | `storage.content_metadata.extracted_at` | server-stamped | every extraction — bookkeeping, not a file date |
| Any row touch (`ctime`) | `storage.files.updated_at` | server-stamped, never client-assertable | every mutation through a repository write path: content **and** metadata |
| Entry list last changed (directory `mtime`) | `storage.folders.content_modified_at` | server-stamped | direct-child add/remove/rename triggers |
| Subtree changed | `storage.folders.tree_modified_at` | server-stamped | `tree_etag_dirty` queue |

`content_modified_at` is `NOT NULL` and read directly — no fallback expression
in the ETag or the hot read path. Rows predating the column are backfilled from
`updated_at`, which is exactly what every surface reported before it existed, so
introducing it changes nothing a client can observe. Those historical values are
therefore ctime-flavoured — a file renamed in 2024 carries that rename time —
and that is accepted rather than fixable: the true value is unrecoverable, and
`updated_at` is wrong-but-stable where `created_at` would have been
wrong-and-disruptive. Correctness begins at the first content mutation after the
column ships. See `docs/plan/normalize-file-dates.md` §1.

### There is no `source_created_at` — and whether there ever is depends on one test

An earlier design had a second creation column — `storage.files.source_created_at`,
the pre-upload `btime`, client-asserted — split from `captured_at` so the trust
bounds applied to exactly one of them. **It has never been built**, and the
server-extracted date took the role it was meant to fill
(`docs/plan/normalize-file-dates.md` §4).

Two findings moved the server-extracted half into one column:

1. **No client-asserted writer exists today, and no browser can ever be one.**
   The File API exposes `lastModified` (an mtime) and no `btime` on any
   platform, and `nc:creation_time` is only ever *emitted* — `grep X-OC-CTime
   src/` finds nothing inbound.
2. **The writer that does exist is server-side extraction**, which belongs in
   the column that already holds server-extracted dates. So that column means
   one thing: *the creation date the bytes themselves claim*, whatever the
   format.

⚠ **It is not ruled out.** §4 keeps it reserved for exactly one case: if a
NextCloud client turns out to send `X-OC-CTime` on upload, that is a
**client-asserted filesystem birthtime** — a different value from what the
bytes claim, in a different trust class, and the trust bounds would apply to
it alone. Then a second column is right, and the emitted chain becomes
`COALESCE(client ctime, content metadata date, 0)`.

So the question is empirical: *does any client actually send it?* The probe
is in the tree — `log_unhandled_oc_headers` in `interfaces/nextcloud/mod.rs`,
behind `RUST_LOG=oxicloud::nc_headers=debug` — because the answer cannot be
observed from behaviour. There is no read path for the header, so a client
that sends it and a client that does not both produce
`nc:creation_time = 0`; the value is invisible precisely because nothing
consumes it.

**First evidence, 2026-10-27: the macOS NextCloud desktop client does NOT
send it.** A WebDAV PUT carried `oc-total-length` and `oc-chunk-size` and no
`x-oc-ctime`.

That is stronger than one data point sounds, because **macOS is the best case
for a birthtime-sending client**: APFS exposes `st_birthtime` natively, so
that client has the easiest possible access to the value. Linux has no
portable read (`statx`/`STATX_BTIME` exists but little tooling uses it), so a
Linux client is *less* likely to send it. If the platform where birthtime is
free does not send it, the field is probably absent from the client's upload
path entirely.

Still open rather than closed: the Windows desktop client, mobile, and
third-party clients (rclone, Cyberduck) are unobserved. Until one of them is
seen sending it the column does not exist, and nothing is lost by its absence
— the chain simply has one fewer arm.

That column is `storage.content_metadata.created_at`. It is keyed by content
(`source_hash`), not by file, because the same bytes always claim the same
creation date whoever copied them. `files.content_modified_at` is per-row, but
a copy *preserves* it (see § COPY below), so the two now agree about copies
and differ only in their key: one is content-addressed and shared across every
file with those bytes, the other belongs to a row and moves when that row's
content is overwritten. They are still not the symmetric pair a
`content_created_at` / `content_modified_at` naming would advertise.

`extracted_at` on the same table is the row's own bookkeeping — when extraction
last ran. It is deliberately not called `created_at`, which is what the old
`file_metadata` table called it, and that misnomer is why the real creation
date looked like it had nowhere to live. It becomes load-bearing with a
re-runnable extractor: "when did we last extract this" is a question
`content_rescan` has to answer.

**What fills it** (as of 2026-10-27): EXIF `DateTimeOriginal` for images, the
container creation time for video, and documents — OOXML
`docProps/core.xml` → `dcterms:created`, ODF `meta.xml` →
`meta:creation-date`, and a PDF's `/Info` → `/CreationDate`, read from the
trailer window or, when it sits inside a compressed object stream, through
the object model.

**Still NULL for everything else**, which is most content by count: an
archive, a binary, a plain text file or a source file claims no creation date,
so the COALESCE chains below fall through to `content_modified_at`. That is
the designed answer, not a gap — see § When creation date is unknown.

⚠ **Extraction runs on upload**, so the existing corpus does not have these
dates until a sweep. That needs `content_rescan` with **`rederive=always`**:
an extractor gaining a format does not change the sniffed type, so the
default `changed` mode skips every row it would have fixed.

### What exactly bumps `updated_at`

"Every mutation" is imprecise in both directions, so to be exact.

**It is a strict superset of the content clock.** Every content mutation bumps
*both* columns; every metadata mutation bumps `updated_at` alone. That
asymmetry is the entire point of the split:

| Operation | `updated_at` | `content_modified_at` |
|---|---|---|
| PUT / chunked complete / delta commit / collab flush | ✅ | ✅ |
| rename, move, trash, restore, grant, favourite | ✅ | — |

**But it is not literally every DB write.** Three classes of write touch a row
and leave `updated_at` alone, by design:

- **Trigger-maintained denormalised columns** — `media_sort_date` is
  recomputed by `trg_sync_media_sort_date` and
  `trg_sync_media_sort_date_content` without bumping ctime, which is correct:
  nothing about the file changed, only a cached projection of it.
- **One-off backfills** — `drive_id`, `created_by`, `category_order` and the
  two `content_modified_at` backfills are migrations, deliberately invisible
  to ctime so a schema change does not look like user activity.
- **The `oxicloud migrate` CLI's NFC rename** (`cli/migrate.rs`) renames rows
  with a bare `SET name = $1`. Arguably an oversight rather than a decision,
  but harmless: it runs once, offline.

**A client cannot set ctime** (fixed 2026-10-18). `swap_blob_hash` writes the
two clocks from deliberately different expressions:

```sql
updated_at          = NOW(),                              -- always
content_modified_at = COALESCE(to_timestamp($4), NOW()),  -- $4 = X-OC-Mtime
```

Aligning them is a regression, not a tidy-up. Until this was fixed both read
`COALESCE(to_timestamp($4), NOW())`, so an upload carrying `X-OC-Mtime`
backdated ctime as well — a leftover from before §1, when the header had
nowhere to go *but* `updated_at`. §1 added the column it belongs in and set it
without reverting the old one.

The reason it matters: ctime is the one clock a client cannot influence, and
that is exactly what makes it usable for audit, consistency sweeps and
retention. POSIX draws the same line — `utimensat` sets atime and mtime, never
ctime.

### `content_modified_at` means the same thing on both tables

Files and folders each carry a `content_modified_at`, and the name is shared on
purpose: both answer *"when did this resource's own content last change"*. What
differs is what "content" **is**.

| | content is | moves when |
|---|---|---|
| file | its bytes | the bytes change |
| folder | its entry list | a **direct** child is added, removed, renamed, moved in or out, trashed or restored |

A folder's clock explicitly does **not** move when a child's bytes change, and
does not propagate from anything deeper in the subtree. Those are POSIX and
NTFS directory semantics — what `ls -l` shows — and they are the reason this is
a separate column from `tree_modified_at` rather than a reuse of it.

Two consequences worth stating, because both were learned the hard way:

- **`modified_at` on the wire is now symmetric.** Before, `FileDto.modified_at`
  was a content clock while `FolderDto.modified_at` was the row clock, so a
  mixed listing sorted its two halves on different meanings and renaming a
  folder looked like a content change while renaming a file did not.
- **Every read names `content_modified_at` and never aliases it.** When only
  files had the column, the correct column depended on which table an alias
  happened to bind to — and `f.` means *files* in five repositories and
  *folders* in one. That ambiguity shipped a broken folder-move query. Giving
  both tables the same column name removes the choice; not renaming it in an
  alias means `grep content_modified_at` finds every read site, and that a
  query's producer and its consumers cannot drift apart.

### Why `tree_modified_at` is not that column

`tree_modified_at` is a **full recursive** rollup: it walks `lpath @>` to bump
every ancestor to the root, and its change tuple includes `blob_hash` and
`size`, so a content edit five levels down moves the top-level folder. It is
maintained out-of-band through the `tree_etag_dirty` queue rather than
synchronously.

That is right for its one job — invalidating a DAV collection ETag, where
missing a deep change serves stale data — and wrong for a human-readable
column, because it **saturates**. Every top-level folder would read "just now"
every day, and a date sort would stop discriminating, which is the only reason
to offer one. The effect worsens the more collaborative the instance, and
collaboration is this product's main axis.

So the two coexist: `content_modified_at` is what a person reads,
`tree_modified_at` is what a cache validates.

## Vocabulary — "Added" vs "Created"

Decided 2026-10-19 (shipped in `docs/plan/normalize-file-dates.md` §6) and
reaffirmed 2026-10-25 when the content-keyed column landed. The two words are
**not** interchangeable, and which one a surface uses is fixed:

| Word | Column | Means |
|---|---|---|
| **Added** | `storage.files.created_at` | when this instance received the bytes |
| **Created** | `storage.content_metadata.created_at` | when the bytes say they were made |

So the UI's file list says **"Added date"**, never "Created date" — that label
was changed in §6 precisely to free the word. `?order_by=created_at` sorts by
arrival and is the admin-facing axis; it is *not* the content's claimed date.

This matters more once document extraction lands (§4), not less. Today a
`.docx` has no claimed date, so the distinction looks academic and "Created"
would merely be imprecise. Once `dcterms:created` is read, a 2019 document
uploaded last week genuinely has two different dates that users will compare —
and a surface that labelled arrival "Created" would be flatly wrong rather than
loose. The vocabulary was separated before the data existed so no surface has
to be relabelled after it does.

Other surfaces already label their own axis the same way, which is the
precedent this follows: `/favorites` says "Added", `/recent` says "Opened",
`/trash` says "Deleted".

⚠ **Two columns are spelled `created_at`.** Qualify the table in any query or
DTO mapping where both are in scope. The one on `storage.files` is arrival; the
one on `storage.content_metadata` is the claim.

### And one column has two wire names, on purpose

`storage.content_metadata.created_at` is served under two different field
names, and that is a decision rather than drift (taken 2026-10-27, after
asking whether to unify them):

| surface | what it may return | field |
|---|---|---|
| `GET /api/files/{id}/metadata` | any file — documents included | **`created_at`** |
| `GET /api/photos/resources` | `image/*` or `video/*` only | **`captured_at`** |

The photos listing is hard-filtered to media in SQL on every `PhotoKind`
branch, backed by a partial covering index, so it **cannot** return a
document. On that endpoint "captured" is not a misnomer but the precise
domain word — EXIF calls the value `DateTimeOriginal`, and a photo *is*
captured. The generic endpoint has to answer for `.docx` and PDF, where
"captured" would be a lie, so it says `created_at`.

So each name is correct where it appears, which is the same resolution the
two `created_at` columns above got: write down which is which rather than
force one spelling onto two meanings.

**Renaming `captured_at` was considered and declined.** It would cost a wire
field, the `?order_by=captured_at` enum value, two i18n keys and a migrate-on-
read for the persisted Photos sort preference — §6 already paid that toll once
for a label change — in exchange for replacing a precise word with a vaguer
one on the only surface where the precise word fits.

Two things would reopen it: the photos timeline listing non-media (which needs
a new `PhotoKind` and a new index, so it is a deliberate act and not a drift
risk), or `order_by=captured_at` gaining a sibling axis that makes the
asymmetry confusing.

## Roles — who actually reads them

Only two of the six are **behavioural**. Sorting the rest by who reads them is
what pushes both server-stamped columns almost entirely out of the protocol.

| Role | Columns | Consumer, and consequence of being wrong |
|---|---|---|
| **Behavioural** | `files.content_modified_at`, `folders.tree_modified_at` | Sync clients. Decides whether a file re-downloads and whether a folder is descended into — the only timestamps where being wrong changes what transfers. |
| **Presentational** | `folders.content_modified_at` | The "Modified" column for a folder, and its `order_by=modified_at` sort. Deliberately *not* behavioural: no sync client reads it, because a collection's cache validity rides on `tree_modified_at` instead. |
| **Presentational** | `content_metadata.created_at` | Ordering and display: the Photos timeline, `nc:creation_time`. Wrong values look wrong and cost no bandwidth. |
| **Informational** | `created_at` | Emitted as `nc:upload_time` and `D:creationdate`; nothing acts on it. Immutable, so it stays trustworthy for audit. **`created_at` later than `modified_at` is normal, not a bug** — see below. |
| **Internal** | `updated_at` (with `updated_by`) | Audit queries, consistency sweeps, retention. No surface asks for `ctime` — WebDAV excludes property changes, NextCloud has no equivalent — so it is emitted nowhere. |

### Why `created_at` is often LATER than `modified_at`

This looks wrong and is not. Upload a file today that you authored in June and
the API returns:

```json
"created_at":  "2026-10-21T18:45:02Z",   // we received the bytes today
"modified_at": "2026-06-06T15:37:43Z"    // the content was last changed in June
```

The two values have different **subjects** — when the row was born *on this
server*, versus when the *content* last changed — so the ordering between them
carries no information. POSIX does exactly this: `cp -p` leaves btime=now with
mtime=old, and `ls -l` reports a modify time older than the inode's birth
without anyone treating it as a defect. Since §9, an upload preserves the
browser's `File.lastModified`, so this is now the *common* case rather than an
edge one.

**`created_at` is deliberately not renamed to `uploaded_at`.** That name is
false for most rows carrying the field: folders are never uploaded, and neither
is a copy (`copy_folder_tree` stamps `DEFAULT NOW()`), a `MKCOL`, a
collab-created file, or `/api/files/by-hash` — where zero content bytes cross
the wire. `D:creationdate` (RFC 4918 §15.1) also reads this column, and 21
`created_at` fields across 14 DTOs share the convention. If it is ever renamed,
the name is `added_at`.

In the UI the label for this field is **"Added"**, never "Created" — that is
where the human-readability fix belongs, and `/favorites` already uses it. See
§6 in `docs/plan/normalize-file-dates.md` for the one place this is still
latent: `/files` offers an "Added date" group-by while its date column is
hard-labelled "Modified".

`updated_at` keeps its broad "any row touch" meaning precisely *because* it is
internal. Narrowing its bumps to content changes would silently change the
semantics of every audit and retention query already reading it.

`updated_by` belongs in the same bucket, and the pair is why. `FileDto` and
`FolderDto` do expose `updated_by` — "the principal that bumped `updated_at`" —
so after this change the wire names *who* last touched a row while the nearest
date means something different (content mtime, which a rename does not move). A
client could therefore render "last changed by Alice" beside a timestamp from
before Alice's rename.

That is accepted rather than fixed: both halves are provenance, not product
surface, and `updated_by` is consumed as an authorship signal rather than
paired with a timestamp in any view. Adding a third date to `FileDto` to restore
the pairing would reintroduce exactly the "which date do I show?" ambiguity this
document exists to remove. If an audit view ever needs the pair, it should take
an explicitly-named field — never one called `updated_at`.

## Wire mapping

| Slot | Direction | Source / destination | Notes |
|---|---|---|---|
| `D:getlastmodified` | out | `content_modified_at` | RFC 4918 §15.7 — content changes only, property changes excluded |
| `D:creationdate` | out | `created_at` | RFC 4918 §15.1 — the *resource* on this server |
| `D:getetag` (folder) | out | `tree_modified_at` | `{id[..16]}-{tree_modified_at}` |
| `D:getetag` (file) | out | `blob_hash` + `content_modified_at` | see [§ ETag coupling](#etag-coupling) |
| `X-OC-Mtime` | in | `content_modified_at` | epoch seconds, on `PUT` |
| `nc:creation_time` | out | `content_metadata.created_at`, **or `0`** — no fallback to any file clock | see [§ When creation date is unknown](#when-creation-date-is-unknown) |
| `nc:creation_time` | in | *nothing — no inbound path* | see [§ Open questions](#open-questions) |
| `nc:upload_time` | out | `created_at` | server receipt |

### REST DTO fields and where they come from

The table above covers the DAV and NextCloud slots. The REST DTOs the SPA reads
are a separate surface, and this is their mapping. All are RFC 3339 UTC strings
unless noted — see § Representations.

**`FileDto`**

| Field | Column | Notes |
|---|---|---|
| `created_at` | `files.created_at` | server receipt; immutable |
| `modified_at` | `files.content_modified_at` | the content clock. A rename, move, trash, grant or favourite does **not** move it |
| `etag` | `blob_hash` + `content_modified_at` | derived, not stored — see § ETag coupling |
| *(none)* | `files.updated_at` | **deliberately absent.** ctime is internal; no REST field exposes it |

**`FolderDto`**

| Field | Column | Notes |
|---|---|---|
| `created_at` | `folders.created_at` | |
| `modified_at` | `folders.content_modified_at` | the **entry-list** clock, POSIX directory semantics — not the byte semantics `FileDto.modified_at` has. See § Collections |
| `tree_modified_at` | `folders.tree_modified_at` | the recursive rollup. Exposed because DAV sources a collection's `getlastmodified` and `getetag` from it; the SPA does not render it |
| `etag` | `id` + `tree_modified_at` | derived |
| *(none)* | `folders.updated_at` | absent, as on files |

**Where the two DTOs deliberately differ:** `modified_at` means "the bytes
changed" on a file and "the entry list changed" on a folder. Both are "this
resource's own content changed" for the respective type — that symmetry is the
point — but a listing that interleaves the two is interleaving two different
*kinds* of event, which is worth knowing when reading a date sort.

**Other DTOs carrying dates**

| DTO | Field | Column |
|---|---|---|
| `PhotoResourceItemDto` | `sort_date` | `media_sort_date` (or `created_at` / `content_modified_at` when the caller picks another axis) |
| `PhotoResourceItemDto` | `captured_at` | `content_metadata.created_at`, null when nothing was extracted. The name differs from the generic endpoint's `created_at` **by decision** — this listing cannot return a document, so "captured" is the precise word here. See [§ And one column has two wire names](#and-one-column-has-two-wire-names-on-purpose). |
| `TrashItemDto` | `trashed_at` | when it entered the trash |
| `TrashItemDto` | `expires_at` | when it will be **purged** — a future instant, not a past one. Called `deletion_date` until §7, which renamed it for exactly that reason: it read as a past event while holding a future value. Pairs with `trashed_at` (past) |

`PhotoResourceItemDto`'s `sort_date` and `captured_at` are RFC 3339 strings
like every field above — **normalised 2026-10-19**, having previously been
epoch-second integers.

That inconsistency was not cosmetic; it caused a crash. `sort_date` is the
value of the active sort axis, so a client must group on it, and the integer
form made it look like a pre-pivot leftover beside the RFC-string `created_at`.
The SPA's `photoTimestamp` therefore preferred `created_at`, grouped the
timeline on an axis the server had not sorted by, and `/photos` died with
`each_key_duplicate` the moment §3 let the two diverge. One representation
removes the tell that invited the wrong guess.

### API names are not column names

One rule, because the alternative is a token that means two things:

> **The wire never says `updated_at`.**

`updated_at` is a real column with a real meaning (ctime) that no surface
exposes. If an API value were also spelled `updated_at` but resolved to
`content_modified_at`, the same identifier would mean ctime in SQL and mtime on
the wire. So the wire uses `modified_at`, which exists only above the repository
layer and always has.

| API / sort value | Column |
|---|---|
| `modified_at` | `content_modified_at` |
| `created_at` | `created_at` |
| `captured_at` | `media_sort_date` |
| *(nothing)* | `updated_at` |

The domain entity and DTO field are `modified_at` for the same reason — the
translation happens once, in the repository SQL, and no layer above it knows
`updated_at` exists.

### `D:creationdate` is the resource, not the file

RFC 4918 §15.1 defines `creationdate` as the moment **the resource** came into
existence — this URL, on this server. WebDAV has no concept of the file's life
before it was uploaded, and no property for it. That gap is exactly why
NextCloud introduced `nc:creation_time` in its own namespace, and why
`D:creationdate` stays wired to `created_at`.

The MOVE/COPY semantics then fall out of the row model without special-casing:
a MOVE keeps the same row, so `created_at` persists (the same resource,
relocated), while a COPY inserts a new row with a new `created_at` (a new
resource).

### When creation date is unknown

Most files have neither EXIF nor a client-supplied creation claim. The rule
there is that **storage and presentation differ**:

- **The column stays NULL.** Never write a fallback into
  `content_metadata.created_at`. The distinction between "the bytes claimed
  this" and "we guessed" would be lost permanently, so a future extractor
  widening has nothing to target; and a stored fallback *freezes* at extraction
  time, so if the file is later overwritten and mtime legitimately moves, the
  stored "creation" date silently drifts behind with nothing to correct it.
  Being keyed by content makes this stricter, not looser: a guessed value would
  be shared by every file with those bytes.

- **The sort axis falls back**, because `media_sort_date` is `NOT NULL` and a
  timeline has to put the file somewhere: `COALESCE(content_metadata.created_at,
  files.content_modified_at)`.

- **`nc:creation_time` does NOT fall back.** It emits `0`. This differs from
  the sort axis deliberately, and an earlier draft of this document had them
  matching — which was rejected during implementation
  (`docs/plan/normalize-file-dates.md` §0).

  The reason is drift. `media_sort_date`'s triggers recompute it on every
  content mutation, so for a file with no claimed date it tracks
  `content_modified_at` permanently — a *creation* date that advances every time
  the file is saved, which is the exact lie §0 removed from `nc:upload_time`.
  Both file clocks fail, in opposite directions: `content_modified_at` gets a
  2019 document right on upload and wrong after any later edit, while
  `created_at` is wrong on upload *and* identical to `nc:upload_time`, the bug
  §0 exists to fix.

  `0` is not a placeholder for a missing feature. In NextCloud this property is
  the client's local filesystem birthtime, sent on upload via `X-OC-CTime`, and
  it stays at its `0` default whenever the client's OS or filesystem cannot
  supply one — so `0` is NextCloud's own "unknown", and every NC client already
  handles it. Reporting `0` for a `.txt` is well-formed; guessing a file clock
  would turn "unknown" into a confident wrong answer.

So `nc:creation_time` and `D:getlastmodified` do **not** carry the same instant
for a file with no claimed date: the first says `0`, the second says when the
bytes last changed.

## The browser edge

The File API exposes exactly one timestamp, and it is in the wrong unit for
everything on the other side.

| Browser has | Maps to | Notes |
|---|---|---|
| `File.lastModified` | `content_modified_at` | epoch **milliseconds** — the only timestamp the File API gives |
| — | a creation date | no `btime` is exposed to web content on any platform — which is why **a browser** can never write a client-asserted creation column |
| — | `content_metadata.created_at` | the bytes carry it; the server extracts it |

So a drag-and-drop upload can preserve mtime and nothing else. From a
**browser**, a creation date can only come out of the bytes.

That is a statement about browsers, not about every client: a native sync
client has filesystem access and could supply a real birthtime, which is
exactly the case `source_created_at` stays reserved for — see
[§ There is no `source_created_at`](#there-is-no-source_created_at--and-whether-there-ever-is-depends-on-one-test).

**This is wired** (re-checked 2026-10-25; it was not on 2026-10-18, and the
paragraph that said so stood for a week after it shipped):

- `X-OC-Mtime` on the two NextCloud surfaces
  (`nextcloud/webdav_handler::handle_put` and `uploads_handler::handle_assemble`)
  and on the native `/webdav/` `PUT`, all via `parse_client_mtime`.
- `source_modified_at` on the REST paths — epoch **milliseconds**, validated by
  `validate_client_mtime` and rounded by `millis_to_seconds_rounded`, as a
  multipart field on `POST /api/files/upload` and as a body field on the
  by-hash create and the delta commit. An implausible value is a 400 with a
  `by_hash.source_mtime_rejected` audit line.
- The SPA sends `File.lastModified` on **both** of its paths — small files via
  `files.ts`, large ones via `createFileByHash` in `deltaUpload.ts` (pinned in
  `deltaUpload.test.ts`). Both UI entry points, the file input and drag-and-drop,
  yield real `File` objects, so neither loses it.

Sending it on both paths is the point: the SPA picks its path by size, so
wiring only one would have preserved mtime for small uploads and silently
dropped it for large ones — a size-dependent capability no single-file test
would catch.

**All four paths now carry it**, the chunked `/complete` included
(2026-10-27). Its `source_modified_at` lives on `CompleteUploadRequest` rather
than at session creation, because `/complete` is where the file row is made.

Worth knowing how it was missing: the field, the validation and the repository
write all existed, and `upload_file_streaming_with_perms` — the variant the
chunked path finalises through — passed a hardcoded `None` when delegating. A
capability can be complete end to end and still never arrive, because one
caller passes a literal where its argument belongs. `grep` for the field name
found it everywhere except the one line that mattered.

**Round, don't truncate** on the way in: discarding up to 999 ms reports a file
a second older than the client believes, which is enough to make the next mtime
comparison flap.

## Representations

| Where | Representation | Example |
|---|---|---|
| Postgres columns | `TIMESTAMPTZ` | `2026-10-11 09:14:22+00` |
| **REST wire** | **RFC 3339 string**, nullable | `"2026-10-11T09:14:22Z"` |
| Domain entities `File` / `Folder` | `u64` epoch seconds | `1792055662` |
| Other domain entities | `DateTime<Utc>` | — |
| Browser File API | integer epoch **milliseconds** | `1792055662417` |
| `X-OC-Mtime` | integer epoch **seconds** | `1792055662` |
| `nc:creation_time`, `nc:upload_time` | integer epoch seconds | `1792055662` |
| `D:getlastmodified` | HTTP-date (rfc1123) | `Sat, 11 Oct 2026 09:14:22 GMT` |
| `D:creationdate` | ISO-8601 / RFC 3339 | `2026-10-11T09:14:22Z` |

The REST wire carries **strings, not integers** — `FileDto.created_at` and
`.modified_at` are `DateTime<Utc>` serialising to RFC 3339 by serde's default,
and `resources/gen/openapi.json` declares them `"type": ["string", "null"]`.

This is the deliberate outcome of **PR #804** (`pivot/dto-timestamps-iso`,
merged `fc3f27a5`, 2026-10-12): RFC 3339 everywhere via chrono's default serde,
chosen over "integer everywhere" because it is OpenAPI-standard and because
making timestamps `string` in TypeScript surfaces every silent-arithmetic site.
Inbound request DTOs stay lenient — `deserialize_flex_datetime_option` accepts
integer epoch, RFC 3339, `null` or a missing key — so pre-pivot clients keep
working.

> That PR shipped the convention in code and tests but left **no design doc**,
> so this section is its record. The commits worth reading if the reasoning
> matters: `94edba1c` (ship RFC 3339), `6af90407` (lenient inbound),
> `a4689620` (wire snapshot tests), `77773efe` (e2e smoke across list surfaces),
> `dca28bad` (ETag convergence via `etag_for_listing`), and `95961545` (the
> precision pin, reverted).

**Sub-second precision is load-bearing; do not pin it.** A seconds pin was
attempted and reverted (`95961545`): two grants created within the same
wall-clock second collapsed to identical ISO strings, and `/api/notifications`
cursor pagination could not advance past `?after=<ts>`. Chrono's default
precision is what the cursor flow depends on.

So the REST response is **not** a lossy hop. The lossy hops are `X-OC-Mtime`
(integer seconds) and the `u64` on the `File` / `Folder` entities.

### `File` and `Folder` keep `u64` by design

`DateTime<Utc>` lives **only at the serde boundary**. Domain entities hold epoch
seconds, because `File::compute_etag(hash, modified_at: u64)` embeds the value
verbatim in the ETag string — so an integer-typed entity makes "ETag input is
integer seconds" a type-level guarantee rather than a convention, with no
rounding step for a callsite to get wrong.

The pre-conversion layer is wider than those two structs: it also covers
`virtual_file_etag(size, modified_at: u64)`
(`domain/services/external_mount_id.rs:154`) and the virtual file/folder
descriptors in `application/ports/external_mount_ports.rs:50-68`.

`src/application/dtos/timestamp_helpers.rs` is the single conversion point —
`epoch_to_datetime` at the DTO mappers, `datetime_to_epoch` in reverse,
`epoch_zero` for stub builders. The listing path additionally needs
`datetime_to_etag_seconds` (see § ETag coupling) precisely because it starts
from a `DateTime` and must round to match `EXTRACT(EPOCH FROM x)::bigint`; the
entity path needs no such care.

## Trust bounds

Applies to the two client-asserted columns only — never to the server-stamped
pair:

- Reject a value more than **one hour in the future**.
- Reject anything earlier than **2000-01-01**.
- Rejection returns **400**. Never silently clamp: a wrong client clock should
  be visible, not absorbed.

Unknown stays NULL. The fallback chain lives in the sort expression, never
written into the column — otherwise the trust bounds would be applied to a
value the server fabricated.

## What bumps `content_modified_at`

Content-mutation paths only, taking `X-OC-Mtime` when the client sent it and
`NOW()` otherwise:

- WebDAV `PUT` replacing the blob
- chunked upload completion
- delta commit
- `/api/files/upload` overwrite

**Not** rename, move, trash, grant or favourite. Those bump `updated_at` alone.

**COPY PRESERVES it**, along with `content_modified_by` — `cp -p`, not bare
`cp`. Reversed 2026-11-11 (`docs/plan/recently-modified.md` §1b); this
previously said `NOW()` on the grounds that a copy's content came into
existence at the moment of copying and that preserving needed no plumbing.

Two things changed the answer. The clock gained a principal, and the pair must
agree: `NOW()` beside a preserved `content_modified_by` reads "the bytes last
changed just now, by Alice" while Alice did nothing just now, and `NOW()`
beside the copier claims authorship of bytes the copier never wrote — which is
exactly what `storage.copy_file_satellites` already refuses to do for
`file_attached_blobs.uploaded_by`: *"the person who supplied the bytes did not
change because someone copied the file, and rewriting it to the copier would
forge provenance."* `media_sort_date` is preserved on copy for the same
reason, so a copied photo keeps its place in the timeline.

The plumbing lives in `storage.copy_file_satellites` — the single home both
copy paths already call — so neither `copy_file` nor the 170-line
`copy_folder_tree` has to remember separately. The source is untouched either
way.

A consequence worth knowing: a copy's ETag suffix therefore matches the
source's, since the ETag is derived from the content hash and this clock. Two
identical copies of one file are indistinguishable to a client by ETag, which
is correct — they *are* identical content.

**Trash restore leaves it alone**, which needs no code: restore flips a
soft-delete flag rather than re-inserting a row, so the value survives while
`updated_at` bumps. Content did not change, so mtime must not move.

## Collections

A folder's `D:getlastmodified` is sourced from `tree_modified_at`, not from the
folder row's `updated_at`. For a collection, "content" *is* its children, so
this is both what RFC 4918 §15.7 asks for and consistent with the folder's own
`D:getetag`, which already derives from `tree_modified_at`. A folder rename
bumps `updated_at` and leaves `getlastmodified` alone — correct, because
renaming a directory does not change what it contains.

**Folders also carry their own `content_modified_at`** — POSIX directory
semantics, covering the entry list only. The two folder clocks answer different
questions and have different consumers:

| | question | consumer |
|---|---|---|
| `content_modified_at` | did this folder's **entry list** change? | the "Modified" column, `order_by=modified_at` |
| `tree_modified_at` | did **anything beneath** this change, recursively? | `D:getetag`, `D:getlastmodified` |

An earlier revision of this document asserted that folders needed no content
clock because `tree_modified_at` already was one. That conflated two things:
`tree_modified_at` is a recursive rollup that includes descendants' *byte*
changes, which is correct for cache invalidation and saturating as a displayed
date — every top-level folder reads "just now" every day. See § The four clocks.

**DAV stays on `tree_modified_at`.** `getlastmodified` and `getetag` keep
deriving from the recursive rollup, so a collection's two properties stay
consistent with each other and a sync client cannot miss a deep change. Pointing
`getlastmodified` at the entry-list clock would arguably describe a
`Depth: 1` response more precisely, but clients act on the ETag rather than on
that property, so it would buy conformance tidiness and nothing functional. The
divergence this creates — REST reports the entry clock, DAV the subtree clock —
is deliberate and recorded under § Known divergences.

## Sort axes

`storage.files.media_sort_date` is `NOT NULL`
(`migrations/20260307000000_initial_schema.sql:561`), so the chain must end on a
column that always has one. `content_modified_at` is that terminator — the date
the bytes claim beats content mtime, and there is no third arm:

```sql
media_sort_date = COALESCE(content_metadata.created_at, files.content_modified_at)
```

⚠ **Two different columns are spelled `created_at`.** On `storage.files` it is
server arrival; on `storage.content_metadata` it is the date the bytes claim.
The chain's first arm is the latter. Qualify the table whenever both are in
scope — the table below does not, because each row names only one.

| Query | Resolves to |
|---|---|
| `?order_by=captured_at` | `media_sort_date` — the axis is "capture date, best effort", so the COALESCE is its implementation rather than a misnomer |
| `?order_by=updated_at` | `files.content_modified_at` — the UI's "Last modified" axis means POSIX mtime, which is what users expect |
| `?order_by=created_at` | `files.created_at` — server arrival, the admin-facing axis. **Not** the content's claimed date |

## ETag coupling

`File::compute_etag` is `{blob_hash[..16]}-{modified_at}`
(`src/domain/entities/file.rs:388`). The suffix exists specifically to catch the
`X-OC-Mtime` touch-then-resync case: identical bytes, new mtime, and the ETag
must still change or clients serve stale metadata.

When mtime moves to `content_modified_at`, **the ETag suffix must move with
it**. Leaving it on `updated_at` would make the ETag change on a rename (it
shouldn't) and not change on a pure mtime touch (it must).

**Two entry points, one rule.** Entity-path callers use `compute_etag` with
`u64`; listing-path callers use

```rust
File::etag_for_listing(blob_hash: Option<&str>, modified_at: DateTime<Utc>)  // file.rs:423
```

which rounds through `timestamp_helpers::datetime_to_etag_seconds` so the
`DateTime` path matches `EXTRACT(EPOCH FROM x)::bigint` exactly, and returns an
empty string for folder rows (where `blob_hash` is `None` in the `UNION ALL`).
It exists because the rounding was previously inlined per listing site and
drifted — see the Cyberduck regression captured in
`tests/api/webdav_etag_cross_check.hurl`. **Never inline the dance; always route
through one of these two.**

That helper also settles a question that recurs: a `DateTime<Utc>` field *can*
feed the ETag with identical output, so the epoch-seconds **format** is the
constraint, not the entity's field type.

The folder formula is separate — `Folder::compute_etag(id, tree_modified_at)` —
and unaffected.

## Known divergences

### Resolved

| What | Resolved by |
|---|---|
| `D:getlastmodified` fed from `updated_at`, so it bumped on rename, move, trash, grant and favourite — non-conformant with RFC 4918 §15.7, and clients re-downloaded files whose bytes never moved | plan §2: all file-side reads now resolve `modified_at` from `content_modified_at` |
| `X-OC-Mtime` parsed and validated but dropped on the CREATE path, so a client's mtime survived only when overwriting an existing file — and new-file upload is the common NextCloud-desktop case | plan §1 completion: `save_file_with_blob` now takes the asserted mtime and writes it in the INSERT. Covered by `nc_webdav_client_mtime.hurl`, which is what found it |
| `nc:creation_time` read `files.created_at` — the upload moment, so every file claimed to have been created when it arrived | plan §0: reads `content_metadata.created_at` and emits `0` when the bytes claim nothing. Both file clocks were considered as fallbacks and **both rejected** — see [§ When creation date is unknown](#when-creation-date-is-unknown) |
| `nc:upload_time` read `modified_at`, the content clock, so a file edited years after upload claimed to have been uploaded years after it was | plan §0: reads `files.created_at`, which is immutable and is exactly "when we received the bytes". The two `nc:` slots now answer different questions instead of duplicating one |
| The chunked upload path accepted no client mtime, so non-SPA chunked clients were stamped `NOW()` while the other three preserved it | plan §9 (2026-10-27): `source_modified_at` on `CompleteUploadRequest`. The cause was `upload_file_streaming_with_perms` delegating with a hardcoded `None` — the capability was fully built below it and simply never arrived. Pinned by `chunked_upload_source_mtime.hurl` |
| NC REPORT rendered a folder's `getlastmodified` from the folder row rather than the subtree, so REPORT and PROPFIND disagreed on the same collection — and its `getetag` was the folder's raw UUID, a token that could never invalidate | §2 completion (2026-10-27): both now come from `tree_modified_at`, carried through `SearchFolderResultDto`. No wider query was needed — `enrich_folder` already held a whole `FolderDto`. Pinned by `nc_report_folder_tree_clock.hurl`, which asserts the two METHODS agree rather than asserting an instant |

### Deliberate

| What | Why |
|---|---|
| REST reports a folder's entry-list clock (`folders.content_modified_at`) while DAV reports its subtree clock (`tree_modified_at`) | The two have different consumers — a person reading a "Modified" column, versus a sync client deciding whether to descend. See § Collections |
| A malformed (non-integer) `X-OC-Mtime` is ignored with a `WARN`, while an implausible-but-parseable one is a 400 | Decided 2026-10-18. A parseable-but-wrong value is the client asserting something specific and wrong, and clamping it would bake a bad timestamp into stored data. An unparseable one carries no information, so on a compatibility surface the lenient reading wins — refusing the request over a header we can disregard would break clients that otherwise work. The `WARN` (`<surface>.mtime_ignored`) keeps the broken client visible |

### Open

| What | Where | Should be |
|---|---|---|
| A document's creation date is never extracted, so `content_metadata.created_at` is NULL for everything that is not an image or a video and `nc:creation_time` emits `0` | `MediaMetadataService::handles` gates on `image/*` \| `video/*` | read OOXML `docProps/core.xml`, PDF `/CreationDate`, ODF `meta.xml` — plan §4 |

## Rejected alternatives

- **`created_at` = client `lastModified`.** Turns an audit-relevant, immutable
  column into client-controllable data.
- **`updated_at` = client `lastModified` on upload.** The source mtime is lost
  the first time anything else touches the row; the axis loses its meaning
  immediately.
- **Two columns, `content_modified_at` + `source_modified_at`.** One column
  covers both the initial upload and later overwrites: a re-upload with a newer
  local mtime updates `content_modified_at` from the new `X-OC-Mtime`, which is
  the correct answer.
- **A claimed creation date into `D:creationdate`** so generic DAV clients
  (Finder, a mapped drive, Cyberduck) show the real date. It goes non-monotonic
  against the server's own history and contradicts `nc:upload_time`. Nothing
  behaviourally depends on `creationdate`, so the upside is cosmetic while the
  downside is a lost guarantee. Revisitable as an explicit opt-in if the
  generic-client case ever becomes a real complaint. (The original objection
  also said it would make a standard live property *client-asserted and
  therefore forgeable*. That half no longer holds — the value is extracted from
  the bytes — but the monotonicity argument stands on its own.)
- **A second column named `origin_at` or `source_created_at`.** Moot: there is
  one creation column and it lives on the content-keyed table. `origin` was
  additionally a bad name — it already denotes provenance here (sessions carry
  `"origin":"opaque"`) and reads as *backend/upstream* in a storage product.

## Scope — files only

This model governs `storage.files`. Two neighbours deliberately keep their own
semantics:

- **Folders** carry a `content_modified_at` of their own, but with POSIX
  directory semantics rather than this document's byte semantics: it tracks the
  entry list, not content, and nothing client-asserted ever writes it — so the
  trust bounds, `X-OC-Mtime` and the rounding rules below do not apply to it.
  Their subtree clock remains `tree_modified_at`, which feeds both `D:getetag`
  and `D:getlastmodified`. See § Collections.
- **CalDAV and CardDAV** feed `getlastmodified` from the calendar or contact
  row's own `updated_at` (`caldav_adapter.rs:201`), and that is correct: an
  event or a contact has no separate blob, so its row change *is* its content
  change. The ctime/mtime split this document draws does not apply there.

## Open questions

**Does any client send creation time? — ANSWERED (no), and it settled the
design.** `nc:creation_time` is only ever emitted; no read path exists anywhere
in the tree. Since no browser can supply a `btime` either, the client-asserted
creation column had no possible writer, so it was never built and the single
server-extracted column took its place. The test this question asked for — one
`tracing::debug!` on the NC upload path logging unrecognised PROPPATCH
properties and unhandled `X-OC-*` headers, left running for a week — would now
only tell us whether to *reopen* the question, not whether to proceed.

This does not block `content_modified_at`, which has both a confirmed writer
(`X-OC-Mtime`, already parsed) and a confirmed reader (`D:getlastmodified`,
which drives actual sync behaviour). The two can ship separately.

**NextCloud's own semantics for the two `nc:` properties are unverified.** The
claim that `nc:creation_time` carries the original creation date and
`nc:upload_time` the server receipt comes from familiarity with the protocol,
not from reading NextCloud's source, and their property set has shifted across
releases. Everything stated about *this* codebase is read from the current tree,
but the re-sourcing of those two slots rests on that assumption — so confirm it
against the NextCloud version being targeted before changing them, or the fix
could make them less correct rather than more.
