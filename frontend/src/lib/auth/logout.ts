import { goto } from '$app/navigation';
import { resolve } from '$app/paths';
import { logout } from '$lib/api/endpoints/auth';
import { setLogoutInProgress } from '$lib/api/client';
import { session } from '$lib/stores/session.svelte';

/**
 * Tear the local session down WITHOUT navigating.
 *
 * Returns the IdP end-session URL when the session was federated, leaving
 * the caller to decide whether to follow it. That decision is the whole
 * reason this is separate from `performLogout`: following it hands the
 * browser to the provider, so anything the page was in the middle of —
 * a NextCloud pairing carried in `?flow=` — is gone.
 *
 * The teardown gate is left ON, as `performLogout` leaves it: a successful
 * login clears it (`session.setUser`), and the login POST itself is exempt
 * via `AUTH_PRIMITIVES`, so a logout → login inside one SPA session works.
 */
export async function clearLocalSession(): Promise<{ postLogoutUrl?: string }> {
	// Gate ambient requests before the POST so nothing fires between
	// teardown and whatever the caller does next.
	setLogoutInProgress(true);
	let postLogoutUrl: string | undefined;
	try {
		({ postLogoutUrl } = await logout());
	} catch {
		/* clear locally regardless */
	}
	session.reset();
	return { postLogoutUrl };
}

/**
 * Explicit sign-out, shared by the avatar dropdown and the mobile Settings
 * page. `?source=logged_out` tells the login page to show the success notice
 * and skip its pointless post-logout session probes.
 */
export async function performLogout(): Promise<void> {
	const { postLogoutUrl } = await clearLocalSession();
	if (postLogoutUrl) {
		// IdP end-session: a full-page navigation; the SPA reboots on /login.
		window.location.replace(postLogoutUrl);
		return;
	}
	await goto(resolve('/login?source=logged_out'));
}
