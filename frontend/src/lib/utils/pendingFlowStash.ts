/**
 * Carry a pending flow across a navigation that leaves the SPA.
 *
 * **Why this exists.** "Use another account" during a pairing ends in an
 * identity-provider logout when the session is federated: the browser is
 * handed to the provider, which returns to whatever post-logout URI it was
 * configured with — not a URL we can put `?flow=` on. Without somewhere to
 * park the token the user switches account successfully and the pairing
 * they were completing is gone, with the client left polling a flow nobody
 * will finish.
 *
 * **Per TAB, deliberately — this was a cookie and should not have been.**
 * A cookie is host-scoped, so once parked it is visible to every tab. That
 * breaks a case worth protecting: a user starts a pairing, does not click
 * anything, opens a second tab and signs in normally. With a cookie, that
 * second tab reads the parked token and attaches someone's pairing to a
 * login that had nothing to do with it. `sessionStorage` cannot do that —
 * it belongs to the tab that wrote it, which is exactly the scope of the
 * journey being protected. (The cookie was also the carrier that did not
 * survive a front-channel logout in testing, so it was giving up scope for
 * nothing.)
 *
 * **Written only on the click.** Nothing is parked when the pairing login
 * merely opens; only choosing to switch accounts stores anything, and it
 * is removed the moment it is consumed.
 *
 * Every access is wrapped: storage throws in a private window, with site
 * data blocked, and during a thumbnail capture — and a lost continuation
 * must never become a thrown error on the login page.
 */

const KEY = 'oxicloud_pending_flow';

/**
 * One minute, which only has to span one navigation — out to the provider
 * and back — and that takes seconds.
 *
 * `sessionStorage` has no expiry of its own and lives as long as the tab,
 * so the window is stamped and checked on read. Without that a token could
 * sit for a whole browsing session and attach itself to an unrelated
 * sign-in by the same person later in the same tab.
 */
const MAX_AGE_MS = 60_000;

/** Hex only: the return leg is where a crafted value would arrive with nothing else questioning it. */
const TOKEN = /^[0-9a-fA-F]+$/;

/** Park a flow token before handing the browser to an external site. */
export function stashPendingFlow(token: string): void {
	if (!TOKEN.test(token)) return;
	try {
		if (typeof sessionStorage === 'undefined') return;
		sessionStorage.setItem(KEY, JSON.stringify({ t: token, at: Date.now() }));
	} catch {
		/* blocked or unavailable: the continuation is lost, not the page */
	}
}

/**
 * Read a parked token WITHOUT consuming it.
 *
 * Deliberately not read-and-clear. The return leg from a provider is the
 * least reliable moment in the journey — a full page load, a fresh SPA
 * boot, a `pending-flow` lookup that can fail or arrive before the session
 * is ready — and clearing on read meant any one of those burned the token,
 * so the user came back signed in with the pairing silently gone. The
 * caller clears it once it has actually resolved the flow.
 */
export function peekStashedFlow(): string | null {
	try {
		if (typeof sessionStorage === 'undefined') return null;
		const raw = sessionStorage.getItem(KEY);
		if (!raw) return null;
		const { t, at } = JSON.parse(raw) as { t?: unknown; at?: unknown };
		if (typeof t !== 'string' || typeof at !== 'number') return null;
		if (Date.now() - at > MAX_AGE_MS) {
			sessionStorage.removeItem(KEY);
			return null;
		}
		return TOKEN.test(t) ? t : null;
	} catch {
		// Includes a malformed value from an older build: absent, not an error.
		return null;
	}
}

/** Drop the parked token, once it has served its purpose. */
export function clearStashedFlow(): void {
	try {
		if (typeof sessionStorage === 'undefined') return;
		sessionStorage.removeItem(KEY);
	} catch {
		/* nothing to do */
	}
}
