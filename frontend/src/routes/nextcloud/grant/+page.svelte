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
	import { useCountdown } from '$lib/composables/useCountdown.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import ScopePicker from '$lib/components/ScopePicker.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import {
		ceilingByArea,
		groupScopesByAccess,
		parseScopes,
		toScopeString,
		type ParsedScope
	} from '$lib/utils/scopeAreas';
	import {
		denyPendingFlow,
		grantPendingFlow,
		NoUsernameError,
		OtherBrowserError,
		pendingFlowOptions
	} from '$lib/api/endpoints/pendingFlow';
	import FlowTerminalActions from '$lib/components/FlowTerminalActions.svelte';
	import type { PendingFlowOptionsDto } from '$lib/api/generated/openapi/types.gen';

	// Hex only — the token goes into a request path, and rejecting anything
	// else here keeps a malformed value from reaching the server at all.
	const token = $derived(page.url.searchParams.get('flow') ?? '');
	const validToken = $derived(/^[0-9a-fA-F]+$/.test(token));

	let options = $state<PendingFlowOptionsDto | null>(null);
	let selectedDrive = $state<string | null>(null);
	let scopes = $state<ParsedScope[]>([]);
	let busy = $state(false);
	/** Set once the user has refused; the form is replaced by the outcome. */
	let refused = $state(false);
	let error = $state<string | null>(null);
	/** Set once the user has been told the request came from elsewhere. */
	let confirmedOtherBrowser = $state(false);
	/**
	 * The access list starts FOLDED.
	 *
	 * Almost nobody edits scopes — they came here to connect a client, and
	 * the preselection is already what that client needs. So the default
	 * view states what is being granted in two lines and gets out of the
	 * way; unfolding is for the few who want to narrow it.
	 *
	 * Folded still SHOWS the grant. Hiding it behind the button would make
	 * this a consent screen that does not say what it is consenting to.
	 */
	let editingScopes = $state(false);

	/**
	 * The same grouped summary the credential list uses — one row per
	 * access level, areas named, the picker's own icons. Reused rather than
	 * reworded so the consent step and the list that outlives it cannot
	 * describe the same credential differently.
	 */
	const scopeSummary = $derived(groupScopesByAccess(toScopeString(scopes)));

	const ceiling = $derived(ceilingByArea(serverConfig.auth.credential_scopes?.app_password));

	/**
	 * Is the chosen drive the user's default one?
	 *
	 * Decides whether the credential gets a chroot marker at all — see the
	 * comment on `driveId` in `grant()` for why marking the home drive
	 * breaks every subsequent request.
	 */
	const homeSelected = $derived(
		options?.drives.find((d) => d.id === selectedDrive)?.is_home ?? false
	);

	/**
	 * How the client identifies itself, for the user to recognise.
	 *
	 * From the agent captured on the BACKCHANNEL at initiate — the client's
	 * own request. This browser's agent would say Chrome.
	 */
	const clientLabel = $derived(
		options?.client_name ?? options?.client_user_agent ?? t('nextcloud.unknown_client', 'A client')
	);

	// Shared with the login page, which shows the same deadline while the
	// user is still signing in.
	const clock = useCountdown();
	const expired = $derived(clock.expired);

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
			clock.start(o.expires_in_secs);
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

	async function deny() {
		busy = true;
		// Revoked server-side before anything is shown, so the token stops
		// being completable the moment the user says no.
		await denyPendingFlow(token);
		refused = true;
		busy = false;
	}

	async function grant() {
		busy = true;
		error = null;
		try {
			await grantPendingFlow(token, {
				// **Omitted for the home drive, deliberately.** A drive id
				// puts a `~{uuid}` chroot marker in the Basic-auth login
				// name, and `SharedNcSession` then requires the DAV path's
				// user segment to equal that whole composite. A real client
				// asks for `/remote.php/dav/files/<user>/` — it is never
				// told the composite (OCS reports `user@drivename`) and an
				// already-configured account keeps the plain name it was
				// set up with. So marking the DEFAULT drive produces a
				// credential that authenticates and is then refused 403 on
				// every request.
				//
				// The server-side picker encoded this too: it passed `None`
				// both for the single-drive shortcut AND for the home
				// choice. Sending it unconditionally is what broke pairing.
				driveId: homeSelected ? undefined : (selectedDrive ?? undefined),
				scopes: scopes.length > 0 ? toScopeString(scopes) : undefined,
				confirmedOtherBrowser
			});
			await goto(resolve('/nextcloud/success'), { replaceState: true });
		} catch (e) {
			if (e instanceof NoUsernameError) {
				// Actionable, because there IS an action: the account needs a
				// username before any client can authenticate with it. The
				// generic failure would leave the user re-clicking Grant.
				error = t(
					'nextcloud.needs_username',
					'This account has no username, so a client cannot sign in with it. Add a username in your profile, then try again.'
				);
			} else if (e instanceof OtherBrowserError) {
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

		{#if refused}
			<!--
				Terminal, and deliberately plain about what happened: the
				client will simply time out, because Login Flow v2 has no
				"denied" reply and its poll answers 404 for pending and for
				gone alike. Saying "the client will stop waiting" is honest;
				claiming it was told would not be.
			-->
			<p class="auth-subtitle" data-testid="nextcloud-grant-refused">
				{t(
					'nextcloud.refused_body',
					'Request refused. Nothing was connected, and this request can no longer be used.'
				)}
			</p>
			<FlowTerminalActions testidPrefix="nextcloud-refused" />
		{:else if options}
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
			<p
				class="auth-hint"
				class:auth-hint--expired={expired}
				data-testid="nextcloud-grant-deadline"
			>
				{#if expired}
					{t(
						'nextcloud.grant_expired_inline',
						'This request has expired. Start again from your client.'
					)}
				{:else}
					{t('nextcloud.grant_expires_in', 'Expires in')}
					<span class="auth-hint__clock">{clock.label}</span>
				{/if}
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
				<legend>{t('nextcloud.scopes_restriction', 'Scopes restriction')}</legend>
				<!--
					One line, inside the area, because "Scopes restriction" names
					the control without saying what it does. A consent step that
					needs the user to understand a limit has to state the limit.
				-->
				<p class="auth-hint auth-hint--tight">
					{t(
						'nextcloud.scopes_restriction_help',
						'This client can only reach the areas listed here.'
					)}
				</p>
				{#if editingScopes}
					<!-- The same picker as the profile page and the device screen. -->
					<ScopePicker grantable={ceiling} bind:value={scopes} />
				{:else}
					<ul class="scope-summary" data-testid="nextcloud-grant-scope-summary">
						{#each scopeSummary as group (group.access)}
							<li class="scope-summary__row">
								<Icon name={group.icon} />
								<span>{group.areas.join(', ')}</span>
							</li>
						{/each}
						{#if scopeSummary.length === 0}
							<li class="scope-summary__row scope-summary__row--empty">
								{t('scopes.not_granted', 'Not granted')}
							</li>
						{/if}
					</ul>
					<button
						type="button"
						class="scope-summary__edit"
						data-testid="nextcloud-grant-scope-edit"
						onclick={() => (editingScopes = true)}
					>
						<Icon name="sliders-h" />
						{t('nextcloud.change_access', 'Change')}
					</button>
				{/if}
			</fieldset>

			<!--
				An opposed pair, not a lone affirmative. A consent screen with
				only "Grant" is not really asking: the refusal has to be as
				reachable as the approval, and it has to DO something —
				`deny` revokes the flow rather than navigating away, so the
				token stops being completable the moment the user says no.

				Red for refuse, accent for grant, icon and label on both.
			-->
			<div class="auth-decide">
				<button
					class="auth-button"
					data-testid="nextcloud-grant-btn"
					disabled={busy || expired || (!options.browser_matches && !confirmedOtherBrowser)}
					onclick={grant}
				>
					<Icon name="check" />
					{t('nextcloud.grant_btn', 'Grant access')}
				</button>
				<button
					type="button"
					class="auth-decide__deny"
					data-testid="nextcloud-deny-btn"
					disabled={busy}
					onclick={deny}
				>
					<Icon name="ban" />
					{t('nextcloud.deny_btn', 'Deny')}
				</button>
			</div>
		{:else if !error}
			<p>{t('common.loading', 'Loading…')}</p>
		{/if}
	</div>
</div>

<style>
	/* The shared panel is 420px — right for a login form, too narrow for a
	   drive list beside three-segment access switches, which wrap into an
	   unreadable column at that width. */

	/* `body` is `height: 100dvh; overflow: hidden` (base/reset.css), so the
	   page itself can never scroll — the scroll has to live here.
	   `align-items: center` additionally CLIPS an overflowing child instead
	   of pushing it below the fold, which is what made the Grant button
	   unreachable.
	   
	   Top-aligned rather than centred-with-`margin: auto`. That trick keeps
	   a short panel centred, but once the panel is taller than the viewport
	   the resolved top margin leaves content ABOVE the scroll origin, so the
	   header could not be scrolled back to after unfolding the scope list.
	   This page is a long form in its usual state, so vertical centring is
	   the thing worth giving up to make the whole panel always reachable. */
	.auth-container {
		/* BLOCK, not flex. The shared container is
		   `display: flex; align-items: center; justify-content: center`,
		   and every attempt to keep that while making it scroll left the
		   panel's top above the scroll origin — reachable by scrolling down
		   to the Grant button, never back up to the first drive.
		   
		   A block container has no cross-axis centring to clip: the panel is
		   an ordinary block at the top of a scrollable box, and
		   `.auth-panel`'s own `margin: 0 auto` still centres it
		   horizontally. */
		display: block;
		height: 100dvh;
		padding: var(--space-6) var(--space-4);
		overflow-y: auto;
	}

	.auth-container :global(.auth-panel) {
		width: 640px;
		max-width: 100%;
		/* Horizontal only — a vertical auto margin is what put the header
		   out of scroll reach. */
		margin-inline: auto;
	}

	/* `.auth-panel` centres its text — right for a login form, wrong for a
	   list of settings. The app's own scope list is left-aligned, and a
	   centred label above a left-aligned control reads as a mistake. */
	.auth-decide {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-3);
		align-items: center;
	}

	.auth-decide :global(.auth-button) {
		flex: 1 1 14rem;
		margin-top: 0;
	}

	/* Quiet danger: the refusal must be as reachable as the approval
	   without competing with it as a second filled button.
	   `--color-danger-alt` is the danger FOREGROUND — the filled danger
	   tokens pair with `--color-danger-text`. */
	.auth-decide__deny {
		display: inline-flex;
		gap: var(--space-2);
		align-items: center;
		justify-content: center;
		padding: var(--space-3-5) var(--space-5);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-2xl);
		background: transparent;
		color: var(--color-danger-alt);
		font-size: var(--text-md);
		cursor: pointer;
	}

	.auth-decide__deny:hover:not(:disabled) {
		background: var(--color-danger-light-bg);
	}

	.auth-decide__deny:disabled {
		opacity: 0.6;
		cursor: default;
	}

	.auth-fieldset,
	.auth-fieldset :global(.scope-picker__row) {
		text-align: left;
	}

	/* Stack every row the same way: label and help on one line, the access
	   switch beneath.

	   The shared row is `flex-wrap: wrap` with `justify-content:
	   space-between`, so whether the switch lands beside its label or below
	   it depends on the switch's WIDTH — and `sharing` has two segments
	   where the others have three (an app password may read who a file is
	   shared with, never change it). So `sharing` alone sat on the right
	   while the rest wrapped underneath, which looks like a bug in the
	   list rather than a difference in the data. Forcing the column makes
	   the arrangement independent of segment count. */
	.auth-fieldset :global(.scope-picker__row) {
		flex-direction: column;
		align-items: stretch;
	}

	/* The shared text block is `flex: 1 1 14rem`, sized for the row's
	   default ROW direction where 14rem is a width. Turning the row into a
	   column reinterprets that basis as a HEIGHT, which is what opened a
	   14rem gap between each label and its switch. */
	.auth-fieldset :global(.scope-picker__text) {
		flex: 0 0 auto;
		min-width: 0;
	}

	/* The folded access view: one line per access level, the picker's own
	   icons so the two views read as the same control. */
	.scope-summary {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		margin: 0;
		padding: 0;
		list-style: none;
	}

	.scope-summary__row {
		display: flex;
		gap: var(--space-2);
		align-items: center;
		color: var(--color-text);
	}

	.scope-summary__row--empty {
		color: var(--color-text-subtle);
	}

	.scope-summary__edit {
		display: inline-flex;
		gap: var(--space-2);
		align-items: center;
		margin-top: var(--space-3);
		padding: var(--space-1-5) var(--space-3);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-muted);
		color: var(--color-text);
		font-size: var(--text-sm);
		cursor: pointer;
	}

	.scope-summary__edit:hover {
		background: var(--color-bg-subtle);
	}

	/* One drive per line, selectable as a whole row — the shape the
	   server-rendered picker had. Its CSS lived with that template and went
	   when the template did, which is why these rows needed restyling
	   rather than inheriting. */
	.auth-drive-option {
		display: flex;
		gap: var(--space-2);
		align-items: center;
		width: 100%;
		margin-bottom: var(--space-2);
		padding: var(--space-2-5) var(--space-3);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--bg-secondary);
		cursor: pointer;
	}

	.auth-drive-option:hover {
		border-color: var(--color-accent);
	}

	.auth-drive-option:has(input:checked) {
		border-color: var(--color-accent);
		background: var(--color-accent-bg-sm);
	}

	.auth-drive-name {
		flex: 1;
		text-align: left;
	}

	.auth-drive-badge {
		padding: 0 var(--space-2);
		border-radius: var(--radius-full);
		background: var(--color-bg-muted);
		color: var(--color-text-subtle);
		font-size: var(--text-xs);
	}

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

	.auth-hint--expired {
		color: var(--color-danger-alt);
	}

	/* Tabular figures so the seconds do not shift the line's width as they
	   tick — a countdown that jitters reads as broken. */
	.auth-hint__clock {
		font-variant-numeric: tabular-nums;
		font-weight: var(--weight-bold);
	}

	.auth-hint--tight {
		margin: 0 0 var(--space-3);
	}

	.auth-hint {
		color: var(--text-secondary);
		font-size: var(--text-sm);
	}
</style>
