# Responsive design

How a surface behaves when there is less room than it wants.

**Why this file exists:** the frontend had five distinct breakpoints written
six ways, including the same width spelled twice:

| spelling | uses |
|---|---|
| `768px` | 10 |
| `48rem` | 6 — *the same width as the line above* |
| `640px` | 5 |
| `600px` | 2 |
| `900px` | 1 |
| `32rem` | 1 |

Each was a local decision by whoever wrote that surface, so two tables
beside each other reflowed at different widths for no reason a user could
perceive. Three named sizes, and one rule about what to do at each, replaces
that.

## Three sizes, in rem, industry-standard

| name | width | px at 16px root | equals |
|---|---|---|---|
| **wide** | `64rem` | 1024 | Tailwind `lg` |
| **mid** | `48rem` | 768 | Tailwind `md` — already this repo's most-used breakpoint (16×) |
| **narrow** | `40rem` | 640 | Tailwind `sm` — already used 5× |

Taken from Tailwind's scale because it is the de-facto standard and because
two of the three are already what this codebase uses most. The outliers
(`900px`, `600px`, `460px`, `32rem`) are migration debt, not alternatives.

**`rem`, never `px`.** A reader at a 20px root font needs the reflow at the
right *content* width, not 25% later. In a container query `rem` resolves
against the root font size, which is what we want.

**The values are written literally, and that is unavoidable.** CSS custom
properties are not valid inside a media or container query condition —
`@container (width <= var(--bp-mid))` does not work, in any browser. So
there is no token to import, and the only thing that keeps the three honest
is the test described under *Enforcement*.

Use the range syntax, matching the media queries already in the repo:

```css
@container (width <= 48rem) { … }    /* yes */
@container (max-width: 48rem) { … }  /* legacy; music.css still has these */
```

## Container, not viewport

**A component reflows on ITS OWN width, not the window's.** The same
`DataTable` renders in the admin content area, inside a profile section, and
potentially in a narrow panel; the viewport says nothing about which. A
media query there drops a column that had room, or keeps one that did not.

```css
.section-table {
    container-type: inline-size;
}

@container (width <= 48rem) { … }
```

`music.css` already does this (`container-type: inline-size` with two
`@container` blocks), so the pattern has precedent here, not just in theory.

**The one cost:** `container-type: inline-size` establishes containment, so
that element can no longer be sized by its own children's width — it takes
its width from its parent. For a block that already fills its parent
(`.section-table`) that changes nothing. For a surface designed to hug its
content, it silently collapses, and the container has to move to a wrapper.

`@media` is still correct for things that genuinely belong to the window:
the mobile nav bar appearing, the sidebar becoming an overlay, print styles.
The test is whether the decision depends on the device or on the space this
component happens to have.

## What to do at each size: merge, then drop, then stack

Three tools, in this order. **The order is the rule** — each step loses more
than the one before it, so a surface reaches for the cheapest that works.

1. **Merge — lossless, so try it first.** Several facts about one moment
   become one stacked cell. The sessions table went from nine columns to
   seven this way: a separate IP column and User-agent column became lines
   inside `Created` and `Last Used`, and nothing was lost. See
   [UI Conventions](/architecture/ui-conventions) § Stacked fact cells.
2. **Drop by priority — lossy, so keep the band narrow.** A column declares
   how droppable it is; the lowest-priority one goes first. Below.
3. **Stack into cards — nothing hidden.** Each row becomes a card, every
   cell labelled by its column. This is the end state and it is strictly
   better than a two-column stub, which is why dropping never continues all
   the way down. `DataTable` already does this through
   `section-table--cards` and a per-variant `grid-template-areas`.

A surface that hides something at the narrowest size, rather than stacking
it, is wrong by this rule unless it says why in a comment.

## Column priority

**Status: designed, not implemented.** `Column` has no `priority` field yet;
this section is the contract to build against.

```ts
{ area: 'expires', label: …, cell: …, priority: 2 }
```

- **`priority: 0` means required.** The identity column (the first one — who
  or what the row is) and the actions column are always required: a row you
  cannot identify, or cannot act on, is not a smaller table but a broken
  one.
- **Higher numbers go first.** At **wide** every column shows; at **mid**
  the highest priority is dropped; at **narrow** the next. Then card mode
  restores everything.
- **Priorities are unique within a table**, so the drop order is defined
  rather than dependent on array order. `DataTable` should assert this —
  a duplicate is a mistake, not a tie to be broken silently.
- **Dropping removes the `<th>` with the `<td>`.** A header with no cells
  breaks the column count for assistive technology. Hide with
  `display: none`, never a visually-hidden class: a column announced to a
  screen reader but invisible on screen is worse than either.

Pick priorities by asking what the column is *for*. A timestamp a user
glances at is droppable; a status they are scanning for is not.

## Per-surface mechanisms

One mechanism per surface kind, so the next one does not invent a third.

| surface | at less width |
|---|---|
| **Table** | merge → drop by priority → cards (above) |
| **Toolbar / row actions** | the primary action stays; secondary collapse into an overflow menu. `ActionMenu` ("⋮") is the button analogue of column priority |
| **Navigation** | collapses to icons, label as `title` — the sidebar already does this |
| **Form** | one column, never two cramped ones. Labels above fields, not beside |
| **Dialog** | full-width at narrow, with the action row at the bottom edge |

## Rules that apply everywhere

- **Reflow on size only.** Never on hover, focus or open state: layout that
  moves under the pointer is the classic cause of a mis-click, and this
  project already treats mis-click safety as a design constraint (see
  `one affordance per input kind`).
- **The primary action is never the thing that disappears.** If something
  must go, it is the third button, not the first.
- **Nothing becomes unreachable.** Dropped data reappears in card mode;
  collapsed actions reappear in the overflow menu. "Not visible here" is
  fine; "not available at this width" is a bug.
- **Test at the three sizes**, not at whatever the laptop happens to be.
  A Playwright viewport or a container width in a component test, asserting
  which columns survive — not a screenshot anyone has to look at.

## Enforcement

Because the widths cannot be tokens, a test is the only thing that keeps
them from drifting back. `frontend/src/lib/components/tableRule.test.ts` is
the model: it scans sources, fails on anything outside an allowlist, and
names the rule in its failure message.

The responsive equivalent — **not yet written** — fails on any `@media` or
`@container` condition whose width is not `40rem`, `48rem` or `64rem`, with
an allowlist for the genuine exceptions (print, the mobile nav's own
threshold) and for the migration debt listed at the top of this file. Until
it exists, this document is advice rather than a rule, and should say so.

## Debt

- `900px`, `600px`, `460px`, `32rem` and the `px` spellings of `640`/`768`
  all predate this file.
- `music.css` uses the legacy `(max-width: …)` form rather than the range
  syntax.
- `Column.priority` does not exist, so tables currently go straight from
  the full set to cards with no middle band.
