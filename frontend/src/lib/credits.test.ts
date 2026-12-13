import { it, expect } from 'vitest';
import { readdirSync } from 'node:fs';
import { join } from 'node:path';
import { CREDITS, OWN_VENDOR_PATHS, geoCredit } from './credits';

const VENDORS = join(process.cwd(), 'static', 'vendors');

/** Top-level entries under `static/vendors/`, files and directories alike. */
function vendorEntries(): string[] {
	return readdirSync(VENDORS);
}

// The direction that catches a MISSING credit: vendor a library, ship its
// bytes, forget to say so. Before this existed the list was inline in
// AboutDialog.svelte and nothing read the files on disk, so the omission
// would have been silent — and a licence breach rather than a cosmetic gap.
it('credits every vendored asset', () => {
	const claimed = new Set(CREDITS.flatMap((c) => c.files ?? []));
	const unclaimed = vendorEntries().filter(
		(entry) => !claimed.has(entry) && !OWN_VENDOR_PATHS.includes(entry)
	);
	expect(unclaimed).toEqual([]);
});

// The opposite direction, which matters as much: a credit for something we
// no longer ship is a false statement about the product. Deleting a vendored
// file must force the entry out too.
it('claims no file that is no longer shipped', () => {
	const present = new Set(vendorEntries());
	const missing = CREDITS.flatMap((c) => c.files ?? []).filter((f) => !present.has(f));
	expect(missing).toEqual([]);
});

// An entry with no files cannot be checked against disk, so each one has to
// say why it is exempt. Keeps the escape hatch from becoming the norm.
it('requires a reason from any entry that claims no file', () => {
	const unjustified = CREDITS.filter((c) => !c.files?.length && !c.why).map((c) => c.name);
	expect(unjustified).toEqual([]);
});

it('has a licence and a URL for every entry', () => {
	const incomplete = CREDITS.filter((c) => !c.licence || !c.url).map((c) => c.name);
	expect(incomplete).toEqual([]);
});

// `hash-wasm/` is built from `wasm/oxicloud-hash` in this repo. The name
// matches a well-known npm package, so the risk is the reverse of the usual
// one: crediting a third party for our own code.
it('treats hash-wasm as ours, not a third party', () => {
	expect(OWN_VENDOR_PATHS).toContain('hash-wasm');
	expect(CREDITS.flatMap((c) => c.files ?? [])).not.toContain('hash-wasm');
});

it('credits DB-IP only for a DB-IP database', () => {
	expect(geoCredit('DBIP-Country-Lite')?.url).toBe('https://db-ip.com');
	expect(geoCredit('GeoLite2-Country')?.url).toBe('');
	expect(geoCredit('GeoLite2-Country')?.name).toBe('GeoLite2-Country');
	expect(geoCredit(null)).toBe(null);
	expect(geoCredit(undefined)).toBe(null);
	expect(geoCredit('')).toBe(null);
});
