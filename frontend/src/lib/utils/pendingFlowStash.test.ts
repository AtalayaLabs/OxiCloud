import { beforeEach, describe, expect, it, vi } from 'vitest';
import { clearStashedFlow, peekStashedFlow, stashPendingFlow } from './pendingFlowStash';

/**
 * The journey this covers is hard to reach by hand — it needs a real
 * identity provider's logout and return — and it has been wrong twice: a
 * read that consumed the token so a slow lookup burned it, and a single
 * carrier that did not survive a front-channel logout at all. Hence tests
 * at the only layer that can see both carriers.
 */
describe('pendingFlowStash', () => {
	beforeEach(() => {
		// jsdom shares one cookie jar across tests.
		clearStashedFlow();
		sessionStorage.clear();
	});

	it('carries a token across a navigation', () => {
		stashPendingFlow('deadbeef');
		expect(peekStashedFlow()).toBe('deadbeef');
	});

	/**
	 * **Peek, not take.** Clearing on read meant any failure on the way
	 * back from a provider — a slow `pending-flow` lookup, a fresh SPA
	 * boot, a transient error — burned the token, and the user returned
	 * signed in with the pairing silently gone.
	 */
	it('survives being read, so a failed lookup can retry', () => {
		stashPendingFlow('deadbeef');
		expect(peekStashedFlow()).toBe('deadbeef');
		expect(peekStashedFlow()).toBe('deadbeef');
	});

	it('is gone once consumed', () => {
		stashPendingFlow('deadbeef');
		clearStashedFlow();
		expect(peekStashedFlow()).toBeNull();
	});

	/**
	 * The second carrier exists because the cookie did not survive a
	 * front-channel OIDC logout. `sessionStorage` is scoped to the tab, so
	 * a top-level navigation away and back keeps it regardless.
	 */
	it('recovers from sessionStorage when the cookie is lost', () => {
		stashPendingFlow('deadbeef');
		// Exactly what that chain did: the cookie vanished.
		document.cookie = 'oxicloud_pending_flow=; Path=/; Max-Age=0';
		expect(peekStashedFlow()).toBe('deadbeef');
	});

	/**
	 * `sessionStorage` has no expiry of its own and lives as long as the
	 * tab, so without a stamp the second carrier would outlive the
	 * cookie's one-minute bound and reopen the stale-token window that
	 * bound closes.
	 */
	it('ignores a sessionStorage copy older than the window', () => {
		stashPendingFlow('deadbeef');
		document.cookie = 'oxicloud_pending_flow=; Path=/; Max-Age=0';
		vi.setSystemTime(Date.now() + 61_000);
		expect(peekStashedFlow()).toBeNull();
		vi.useRealTimers();
	});

	/** The return leg is where a crafted value would arrive unquestioned. */
	it('refuses anything that is not a hex token', () => {
		stashPendingFlow('../../evil');
		expect(peekStashedFlow()).toBeNull();

		sessionStorage.setItem(
			'oxicloud_pending_flow',
			JSON.stringify({ t: 'not-hex!', at: Date.now() })
		);
		expect(peekStashedFlow()).toBeNull();
	});

	/** A malformed value from an older build must read as absent. */
	it('treats an unparseable sessionStorage value as absent', () => {
		sessionStorage.setItem('oxicloud_pending_flow', 'not-json');
		expect(peekStashedFlow()).toBeNull();
	});
});
