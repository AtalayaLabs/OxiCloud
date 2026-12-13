import { it, expect } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import { createRawSnippet } from 'svelte';
import DataTable from './DataTable.svelte';
import type { Column } from './dataTable';

interface Row {
	id: string;
	name: string;
}

/** A cell snippet that just prints a field. */
const text = (get: (row: Row) => string) =>
	createRawSnippet<[Row]>((row) => ({
		render: () => `<span>${get(row())}</span>`
	}));

const columns: Column<Row>[] = [
	{ area: 'name', label: 'Name', cell: text((r) => r.name) },
	{
		area: 'extra',
		label: 'Extra',
		cell: text((r) => r.id),
		cellClass: 'col-center',
		cellTestId: (r) => `cell-${r.id}`
	},
	{ area: 'actions', label: '', cell: text(() => 'x'), unlabelled: true }
];

const rows: Row[] = [
	{ id: 'a', name: 'Alpha' },
	{ id: 'b', name: 'Beta' }
];

/**
 * `render` cannot be handed `DataTable`'s `Row` type parameter — a generic
 * component's parameter has no syntax at a call site — so TypeScript infers
 * `unknown` and rejects the props. Widened here, at the boundary only: the
 * column list above stays fully typed as `Column<Row>`, which is where a
 * mistake would actually be.
 */
const renderTable = (props: Record<string, unknown>) => render(DataTable, props as never);

// The whole reason this component exists: card mode needs `data-area` and
// `data-label` on EVERY cell, and hand-writing them failed twice in the
// sessions table — once with positional `nth-child` rules, once when a
// conditional column shifted every index. A column declares its area and the
// component writes both attributes, so a wrong one requires lying in the
// column list.
it('writes the card-mode attributes on every cell', () => {
	renderTable({ variant: 'test', columns, rows, rowKey: (r: Row) => r.id });

	const cells = [...document.querySelectorAll('tbody tr:first-child td')];
	expect(cells.map((c) => c.getAttribute('data-area'))).toEqual(['name', 'extra', 'actions']);
	expect(cells.map((c) => c.getAttribute('data-label'))).toEqual(['Name', 'Extra', null]);
});

// `grid-area` is set inline rather than restated as a rule per column per
// variant, so a new variant needs only its `grid-template-areas`. Inert
// outside card mode, where the row is not a grid.
it('sets grid-area inline from the column', () => {
	renderTable({ variant: 'test', columns, rows, rowKey: (r: Row) => r.id });

	const first = document.querySelector('tbody tr:first-child td') as HTMLElement;
	expect(first.style.gridArea).toBe('name');
});

it('carries the variant class, so the table picks up its own layout', () => {
	renderTable({ variant: 'credentials', columns, rows, rowKey: (r: Row) => r.id });

	const wrap = document.querySelector('.section-table');
	expect(wrap?.classList.contains('section-table--credentials')).toBe(true);
	// …and the shared card-mode class, which is what makes the variant's
	// grid-template-areas apply at all.
	expect(wrap?.classList.contains('section-table--cards')).toBe(true);
});

it('renders a header per column, and an empty one where a column has no label', () => {
	renderTable({ variant: 'test', columns, rows, rowKey: (r: Row) => r.id });

	const heads = screen.getAllByRole('columnheader').map((h) => h.textContent?.trim());
	expect(heads).toEqual(['Name', 'Extra', '']);
});

it('keys rows by the caller function and passes through row and cell testids', () => {
	renderTable({
		variant: 'test',
		columns,
		rows,
		rowKey: (r: Row) => r.id,
		rowTestId: (r: Row) => `row-${r.id}`,
		rowClass: (r: Row) => (r.id === 'b' ? 'muted' : undefined)
	});

	expect(screen.getByTestId('row-a')).toBeTruthy();
	expect(screen.getByTestId('cell-b')).toBeTruthy();
	expect(screen.getByTestId('row-b').classList.contains('muted')).toBe(true);
});

// A column list can be built conditionally — the sessions table splices its
// user column in only for the admin listing. Placement is by area, so
// dropping a column shifts nothing.
it('omits a column without disturbing the others', () => {
	renderTable({ variant: 'test', columns: columns.slice(1), rows, rowKey: (r: Row) => r.id });

	const cells = [...document.querySelectorAll('tbody tr:first-child td')];
	expect(cells.map((c) => c.getAttribute('data-area'))).toEqual(['extra', 'actions']);
	expect((cells[0] as HTMLElement).style.gridArea).toBe('extra');
});

it('renders no rows, and no error, for an empty list', () => {
	renderTable({ variant: 'test', columns, rows: [] as Row[], rowKey: (r: Row) => r.id });

	expect(document.querySelectorAll('tbody tr')).toHaveLength(0);
	// The header stays: a caller renders its own empty state beside the table,
	// as both current callers do.
	expect(screen.getAllByRole('columnheader')).toHaveLength(3);
});
