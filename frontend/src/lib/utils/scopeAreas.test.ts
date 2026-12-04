import { describe, expect, it } from 'vitest';
import {
	SCOPE_AREAS,
	ceilingByArea,
	parseScopes,
	groupScopesByAccess,
	toScopeString
} from './scopeAreas';

describe('parseScopes', () => {
	it('parses the area vocabulary with both access levels', () => {
		expect(parseScopes('oxicloud:files:rw,oxicloud:sharing:ro')).toEqual([
			{ area: 'files', access: 'rw' },
			{ area: 'sharing', access: 'ro' }
		]);
	});

	/**
	 * The server still accepts `webdav` / `caldav` / `carddav` as aliases,
	 * logging them for removal at the next major. A credential minted before
	 * the area vocabulary must not render as blank — which would be
	 * indistinguishable from "this credential can reach nothing", the exact
	 * confusion the `all` bug produced.
	 */
	it('accepts the legacy protocol aliases at :rw', () => {
		expect(parseScopes('webdav,caldav,carddav')).toEqual([
			{ area: 'files', access: 'rw' },
			{ area: 'calendar', access: 'rw' },
			{ area: 'contacts', access: 'rw' }
		]);
	});

	/**
	 * `all` was never a scope — it was the unparseable value that resolved to
	 * an empty set server-side and refused everything. Parsing it to anything
	 * other than nothing would resurrect the falsehood this work removed.
	 */
	it('treats `all` as naming no area', () => {
		expect(parseScopes('all')).toEqual([]);
		expect(parseScopes('oxicloud:all:rw')).toEqual([]);
	});

	/**
	 * Display parsing is deliberately lenient where the server fails closed:
	 * an unknown token is skipped so the areas we DO understand still render.
	 * Showing nothing looks identical to holding nothing.
	 */
	it('skips unknown tokens but keeps the recognised ones', () => {
		expect(parseScopes('oxicloud:files:ro,oxicloud:nonsense:rw,bogus')).toEqual([
			{ area: 'files', access: 'ro' }
		]);
	});

	/** `rw` implies `ro`, matching the server's mask invariant. */
	it('lets rw win when an area appears twice', () => {
		expect(parseScopes('oxicloud:files:ro,oxicloud:files:rw')).toEqual([
			{ area: 'files', access: 'rw' }
		]);
	});

	it('returns nothing for null, undefined and empty input', () => {
		expect(parseScopes(null)).toEqual([]);
		expect(parseScopes(undefined)).toEqual([]);
		expect(parseScopes('')).toEqual([]);
	});

	/** Order is reading order, not the order tokens arrived in. */
	it('normalises to reading order', () => {
		const parsed = parseScopes('oxicloud:account:ro,oxicloud:files:rw');
		expect(parsed.map((s) => s.area)).toEqual(['files', 'account']);
	});
});

describe('toScopeString', () => {
	it('round-trips through parseScopes', () => {
		const raw = 'oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:sharing:ro';
		expect(toScopeString(parseScopes(raw))).toBe(raw);
	});
});

describe('groupScopesByAccess', () => {
	/**
	 * The point of grouping: a flat list of names reads as full access to
	 * all of them. The default set is three writable areas plus a
	 * read-only one, and that difference has to survive into the summary —
	 * it is what a user checks before leaving a credential enabled.
	 */
	it('separates read-write from read-only, write first', () => {
		const groups = groupScopesByAccess(
			'oxicloud:files:rw,oxicloud:calendar:rw,oxicloud:sharing:ro'
		);
		expect(groups).toHaveLength(2);
		expect(groups[0].access).toBe('rw');
		expect(groups[0].areas).toHaveLength(2);
		expect(groups[1].access).toBe('ro');
		expect(groups[1].areas).toHaveLength(1);
	});

	/** One group when every area shares a level — the common cases. */
	it('collapses to one group when the level is uniform', () => {
		expect(groupScopesByAccess('oxicloud:files:rw,oxicloud:calendar:rw')).toHaveLength(1);
		expect(groupScopesByAccess('oxicloud:files:ro,oxicloud:sharing:ro')).toHaveLength(1);
	});

	/** Icons are the picker's, so the column needs no legend. */
	it('uses the picker icons per level', () => {
		const [rw] = groupScopesByAccess('oxicloud:files:rw');
		const [ro] = groupScopesByAccess('oxicloud:files:ro');
		expect(rw.icon).toBe('pencil-alt');
		expect(ro.icon).toBe('eye');
	});

	/**
	 * Empty rather than a group labelled "none", so the caller decides how
	 * to say "this credential reaches nothing" — a real state, and the
	 * symptom of the `all` bug, which must not look like a blank cell.
	 */
	it('returns nothing for an empty set', () => {
		expect(groupScopesByAccess('')).toEqual([]);
		expect(groupScopesByAccess('all')).toEqual([]);
	});
});

describe('SCOPE_AREAS', () => {
	/**
	 * Every area the generated union can hold needs a definition. The
	 * `Record<ScopeAreaDto, …>` type already enforces this at compile time;
	 * this asserts the exported list did not lose one on the way out.
	 */
	it('covers all eight areas exactly once', () => {
		const areas = SCOPE_AREAS.map((d) => d.area);
		expect(areas).toHaveLength(8);
		expect(new Set(areas).size).toBe(8);
	});

	it('puts files first and the escalation areas last', () => {
		const areas = SCOPE_AREAS.map((d) => d.area);
		expect(areas[0]).toBe('files');
		expect(areas.slice(-2)).toEqual(['admin', 'security']);
	});
});

describe('ceilingByArea', () => {
	it('indexes the published ceiling', () => {
		const map = ceilingByArea([
			{ area: 'files', max_access: 'rw', token: 'oxicloud:files:rw' },
			{ area: 'sharing', max_access: 'ro', token: 'oxicloud:sharing:ro' }
		]);
		expect(map.get('files')).toBe('rw');
		expect(map.get('sharing')).toBe('ro');
		expect(map.has('admin')).toBe(false);
	});

	/**
	 * An absent ceiling must yield an EMPTY map, not a permissive one. The
	 * picker renders only areas present in the map, so this is what makes a
	 * pre-`/api/config` render offer nothing rather than everything.
	 */
	it('yields nothing when the ceiling has not loaded', () => {
		expect(ceilingByArea(undefined).size).toBe(0);
		expect(ceilingByArea([]).size).toBe(0);
	});
});
