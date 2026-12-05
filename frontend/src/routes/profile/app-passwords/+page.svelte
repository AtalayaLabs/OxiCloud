<script lang="ts">
	import { errorMessage, errorToast } from '$lib/utils/errors';
	import { lastSeenAgo } from '$lib/utils/time';
	import { onMount } from 'svelte';
	import {
		createAppPassword,
		listAppPasswords,
		deleteAppPassword,
		updateAppPassword
	} from '$lib/api/endpoints/profile';
	import { deviceLabel } from '$lib/utils/deviceIdentity';
	import {
		ceilingByArea,
		parseScopes,
		toScopeString,
		type ParsedScope
	} from '$lib/utils/scopeAreas';
	import ScopePicker from '$lib/components/ScopePicker.svelte';
	import ContentSection from '$lib/components/ContentSection.svelte';
	import DataTable from '$lib/components/DataTable.svelte';
	import Modal from '$lib/components/Modal.svelte';
	import { accessLabel, groupScopesByAccess } from '$lib/utils/scopeAreas';
	// Phase-4 cleanup: the two types we need come from the generated
	// SDK directly, NOT re-exported through the wrapper. Pass-through
	// re-exports hide drift — if the backend DTO shape changes, the
	// SDK regen catches it only when callers consume the SDK type
	// at their own import site. See `feedback_no_passthrough_reexports`
	// memory.
	import type { AppPasswordSummaryDto } from '$lib/api/generated/openapi/types.gen';
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import ConfirmButton from '$lib/components/ConfirmButton.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { ui } from '$lib/stores/ui.svelte';
	import { formatDate } from '$lib/utils/display';

	let appPasswords = $state<AppPasswordSummaryDto[]>([]);
	/** Credential id whose toggle is in flight, so only that row's button disables. */
	let busyPw = $state<string | null>(null);

	/**
	 * What an app password may be granted on this deployment, from
	 * `/api/config`. NOT a constant here: the ceiling is server policy, and
	 * a copy in the frontend would offer areas the mint silently drops.
	 * Empty until the config lands, which makes the picker render nothing
	 * rather than guess — visibly incomplete beats confidently wrong.
	 */
	const scopeCeiling = $derived(ceilingByArea(serverConfig.auth.credential_scopes?.app_password));

	/**
	 * The open dialog, or `null`. One model for both jobs, because the only
	 * difference is whether a label is being chosen — a discriminated union
	 * rather than a pile of booleans, so "editing while also creating"
	 * cannot be represented.
	 */
	type CredentialDialog =
		| { mode: 'create' }
		| { mode: 'edit'; pw: AppPasswordSummaryDto }
		/**
		 * The secret, shown exactly once.
		 *
		 * A PHASE of the same dialog rather than a second popup: there is no
		 * transition in which the secret could be missed or a second modal
		 * suppressed, the dialog already holds focus, and there is one thing
		 * to dismiss instead of two.
		 *
		 * The inline card stays populated underneath as well, deliberately.
		 * A modal is harder to MISS but easier to LOSE — `Modal` closes on
		 * backdrop click and on Escape — so the card is the fallback for a
		 * stray keypress, and it costs nothing because it already existed.
		 */
		| { mode: 'created'; label: string; password: string };

	let dialog = $state<CredentialDialog | null>(null);
	let dialogScopes = $state<ParsedScope[]>([]);
	let dialogBusy = $state(false);
	/**
	 * Failure text for the OPEN dialog.
	 *
	 * Not a toast: a dialog's errors belong inside it. A toast fires behind
	 * a modal backdrop, can be missed entirely, and leaves the user staring
	 * at a dialog that simply did not do anything.
	 */
	let dialogError = $state<string | null>(null);

	/** Every area the ceiling permits, which is what a new credential gets. */
	function fullCeiling(): ParsedScope[] {
		return [...scopeCeiling].map(([area, access]) => ({ area, access }));
	}

	function openCreateDialog() {
		newLabel = '';
		dialogError = null;
		// Pre-filled with the ceiling so the common case is open-and-confirm,
		// and narrowing is a deliberate act rather than something a user has
		// to do before the dialog is usable at all.
		dialogScopes = fullCeiling();
		dialog = { mode: 'create' };
	}

	function openScopeEditor(pw: AppPasswordSummaryDto) {
		dialogError = null;
		dialogScopes = parseScopes(pw.scopes);
		dialog = { mode: 'edit', pw };
	}

	function closeDialog() {
		dialog = null;
		dialogError = null;
	}
	let appPwLoadFailed = $state(false);
	let newLabel = $state('');

	/** Relative time (e.g. "3 days ago"); "Never" when absent. */

	// ── App passwords ──────────────────────────────────────────────────────
	async function loadAppPasswords() {
		try {
			appPasswords = await listAppPasswords();
			appPwLoadFailed = false;
		} catch {
			appPwLoadFailed = true;
		}
	}

	/**
	 * Pause or resume a credential, keeping its secret.
	 *
	 * Distinct from delete on purpose: re-enabling restores the SAME
	 * secret, so a paused client resumes without re-pairing. It is
	 * therefore not a leak response — anyone holding the old secret
	 * regains access on enable. Delete, or a rotate, is the leak response.
	 */
	/**
	 * Create or re-scope, depending on the dialog.
	 *
	 * Both branches refetch rather than patching optimistically: the server
	 * returns what it ACTUALLY granted once the ceiling applied, and a
	 * request it narrowed must not leave the UI claiming the wider set.
	 */
	async function saveDialog() {
		if (!dialog) return;
		dialogBusy = true;
		dialogError = null;
		try {
			if (dialog.mode === 'create') {
				const label = newLabel.trim();
				if (!label) {
					dialogError = t('profile.app_pw_label_required', 'Give the password a label.');
					return;
				}
				// `undefined` when nothing is selected, so the wrapper omits
				// `scopes` and the server chooses. An empty string would be a
				// request for no access at all, which it rejects.
				const password = await createAppPassword(
					label,
					dialogScopes.length > 0 ? toScopeString(dialogScopes) : undefined
				);
				newLabel = '';
				// Hand the secret over IN the dialog rather than closing and
				// hoping the card below gets noticed.
				dialog = { mode: 'created', label, password };
			} else if (dialog.mode === 'edit') {
				// Explicit, not `else`: the union now has a third member
				// (`created`), so a bare else no longer narrows to `edit`.
				await updateAppPassword(dialog.pw.id, { scopes: toScopeString(dialogScopes) });
				dialog = null;
			}
			await loadAppPasswords();
		} catch (err) {
			// Into the dialog, which stays open — a toast behind the backdrop
			// would leave the user looking at a dialog that did nothing.
			dialogError = errorMessage(err);
		} finally {
			dialogBusy = false;
		}
	}

	async function togglePw(p: AppPasswordSummaryDto) {
		busyPw = p.id;
		try {
			await updateAppPassword(p.id, { enabled: p.status !== 'active' });
			await loadAppPasswords();
		} catch (err) {
			errorToast(err);
		} finally {
			busyPw = null;
		}
	}

	async function revokePw(p: AppPasswordSummaryDto) {
		try {
			await deleteAppPassword(p.id);
			await loadAppPasswords();
		} catch (err) {
			errorToast(err);
		}
	}

	/**
	 * Copy the secret the dialog is currently showing.
	 *
	 * Reads the dialog rather than a page-level `generated`, which went
	 * away with the inline card: the secret now lives for exactly as long
	 * as the dialog that hands it over, so there is one place it can be
	 * read from and nothing left on the page afterwards.
	 */
	async function copySecret() {
		if (dialog?.mode !== 'created') return;
		try {
			await navigator.clipboard.writeText(dialog.password);
			ui.notify(t('profile.copied', 'Copied'), 'success');
		} catch {
			// A toast is right here: the clipboard failing is not the
			// dialog's business and the dialog's own body is the secret.
			ui.notify(t('profile.copy_failed', 'Could not copy'), 'error');
		}
	}

	onMount(async () => {
		if (!session.loaded) await session.load();
		void loadAppPasswords();
	});
</script>

<svelte:head><title>{t('nav.profile', 'Profile')} · OxiCloud</title></svelte:head>

<ContentSection title={t('profile.section_app_passwords', 'App passwords')}>
	{#snippet actions()}
		<!-- The section header, not the card: that is where every other section
		     puts its primary action (admin's create buttons, the sessions
		     filters), and it stays put when the credential list scrolls. -->
		<button
			class="btn btn-primary"
			data-testid="profile-app-pw-generate-btn"
			onclick={openCreateDialog}
		>
			<Icon name="plus" />
			{t('profile.add', 'Add')}
		</button>
	{/snippet}

	{#if session.user}
		<!-- The card carries no <h2>: `ContentSection`'s sticky header already
		     says "App passwords", and this card is the whole section. The
		     heading was right when this lived among several cards on one long
		     profile page; once the page became a section it read as the title
		     twice, a line apart.
		     Sections with SEVERAL cards keep their per-card headings — see
		     Authentication, where "Change Password" and the SSO card need
		     telling apart. -->
		<!-- No `.card` wrapper either: the section IS the card now — its title
		     and its action live in `ContentSection`'s header, and
		     `.section-page` already supplies the flex column and the gap the
		     card was contributing. A surface inside a card inside a section
		     was one frame too many. -->
		{#if !appPwLoadFailed}
			<p class="muted">
				{t(
					'profile.app_pw_desc',
					'Generate passwords for WebDAV, CalDAV, and CardDAV clients. Each password is shown only once.'
				)}
			</p>

			<!--
						ONE table, replacing the former "App Passwords" / "Client
						Sessions" split. That split was never a server concept: it was
						`AUTO_LABELS.includes(pw.label)` — an exact match on
						['Nextcloud', 'Nextcloud (OIDC)'] — so a user who named a
						credential exactly `Nextcloud` was filed under machine sessions,
						and the label could never be improved without breaking the
						sniffing. `origin` is a stored column now.
						Merging also closes a hole: the auto section had NO status
						column, and it is where credentials accumulate one per pairing —
						so a disabled or expired client session was indistinguishable
						from a working one exactly where it mattered most.
					-->
			{#if appPasswords.length === 0}
				<p class="muted">{t('profile.no_app_passwords', 'No app passwords yet.')}</p>
			{:else}
				{#snippet labelCell(p: AppPasswordSummaryDto)}
					{p.label}
					<!--
								The prefix is in the DTO and was shown nowhere. It is
								what disambiguates several identically labelled rows,
								which a user must be able to do before deleting one.
							-->
					<small class="credential-prefix">{p.prefix}</small>
					{#if p.origin !== 'user'}
						<span class="badge badge--count">{t('profile.origin_client', 'client')}</span>
					{/if}
				{/snippet}

				{#snippet accessCell(p: AppPasswordSummaryDto)}
					<!--
								Grouped by LEVEL, not a flat list of names. A flat
								"Files, Calendars, Contacts, Sharing" reads as full
								access to all four, which is wrong whenever one of them
								is read-only — and this is the cell a user consults
								before deciding a credential is safe to leave enabled.
								Annotating every name repeats the level three or four
								times; one marker per level says it once.

								The icons are the picker's own (`pencil-alt` / `eye`),
								so the column needs no legend — the user has just seen
								them on the switch.

								An empty set means the credential reaches NOTHING,
								which is a real state and was the symptom of the `all`
								bug, so it is said plainly rather than left blank.
							-->
					{#each groupScopesByAccess(p.scopes) as group (group.access)}
						<span class="credential-scopes" title={accessLabel(group.access)}>
							<Icon name={group.icon} />
							{group.areas.join(', ')}
						</span>
					{/each}
					{#if groupScopesByAccess(p.scopes).length === 0}
						<span class="muted">{t('profile.scopes_none', 'Nothing')}</span>
					{/if}
				{/snippet}

				{#snippet createdCell(p: AppPasswordSummaryDto)}
					{formatDate(p.created_at)}
				{/snippet}

				<!--
																Three lines — when, as what, from where — in one cell,
																because all three are written by the SAME touch. Separate
																columns implied they were independent measurements; they
																are one sample taken on an auth-cache miss, not a history.
															-->

				{#snippet lastUsedCell(p: AppPasswordSummaryDto)}
					{#if p.last_used_at}
						<span>{lastSeenAgo(p.last_used_at)}</span>
						{#if p.last_used_ip}
							<small class="section-cell__sub">{p.last_used_ip.ip}</small>
						{/if}
						{#if deviceLabel(p.last_used_ua)}
							<!-- `title` carries the full agent; the line shows the
									     recognisable short form. Client-controlled text,
									     escaped by Svelte on interpolation. -->
							<small class="section-cell__sub" title={p.last_used_ua ?? ''}>
								{deviceLabel(p.last_used_ua)}
							</small>
						{/if}
					{:else}
						<span class="muted">{t('profile.never', 'Never')}</span>
					{/if}
				{/snippet}

				{#snippet statusCell(p: AppPasswordSummaryDto)}
					{#if p.status === 'active'}
						<span class="badge badge--active">{t('profile.active', 'Active')}</span>
					{:else if p.status === 'disabled'}
						<span class="badge badge--revoked">{t('profile.disabled', 'Disabled')}</span>
					{:else}
						<span class="badge badge--revoked">{t('profile.expired', 'Expired')}</span>
					{/if}
				{/snippet}

				<!-- Three controls, three COLUMNS — not one cell holding three
				     buttons. In one cell each row is its own flex container, so a
				     wider first label ("Désactiver" against "Activer") pushed
				     Scopes and the bin to a different x in every row. A fixed
				     min-width would have to guess the longest label in 16
				     locales; three columns let the TABLE align them, which is
				     what a table is for.
				     An expired credential renders an empty toggle cell, so the
				     other two still line up with every other row. -->
				{#snippet toggleCell(p: AppPasswordSummaryDto)}
					<!--
						Enable/disable is a plain button: it is reversible and keeps the
						secret, so it needs no confirmation. Delete is a ConfirmButton
						because it is permanent now — a second DELETE answers 404.
					-->
					{#if p.status !== 'expired'}
						<!--
							Icon + label, never icon alone: these are opposed actions, and
							the label is what disambiguates them. The icons name the
							ACTION, not the state — a `toggle-on` glyph beside a "Disable"
							label would have the icon describing what is and the label
							describing what happens, leaving the user to pick which to
							trust.

							`ban` already means "blocked / refused" elsewhere in this app
							(upload skip, revoked share), so it carries the right meaning
							rather than borrowing a new one. `play` was avoided because it
							already means playback.

							Red for the restrictive action, accent for the permissive one
							— never green.
						-->
						<button
							class="credential-btn"
							class:credential-btn--danger={p.status === 'active'}
							data-testid={`profile-app-pw-toggle-${p.id}`}
							disabled={busyPw === p.id}
							onclick={() => togglePw(p)}
						>
							<Icon name={p.status === 'active' ? 'ban' : 'check'} />
							<span>
								{p.status === 'active'
									? t('profile.disable', 'Disable')
									: t('profile.enable', 'Enable')}
							</span>
						</button>
					{/if}
				{/snippet}

				{#snippet scopesCell(p: AppPasswordSummaryDto)}
					<!--
						Opens the same picker the create form uses. A button rather than
						inline controls, so the row stays scannable and the areas get
						room for their help text.
					-->
					<button
						class="credential-btn"
						data-testid={`profile-app-pw-scopes-${p.id}`}
						onclick={() => openScopeEditor(p)}
					>
						<Icon name="sliders-h" />
						<span>{t('profile.scopes_edit', 'Scopes')}</span>
					</button>
				{/snippet}

				{#snippet deleteCell(p: AppPasswordSummaryDto)}
					<ConfirmButton
						icon="trash-alt"
						variant="icon"
						data-testid={`profile-app-pw-revoke-${p.id}`}
						title={t('profile.delete_title', 'Delete')}
						onconfirm={() => revokePw(p)}
					/>
				{/snippet}

				<DataTable
					variant="credentials"
					rows={appPasswords}
					rowKey={(p) => p.id}
					columns={[
						{
							area: 'label',
							label: t('profile.col_label', 'Label'),
							cell: labelCell
						},
						{
							area: 'access',
							label: t('profile.col_access', 'Access'),
							cell: accessCell
						},
						{
							area: 'created',
							label: t('profile.col_created', 'Created'),
							cell: createdCell
						},
						{
							area: 'lastused',
							label: t('profile.col_last_used', 'Last Used'),
							cell: lastUsedCell
						},
						{
							area: 'status',
							label: t('profile.col_status', 'Status'),
							cell: statusCell
						},
						{
							area: 'toggle',
							label: '',
							cell: toggleCell,
							cellClass: 'credential-action',
							unlabelled: true
						},
						{
							area: 'scopes',
							label: '',
							cell: scopesCell,
							cellClass: 'credential-action',
							unlabelled: true
						},
						{
							area: 'delete',
							label: '',
							cell: deleteCell,
							cellClass: 'credential-action',
							unlabelled: true
						}
					]}
				/>
			{/if}
		{/if}
	{:else}
		<p>{t('common.loading', 'Loading…')}</p>
	{/if}
</ContentSection>

<!--
	ONE dialog for creating and for editing, because the only difference is
	whether a label is being chosen — the access half is identical, and two
	dialogs would be two places to keep the footer, the ceiling wiring and
	the narrowing behaviour in step.

	`ScopePicker` here is the same component the device-consent screen uses
	and that the NextCloud grant step will use: the eight areas are
	described once, in `scopeAreas.ts`.
-->
<Modal
	open={dialog !== null}
	title={dialog?.mode === 'created'
		? t('profile.app_pw_created_title', 'Copy this password now')
		: dialog?.mode === 'create'
			? t('profile.app_pw_new_title', 'New app password')
			: t('profile.scopes_edit_title', 'Access for this app password')}
	onclose={closeDialog}
>
	{#if dialogError}
		<!-- Inside the dialog on purpose: see `dialogError`. -->
		<p class="app-pw-dialog__error" role="alert" data-testid="profile-app-pw-dialog-error">
			{dialogError}
		</p>
	{/if}

	{#if dialog?.mode === 'created'}
		<p>
			{t('profile.new_password_for', 'New password for')}
			<strong>{dialog.label}</strong>:
		</p>
		<code class="app-pw-dialog__secret" data-testid="profile-app-pw-dialog-secret"
			>{dialog.password}</code
		>
		<p class="muted">
			{t('profile.copy_warning', "Copy this password now. You won't be able to see it again.")}
		</p>
	{:else if dialog?.mode === 'create'}
		<label class="app-pw-dialog__label">
			<span>{t('profile.app_pw_label', 'Label')}</span>
			<input
				data-testid="profile-app-pw-label-input"
				bind:value={newLabel}
				maxlength="128"
				placeholder={t('profile.app_pw_label_placeholder', 'e.g. Thunderbird, my phone')}
			/>
		</label>
		<ScopePicker grantable={scopeCeiling} bind:value={dialogScopes} />
	{:else if dialog}
		<p class="muted">{dialog.pw.label} · {dialog.pw.prefix}</p>
		<ScopePicker grantable={scopeCeiling} bind:value={dialogScopes} />
	{/if}

	{#snippet footer()}
		{#if dialog?.mode === 'created'}
			<!--
				Copy sits where Cancel was, because copying IS the action here —
				"I've saved it" merely acknowledges. The inline card below the
				dialog keeps the secret if this gets dismissed by a stray Escape
				or backdrop click, which `Modal` allows.
			-->
			<button class="btn" data-testid="profile-app-pw-dialog-copy" onclick={copySecret}>
				<Icon name="copy" />
				{t('profile.copy', 'Copy')}
			</button>
			<button
				class="btn btn-primary"
				data-testid="profile-app-pw-dialog-done"
				onclick={closeDialog}
			>
				{t('profile.app_pw_saved_it', "I've saved it")}
			</button>
		{:else}
			<button class="btn" data-testid="profile-app-pw-dialog-cancel" onclick={closeDialog}>
				{t('common.cancel', 'Cancel')}
			</button>
			<!--
				Blocked on an empty selection ONLY when the ceiling is known.
				Those are different states, and conflating them made the dialog
				unusable before `/api/config` landed:

				  • ceiling known, nothing ticked → a credential that reaches
				    nothing, which the server rejects. Block it.
				  • ceiling unknown → the picker has nothing to offer, so an
				    empty selection is not a choice. Allow it; the request omits
				    `scopes` and the server applies its default.
			-->
			<button
				class="btn btn-primary"
				data-testid="profile-app-pw-dialog-save"
				disabled={dialogBusy || (scopeCeiling.size > 0 && dialogScopes.length === 0)}
				onclick={saveDialog}
			>
				{dialog?.mode === 'create' ? t('profile.generate', 'Generate') : t('common.save', 'Save')}
			</button>
		{/if}
	{/snippet}
</Modal>

<style>
	/* Matches `.section-page`: a flex column with a gap token, and nothing
	   else. `.content-area` in `AppShell` already owns the padding
	   (`var(--space-5) var(--gutter)`) and the scrollport, so the
	   `padding: 1.5rem 1rem` that stood here was a second helping of it.
	   The `max-width: 40rem` cap went with it — the credential table is
	   seven columns wide now and was being squeezed into a column sized
	   for a login form. */

	.muted {
		color: var(--color-text-muted);
		font-size: var(--text-sm);
		margin: 0;
	}

	/* Secondary lines under the timestamp: device, then address. */
	/* One line per level, so a mixed credential reads as two short lines
	   rather than one long one. */
	.credential-scopes {
		display: flex;
		align-items: baseline;
		gap: 0.3rem;
	}

	/* The dialog's label field. The row's old `input` rule went with the
	   inline create form it styled. */
	.app-pw-dialog__error {
		margin: 0 0 var(--space-3);
		padding: var(--space-2) var(--space-3);
		border-radius: var(--radius-md);
		background: var(--color-error-bg);
		color: var(--color-error-text);
		font-size: var(--text-sm);
	}

	.app-pw-dialog__secret {
		display: block;
		padding: var(--space-2) var(--space-3);
		margin: var(--space-2) 0;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-muted);
		font-family: var(--font-mono, monospace);
		word-break: break-all;
		/* One click selects the whole secret, for anyone who prefers
		   select-and-copy to the button. */
		user-select: all;
	}

	.app-pw-dialog__label {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
		margin-bottom: var(--space-3);
	}

	.badge {
		display: inline-block;
		padding: 0.05rem 0.45rem;
		border-radius: var(--radius-sm);
		font-size: var(--text-xs, 0.7rem);
		font-weight: var(--weight-semibold, 600);
	}

	.badge--active {
		background: var(--color-success-bg, var(--color-bg-muted));
		color: var(--color-success-text, var(--color-text));
	}

	.badge--revoked {
		background: var(--color-bg-muted);
		color: var(--color-text-muted);
	}

	.badge--count {
		background: var(--color-bg-muted);
		color: var(--color-text-muted);
	}

	label {
		display: flex;
		flex-direction: column;
		gap: 0.375rem;
		font-size: 0.875rem;
		color: var(--color-text);
	}

	input {
		padding: 0.5rem 0.625rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-input);
		color: var(--color-text);
		font-size: 1rem;
	}

	.btn {
		display: inline-flex;
		align-items: center;
		gap: 0.375rem;
		padding: 0.5rem 0.875rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-surface);
		color: var(--color-text);
		cursor: pointer;
	}

	.btn-primary {
		background: var(--color-primary);
		color: var(--color-text-light);
		border-color: transparent;
	}

	.credential-btn {
		display: inline-flex;
		align-items: center;
		gap: 0.375rem;
		padding: 0.25rem 0.5rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-sm, 4px);
		background: var(--color-bg-surface);
		color: var(--color-accent);
		font-size: 0.8125rem;
		cursor: pointer;
	}

	.credential-btn:hover:not(:disabled) {
		background: var(--color-accent-bg);
	}

	.credential-btn:disabled {
		opacity: 0.5;
		cursor: default;
	}

	/* Restrictive half of the pair. Delete in the same cell is also red,
	   but it is icon-only — the label is what tells these apart. */
	.credential-btn--danger {
		color: var(--color-danger-alt);
	}

	/* Hover switches BOTH halves. The bug was setting the background to
	   `--color-danger-bg-hover` (#dc2626) while leaving the text at
	   `--color-danger-alt` (#ef4444) — two mid-reds at roughly 1.3:1, so
	   the label vanished.
	   #dc2626 is a FILLED danger surface, and its intended foreground is
	   `--color-danger-text` (#ffffff) — the pairing `ConfirmButton`
	   already uses. That lands at 4.91:1, clearing WCAG AA for text this
	   size, and a filled hover is a stronger affordance than a tint.
	   Beware the two confusable token names: `--color-danger-bg-hover` is
	   this filled surface, while `--color-danger-hover-bg` is a 10% tint
	   meant to sit under `--color-danger-alt` text. */
	.credential-btn--danger:hover:not(:disabled) {
		background: var(--color-danger-bg-hover);
		border-color: var(--color-danger-bg-hover);
		color: var(--color-danger-text);
	}

	/* NOT `display: flex` on the `<td>`. A table cell given a flex display
	   leaves the table's row-height algorithm, so it stops stretching to
	   the row and the last column rendered shorter than its neighbours.
	   The cell stays a `table-cell`; an inner wrapper does the flexing. */

	.credential-prefix {
		display: block;
		color: var(--text-secondary);
		font-size: 0.75rem;
	}
</style>
