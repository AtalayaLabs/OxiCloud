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
/**
 * One minute, and deliberately far shorter than the flow's own ten.
 *
 * This only has to span one navigation — out to the identity provider and
 * back — which takes seconds. Sizing it to the flow instead would leave a
 * usable token parked for ten minutes, where it could attach itself to an
 * unrelated sign-in by the same person on the same machine. A minute is
 * generous for the journey and narrow for everything else, and the token
 * is removed the moment it is consumed regardless.
 */
const MAX_AGE_SECS = 60;

function write(value: string, maxAge: number): void {
	if (typeof document === 'undefined') return;
	const secure = typeof location !== 'undefined' && location.protocol === 'https:';
	document.cookie =
		`${COOKIE}=${encodeURIComponent(value)}; Path=/; Max-Age=${maxAge}; SameSite=Lax` +
		(secure ? '; Secure' : '');
}

/**
 * The same token in `sessionStorage`, as a second copy.
 *
 * **Two mechanisms on purpose.** The cookie alone proved unreliable across
 * a front-channel OIDC logout: the chain runs through the provider's pages
 * and back, and the token did not survive it — the countdown was simply
 * gone on return. `sessionStorage` is scoped to the TAB rather than to a
 * request, so a top-level navigation away and back keeps it whatever the
 * cookie did, while the cookie still covers a return that lands in a
 * fresh tab. Either one is enough; both failing is what we are insuring
 * against.
 *
 * Every access is wrapped: storage throws in a private window, with site
 * data blocked, and during a thumbnail capture, and a lost continuation
 * must never become a thrown error on the login page.
 */
function sessionWrite(value: string | null): void {
	try {
		if (typeof sessionStorage === 'undefined') return;
		if (value === null) {
			sessionStorage.removeItem(COOKIE);
			return;
		}
		// STAMPED, because `sessionStorage` has no expiry of its own and
		// lives as long as the tab. Without this the second carrier would
		// quietly outlive the cookie's one-minute bound and reintroduce
		// exactly the stale-token window that bound exists to close.
		sessionStorage.setItem(COOKIE, JSON.stringify({ t: value, at: Date.now() }));
	} catch {
		/* unavailable or blocked — the cookie is the other half */
	}
}

function sessionRead(): string | null {
	try {
		if (typeof sessionStorage === 'undefined') return null;
		const raw = sessionStorage.getItem(COOKIE);
		if (!raw) return null;
		const { t, at } = JSON.parse(raw) as { t?: unknown; at?: unknown };
		if (typeof t !== 'string' || typeof at !== 'number') return null;
		// Same window as the cookie, enforced here since the store has none.
		if (Date.now() - at > MAX_AGE_SECS * 1000) {
			sessionStorage.removeItem(COOKIE);
			return null;
		}
		return t;
	} catch {
		// Includes a malformed value from an older build: treat it as absent
		// rather than letting a parse error reach the login page.
		return null;
	}
}

/** Park a flow token before handing the browser to an external site. */
export function stashPendingFlow(token: string): void {
	// Hex only — the same shape the pages accept. Refusing anything else
	// keeps a crafted value from riding back in on the return leg, where
	// nothing else would question it.
	if (!/^[0-9a-fA-F]+$/.test(token)) return;
	write(token, MAX_AGE_SECS);
	sessionWrite(token);
}

/**
 * Read a parked flow token WITHOUT consuming it.
 *
 * Deliberately not read-and-clear. The return leg from an identity
 * provider is the slowest, least reliable moment in the whole journey —
 * a full page load, a fresh SPA boot, a `pending-flow` lookup that can
 * fail or arrive before the session is ready — and clearing on read meant
 * any one of those burned the token permanently. The user then came back
 * signed in as the right account with the pairing silently gone, which is
 * exactly what the cookie exists to prevent.
 *
 * The caller clears it once it has actually resolved the flow, so a
 * failure leaves it for the next attempt. Lingering is bounded and
 * harmless: the cookie's own `Max-Age` expires it just after the flow
 * does, and a flow that has expired resolves to nothing, so a leftover
 * cannot attach a live pairing to an unrelated sign-in.
 */
export function peekStashedFlow(): string | null {
	const fromCookie = (() => {
		if (typeof document === 'undefined') return null;
		const hit = document.cookie
			.split(';')
			.map((c) => c.trim())
			.find((c) => c.startsWith(`${COOKIE}=`));
		if (!hit) return null;
		return decodeURIComponent(hit.slice(COOKIE.length + 1));
	})();

	// Either half will do; the cookie first because it also survives a
	// return that lands in a different tab.
	const raw = fromCookie || sessionRead();
	if (!raw) return null;
	// Hex only. The return leg is where a crafted value would arrive with
	// nothing else questioning it.
	return /^[0-9a-fA-F]+$/.test(raw) ? raw : null;
}

/** Drop the parked token, once it has served its purpose. */
export function clearStashedFlow(): void {
	write('', 0);
	sessionWrite(null);
}
