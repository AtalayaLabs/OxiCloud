import { goto } from '$app/navigation';
import { resolve } from '$app/paths';
import { resolveDynamic } from '$lib/utils/appPath';
import type { Pathname } from '$app/types';
import { logout } from '$lib/api/endpoints/auth';
import { setLogoutInProgress } from '$lib/api/client';
import { session } from '$lib/stores/session.svelte';

/**
 * Explicit sign-out, shared by the avatar dropdown, the mobile Settings
 * page and the pairing screens. `?source=logged_out` tells the login page
 * to show the success notice and skip its pointless post-logout session
 * probes.
 *
 * `returnTo` replaces that landing — used when the sign-out is a means to
 * an end rather than the end itself. Switching accounts to finish a
 * NextCloud pairing is the case: the flow token has to survive the logout,
 * or the user signs in as the right account and the pairing they were
 * completing is gone.
 *
 * Note the IdP branch below cannot honour it: an end-session redirect
 * hands the browser to the provider, which returns wherever it was
 * configured to. A continuation crossing an IdP logout is lost, and the
 * client's poll times out as it would if the user had closed the tab.
 */
export async function performLogout(returnTo?: string): Promise<void> {
	// Gate ambient requests before the POST so nothing fires between teardown
	// and the /login mount. Module state survives soft navigation, so a stale
	// reactive fetch still no-ops while the transition runs.
	setLogoutInProgress(true);
	let postLogoutUrl: string | undefined;
	try {
		({ postLogoutUrl } = await logout());
	} catch {
		/* clear locally regardless */
	}
	if (postLogoutUrl) {
		// IdP end-session: a full-page navigation; the SPA reboots on /login.
		window.location.replace(postLogoutUrl);
		return;
	}
	session.reset();
	if (returnTo) {
		// `resolveDynamic` IS `resolve` with the cast a runtime-chosen route
		// needs; the rule cannot follow a helper.
		// eslint-disable-next-line svelte/no-navigation-without-resolve
		await goto(resolveDynamic(returnTo as Pathname));
		return;
	}
	await goto(resolve('/login?source=logged_out'));
}
