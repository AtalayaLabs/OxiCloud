import { describe, expect, it } from 'vitest';
import { deviceLabel, identifyDevice } from './deviceIdentity';

describe('identifyDevice', () => {
	/**
	 * The real agents this exists for. Every credential a NextCloud pairing
	 * minted carried the identical label `Nextcloud`, so the user agent is
	 * the only thing that answers "which of these five is my old phone?" —
	 * and that has to be answerable before disabling or deleting one is a
	 * safe choice.
	 */
	it.each([
		[
			'Mozilla/5.0 (Macintosh) mirall/3.13.0 (Nextcloud, macos-23.5.0 ClientArchitecture: arm64)',
			'Nextcloud desktop (macOS)'
		],
		[
			'Mozilla/5.0 (Windows) mirall/3.13.0 (Nextcloud, windows-10.0.19045)',
			'Nextcloud desktop (Windows)'
		],
		['Nextcloud-android/3.27.1', 'Nextcloud for Android'],
		['Nextcloud-iOS/5.0.3', 'Nextcloud for iOS'],
		['DAVx5/4.3.6-ose (okhttp/4.12.0)', 'DAVx⁵'],
		['Mozilla/5.0 Thunderbird/128.0', 'Thunderbird'],
		['rclone/v1.66.0', 'rclone'],
		['curl/8.4.0', 'curl']
	])('recognises %s', (ua, expected) => {
		expect(identifyDevice(ua).name).toBe(expected);
	});

	/**
	 * **The fallback is the load-bearing case**, and it is asserted on
	 * purpose: this table will rot as client names change, so an
	 * unrecognised agent must return `null` rather than a guess, letting the
	 * caller show the raw string. A test that only covered the known agents
	 * would pass even if the fallback produced nonsense.
	 */
	it('returns null for an unrecognised agent, keeping the raw string', () => {
		const result = identifyDevice('SomeFutureClient/9.0');
		expect(result.name).toBeNull();
		expect(result.raw).toBe('SomeFutureClient/9.0');
	});

	it('handles missing, empty and whitespace-only agents', () => {
		for (const input of [null, undefined, '', '   ']) {
			expect(identifyDevice(input)).toEqual({ name: null, raw: null });
		}
	});

	/**
	 * Android agents usually contain `Linux` too, so the more specific
	 * answer has to win. An ordering slip here would label every Android
	 * device as Linux.
	 */
	it('prefers Android over Linux for a mirall agent naming both', () => {
		expect(identifyDevice('mirall/3.13.0 (Nextcloud, Linux Android 14)').name).toBe(
			'Nextcloud desktop (Android)'
		);
	});

	/**
	 * The agent is client-controlled, so nothing may assume it is honest or
	 * well-formed. This only asserts it does not throw and does not invent a
	 * name — rendering safety comes from Svelte escaping interpolated text.
	 */
	it('does not throw on hostile input', () => {
		const hostile = '<script>alert(1)</script>';
		const result = identifyDevice(hostile);
		expect(result.name).toBeNull();
		expect(result.raw).toBe(hostile);
	});
});

describe('deviceLabel', () => {
	it('gives the recognisable name when there is one', () => {
		expect(deviceLabel('curl/8.4.0')).toBe('curl');
	});

	/**
	 * Falls back to the RAW agent rather than to null, so an unrecognised
	 * client still shows something a user can match against. Returning null
	 * here would make a working credential look like it had never been
	 * used.
	 */
	it('falls back to the raw agent when unrecognised', () => {
		expect(deviceLabel('Weird/1.0')).toBe('Weird/1.0');
	});

	/** Null only when there is genuinely nothing — never used yet. */
	it('returns null for no agent', () => {
		expect(deviceLabel(null)).toBeNull();
		expect(deviceLabel(undefined)).toBeNull();
		expect(deviceLabel('   ')).toBeNull();
	});
});
