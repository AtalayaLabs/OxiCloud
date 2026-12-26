/**
 * Tests for `expiryToIso` + `todayIso`, moved out of
 * `$lib/api/endpoints/grants.test.ts` when the helpers were extracted
 * to `$lib/utils/dateInput.ts` as generic date-picker plumbing (not
 * grant-specific).
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { expiryToIso, isoToDate, todayIso } from './dateInput';

describe('expiryToIso', () => {
	afterEach(() => {
		vi.useRealTimers();
		vi.unstubAllEnvs();
	});

	// #640: midnight UTC made a link expiring "today" dead on arrival.
	it.each(['UTC', 'Pacific/Kiritimati', 'America/Los_Angeles'])(
		'keeps today in the future and round-trips in %s',
		(zone) => {
			vi.stubEnv('TZ', zone);
			vi.useFakeTimers();
			for (const now of ['2030-01-02T00:30:00Z', '2030-01-02T12:00:00Z', '2030-01-02T23:30:00Z']) {
				vi.setSystemTime(new Date(now));
				const today = todayIso();
				const iso = expiryToIso(today)!;
				expect(new Date(iso).getTime()).toBeGreaterThan(Date.now());
				expect(isoToDate(iso)).toBe(today);
			}
		}
	);
	it('returns null for empty input', () => {
		expect(expiryToIso(null)).toBeNull();
		expect(expiryToIso(undefined)).toBeNull();
		expect(expiryToIso('')).toBeNull();
	});
});

describe('todayIso', () => {
	it('returns a YYYY-MM-DD string parseable by Date', () => {
		const iso = todayIso();
		expect(iso).toMatch(/^\d{4}-\d{2}-\d{2}$/);
		expect(Number.isNaN(new Date(iso).getTime())).toBe(false);
	});
});
