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
	 * **A second tab must see nothing**, which is why this is per-tab
	 * storage and not a cookie.
	 *
	 * The case: a user starts a pairing, clicks nothing, opens another tab
	 * and signs in normally. A host-scoped cookie would be read by that
	 * tab and attach someone's pairing to a login that had nothing to do
	 * with it. `sessionStorage` belongs to the tab that wrote it, so the
	 * guarantee holds by construction — asserted here because a future
	 * change back to a cookie would look harmless and break it silently.
	 */
	it('leaves nothing a second tab could pick up', () => {
		stashPendingFlow('deadbeef');
		expect(document.cookie).not.toContain('oxicloud_pending_flow');
	});

	/**
	 * `sessionStorage` has no expiry of its own and lives as long as the
	 * tab, so the one-minute window is enforced on read. Without it a
	 * token could sit for a whole browsing session and attach to an
	 * unrelated sign-in later in the same tab.
	 */
	it('ignores a copy older than the window', () => {
		stashPendingFlow('deadbeef');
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
