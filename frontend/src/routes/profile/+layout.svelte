<script lang="ts">
	/**
	 * My Profile's layout. It carries no chrome — the sidebar menu comes from
	 * `AppShell` (`PROFILE_LINKS`, swapped in by URL prefix) and each section
	 * renders its own `ContentSection`.
	 *
	 * What it does carry is the ROUTING of the query parameters that aim at
	 * this area from outside, because three of them belong to the
	 * Authentication section while every caller sends them to `/profile`:
	 *
	 *   ?forcePasswordChange=1&next=…   the 403 `PasswordChangeRequired`
	 *                                   interceptor in `api/transport.ts` and
	 *                                   the nav guard in the root layout
	 *   ?linked=1                       OIDC link succeeded (server redirect)
	 *   ?link_error=<reason>            OIDC link refused (server redirect)
	 *
	 * Redirecting here rather than changing the emitters is deliberate: a
	 * bookmark, an in-flight redirect from an older build, and a server that
	 * has not been restarted all still aim at `/profile`. Those three keep
	 * working for as long as this layout does, which is the point of putting
	 * the hop in one place.
	 *
	 * `next` is carried along untouched — it is consumed by the password form
	 * after a successful change, and dropping it here would send the user to
	 * /files instead of back where they were interrupted.
	 */
	import { page } from '$app/state';
	import { goto } from '$app/navigation';
	import { appPath, resolveDynamic } from '$lib/utils/appPath';
	import type { Pathname } from '$app/types';
	import type { Snippet } from 'svelte';

	let { children }: { children: Snippet } = $props();

	/** Parameters whose meaning lives in the Authentication section. */
	const AUTH_SECTION_PARAMS = ['forcePasswordChange', 'linked', 'link_error'];

	$effect(() => {
		// Only the section index hops. A parameter arriving on a sub-section is
		// already where it belongs — and redirecting from a sub-section could
		// loop.
		if (appPath(page.url.pathname) !== '/profile') return;
		if (!AUTH_SECTION_PARAMS.some((p) => page.url.searchParams.has(p))) return;

		// `replaceState` so Back does not bounce the user through the hop, and
		// the search string is passed through verbatim: the destination reads
		// these parameters itself, including `next`.
		//
		// `resolveDynamic` IS `resolve` with the cast a runtime-chosen route
		// needs — see its doc in appPath.ts — and the query is appended after
		// resolution, since `resolve` takes a route, not a URL.
		const href = resolveDynamic('/profile/authentication' as Pathname) + page.url.search;
		// `href` is resolved on the line above, but the rule cannot follow a
		// helper, so it has to be told. The directive must sit on the line
		// DIRECTLY above the call — a wrapped explanation between the two
		// silently detaches it.
		// eslint-disable-next-line svelte/no-navigation-without-resolve
		void goto(href, { replaceState: true });
	});
</script>

{@render children()}
