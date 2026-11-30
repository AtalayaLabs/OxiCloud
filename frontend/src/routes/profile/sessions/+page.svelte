<script lang="ts">
	/**
	 * My Profile → Sessions. The admin sessions view, limited to the caller.
	 *
	 * The table is `SessionsTable`, the same component the admin panel
	 * renders — so a column added there appears here, which is the whole
	 * reason it is a component. What differs is this page's authority: it
	 * calls `/api/auth/sessions`, which the server scopes to the caller, and
	 * passes no `showUser` because every row is theirs.
	 */
	import ContentSection from '$lib/components/ContentSection.svelte';
	import SessionsTable from '$lib/components/SessionsTable.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { listOwnSessions, revokeOwnSession } from '$lib/api/endpoints/profile';
	import { confirmDialog } from '$lib/stores/dialogs.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import { session } from '$lib/stores/session.svelte';
	import { ui } from '$lib/stores/ui.svelte';
	import type { SessionSummary } from '$lib/api/types';
	import { onMount } from 'svelte';

	let rows = $state<SessionSummary[]>([]);
	let loading = $state(true);
	let loadError = $state<string | null>(null);
	let revokingId = $state<string | null>(null);

	/**
	 * Show revoked and expired rows. Off by default — the live list is what a
	 * user normally wants — but available, because "was someone else signed
	 * in, and are they gone?" is the one question this page exists to answer,
	 * and it cannot be answered from active rows alone.
	 */
	let includeRevoked = $state(false);

	async function load() {
		loading = true;
		loadError = null;
		try {
			const page = await listOwnSessions({ includeRevoked, limit: 100 });
			rows = page.sessions;
		} catch (e) {
			// Errors surface rather than rendering an empty list: a signed-in
			// caller always has at least the session they are reading this
			// through, so "no sessions" would state something impossible.
			loadError = errorMessage(e);
		} finally {
			loading = false;
		}
	}

	onMount(async () => {
		if (!session.loaded) await session.load();
		await load();
	});

	async function onRevoke(id: string, isCurrent: boolean) {
		// Every row here belongs to the caller, so the escalated wording is
		// not an edge case — one of these rows IS the browser they are
		// clicking in, and revoking it signs them out immediately.
		const ok = await confirmDialog({
			title: isCurrent
				? t('profile.sessions.revoke_current_title', 'Sign out of this browser?')
				: t('profile.sessions.revoke_title', 'Revoke this session?'),
			message: isCurrent
				? t(
						'profile.sessions.revoke_current_body',
						'This is the session you are using right now. Revoking it signs you out immediately and you will have to sign in again.'
					)
				: t(
						'profile.sessions.revoke_body',
						'That browser will be signed out on its next request. Anything it was doing stops.'
					),
			confirmText: t('admin.sessions.revoke', 'Revoke'),
			danger: true
		});
		if (!ok) return;

		revokingId = id;
		try {
			await revokeOwnSession(id);
			if (isCurrent) {
				// The access token is refused on the next request, so there is
				// nothing useful left to render here. Let the session store's
				// own 401 handling take the user to the login screen rather
				// than racing it with a reload.
				ui.notify(t('profile.sessions.revoked_current', 'Signed out of this browser.'), 'success');
			} else {
				ui.notify(t('profile.sessions.revoked', 'Session revoked.'), 'success');
			}
			await load();
		} catch (e) {
			ui.notify(errorMessage(e), 'error');
		} finally {
			revokingId = null;
		}
	}
</script>

<ContentSection title={t('profile.section_sessions', 'Sessions')} filters>
	{#snippet actions()}
		<!--
		  A toggle, not a checkbox: this is a STATE, so the icon shows what is
		  currently shown and the label stays fixed. That inverts the
		  convention the credential list documents, where the icon names the
		  ACTION and the label disambiguates — correct there, because those are
		  two opposed actions rather than one state.

		  `aria-pressed` carries the state for a screen reader, since the label
		  alone cannot.
		-->
		<button
			class="btn btn-secondary"
			type="button"
			aria-pressed={includeRevoked}
			data-testid="profile-sessions-include-revoked-toggle"
			title={t(
				'profile.sessions.include_revoked_hint',
				'Also list sessions that have been revoked or have expired.'
			)}
			onclick={() => {
				includeRevoked = !includeRevoked;
				void load();
			}}
		>
			<Icon name={includeRevoked ? 'eye' : 'eye-slash'} />
			<span>{t('profile.sessions.include_revoked', 'Show revoked')}</span>
		</button>
		<button
			class="btn btn-secondary"
			type="button"
			data-testid="profile-sessions-refresh-btn"
			onclick={() => void load()}
			disabled={loading}
		>
			<Icon name="sync-alt" />
			{loading ? t('common.loading', 'Loading…') : t('admin.sessions.refresh', 'Refresh')}
		</button>
	{/snippet}

	<p class="section-meta">
		<Icon name="shield-alt" />
		<span>
			{t(
				'profile.sessions.intro',
				'Every browser signed in to your account. Revoke anything you do not recognise.'
			)}
		</span>
	</p>

	{#if loadError}
		<EmptyState icon="exclamation-circle" title={loadError} error />
	{:else}
		<SessionsTable {rows} {loading} {revokingId} {onRevoke} testIdPrefix="profile-sessions" />
	{/if}
</ContentSection>
