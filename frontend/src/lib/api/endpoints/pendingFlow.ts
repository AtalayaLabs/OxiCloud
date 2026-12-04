/**
 * Pending-flow continuation: what a login should resume after it finishes.
 *
 * A pending flow is a job started elsewhere that needs the user to be
 * signed in before it can complete. Today the only kind is a NextCloud
 * client pairing; a later one might issue an API key or authorise
 * something else.
 *
 * **The destination comes from `FLOW_DESTINATIONS`, never from the
 * server.** The caller supplies only a token, the server says only what
 * KIND of flow it is, and this module maps that to a route. So nothing a
 * caller sends can aim the browser — which is the whole reason the
 * continuation is a token plus a kind rather than a redirect carrying a
 * path.
 */
import {
	describePendingFlow as sdkDescribePendingFlow,
	pendingFlowOptions as sdkPendingFlowOptions,
	grantPendingFlow as sdkGrantPendingFlow,
	denyPendingFlow as sdkDenyPendingFlow
} from '../generated/openapi/sdk.gen';
import type {
	PendingFlowDto,
	PendingFlowOptionsDto,
	PendingFlowGrantedDto
} from '../generated/openapi/types.gen';

/**
 * Where each flow kind continues after login.
 *
 * A CLOSED map, deliberately: the destination set is enumerable here, so
 * adding a kind is a visible change to this file rather than something the
 * server can introduce at runtime. An unknown kind resolves to `null` and
 * the caller falls back to its normal landing page — a flow we do not
 * understand must not strand the user.
 */
const FLOW_DESTINATIONS: Record<string, (token: string) => string> = {
	nextcloud_pairing: (token) => `/nextcloud/grant?flow=${encodeURIComponent(token)}`
};

/** The route a flow continues at, or `null` for a kind we do not know. */
export function flowDestination(kind: string, token: string): string | null {
	return FLOW_DESTINATIONS[kind]?.(token) ?? null;
}

/**
 * What a pending flow is, before the user has signed in.
 *
 * Public, because the caller is mid-login. Returns `null` for an unknown or
 * EXPIRED flow — which must be presented as "start again from your client",
 * never as a retry here: the client polls the old token and there is no
 * front-channel to tell it about a new one.
 */
export async function describePendingFlow(token: string): Promise<PendingFlowDto | null> {
	try {
		return await sdkDescribePendingFlow({ path: { token }, throwOnError: true });
	} catch {
		return null;
	}
}

/** Drives, suggested scopes and the browser check for the grant step. */
export async function pendingFlowOptions(token: string): Promise<PendingFlowOptionsDto> {
	try {
		return await sdkPendingFlowOptions({ path: { token }, throwOnError: true });
	} catch (e) {
		const err = e as { response?: { status?: number } };
		throw new Error(`pending flow options failed: ${err.response?.status ?? 0}`, { cause: e });
	}
}

/**
 * Thrown when the account cannot hold a usable credential.
 *
 * `users.username` is optional: an email-only registration leaves it
 * unset, and Basic auth resolves an identifier by username and nothing
 * else — so a credential minted for such an account would authenticate
 * nowhere. The server refuses rather than handing one over.
 *
 * Its own type because the message has to be ACTIONABLE. Collapsed into
 * the generic failure it reads "could not complete the request", which
 * tells the user nothing about the one thing that would fix it.
 */
export class NoUsernameError extends Error {
	constructor() {
		super('account has no username');
		this.name = 'NoUsernameError';
	}
}

/** Thrown when the grant needs an explicit cross-browser confirmation. */
export class OtherBrowserError extends Error {
	constructor() {
		super('pending flow started in another browser');
		this.name = 'OtherBrowserError';
	}
}

/**
 * Complete a pairing.
 *
 * A 409 means the server wants `confirmedOtherBrowser` — the request was
 * started in a different browser, so completing it silently would make a
 * shared link a one-click credential handover. Surfaced as a distinct error
 * so the caller shows a confirmation rather than a generic failure.
 */
export async function grantPendingFlow(
	token: string,
	body: { driveId?: string; scopes?: string; confirmedOtherBrowser?: boolean }
): Promise<PendingFlowGrantedDto> {
	try {
		return await sdkGrantPendingFlow({
			path: { token },
			body: {
				drive_id: body.driveId ?? null,
				scopes: body.scopes ?? null,
				confirmed_other_browser: body.confirmedOtherBrowser ?? false
			},
			throwOnError: true
		});
	} catch (e) {
		// Switch on `error_type`, never on the message: the server's text is
		// English and not for display — the SPA renders its own localised
		// string (see `interfaces/errors.rs`). The SDK throws the parsed
		// body, so it is read straight off `data`.
		const err = e as {
			response?: { status?: number };
			data?: { error_type?: string };
		};
		if (err.data?.error_type === 'AccountHasNoUsername') throw new NoUsernameError();
		if (err.response?.status === 409) throw new OtherBrowserError();
		throw new Error(`pending flow grant failed: ${err.response?.status ?? 0}`, { cause: e });
	}
}

/**
 * Refuse a pairing.
 *
 * **Revokes the flow server-side**, rather than just navigating away.
 * Walking away leaves the token live for the rest of its TTL, completable
 * by anyone still holding it; refusing closes that window at once.
 *
 * Never throws. The user refused — surfacing a failure would leave them on
 * a consent screen with nothing to do, and the flow expires on its own
 * regardless.
 */
export async function denyPendingFlow(token: string): Promise<void> {
	try {
		await sdkDenyPendingFlow({ path: { token }, throwOnError: true });
	} catch {
		/* refused either way; the flow expires on its own */
	}
}
