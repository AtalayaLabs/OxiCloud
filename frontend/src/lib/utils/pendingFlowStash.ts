/**
 * Carry a pending flow across a navigation that leaves the SPA.
 *
 * **Why a cookie and not the URL.** "Use another account" during a pairing
 * ends in an IdP end-session redirect when the session is federated: the
 * browser is handed to the provider, which returns to whatever
 * post-logout URI it was configured with — not a URL we can put `?flow=`
 * on. Without somewhere to park the token, the user switches account
 * successfully and the pairing they were completing is gone, with the
 * client left polling a flow nobody will finish.
 *
 * `SameSite=Lax`, and that is load-bearing: the return leg is a
 * cross-site top-level navigation from the provider, and `Strict` is
 * withheld on exactly that. Getting this wrong is what made every
 * magic-link sign-in look like a different browser.
 *
 * Not `HttpOnly`, because the page sets and reads it. That costs nothing
 * here: the same token is in the address bar the user is looking at, so
 * script that could read this cookie could already read the URL.
 *
 * Single-use and short-lived. A stale token must not attach itself to an
 * unrelated login later, so `take` clears as it reads and the lifetime is
 * capped near the flow's own.
 */

const COOKIE = 'oxicloud_pending_flow';
/** Slightly over the server's 10-minute flow TTL; the flow dies first. */
const MAX_AGE_SECS = 660;

function write(value: string, maxAge: number): void {
	if (typeof document === 'undefined') return;
	const secure = typeof location !== 'undefined' && location.protocol === 'https:';
	document.cookie =
		`${COOKIE}=${encodeURIComponent(value)}; Path=/; Max-Age=${maxAge}; SameSite=Lax` +
		(secure ? '; Secure' : '');
}

/** Park a flow token before handing the browser to an external site. */
export function stashPendingFlow(token: string): void {
	// Hex only — the same shape the pages accept. Refusing anything else
	// keeps a crafted value from riding back in on the return leg, where
	// nothing else would question it.
	if (!/^[0-9a-fA-F]+$/.test(token)) return;
	write(token, MAX_AGE_SECS);
}

/**
 * Read and consume a parked flow token.
 *
 * Clears as it reads: whatever happens next, this token has had its one
 * chance, and a leftover would silently attach a dead pairing to some
 * later sign-in.
 */
export function takeStashedFlow(): string | null {
	if (typeof document === 'undefined') return null;
	const hit = document.cookie
		.split(';')
		.map((c) => c.trim())
		.find((c) => c.startsWith(`${COOKIE}=`));
	write('', 0);
	if (!hit) return null;
	const raw = decodeURIComponent(hit.slice(COOKIE.length + 1));
	return /^[0-9a-fA-F]+$/.test(raw) ? raw : null;
}
