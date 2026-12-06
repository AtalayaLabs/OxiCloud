import { it, expect } from 'vitest';
import { render } from '@testing-library/svelte';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import IPGeoLoc from './IPGeoLoc.svelte';

const renderIp = (props: Record<string, unknown>) => render(IPGeoLoc, props as never);

// The branch that must never regress: with no database configured, or no
// entry for this address, the server omits `country` and this has to render
// exactly what it rendered before the feature existed — the address, alone.
// A component that printed "undefined", an empty separator, or a stray
// element would pass a smoke test and look broken on every self-hosted
// instance that never configures a database, which is most of them.
it('renders the address alone when no country resolved', () => {
	renderIp({ value: { ip: '198.51.100.7' } });
	const el = document.querySelector('.ipgeoloc') as HTMLElement;
	expect(el.textContent?.trim()).toBe('198.51.100.7');
	expect(document.querySelector('.ipgeoloc__country')).toBe(null);
	// No tooltip either: there is nothing to expand.
	expect(el.getAttribute('title')).toBe(null);
});

it('renders the localised country beside the address, with the code in the tooltip', () => {
	renderIp({ value: { ip: '198.51.100.7', country: 'FR' } });
	const el = document.querySelector('.ipgeoloc') as HTMLElement;
	expect(el.textContent).toContain('198.51.100.7');
	expect(document.querySelector('.ipgeoloc__country')?.textContent).toBe('France');
	// The line shows the NAME, so the tooltip is where the code stays
	// readable — the two never both occupy the row.
	expect(el.getAttribute('title')).toBe('France (FR)');
});

// A country the server sends but `Intl` cannot name must degrade to the
// address rather than printing the raw code twice. `QQ` is unassigned;
// `countryName` has the unit pin for the distinction from `ZZ`.
it('ignores a country code Intl cannot name', () => {
	renderIp({ value: { ip: '198.51.100.7', country: 'QQ' } });
	expect(document.querySelector('.ipgeoloc__country')).toBe(null);
	expect(document.querySelector('.ipgeoloc')?.textContent?.trim()).toBe('198.51.100.7');
});

// Reported from a live instance: double-clicking `88.184.244.199 France`
// selected "88.184.244.199France", so copying the address for a whois lookup
// — the reason anyone reads this cell — yielded something unusable. The
// country is excluded from selection rather than separated by a space, since
// a space would itself be copied.
it('keeps the country out of a selection, so the address copies alone', () => {
	renderIp({ value: { ip: '88.184.244.199', country: 'FR' } });
	const country = document.querySelector('.ipgeoloc__country') as HTMLElement;
	expect(country.textContent).toBe('France');
});

// Asserted against the SOURCE, not the DOM: jsdom does not inject Svelte's
// scoped styles, so a rendered test cannot see the rule at all. Same
// approach as `tableRule.test.ts`, which scans sources for what the DOM
// cannot show. It pins that the declaration exists AND that it targets the
// country rather than the whole cell — applying it to `.ipgeoloc` would make
// the ADDRESS unselectable too, which is the opposite of the point.
it('declares user-select: none on the country, not on the whole cell', () => {
	const source = readFileSync(join(process.cwd(), 'src/lib/components/IPGeoLoc.svelte'), 'utf8');
	const countryRule = source.match(/\.ipgeoloc__country\s*\{[^}]*\}/);
	expect(countryRule, 'the .ipgeoloc__country rule must exist').toBeTruthy();
	expect(countryRule?.[0]).toMatch(/user-select:\s*none/);

	const cellRule = source.match(/\.ipgeoloc\s*\{[^}]*\}/);
	expect(cellRule?.[0] ?? '').not.toMatch(/user-select/);
});

it('renders nothing at all when there is no address', () => {
	renderIp({ value: null });
	expect(document.querySelector('.ipgeoloc')).toBe(null);
});

// The roam tint is a prop rather than the caller's own markup, which is what
// let the sessions table drop two near-identical branches. A caller title
// wins over the component's own, because it has more to say.
it('tints when roamed and lets the caller override the tooltip', () => {
	renderIp({
		value: { ip: '203.0.113.9', country: 'FR' },
		roamed: true,
		title: 'used from elsewhere',
		testId: 'ip-roamed-1'
	});
	const el = document.querySelector('.ipgeoloc') as HTMLElement;
	expect(el.classList.contains('session-ip-roamed')).toBe(true);
	expect(el.getAttribute('title')).toBe('used from elsewhere');
	expect(el.getAttribute('data-testid')).toBe('ip-roamed-1');
});

it('does not tint by default', () => {
	renderIp({ value: { ip: '203.0.113.9' } });
	expect(document.querySelector('.ipgeoloc')?.classList.contains('session-ip-roamed')).toBe(false);
});
