import { describe, expect, it } from 'vitest';
import { safeRedirectTarget } from './appPath';

describe('safeRedirectTarget', () => {
	it('accepts an in-app path', () => {
		expect(safeRedirectTarget('/drive/abc')).toBe('/drive/abc');
		expect(safeRedirectTarget('/files/photos/2026')).toBe('/files/photos/2026');
	});

	/**
	 * The query string is PRESERVED on purpose: a NextCloud pairing passes
	 * `?redirect=/nextcloud/grant?flow=<token>`, so stripping it would
	 * break the feature this validator exists to make safe.
	 */
	it('preserves query and fragment', () => {
		expect(safeRedirectTarget('/nextcloud/grant?flow=abc123')).toBe('/nextcloud/grant?flow=abc123');
		expect(safeRedirectTarget('/files#top')).toBe('/files#top');
	});

	it('accepts an encoded path, as a query string delivers it', () => {
		expect(safeRedirectTarget('%2Fdrive%2Fabc')).toBe('/drive/abc');
	});

	/**
	 * **The case the previous checks let through.** Both call sites used
	 * `startsWith('/')`, which `//evil.com` satisfies — and a
	 * protocol-relative URL is cross-origin. That is the open redirect, and
	 * with a pairing continuation in the query it would hand the
	 * destination a flow it can complete.
	 */
	/**
	 * The round trip that matters, and the trap in it.
	 *
	 * A nested query MUST be encoded when the target is put into a query
	 * parameter: unencoded, the OUTER parser reads the inner `?` as a
	 * separate parameter, so `redirect=/x?flow=T` arrives as
	 * `redirect=/x` with a stray `flow=T` and the continuation is gone.
	 * `searchParams.get()` hands us the decoded value, which is what this
	 * validator must accept and return intact.
	 */
	it('survives the encode/decode round trip a query parameter imposes', () => {
		const target = '/nextcloud/grant?flow=abc123#top';
		const url = new URL(`https://example.test/login?redirect=${encodeURIComponent(target)}`);
		expect(safeRedirectTarget(url.searchParams.get('redirect'))).toBe(target);
	});

	it('rejects protocol-relative URLs', () => {
		expect(safeRedirectTarget('//evil.com')).toBeNull();
		expect(safeRedirectTarget('//evil.com/path')).toBeNull();
		expect(safeRedirectTarget('%2F%2Fevil.com')).toBeNull();
	});

	/** Browsers normalise backslashes in some contexts; reject, never rewrite. */
	it('rejects backslash tricks', () => {
		expect(safeRedirectTarget('/\\evil.com')).toBeNull();
		expect(safeRedirectTarget('/\\/evil.com')).toBeNull();
	});

	it('rejects absolute URLs and non-path schemes', () => {
		for (const bad of [
			'https://evil.com',
			'http://evil.com',
			'javascript:alert(1)',
			'data:text/html,<script>alert(1)</script>',
			'mailto:someone@example.com'
		]) {
			expect(safeRedirectTarget(bad)).toBeNull();
		}
	});

	it('rejects nothing-at-all and malformed escapes', () => {
		expect(safeRedirectTarget(null)).toBeNull();
		expect(safeRedirectTarget(undefined)).toBeNull();
		expect(safeRedirectTarget('')).toBeNull();
		expect(safeRedirectTarget('%E0%A4%A')).toBeNull();
	});

	/**
	 * A same-origin ABSOLUTE url is rejected too. It would be harmless to
	 * allow, but a caller has no reason to hand us one, and accepting it
	 * widens the surface for no gain.
	 */
	it('rejects even a same-origin absolute URL', () => {
		expect(safeRedirectTarget(`${window.location.origin}/files`)).toBeNull();
	});
});
