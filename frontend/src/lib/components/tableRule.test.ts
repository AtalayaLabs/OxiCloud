import { it, expect } from 'vitest';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';

/**
 * Guards the rule in `docs/architecture/ui-conventions.md` § Every section
 * table goes through `DataTable`: a table that lists rows is rendered by
 * `DataTable`, never hand-written in a page.
 *
 * A doc alone does not hold a rule like this — the next person writes
 * `<table>` because it is the obvious thing and nobody tells them. This
 * test tells them, and points at the norm.
 *
 * The allowlist is the honest part. Each entry is either DEBT (a plain
 * section table that predates the component and should move) or a genuinely
 * different shape where the rule does not apply. Adding a new `<table>`
 * fails this test; the fix is normally to use `DataTable`, and occasionally
 * to add an entry here WITH a reason.
 */
// From the working directory, not `import.meta.url`: under the component
// test environment that URL is not a `file:` one, so `fileURLToPath` throws.
// Vitest runs with `frontend/` as cwd.
const SRC = join(process.cwd(), 'src') + '/';

/** Files allowed to contain a hand-written `<table>`, and why. */
const ALLOWED: Record<string, { tables: number; why: string }> = {
	'lib/components/DataTable.svelte': {
		tables: 1,
		why: 'the component itself — this is the one table markup in the app'
	},
	'lib/components/AdminJobsPanel.svelte': {
		tables: 3,
		why:
			'DEBT for the outer jobs table (a plain section table, no card mode). ' +
			'The two nested ones are detail tables inside an expanded row, where ' +
			'stacking into cards says nothing.'
	},
	'lib/components/AdminDrivePoliciesPanel.svelte': {
		tables: 1,
		why: 'a capability matrix (areas × access), not a list of rows'
	},
	'routes/admin/[[tab]]/+page.svelte': {
		tables: 2,
		why:
			'DEBT for the plugins table (a plain section table). The log viewer is ' +
			'dense and scrolled rather than stacked, so the rule does not apply.'
	}
};

/**
 * Count real `<table>` markup, ignoring mentions in comments — a doc comment
 * explaining the rule says `<table>` and must not trip it. Strips HTML, block
 * and line comments first.
 */
function countTables(source: string): number {
	const stripped = source
		.replace(/<!--[\s\S]*?-->/g, '')
		.replace(/\/\*[\s\S]*?\*\//g, '')
		.replace(/(^|[^:])\/\/.*$/gm, '$1');
	return (stripped.match(/<table[\s>]/g) ?? []).length;
}

function svelteFiles(dir: string, out: string[] = []): string[] {
	for (const entry of readdirSync(dir)) {
		const full = join(dir, entry);
		if (statSync(full).isDirectory()) svelteFiles(full, out);
		else if (entry.endsWith('.svelte')) out.push(full);
	}
	return out;
}

it('has no hand-written table outside the allowlist', () => {
	const offenders: string[] = [];
	for (const file of svelteFiles(SRC)) {
		const rel = file.slice(SRC.length).replace(/\\/g, '/');
		const count = countTables(readFileSync(file, 'utf8'));
		if (count === 0) continue;
		const allowed = ALLOWED[rel];
		if (!allowed) {
			offenders.push(
				`${rel} has ${count} hand-written <table>. Render it with DataTable — ` +
					'see docs/architecture/ui-conventions.md § Every section table goes ' +
					'through `DataTable`. If it is a genuinely different shape (a matrix, ' +
					'a log viewer, a detail table inside an expanded row), add it to ' +
					'ALLOWED in this file with the reason.'
			);
		} else if (count !== allowed.tables) {
			offenders.push(
				`${rel} has ${count} hand-written <table>, the allowlist expects ` +
					`${allowed.tables} (${allowed.why}). A new one should use DataTable; ` +
					'if one was removed, lower the count here.'
			);
		}
	}
	expect(offenders).toEqual([]);
});

// The counterpart: the allowlist must not outlive what it describes. Once a
// debt entry is migrated, its count drops and the entry has to be corrected
// — which is the moment to delete it rather than leave a licence to
// hand-write tables in that file.
it('has no allowlist entry for a file that no longer exists', () => {
	const present = new Set(svelteFiles(SRC).map((f) => f.slice(SRC.length).replace(/\\/g, '/')));
	const stale = Object.keys(ALLOWED).filter((rel) => !present.has(rel));
	expect(stale).toEqual([]);
});
