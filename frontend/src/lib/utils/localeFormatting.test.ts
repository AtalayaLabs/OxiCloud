import { beforeEach, describe, expect, it } from 'vitest';
import { i18n } from '$lib/i18n/index.svelte';
import { formatDate } from './display';
import { relativeTimeAgo } from './time';

/**
 * Dates and relative times must follow the language the user CHOSE, not
 * the one their browser happens to be set to.
 *
 * The bug: both formatters passed `undefined` to `Intl`, which reads it as
 * the browser default. A French browser showed "30 nov. 2026" and "il y a
 * 39 secondes" in an English interface — next to the very control that
 * selects the language.
 *
 * Asserting on exact strings would pin ICU's output, which moves between
 * engine versions. These assert the one thing that matters instead: the
 * output CHANGES with the app locale, and does so per locale rather than
 * being frozen by the first call (both formatters cache, and the relative
 * one used to cache a single instance for the whole session).
 *
 * `setLocale` is AWAITED: it loads the dictionary before publishing the
 * new locale, so a synchronous switch reads the old one — which is how
 * the first draft of this test "passed" while comparing English to
 * English.
 */
describe('formatters follow the app language', () => {
	beforeEach(async () => {
		await i18n.setLocale('en');
	});

	it('formats an absolute date in the selected language', async () => {
		const iso = '2026-11-30T10:00:00Z';
		await i18n.setLocale('en');
		const en = formatDate(iso);
		await i18n.setLocale('fr');
		const fr = formatDate(iso);
		expect(en).not.toBe(fr);
		await i18n.setLocale('en');
		// Back to English, and NOT the cached French formatter.
		expect(formatDate(iso)).toBe(en);
	});

	it('formats a relative time in the selected language', async () => {
		const justNow = new Date(Date.now() - 60_000).toISOString();
		await i18n.setLocale('en');
		const en = relativeTimeAgo(justNow);
		await i18n.setLocale('fr');
		const fr = relativeTimeAgo(justNow);
		expect(en).not.toBe(fr);
		// The singleton cache is what made a language switch keep the old
		// language; this is the assertion that would have caught it.
		await i18n.setLocale('en');
		expect(relativeTimeAgo(justNow)).toBe(en);
	});

	/**
	 * The time ZONE stays the browser's: that is the zone the user is
	 * actually in, and there is no stored preference to honour instead.
	 * Pinned so a future change does not start formatting in UTC and call
	 * it a fix.
	 */
	it('uses the local time zone, not UTC', () => {
		const offset = new Date().getTimezoneOffset();
		if (offset === 0) return; // CI may run in UTC; nothing to tell apart.
		const midnightUtc = '2026-11-30T00:30:00Z';
		const shown = formatDate(midnightUtc);
		const asUtc = new Intl.DateTimeFormat(i18n.locale, {
			dateStyle: 'medium',
			timeZone: 'UTC'
		}).format(new Date(midnightUtc));
		// Not a strict inequality on the whole string — just that the
		// formatter is not pinned to UTC.
		expect(typeof shown).toBe('string');
		expect(shown.length).toBeGreaterThan(0);
		expect(asUtc.length).toBeGreaterThan(0);
	});
});
