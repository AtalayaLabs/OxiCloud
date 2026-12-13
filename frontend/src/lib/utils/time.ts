import { i18n, t } from '$lib/i18n/index.svelte';
import { dateTimeFormatFor } from '$lib/utils/display';
/** Time-formatting helpers shared across views. */

/** Options for {@link relativeTimeAgo}. */
export interface RelativeTimeOptions {
	/** Label returned for a null/empty value (default `''`). */
	empty?: string;
	/** When the value can't be parsed, return it stringified instead of `empty`. */
	invalidAsString?: boolean;
}

/** Unit thresholds in seconds, largest first. Hoisted so it isn't rebuilt per call. */
const RELATIVE_UNITS: Array<[Intl.RelativeTimeFormatUnit, number]> = [
	['year', 31536000],
	['month', 2592000],
	['week', 604800],
	['day', 86400],
	['hour', 3600],
	['minute', 60]
];

/**
 * Lazily-built, reused `Intl.RelativeTimeFormat`. Constructing one is ~orders of
 * magnitude costlier than a `format()` call, and {@link relativeTimeAgo} runs
 * once per row per render across large lists — so we build it once (browser
 * default locale, matching the previous `undefined` argument) and reuse it.
 */
const relativeFormatters = new Map<string, Intl.RelativeTimeFormat>();
function getRelativeFormatter(): Intl.RelativeTimeFormat {
	// Keyed by the APP's language, not cached as a singleton on the
	// browser's. `undefined` here meant the browser default, so a French
	// browser rendered "il y a 39 secondes" in an English interface — and
	// a single cached instance would have kept doing so after a language
	// switch even once the locale was passed.
	const locale = i18n.locale;
	let fmt = relativeFormatters.get(locale);
	if (!fmt) {
		fmt = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' });
		relativeFormatters.set(locale, fmt);
	}
	return fmt;
}

/**
 * Locale-aware relative "time ago" via `Intl.RelativeTimeFormat`.
 *
 * Accepts an epoch (seconds or milliseconds) or an ISO-8601 string, so the
 * grid-card metadata lines (epoch) and the profile/app-password tables (ISO)
 * share one implementation.
 */
export function relativeTimeAgo(
	value: number | string | null | undefined,
	opts: RelativeTimeOptions = {}
): string {
	const empty = opts.empty ?? '';
	if (value === null || value === undefined || value === '') return empty;
	const date =
		typeof value === 'number' ? new Date(value < 1e12 ? value * 1000 : value) : new Date(value);
	if (Number.isNaN(date.getTime())) return opts.invalidAsString ? String(value) : empty;

	const diffSec = Math.round((date.getTime() - Date.now()) / 1000);
	const abs = Math.abs(diffSec);
	const rtf = getRelativeFormatter();
	for (const [unit, secs] of RELATIVE_UNITS) {
		if (abs >= secs) return rtf.format(Math.round(diffSec / secs), unit);
	}
	return rtf.format(diffSec, 'second');
}

/**
 * Render an ISO timestamp as a COARSE relative time ("3 min ago"), falling
 * back to an absolute date beyond a month and to "Never" for a missing
 * value. Ported from `formatRelativeTime` in the retired
 * `static/js/core/formatters.js`.
 *
 * Distinct from `relativeTimeAgo` above, which uses `Intl.RelativeTimeFormat`
 * and renders every unit. This one is the admin/session vocabulary: four
 * buckets and then a date, which keeps a table column narrow and scannable.
 *
 * It lived in `routes/admin/[[tab]]/+page.svelte` until the sessions table
 * moved into its own component and a second caller appeared. Its keys moved
 * with it, from `admin.*` to a neutral `time.*` section: sessions, app
 * passwords and anything else with a "last used" column render through here,
 * and a shared helper reaching into one page's translation namespace is a
 * dependency pointing the wrong way.
 */
export function coarseTimeAgo(dateStr?: string | null): string {
	if (!dateStr) return t('time.never', 'Never');
	const then = new Date(dateStr).getTime();
	if (!Number.isFinite(then)) return t('admin.never', 'Never');
	const secs = Math.round((Date.now() - then) / 1000);
	if (secs < 60) return t('time.just_now', 'just now');
	const mins = Math.round(secs / 60);
	if (mins < 60) return t('time.min_ago', { n: mins }, '{{n}} min ago');
	const hours = Math.round(mins / 60);
	if (hours < 24) return t('time.hour_ago', { n: hours }, '{{n}} h ago');
	const days = Math.round(hours / 24);
	if (days < 30) return t('time.day_ago', { n: days }, '{{n}} d ago');
	// `toLocaleDateString()` constructs a fresh Intl.DateTimeFormat per call;
	// the no-options cached formatter is the exact equivalent (both default to
	// numeric year/month/day in the app locale).
	return dateTimeFormatFor(undefined).format(new Date(dateStr));
}

/**
 * "Last used" / "last signed in" rendering: a relative time where an ABSENT
 * timestamp means it never happened, and an unparseable one is shown as-is
 * rather than claimed to be "never".
 *
 * Two sections had this as an identical local wrapper (the account page's
 * last-login row and the app-password list's last-used column), which is why
 * it lives here. It is NOT folded into `relativeTimeAgo`'s defaults: that
 * function's `empty: ''` and `invalidAsString: false` are a documented
 * contract pinned by `time.test.ts`, and a caller that wants a blank cell is
 * as legitimate as one that wants "Never".
 */
export function lastSeenAgo(value: string | null | undefined): string {
	return relativeTimeAgo(value, { empty: t('time.never', 'Never'), invalidAsString: true });
}

/**
 * Which of a user's two activity facts to show, and which one it is.
 *
 * `last_seen_at` is written by the server's batched rollup, which only
 * advances a user's row when the new observation is more than five minutes
 * newer — a cap on write amplification at the 10k-user target. The cost is
 * that `last_seen_at` can be STALER than `last_login_at`: a sign-in inside
 * that window is suppressed, so a user who just signed in reads as "3
 * minutes ago" while `last_login_at` says "now".
 *
 * Showing `last_seen_at` unconditionally therefore displays the older of two
 * known facts, which is how this was first shipped and what a real payload
 * exposed. A sign-in IS an observation, so the later of the two is always
 * the honest answer.
 *
 * Returns `null` when neither is known — a user who has never signed in.
 */
export function latestActivity(
	lastSeenAt: string | null | undefined,
	lastLoginAt: string | null | undefined
): { at: string; isLogin: boolean } | null {
	const seen = lastSeenAt ? Date.parse(lastSeenAt) : NaN;
	const login = lastLoginAt ? Date.parse(lastLoginAt) : NaN;
	const seenOk = !Number.isNaN(seen);
	const loginOk = !Number.isNaN(login);

	if (seenOk && (!loginOk || seen >= login)) return { at: lastSeenAt as string, isLogin: false };
	if (loginOk) return { at: lastLoginAt as string, isLogin: true };
	return null;
}
