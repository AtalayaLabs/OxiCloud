import { it, expect, beforeEach } from 'vitest';
import { render } from '@testing-library/svelte';
import AboutDialog from './AboutDialog.svelte';
import { serverConfig } from '$lib/stores/serverConfig.svelte';

beforeEach(() => {
	serverConfig.features.geoip_database = undefined;
});

// CC BY 4.0 obliges crediting DB-IP when their data is in use — so this
// branch is a licence obligation, not a nicety. It is driven by what the
// SERVER reports is loaded, because crediting them for a MaxMind database
// would be a false statement and crediting nobody when DB-IP is loaded
// would breach the licence.
it('credits DB-IP when a DB-IP database is loaded', () => {
	serverConfig.features.geoip_database = 'DBIP-Country-Lite';
	render(AboutDialog, { open: true } as never);

	const credits = document.querySelector('[data-testid="appshell-about-credits"]');
	expect(credits?.textContent).toContain('DB-IP');
	expect(credits?.querySelector('a[href="https://db-ip.com"]')).toBeTruthy();
});

// The other vendor's data: name what is loaded, credit nobody falsely.
it('names a non-DB-IP database without crediting DB-IP', () => {
	serverConfig.features.geoip_database = 'GeoLite2-Country';
	render(AboutDialog, { open: true } as never);

	const credits = document.querySelector('[data-testid="appshell-about-credits"]');
	expect(credits?.textContent).toContain('GeoLite2-Country');
	expect(credits?.querySelector('a[href="https://db-ip.com"]')).toBe(null);
});

// No database configured means no geo data is in use and nothing is owed.
// The rest of the credits still show: those libraries ship unconditionally.
it('omits any geo credit when no database is configured', () => {
	render(AboutDialog, { open: true } as never);

	const credits = document.querySelector('[data-testid="appshell-about-credits"]');
	expect(credits?.textContent).not.toContain('DB-IP');
	expect(credits?.textContent).toContain('MapLibre');
	expect(credits?.textContent).toContain('Font Awesome');
});

// Folded, and that is the point: the list is an obligation to discharge,
// not something anyone opens the dialog to read. It must still be in the
// DOM while collapsed, which is what `<details>` gives us for free — a
// JS-driven panel that only mounts on click would not be present at all.
it('is collapsed by default but present in the DOM', () => {
	serverConfig.features.geoip_database = 'DBIP-Country-Lite';
	render(AboutDialog, { open: true } as never);

	const details = document.querySelector(
		'[data-testid="appshell-about-credits"]'
	) as HTMLDetailsElement;
	expect(details.tagName).toBe('DETAILS');
	expect(details.open).toBe(false);
	expect(details.textContent).toContain('DB-IP');
});
