<script lang="ts">
	/**
	 * The pairing grant step: which drive, which access, then confirm.
	 *
	 * Reached after login via `?flow=<token>`, or straight away when a
	 * session already exists. Shown for EVERY pairing — the old drive
	 * picker appeared only when a user had two or more drives, so a
	 * single-drive user was minted directly and never saw what was being
	 * granted. That also moves us closer to upstream, whose Login Flow v2
	 * ends on an explicit "Grant access".
	 */
	import '$lib/styles/ported/auth.css';
	import { page } from '$app/state';
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { t } from '$lib/i18n/index.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import ScopePicker from '$lib/components/ScopePicker.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import {
		ceilingByArea,
		parseScopes,
		toScopeString,
		type ParsedScope
	} from '$lib/utils/scopeAreas';
	import {
		grantPendingFlow,
		OtherBrowserError,
		pendingFlowOptions
	} from '$lib/api/endpoints/pendingFlow';
	import type { PendingFlowOptionsDto } from '$lib/api/generated/openapi/types.gen';

	// Hex only — the token goes into a request path, and rejecting anything
	// else here keeps a malformed value from reaching the server at all.
	const token = $derived(page.url.searchParams.get('flow') ?? '');
	const validToken = $derived(/^[0-9a-fA-F]+$/.test(token));

	let options = $state<PendingFlowOptionsDto | null>(null);
	let selectedDrive = $state<string | null>(null);
	let scopes = $state<ParsedScope[]>([]);
	let busy = $state(false);
	let error = $state<string | null>(null);
	/** Set once the user has been told the request came from elsewhere. */
	let confirmedOtherBrowser = $state(false);

	const ceiling = $derived(ceilingByArea(serverConfig.auth.credential_scopes?.app_password));

	/**
	 * How the client identifies itself, for the user to recognise.
	 *
	 * From the agent captured on the BACKCHANNEL at initiate — the client's
	 * own request. This browser's agent would say Chrome.
	 */
	const clientLabel = $derived(
		options?.client_name ?? options?.client_user_agent ?? t('nextcloud.unknown_client', 'A client')
	);

	const minutesLeft = $derived(options ? Math.max(1, Math.round(options.expires_in_secs / 60)) : 0);

	onMount(async () => {
		if (!validToken) {
			error = t('nextcloud.invalid_token', 'Invalid session token.');
			return;
		}
		try {
			const o = await pendingFlowOptions(token);
			options = o;
			// Home first from the server, so index 0 is the sensible default.
			selectedDrive = o.drives[0]?.id ?? null;
			// Preselected from the client's agent, capped by the ceiling. An
			// unrecognised client gets everything an app password may hold,
			// never a narrower guess.
			scopes = parseScopes(o.suggested_scopes);
		} catch {
			// Expired is the common case, and it cannot be retried here: the
			// client polls the OLD token, and nothing can tell it about a new
			// one. So the only honest instruction is to start again there.
			error = t(
				'nextcloud.flow_expired',
				'This request has expired. Start again from your Nextcloud client.'
			);
		}
	});

	async function grant() {
		busy = true;
		error = null;
		try {
			await grantPendingFlow(token, {
				driveId: selectedDrive ?? undefined,
				scopes: scopes.length > 0 ? toScopeString(scopes) : undefined,
				confirmedOtherBrowser
			});
			await goto(resolve('/nextcloud/success'), { replaceState: true });
		} catch (e) {
			if (e instanceof OtherBrowserError) {
				// Ask, do not refuse: a cleared cookie produces the same
				// signal as a genuinely different browser, and the user is
				// the only one who knows which it was.
				confirmedOtherBrowser = false;
				error = t(
					'nextcloud.other_browser',
					'This request was started somewhere else. Only continue if you started it.'
				);
			} else {
				error = t('nextcloud.grant_failed', 'Could not complete the request.');
			}
		} finally {
			busy = false;
		}
	}
</script>

<svelte:head><title>{t('nextcloud.grant_title', 'Grant access')}</title></svelte:head>

<div class="auth-container">
	<div class="auth-panel">
		<h1 class="auth-title">{t('nextcloud.grant_title', 'Grant access')}</h1>

		{#if error}
			<p class="auth-error" role="alert" data-testid="nextcloud-grant-error">{error}</p>
		{/if}

		{#if options}
			<p class="auth-subtitle">
				{t('nextcloud.grant_subtitle_client', 'Connecting')}
				<strong data-testid="nextcloud-grant-client">{clientLabel}</strong>
			</p>

			<!--
				Shown because the email path can easily outlive the flow: the
				link stays valid for hours while the pairing request does not.
				An expired one cannot be recovered here, so the deadline is the
				only warning that helps.
			-->
			<p class="auth-hint" data-testid="nextcloud-grant-deadline">
				{t('nextcloud.grant_expires', 'This request expires in')}
				{minutesLeft}
				{t('nextcloud.grant_minutes', 'minutes')}
			</p>

			{#if !options.browser_matches}
				<!--
					The request was opened in a different browser — or this one
					lost its cookie, which is indistinguishable. In Login Flow
					v2 whoever holds the token can be granted, so completing
					silently here would make a shared link a one-click
					credential handover.
				-->
				<label class="auth-confirm" data-testid="nextcloud-grant-confirm">
					<input type="checkbox" bind:checked={confirmedOtherBrowser} />
					<span>
						{t(
							'nextcloud.confirm_other_browser',
							'This request was started on another device or browser. I started it.'
						)}
					</span>
				</label>
			{/if}

			{#if options.drives.length > 1}
				<fieldset class="auth-fieldset">
					<legend>{t('nextcloud.choose_drive', 'Which drive?')}</legend>
					{#each options.drives as drive (drive.id)}
						<label class="auth-drive-option">
							<input
								type="radio"
								name="drive"
								value={drive.id}
								checked={selectedDrive === drive.id}
								onchange={() => (selectedDrive = drive.id)}
								data-testid={`nextcloud-grant-drive-${drive.id}`}
							/>
							<span class="auth-drive-name">{drive.name}</span>
							{#if drive.is_home}
								<span class="auth-drive-badge">{t('nextcloud.home', 'Home')}</span>
							{/if}
						</label>
					{/each}
				</fieldset>
			{/if}

			<fieldset class="auth-fieldset">
				<legend>{t('nextcloud.choose_access', 'What may it reach?')}</legend>
				<!-- The same picker as the profile page and the device screen. -->
				<ScopePicker grantable={ceiling} bind:value={scopes} />
			</fieldset>

			<button
				class="auth-submit"
				data-testid="nextcloud-grant-btn"
				disabled={busy || (!options.browser_matches && !confirmedOtherBrowser)}
				onclick={grant}
			>
				<Icon name="check" />
				{t('nextcloud.grant_btn', 'Grant access')}
			</button>
		{:else if !error}
			<p>{t('common.loading', 'Loading…')}</p>
		{/if}
	</div>
</div>

<style>
	.auth-fieldset {
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		padding: var(--space-3);
		margin: 0 0 var(--space-3);
	}

	.auth-confirm {
		display: flex;
		gap: var(--space-2);
		align-items: flex-start;
		margin: 0 0 var(--space-3);
		padding: var(--space-2) var(--space-3);
		border-radius: var(--radius-md);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		font-size: var(--text-sm);
	}

	.auth-hint {
		color: var(--text-secondary);
		font-size: var(--text-sm);
	}
</style>
