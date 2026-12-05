# UI conventions

The rules a surface has to follow to look like the rest of OxiCloud.

**Why this file exists:** [components.md](/architecture/components) answers
*what already exists* so nobody writes a second one. This answers *how a
surface behaves* — the decisions that are invisible until two screens
disagree about them. Both of the norms below were already true in one place
and false in another, which is how they got written down.

For *what a surface does when there is less room than it wants* — the three
widths every component reflows at, and the merge → drop → stack order — see
[Responsive Design](/architecture/responsive). The stacked-cell grammar
below is the first of those three steps, which is why it is lossless.

A norm here is not advice. It is the expected behaviour of every surface, and
a surface that breaks one is a defect rather than a variation. Where a norm is
mechanically enforceable, the enforcement is named; where it is a convention,
the place to copy from is named instead.

## Action buttons sit at the trailing edge

**Every commit row in a card — save, apply, update, connect, add — is aligned
to the trailing edge.** In a left-to-right locale that is the right; in Arabic
and Farsi it is the left.

The eye runs down the fields and finds the action where it expects one, while
the card's prose stays anchored at the leading edge. A left-aligned submit
under a column of inputs reads as another field.

Use the shared class rather than a local rule:

```svelte
<div class="section-card__actions">
	<button type="submit">{t('profile.save_profile', 'Save changes')}</button>
</div>
```

`.section-card__actions` lives in `frontend/src/lib/styles/ported/section.css`
and is `display: flex` with `justify-content: flex-end`. **`flex-end`, never
`right`:** it follows the writing direction, so the RTL locales are handled by
the same rule rather than a second one. It also carries the gap and the wrap,
so a pair of buttons (confirm + cancel) needs no extra styling.

This is also why the class is in the shared sheet and not in a page: the rule
existed as a local one-off in the app-password list for months while every
other profile form was left-aligned. A norm kept in one component's `<style>`
is a norm the next component does not inherit.

Two things the norm does NOT cover:

- **Row actions** inside a table cell (revoke, delete, toggle) belong with
  their row, not at the card's edge.
- **An affordance attached to a thing** — the pencil on an avatar — belongs on
  the thing. It is not a commit row.

## A dialog's errors stay in the dialog

**A failure raised by a modal is rendered inside that modal. The modal stays
open, and no toast is fired.**

A toast fires *behind* the modal backdrop, where it can be missed completely,
and closing the dialog to report the failure throws away everything the user
typed. Either way the user is left looking at a surface that did not do what
they asked and does not say why.

The shape to copy is `frontend/src/routes/profile/app-passwords/+page.svelte`:

```ts
/**
 * Failure text for the OPEN dialog.
 *
 * Not a toast: a dialog's errors belong inside it. A toast fires behind a
 * modal backdrop, can be missed entirely, and leaves the user staring at a
 * dialog that simply did not do anything.
 */
let dialogError = $state<string | null>(null);
```

rendered as the dialog's first child, with `role="alert"` so a screen reader
announces it:

```svelte
{#if dialogError}
	<p class="app-pw-dialog__error" role="alert" data-testid="profile-app-pw-dialog-error">
		{dialogError}
	</p>
{/if}
```

Clear it when the dialog opens and when a retry starts, so a stale failure
never greets the next attempt.

**Pinned**, because it is the kind of rule a refactor quietly inverts:
`routes/profile/app-passwords/page.test.ts` → *"reports a dialog error inside
the dialog, not as a toast"*. A regression that moved the message to
`ui.notify` would turn that test red.

Toasts remain correct for a result the user is *not* waiting in front of — a
background job finishing, a row saved from a list — and for a success that
needs no acknowledgement.

### Stacked fact cells answer when, where, what — in that order

**A table cell that stacks several facts about one moment orders them
WHEN, then WHERE, then WHAT**, with the secondary lines as
`.section-cell__sub`. Time columns additionally carry
`.section-cell--top`, both from `lib/styles/ported/section.css`.

```svelte
<td class="section-cell--top" data-label={t('admin.sessions.col_created', 'Created')}>
	<span>{shortDateTime.format(new Date(s.created_at))}</span>
	<small class="section-cell__sub section-mono">{s.created_ip}</small>
	<small class="section-cell__sub" title={s.user_agent}>{shortUserAgent(s.user_agent)}</small>
</td>
```

**The order is load-bearing, not taste.** Top-aligning the time columns
registers line against line — when above when, where above where — so two
addresses in adjacent cells land on one row and can be compared at a
glance. That is the whole point in the sessions table, where
created-from versus last-used-from is a credential-theft signal. Swap the
address with the device and the comparison stops lining up.

Only the time cells are top-aligned. A one-line value floated to the top of
a three-line row reads as misaligned rather than as a column.

**Put a fact in the cell for the moment it was OBSERVED, not the cell where
it reads nicely.** A session's `user_agent` is stamped once at creation —
`last_seen_tracker` re-observes only `last_seen_at` and `last_seen_ip` — so
it belongs under Created, and a Last Used cell showing it would assert a
freshness the column does not have. An app password's `last_used_ua` IS
re-sampled per use, so there it belongs under Last Used. Same grammar,
different cell, for a reason that is about the data rather than the layout.

**Both tables render through `DataTable`** (`lib/components/DataTable.svelte`),
which owns the chrome and writes each cell's `data-area` / `data-label` from
its column. A new table needs a `grid-template-areas` block in `section.css`
under `section-table--<variant>` and nothing else — the component sets
`grid-area` inline per cell. Two constraints come with that: a `cellClass`,
and any row-level rule, must be GLOBAL, because the `<td>` and `<tr>` belong
to the component rather than to the caller's scoped `<style>`. svelte-check
reports the mistake as an unused selector, which is how both were found.

Pinned on both surfaces, because the tidy-up that breaks it looks like
making the two consistent: `SessionsTable.test.ts` asserts the agent is
absent from Last Used and that the address is the second line;
`app-passwords/page.test.ts` asserts the order in its own cell.

**Known divergence:** the sessions tables render relative time with
`coarseTimeAgo` ("5 min ago", four buckets then a date — it keeps a column
narrow) and the app-password list with `lastSeenAgo`
(`Intl.RelativeTimeFormat`, "5 minutes ago"). The grammar is shared; the
wording is not. Worth unifying, but it changes one surface's copy either
way, so it is a decision rather than a cleanup.

### Every section table goes through `DataTable`

**A table that lists rows under a section header is rendered by
`lib/components/DataTable.svelte`. Do not hand-write `<table>` in a page.**

A new one needs three things and no CSS beyond the third:

1. a snippet per column — `{#snippet createdCell(row)}…{/snippet}`;
2. a `columns` array naming each column's `area`, `label` and `cell`, built
   in the MARKUP (snippets live in the template's scope, not the script's);
3. a `grid-template-areas` block in `styles/ported/section.css` under
   `.section-table--<variant>`, which is how the table stacks into cards at
   phone width.

**Why this is a rule and not a preference.** Card mode needs `data-area` and
`data-label` on every cell, and hand-writing them fails silently: a wrong
area lands the cell in flow and reads as a styling accident; a missing one
leaves the cell uncaptioned once the header is gone. The sessions table
shipped that bug twice — first with positional `nth-child` rules, then when
a conditional column shifted every index — and the app-password list simply
had no card mode at all, overflowing sideways on a phone, because its
wrapper carried `section-table--cards` with no variant to name the areas.
The class alone does nothing. A column list cannot make either mistake.

Two constraints come with it, both reported by svelte-check as unused
selectors when you get them wrong:

- a `cellClass` must be a GLOBAL class — the `<td>` is rendered by
  `DataTable`, so a rule in the caller's scoped `<style>` never matches it;
- the same for any row-level rule, since `rowClass` lands on a `<tr>` the
  component owns. Both belong in `section.css` under the variant.

**Through it today:** the sessions table (`SessionsTable`, shared by the
admin panel and My Profile), the app-password list, and admin's users,
external mounts and drives.

**Not yet, and that is debt rather than precedent** — do not copy from
these:

| | |
|---|---|
| admin jobs (`AdminJobsPanel.svelte`) | a plain section table; same state mounts was in, with no card mode |
| admin plugins (`admin/[[tab]]`) | likewise |

**Genuinely different shapes**, where the rule does not apply and judgement
does:

| | why |
|---|---|
| `jobs-panel__inner-table`, and the table nested inside it | detail tables inside an expanded row, not a section's row list — stacking them into cards says nothing |
| `dp__table` (`AdminDrivePoliciesPanel`) | a capability matrix (areas × access), not a list of rows |
| `logs-table` (`admin/[[tab]]`) | a log viewer: dense, monospaced, scrolled rather than stacked |
| `ResourceList` | the files/photos surface, with its own selection, sorting and drag machinery; not a `<table>` at all |

If a new table is one of those shapes, say so in a comment where you write
it. A hand-written `<table>` with no such note reads as someone who did not
know the rule.

## Adding a norm

Add one when two surfaces disagree and you have to pick, or when a reviewer
asks "why is this one different?" and the answer is "nobody said". State the
rule in the imperative, say what breaks without it, name the class, component
or module to copy from, and name the test if one pins it. A norm with no
rationale gets "improved" away by the next person who finds it inconvenient.

Keep it here rather than in `AGENTS.md`: that file tells an agent how to work
in this repo, while this one describes the product. Cross-link instead of
copying — a rule in two files drifts, and the copy a reader finds first is as
likely to be the stale one.
