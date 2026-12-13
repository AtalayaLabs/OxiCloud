/**
 * Third-party assets OxiCloud ships, and the licences that oblige us to say
 * so.
 *
 * **This file is the record, not a copy of one.** AGENTS.md requires a
 * licence to be recorded when an asset is vendored, and
 * `resources/themes/NOTICE.md` is the same obligation for the theme
 * dependency. Before this existed the list lived inline in
 * `AboutDialog.svelte`, which meant vendoring a fifth library and
 * forgetting its credit was silent — nothing read the files on disk.
 *
 * `credits.test.ts` closes that: every file under `static/vendors/` must be
 * claimed by an entry here, and every entry must still claim files that
 * exist. The second direction matters as much as the first — a credit for a
 * library we dropped is a false statement about what we ship.
 *
 * Entries with no `files` are shipped some other way (Font Awesome's glyphs
 * are inlined into the generated icon registry) and are therefore the
 * entries a file-based check cannot police. Keep them few, and justify each.
 */
export interface Credit {
	/** As the project calls itself. */
	name: string;
	/** SPDX identifier where one exists. */
	licence: string;
	url: string;
	/**
	 * Paths under `frontend/static/vendors/` this entry accounts for.
	 * Omitted for an asset that reaches the bundle another way.
	 */
	files?: string[];
	/** Why there are no files, for the entries that have none. */
	why?: string;
}

export const CREDITS: readonly Credit[] = [
	{
		name: 'MapLibre GL JS',
		licence: 'BSD-3-Clause',
		url: 'https://maplibre.org/',
		files: ['maplibre-gl.js', 'maplibre-gl.css']
	},
	{
		name: 'PMTiles',
		licence: 'BSD-3-Clause',
		url: 'https://protomaps.com/',
		files: ['pmtiles.js']
	},
	{
		name: 'pdf.js',
		licence: 'Apache-2.0',
		url: 'https://mozilla.github.io/pdf.js/',
		files: ['pdf.min.mjs', 'pdf.worker.min.mjs']
	},
	{
		name: 'Font Awesome Free',
		licence: 'CC BY 4.0',
		url: 'https://fontawesome.com/',
		why: 'the glyphs are inlined into the generated icon registry, so no file is vendored'
	}
];

/**
 * Files under `static/vendors/` that are OURS, so no credit is owed.
 *
 * `hash-wasm/` is built from `wasm/oxicloud-hash` in this repository — the
 * name misleads, which is exactly why it is written down.
 */
export const OWN_VENDOR_PATHS: readonly string[] = ['hash-wasm'];

/**
 * The geo-data credit, chosen from what the server reports is loaded.
 *
 * Not a constant because it depends on the operator's database: DB-IP's
 * CC BY 4.0 obliges crediting them when THEIR data is in use, and saying so
 * over a MaxMind database would be false. No database means no data in use
 * and nothing owed.
 */
export function geoCredit(databaseType: string | null | undefined): Credit | null {
	if (!databaseType) return null;
	if (/^dbip/i.test(databaseType)) {
		return {
			name: 'IP Geolocation by DB-IP',
			licence: 'CC BY 4.0',
			url: 'https://db-ip.com'
		};
	}
	// Someone else's database: name what is loaded, credit nobody falsely.
	return { name: databaseType, licence: '', url: '' };
}
