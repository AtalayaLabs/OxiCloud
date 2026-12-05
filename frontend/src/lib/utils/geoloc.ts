import { i18n } from '$lib/i18n/index.svelte';

/**
 * The localised name of a country, from its ISO 3166-1 alpha-2 code.
 *
 * `Intl.DisplayNames` is why no country NAME crosses the wire: the server
 * sends two letters and the browser knows all sixteen of our locales, so the
 * database's own translation tables go unused and a new locale needs no
 * server work. See `docs/plan/ip-geolocation.md`.
 */
export function countryName(code: string | null | undefined, locale?: string): string | null {
	if (!code) return null;
	// Two ASCII letters or nothing: a database could hold anything, and a
	// malformed value must not reach `Intl`, which throws on some inputs.
	const iso = code.trim().toUpperCase();
	if (!/^[A-Z]{2}$/.test(iso)) return null;
	try {
		const names = new Intl.DisplayNames([locale ?? i18n.locale], { type: 'region' });
		const name = names.of(iso);
		// `of` returns the input unchanged for a code it does not know — `ZZ`
		// yields `'ZZ'`. That is not a name, so treat it as unknown and let the
		// caller fall back to the code.
		return name && name !== iso ? name : null;
	} catch {
		// An environment without region display names, or a locale it rejects.
		// The code alone is still useful, so this is not an error.
		return null;
	}
}
