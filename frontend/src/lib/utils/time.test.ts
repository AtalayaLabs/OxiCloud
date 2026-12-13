import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { relativeTimeAgo, latestActivity } from './time';

describe('relativeTimeAgo', () => {
	beforeEach(() => {
		vi.useFakeTimers();
		vi.setSystemTime(new Date('2024-06-15T12:00:00Z'));
	});
	afterEach(() => vi.useRealTimers());

	it('returns the empty label for null/undefined/empty', () => {
		expect(relativeTimeAgo(null)).toBe('');
		expect(relativeTimeAgo(undefined)).toBe('');
		expect(relativeTimeAgo('')).toBe('');
		expect(relativeTimeAgo(null, { empty: 'never' })).toBe('never');
	});

	it('handles unparseable input', () => {
		expect(relativeTimeAgo('garbage')).toBe('');
		expect(relativeTimeAgo('garbage', { invalidAsString: true })).toBe('garbage');
	});

	it('formats past times in the largest matching unit', () => {
		expect(relativeTimeAgo(Date.now() - 2 * 31_536_000_000)).toMatch(/year/);
		expect(relativeTimeAgo(Date.now() - 2 * 2_592_000_000)).toMatch(/month/);
		expect(relativeTimeAgo(Date.now() - 2 * 604_800_000)).toMatch(/week/);
		expect(relativeTimeAgo(Date.now() - 3 * 86_400_000)).toMatch(/day/);
		expect(relativeTimeAgo(Date.now() - 3_600_000)).toMatch(/hour/);
		expect(relativeTimeAgo(Date.now() - 120_000)).toMatch(/minute/);
	});

	it('accepts epoch seconds as well as milliseconds', () => {
		expect(relativeTimeAgo(Math.floor((Date.now() - 3_600_000) / 1000))).toMatch(/hour/);
	});

	it('falls back to seconds for very recent timestamps', () => {
		expect(relativeTimeAgo(Date.now() - 5_000)).toMatch(/second/);
	});
});

// The rollup's five-minute guard can leave `last_seen_at` BEHIND
// `last_login_at`, so preferring it unconditionally showed the staler of two
// known facts — a user who had just signed in read as "3 minutes ago". Found
// in a real payload, not in review. These pin the branch, not just the call.
describe('latestActivity', () => {
	it('prefers last_seen_at when it is the more recent fact', () => {
		const r = latestActivity('2026-12-05T15:40:00Z', '2026-12-05T15:35:07Z');
		expect(r).toEqual({ at: '2026-12-05T15:40:00Z', isLogin: false });
	});

	it('prefers the SIGN-IN when the guard left last_seen_at behind', () => {
		// The exact shape of the reported payload: seen 15:32, login 15:35.
		const r = latestActivity('2026-12-05T15:32:03Z', '2026-12-05T15:35:07Z');
		expect(r).toEqual({ at: '2026-12-05T15:35:07Z', isLogin: true });
	});

	it('falls back to the sign-in when nothing was ever observed', () => {
		// Every row predating the migration: the column is NULL with no
		// backfill, deliberately.
		expect(latestActivity(null, '2026-10-16T20:10:11Z')).toEqual({
			at: '2026-10-16T20:10:11Z',
			isLogin: true
		});
	});

	it('uses last_seen_at when there is no sign-in on record', () => {
		expect(latestActivity('2026-12-05T15:32:03Z', null)).toEqual({
			at: '2026-12-05T15:32:03Z',
			isLogin: false
		});
	});

	it('returns nothing for a user with neither', () => {
		expect(latestActivity(null, null)).toBe(null);
		expect(latestActivity(undefined, undefined)).toBe(null);
	});

	// A malformed timestamp must not win by producing NaN comparisons that
	// silently favour it.
	it('ignores an unparseable value in favour of the other', () => {
		expect(latestActivity('not-a-date', '2026-12-05T15:35:07Z')).toEqual({
			at: '2026-12-05T15:35:07Z',
			isLogin: true
		});
		expect(latestActivity('2026-12-05T15:32:03Z', 'not-a-date')).toEqual({
			at: '2026-12-05T15:32:03Z',
			isLogin: false
		});
		expect(latestActivity('not-a-date', 'also-not')).toBe(null);
	});
});
