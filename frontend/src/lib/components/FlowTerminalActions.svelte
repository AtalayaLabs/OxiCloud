<script lang="ts">
	/**
	 * What to offer once a pairing has ended — granted or refused.
	 *
	 * Shared by the success page and the grant page's refused state. Both
	 * reach the same place: the browser holds a real session that the
	 * pairing established, so the user can either use it or shed it. Two
	 * copies would be two chances for "Sign out of this browser" to mean
	 * something different on each.
	 *
	 * Sign-out matters because the pairing LEFT that session behind — which
	 * is exactly what someone on a borrowed or kiosk machine needs to be
	 * able to undo, and it is no less true when they refused the pairing
	 * than when they granted it.
	 */
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import Icon from '$lib/icons/Icon.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { performLogout } from '$lib/auth/logout';

	let { testidPrefix = 'flow-terminal' }: { testidPrefix?: string } = $props();

	let busy = $state(false);

	async function continueToApp() {
		busy = true;
		await goto(resolve('/files'));
	}

	async function signOutHere() {
		busy = true;
		// The shared teardown the avatar menu uses: it gates ambient
		// requests before the POST and handles an IdP end-session redirect,
		// neither of which a local logout would.
		await performLogout();
	}
</script>

<!--
	An opposed pair: continuing keeps the filled accent, signing out is
	quiet. Icon and label on both.
-->
<div class="flow-actions">
	<button
		type="button"
		class="flow-actions__btn flow-actions__btn--primary"
		data-testid={`${testidPrefix}-continue-btn`}
		disabled={busy}
		onclick={continueToApp}
	>
		<Icon name="folder" />
		{t('nextcloud.continue_to_app', 'Continue to OxiCloud')}
	</button>
	<button
		type="button"
		class="flow-actions__btn flow-actions__btn--quiet"
		data-testid={`${testidPrefix}-signout-btn`}
		disabled={busy}
		onclick={signOutHere}
	>
		<Icon name="sign-out-alt" />
		{t('nextcloud.sign_out_here', 'Sign out of this browser')}
	</button>
</div>

<style>
	.flow-actions {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-3);
		align-items: center;
		justify-content: center;
		margin-top: var(--space-4);
	}

	.flow-actions__btn {
		display: inline-flex;
		gap: var(--space-2);
		align-items: center;
		justify-content: center;
		padding: var(--space-2-5) var(--space-5);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		cursor: pointer;
	}

	.flow-actions__btn:disabled {
		opacity: 0.6;
		cursor: default;
	}

	.flow-actions__btn--primary {
		background: var(--color-primary);
		color: var(--color-text-light);
	}

	/* `--color-danger-alt` is the danger FOREGROUND, readable on the page
	   surface. The filled danger tokens pair with `--color-danger-text`;
	   mixing a filled background with this foreground is how a 1.3:1 button
	   shipped once already. */
	.flow-actions__btn--quiet {
		background: transparent;
		color: var(--color-danger-alt);
	}

	.flow-actions__btn--quiet:hover:not(:disabled) {
		background: var(--color-danger-light-bg);
	}
</style>
