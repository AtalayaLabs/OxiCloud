import { it, expect } from 'vitest';
import { countryName } from './geoloc';

it('localises a country code per locale', () => {
	expect(countryName('FR', 'en')).toBe('France');
	expect(countryName('DE', 'fr')).toBe('Allemagne');
});

it('accepts a lowercase or padded code, since the wire is not the only source', () => {
	expect(countryName(' fr ', 'en')).toBe('France');
});

// The guard that matters: a database holds whatever it holds, and
// `Intl.DisplayNames` throws on some inputs. Anything that is not two ASCII
// letters never reaches it.
it('returns nothing for a value that is not an alpha-2 code', () => {
	expect(countryName(null)).toBe(null);
	expect(countryName(undefined)).toBe(null);
	expect(countryName('')).toBe(null);
	expect(countryName('FRA', 'en')).toBe(null);
	expect(countryName('F1', 'en')).toBe(null);
	expect(countryName('<script>', 'en')).toBe(null);
});

// `Intl` echoes an UNASSIGNED code back rather than failing, so `QQ` would
// otherwise render as the name "QQ" beside the code "QQ".
it('returns nothing for a well-formed code Intl does not know', () => {
	expect(countryName('QQ', 'en')).toBe(null);
	expect(countryName('XX', 'en')).toBe(null);
});

// `ZZ` is NOT that case, which is why this is pinned separately: CLDR
// assigns it the real name "Unknown Region", so the echo-back guard must not
// swallow it. A database that encodes "I don't know" as `ZZ` therefore
// surfaces as "Unknown Region" rather than as an absent country — the first
// draft of the guard asserted the opposite and this caught it.
it('keeps the CLDR name for ZZ, which is assigned rather than unknown', () => {
	expect(countryName('ZZ', 'en')).toBe('Unknown Region');
});
