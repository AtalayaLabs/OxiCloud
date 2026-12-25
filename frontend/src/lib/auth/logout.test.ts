import { beforeEach, expect, it, vi } from 'vitest';

// The transport captures `fetch` at import time, so stub it before the imports.
const network = vi.hoisted(() => {
	const fetch = vi.fn<typeof globalThis.fetch>();
	globalThis.fetch = fetch;
	return fetch;
});
const goto = vi.hoisted(() => vi.fn());
vi.mock('$app/navigation', () => ({ goto }));
vi.mock('$lib/auth/dpop-proof', async (importOriginal) => ({
	...(await importOriginal<typeof import('$lib/auth/dpop-proof')>()),
	buildDpopProof: vi.fn(async () => null)
}));

import { setLogoutInProgress } from '$lib/api/client';
import { performLogout } from './logout';

/** Paths requested, in order; `reply` decides each response. */
function serve(reply: (path: string, calls: string[]) => Response): string[] {
	const calls: string[] = [];
	network.mockImplementation(async (input) => {
		const url = input instanceof Request ? input.url : String(input);
		const path = new URL(url, location.origin).pathname;
		calls.push(path);
		return reply(path, calls);
	});
	return calls;
}

beforeEach(() => {
	network.mockReset();
	goto.mockReset();
	setLogoutInProgress(false);
});

// #241: the server refused the sign-out (expired access token, or no CSRF
// cookie), the SPA said "signed out", and the live refresh cookie logged the
// user back in on the next page load.
it.each([401, 403])('refreshes and signs out again when the server answers %i', async (status) => {
	const calls = serve((path, seen) =>
		path === '/api/auth/logout' && !seen.includes('/api/auth/refresh')
			? Response.json({ error: 'refused' }, { status })
			: Response.json({})
	);
	await performLogout();
	expect(calls).toEqual(['/api/auth/logout', '/api/auth/refresh', '/api/auth/logout']);
	expect(goto).toHaveBeenCalledWith('/login?source=logged_out');
});

it('gives up after one refresh when the session is already dead', async () => {
	const calls = serve(() => Response.json({ error: 'expired' }, { status: 401 }));
	await performLogout();
	expect(calls).toEqual(['/api/auth/logout', '/api/auth/refresh']);
	expect(goto).toHaveBeenCalledWith('/login?source=logged_out');
});

it('does not refresh after a successful sign-out', async () => {
	const calls = serve(() => Response.json({}));
	await performLogout();
	expect(calls).toEqual(['/api/auth/logout']);
});
