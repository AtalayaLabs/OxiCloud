import type { Snippet } from 'svelte';

/**
 * One column of a {@link DataTable}.
 *
 * Lives here rather than in `DataTable.svelte` because a type cannot be
 * exported from a component's instance script — callers need to import it to
 * annotate their column list.
 *
 * A column owns its cell. That is what lets `DataTable` write `data-area`
 * and `data-label` on every `<td>` itself: card mode needs both on every
 * cell, and hand-writing them is a silent failure — a wrong area lands the
 * cell in flow and looks like a styling accident, a missing one leaves it
 * uncaptioned once the header is gone. The sessions table shipped that bug
 * twice before this existed.
 */
export interface Column<Row> {
	/**
	 * The cell's `data-area`, and its `grid-area` in card mode. Unique within
	 * a table, and the name used in that variant's `grid-template-areas`.
	 */
	area: string;
	/** Header text, and the cell's caption in card mode. */
	label: string;
	/** Renders this column's contents for one row. */
	cell: Snippet<[Row]>;
	/**
	 * Extra classes on the `<td>` — `col-center`, `section-cell--top`, …
	 *
	 * **Must be a GLOBAL class.** The `<td>` is rendered by `DataTable`, so a
	 * class defined in the caller's scoped `<style>` never matches it and
	 * svelte-check reports it as an unused selector. Put the rule in
	 * `styles/ported/section.css`, keyed on the variant.
	 */
	cellClass?: string;
	/** Extra classes on the `<th>`. */
	headClass?: string;
	/**
	 * Omit the card-mode caption. For a column whose content needs no label
	 * (an avatar, a row's action buttons) — and for those, `label` is still
	 * required, because it is the header text.
	 */
	unlabelled?: boolean;
	/**
	 * `data-testid` for this cell, per row. A column concern because the
	 * alternative is hanging the attribute on whatever element happens to be
	 * inside, which moves a test's selector for a reason unrelated to the
	 * test.
	 */
	cellTestId?: (row: Row) => string | undefined;
}
