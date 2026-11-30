<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import Icon from '$lib/icons/Icon.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { performLogout } from '$lib/auth/logout';

	// Pairing now always leaves a real signed-in session in this browser —
	// including on the SSO path, which never used to establish one (the
	// OIDC callback returned before session issuance and minted the
	// credential itself). So there is something to offer besides closing
	// the tab.
	const signedIn = $derived(session.user !== null);
	let busy = $state(false);

	function closeWindow() {
		window.close();
	}

	async function continueToApp() {
		busy = true;
		await goto(resolve('/files'));
	}

	async function signOutHere() {
		busy = true;
		// The shared teardown — the same one the avatar menu uses. It gates
		// ambient requests before the POST and handles an IdP end-session
		// redirect, neither of which a hand-rolled logout here would do.
		await performLogout();
	}

	onMount(() => {
		// **Auto-close only when there is nothing to decide.** NC clients get
		// their credentials through the LFv2 poll backchannel, so for an
		// anonymous landing this tab is pure confirmation and closing it is
		// a kindness. But snatching the tab away from someone who has just
		// been offered two choices is not a kindness — it removes the choice
		// before it can be read.
		if (signedIn) return;
		const timer = setTimeout(closeWindow, 3000);
		return () => clearTimeout(timer);
	});
</script>

<svelte:head><title>{t('nextcloud.success_title', 'Access granted')} · OxiCloud</title></svelte:head
>

<main class="nc-status">
	<Icon name="check" class="nc-status__icon nc-status__icon--ok" />
	<h1>{t('nextcloud.success_title', 'Access granted')}</h1>
	<p>{t('nextcloud.success_body', 'You can now return to your application — it is connected.')}</p>
	{#if signedIn}
		<!--
			Both actions carry an icon AND a label, and neither is green:
			continuing is the affirmative path (accent), signing out is its
			opposite. Sign-out matters on a shared or kiosk machine — the
			pairing just left a live session behind, which is exactly the
			thing someone borrowing a computer needs to be able to undo.
		-->
		<div class="nc-status__actions">
			<button
				type="button"
				class="nc-status__action nc-status__action--primary"
				data-testid="nextcloud-success-continue-btn"
				disabled={busy}
				onclick={continueToApp}
			>
				<Icon name="folder" />
				{t('nextcloud.continue_to_app', 'Continue to OxiCloud')}
			</button>
			<button
				type="button"
				class="nc-status__action nc-status__action--quiet"
				data-testid="nextcloud-success-signout-btn"
				disabled={busy}
				onclick={signOutHere}
			>
				<Icon name="sign-out-alt" />
				{t('nextcloud.sign_out_here', 'Sign out of this browser')}
			</button>
		</div>
	{:else}
		<button
			type="button"
			class="nc-status__action"
			data-testid="nextcloud-success-close-btn"
			onclick={closeWindow}
		>
			{t('nextcloud.close_window', 'Close Window')}
		</button>
	{/if}
</main>

<style>
	.nc-status {
		/* `base/reset.css` sets `body { display: flex }`. Public
		   `/nextcloud/*` routes render children directly (bypassing
		   AppShell), so <main> is a flex item on the body's row axis
		   and needs to claim the full slot for its own centering to
		   land in the viewport middle. */
		flex: 1;
		min-height: 100dvh;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: 1rem;
		text-align: center;
		padding: 2rem 1rem;
	}

	:global(.nc-status__icon) {
		font-size: 3rem;
	}

	:global(.nc-status__icon--ok) {
		color: var(--color-success-text);
	}

	.nc-status__action {
		display: inline-flex;
		gap: 0.5rem;
		align-items: center;
		justify-content: center;
		margin-top: 0.5rem;
		padding: 0.5rem 1.25rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-primary);
		color: var(--color-text-light);
		cursor: pointer;
	}

	.nc-status__action:disabled {
		opacity: 0.6;
		cursor: default;
	}

	.nc-status__actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.75rem;
		align-items: center;
		justify-content: center;
	}

	/* The quiet half of an opposed pair: continuing is the affirmative
	   action and keeps the filled accent, so signing out must not compete
	   with it as a second filled button.

	   `--color-danger-alt` is the danger FOREGROUND, readable on the page
	   surface. The filled danger tokens (`--color-danger-bg`,
	   `--color-danger-bg-hover`) go with `--color-danger-text`; pairing a
	   filled background with this foreground is how a 1.3:1 button got
	   shipped once already. */
	.nc-status__action--quiet {
		border-color: var(--color-border);
		background: transparent;
		color: var(--color-danger-alt);
	}

	.nc-status__action--quiet:hover:not(:disabled) {
		background: var(--color-danger-light-bg);
	}
</style>
