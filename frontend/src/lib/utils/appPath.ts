import { base, resolve } from '$app/paths';
import type { Pathname } from '$app/types';

/**
 * The app-route pathname of a document pathname: strips the deployment
 * base path (`kit.paths.base`) so the result can be compared against
 * route-style literals (`/login`, `/admin`, `PUBLIC_PREFIXES`) and safely
 * re-prefixed later via `resolve()`/`goto`. Without this, every such
 * comparison silently fails under a subpath deployment — e.g. the auth
 * guard treats `/oxicloud/login` as a protected route and bounces it to
 * `/login?redirect=…` in an endless navigation loop.
 *
 * Identity at the root (`base === ''`) and for pathnames outside the base.
 */
export function appPath(pathname: string): string {
	if (base && (pathname === base || pathname.startsWith(`${base}/`))) {
		return pathname.slice(base.length) || '/';
	}
	return pathname;
}

/**
 * `resolve()` for a route chosen at RUNTIME rather than written as a literal.
 *
 * `resolve` is overloaded once per route so that a literal gets its params
 * type-checked. That is the right trade for `resolve('/files/[...path]')`,
 * but it means TypeScript has to match a call against every overload — and it
 * gives up once the union grows past an internal limit. Adding the `/player`
 * route crossed that line, and five unrelated call sites that pass a
 * `Pathname` variable (post-login redirect targets, the hash-URL migration)
 * stopped compiling at once.
 *
 * So the cast lives here, with the explanation, instead of being repeated at
 * each site with none. It casts the FUNCTION rather than the argument, which
 * sidesteps overload resolution altogether — casting the argument (to `never`
 * or to one route) still leaves TypeScript picking among the overloads, and
 * it picks badly. The value is a real `Pathname` either way, which is what
 * the signature actually requires.
 */
export function resolveDynamic(path: Pathname): string {
	return (resolve as (p: Pathname) => string)(path);
}

/** Prefix root-relative paths once for subpath deployments. */
export function withBase(path: string): string {
	if (!base || !path.startsWith('/') || path === base || path.startsWith(`${base}/`)) {
		return path;
	}
	return base + path;
}

/**
 * Validate a post-login (or post-anything) return-to target.
 *
 * Returns a same-origin `path?query#hash` string, or `null` when the
 * candidate is not safe to navigate to.
 *
 * **Parsed, not pattern-matched.** The two call sites this replaces both
 * used `raw.startsWith('/')`, which accepts `//evil.com` — a
 * protocol-relative URL, and therefore cross-origin. Browsers also
 * normalise backslashes in some contexts, so `/\evil.com` and `/\/evil.com`
 * are candidates too. Enumerating those tricks is a losing game; resolving
 * the candidate against our own origin and comparing origins is not.
 *
 * Why it matters more than a usual open redirect: this value can carry a
 * CONTINUATION. A NextCloud pairing passes
 * `?redirect=/nextcloud/grant?flow=<token>`, so a target that escapes
 * same-origin would not merely send the user elsewhere — it would hand the
 * destination a pairing it can complete.
 *
 * Query and fragment are preserved deliberately: the pairing continuation
 * lives in the query string, so stripping it would break the feature this
 * exists to make safe.
 */
export function safeRedirectTarget(raw: string | null | undefined): string | null {
	if (!raw) return null;

	let decoded: string;
	try {
		decoded = decodeURIComponent(raw);
	} catch {
		// A malformed escape is not a path we are willing to guess at.
		return null;
	}

	// Must be root-relative to begin with: an absolute URL that happens to
	// be same-origin is still not something a caller should be handing us,
	// and allowing it widens the surface for no gain.
	if (!decoded.startsWith('/')) return null;

	// Backslashes never appear in a legitimate in-app path and are a known
	// normalisation trick. Reject rather than rewrite.
	if (decoded.includes('\\')) return null;

	let url: URL;
	try {
		url = new URL(decoded, window.location.origin);
	} catch {
		return null;
	}

	// The check that actually holds: whatever the candidate claimed, where
	// does it RESOLVE to? `//evil.com` resolves to evil.com's origin.
	if (url.origin !== window.location.origin) return null;

	return `${url.pathname}${url.search}${url.hash}`;
}
