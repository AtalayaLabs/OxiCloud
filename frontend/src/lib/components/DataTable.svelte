<script lang="ts" generics="Row">
	/**
	 * The table chrome every section table shares: the scroll wrapper, the
	 * header row, and the card-mode plumbing that turns a table into stacked
	 * cards at phone width.
	 *
	 * **Why a component and not just shared CSS.** Card mode needs two
	 * attributes on every cell — `data-area` to place it in the grid and
	 * `data-label` to caption it once the header is gone — and hand-writing
	 * them is a quiet failure: a cell with the wrong area lands in flow and
	 * looks like a styling accident, a cell with none is unlabelled. The
	 * sessions table shipped exactly that bug twice (positional `nth-child`
	 * rules, then a conditional column shifting every index). Here a column
	 * declares its area once and the component writes both attributes, so
	 * getting it wrong requires lying in the column list.
	 *
	 * **Columns carry their cell.** Each column holds a snippet taking the
	 * row, so the caller writes `{#snippet labelCell(row)}…{/snippet}` and
	 * never writes a `<td>`. The alternative — one snippet for the whole row
	 * — leaves the caller writing cells and their attributes again, which is
	 * the thing being removed.
	 *
	 * **Row-level styling must be global.** This component renders the `<tr>`
	 * and the `<td>`, so a rule scoped to the component that supplied the
	 * CELLS cannot reach them — `rowClass` lands a class on a row this file
	 * owns. Put such rules in `section.css` under the variant, as the
	 * sessions table's current-row accent is.
	 *
	 * `grid-area` is set inline from the column rather than restated as a
	 * `td[data-area='x'] { grid-area: x }` rule per column per variant. It is
	 * inert outside card mode (the `<tr>` is only a grid there), so one
	 * `grid-template-areas` per variant is all the CSS a new table needs.
	 */
	import type { Column } from './dataTable';

	interface Props {
		/**
		 * Suffix for `section-table--{variant}`, which is where a table's
		 * column widths and its card-mode `grid-template-areas` live.
		 */
		variant: string;
		columns: Column<Row>[];
		rows: Row[];
		/** Stable key for the `{#each}` — never the index. */
		rowKey: (row: Row) => string;
		/** `data-testid` for each `<tr>`, if the caller's tests select rows. */
		rowTestId?: (row: Row) => string | undefined;
		/** Extra classes per row — `muted` for an inactive one, say. */
		rowClass?: (row: Row) => string | undefined;
		/** `data-testid` on the `<table>` itself. */
		testId?: string;
	}

	let { variant, columns, rows, rowKey, rowTestId, rowClass, testId }: Props = $props();
</script>

<div class="section-table section-table--cards section-table--{variant}">
	<table data-testid={testId}>
		<thead>
			<tr>
				{#each columns as column (column.area)}
					<th class={column.headClass}>{column.label}</th>
				{/each}
			</tr>
		</thead>
		<tbody>
			{#each rows as row (rowKey(row))}
				<tr data-testid={rowTestId?.(row)} class={rowClass?.(row)}>
					{#each columns as column (column.area)}
						<td
							data-area={column.area}
							data-label={column.unlabelled ? undefined : column.label}
							data-testid={column.cellTestId?.(row)}
							class={column.cellClass}
							style:grid-area={column.area}
						>
							{@render column.cell(row)}
						</td>
					{/each}
				</tr>
			{/each}
		</tbody>
	</table>
</div>
