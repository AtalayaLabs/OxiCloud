<script lang="ts">
	import { errorToast } from '$lib/utils/errors';
	import { lastSeenAgo } from '$lib/utils/time';
	import { onMount } from 'svelte';
	import { updateAvatar, updateProfile } from '$lib/api/endpoints/profile';
	import {} from '$lib/utils/scopeAreas';
	import ContentSection from '$lib/components/ContentSection.svelte';
	// Phase-4 cleanup: the two types we need come from the generated
	// SDK directly, NOT re-exported through the wrapper. Pass-through
	// re-exports hide drift — if the backend DTO shape changes, the
	// SDK regen catches it only when callers consume the SDK type
	// at their own import site. See `feedback_no_passthrough_reexports`
	// memory.
	import type { UpdateProfileDto } from '$lib/api/generated/openapi/types.gen';
	import { setLocale, t, type Locale } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import LanguageSelect from '$lib/components/LanguageSelect.svelte';
	import { preferences } from '$lib/stores/preferences.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { isAtLeastAdmin } from '$lib/utils/roles';
	import { ui } from '$lib/stores/ui.svelte';
	import { formatBytes } from '$lib/utils/format';
	import { resizeImageToDataUrl } from '$lib/utils/imageResize';

	let givenName = $state('');
	let familyName = $state('');
	let username = $state('');
	let preferredLocale = $state<string>('');
	let notifyOnShare = $state(true);
	// Batched into the profile save flow (same UX as
	// `notifyOnShare` above). The `preferences` store is still the
	// source of truth for the persisted value — this local mirrors it
	// on hydrate, and the diff feeds `patch.ui_preferences` on save
	// so the whole card follows one save discipline.
	let hideDotfiles = $state(false);

	let savingProfile = $state(false);

	let avatarBusy = $state(false);

	// Avatar edit panel.
	let avatarEditOpen = $state(false);
	let avatarTab = $state<'url' | 'upload'>('url');
	let avatarUrl = $state('');
	let avatarPreview = $state<string | null>(null);
	let uploadedDataUrl = $state<string | null>(null);
	let avatarImgFailed = $state(false);

	const isOidc = $derived(session.me?.full.federation_kind === 'oidc');
	const usernameClaimed = $derived(!!session.user?.username);
	const isAdmin = $derived(isAtLeastAdmin(session.user?.role));
	// `can_edit_image` alone, with no `&& isLocal`. The server decides this:
	// it is false for a federated account only while the IdP actually sends a
	// `picture` claim, so an OIDC user whose provider sends none owns their
	// avatar and may change it. ANDing `isLocal` here re-implemented the old
	// server rule in the client and would now withhold an affordance the
	// server permits.
	const canEditImage = $derived(session.me?.can_edit_image === true);

	const storagePct = $derived.by(() => {
		const full = session.me?.full;
		if (!full || full.storage_quota_bytes <= 0) return 0;
		return Math.min(100, Math.round((full.storage_used_bytes / full.storage_quota_bytes) * 100));
	});
	const storageBarClass = $derived(
		storagePct > 90 ? 'bar__fill--red' : storagePct > 70 ? 'bar__fill--orange' : 'bar__fill--green'
	);
	const initials = $derived(
		(session.user?.username || session.user?.email || '?').slice(0, 2).toUpperCase()
	);

	/** Relative time (e.g. "3 days ago"); "Never" when absent. */

	function hydrate() {
		const me = session.me;
		if (!me) return;
		// Public identity (name / handle) reads via `me.full.user`;
		// admin-visible extras (preferred_locale) via `me.full`;
		// self-only bag flags (notify_on_share) via `me` directly.
		// The three-level indirection makes the audience of each
		// field visible at the callsite (docs/plan/userdto-refactor.md).
		givenName = me.full.user.given_name ?? '';
		familyName = me.full.user.family_name ?? '';
		username = me.full.user.username ?? '';
		preferredLocale = me.full.preferred_locale ?? '';
		notifyOnShare = me.notify_on_share;
		// Source of truth is the preferences store, which itself
		// derives from `session.me.ui_preferences`. Reading through
		// the store here (rather than the raw bag) means a new
		// preference field just needs a getter in the store and its
		// own line here — no wire-format knowledge on the page.
		hideDotfiles = preferences.hideDotfiles;
	}

	async function saveProfile(e: SubmitEvent) {
		e.preventDefault();
		const me = session.me;
		if (!me) return;

		// Build a sparse patch of only the fields the user actually changed.
		// Sending empty strings the user never touched would 400 on the server.
		const patch: UpdateProfileDto = {};
		if (!usernameClaimed && username.trim() && username.trim() !== (me.full.user.username ?? '')) {
			patch.username = username.trim();
		}
		if (givenName.trim() !== (me.full.user.given_name ?? '')) patch.given_name = givenName.trim();
		if (familyName.trim() !== (me.full.user.family_name ?? ''))
			patch.family_name = familyName.trim();
		if ((preferredLocale || '') !== (me.full.preferred_locale ?? '')) {
			patch.preferred_locale = preferredLocale || undefined;
		}
		if (notifyOnShare !== me.notify_on_share) patch.notify_on_share = notifyOnShare;
		// Ship the diff as a partial `ui_preferences` patch — the
		// server does a shallow merge, so only the changed key is
		// touched; siblings set on other devices survive.
		if (hideDotfiles !== preferences.hideDotfiles) {
			patch.ui_preferences = { hide_dotfiles: hideDotfiles };
		}

		if (Object.keys(patch).length === 0) {
			ui.notify(t('profile.profile_no_changes', 'No changes to save.'), 'info');
			return;
		}

		savingProfile = true;
		try {
			// PATCH /me/profile echoes SelfUser (same shape as GET /me)
			// so the SPA absorbs the just-written state in one round
			// trip — no follow-up refresh needed. `session.user` is a
			// derived accessor over `session.me.full.user`, so it
			// updates in lockstep with the me assignment.
			const updated = await updateProfile(patch);
			session.me = updated;
			if (patch.preferred_locale) await setLocale(patch.preferred_locale as Locale);
			ui.notify(t('profile.saved', 'Profile saved'), 'success');
		} catch (err) {
			errorToast(err);
		} finally {
			savingProfile = false;
		}
	}

	// ── Avatar edit panel ──────────────────────────────────────────────────
	function openAvatarEdit() {
		avatarEditOpen = true;
		avatarTab = 'url';
		avatarUrl = '';
		avatarPreview = null;
		uploadedDataUrl = null;
	}

	function closeAvatarEdit() {
		avatarEditOpen = false;
		uploadedDataUrl = null;
		avatarPreview = null;
	}

	async function onAvatarFile(e: Event) {
		const input = e.target as HTMLInputElement;
		const file = input.files?.[0];
		if (!file) return;
		try {
			const dataUrl = await resizeImageToDataUrl(file);
			uploadedDataUrl = dataUrl;
			avatarPreview = dataUrl;
		} catch (err) {
			uploadedDataUrl = null;
			avatarPreview = null;
			errorToast(err);
		} finally {
			input.value = '';
		}
	}

	async function commitAvatar(image: string | null) {
		avatarBusy = true;
		try {
			await updateAvatar(image);
			if (session.user) session.user = { ...session.user, image };
			avatarImgFailed = false;
			closeAvatarEdit();
		} catch (err) {
			errorToast(err);
		} finally {
			avatarBusy = false;
		}
	}

	async function saveAvatar() {
		if (avatarTab === 'url') {
			await commitAvatar(avatarUrl.trim() || null);
		} else {
			if (!uploadedDataUrl) {
				ui.notify(t('profile.photo_no_file', 'Choose a photo first.'), 'error');
				return;
			}
			await commitAvatar(uploadedDataUrl);
		}
	}

	onMount(async () => {
		if (!session.loaded) await session.load();
		hydrate();
	});
</script>

<svelte:head><title>{t('nav.profile', 'Profile')} · OxiCloud</title></svelte:head>

<ContentSection title={t('profile.section_account', 'Account')}>
	{#if session.user}
		<!-- Avatar / identity -->
		<div class="card avatar-card">
			<div class="avatar-section">
				{#if session.user.image && !avatarImgFailed}
					<img
						class="avatar-lg"
						src={session.user.image}
						alt={initials}
						onerror={() => (avatarImgFailed = true)}
					/>
				{:else}
					<span class="avatar-lg avatar-lg--initials">{initials}</span>
				{/if}
				<div class="avatar-info">
					<h2>{session.user.username || session.user.email || '—'}</h2>
					<div class="muted">{session.user.email}</div>
					<span class="role-badge" class:role-badge--admin={isAdmin}>
						<Icon name={isAdmin ? 'shield-alt' : 'user'} />
						{isAdmin ? t('profile.role_admin', 'Administrator') : t('profile.role_user', 'User')}
					</span>
					<!-- Only when the IdP is ACTUALLY managing it. Keyed off the
					     same server flag as the edit affordance, so the two cannot
					     contradict each other — `isOidc && image` would print
					     "managed by your provider" beside a working edit button
					     for a federated user who owns their avatar. -->
					{#if isOidc && !canEditImage}
						<p class="muted">
							{t('profile.photo_managed_by_oidc', 'Photo managed by your identity provider.')}
						</p>
					{/if}
				</div>
				{#if canEditImage}
					<button
						class="btn btn-secondary avatar-edit-btn"
						data-testid="profile-avatar-edit-btn"
						title={t('profile.edit_photo', 'Edit photo')}
						onclick={openAvatarEdit}
					>
						<Icon name="pencil-alt" />
					</button>
				{/if}
			</div>

			{#if canEditImage && avatarEditOpen}
				<div class="avatar-edit" data-testid="profile-avatar-edit-panel">
					<div class="avatar-tabs">
						<button
							class="avatar-tab"
							data-testid="profile-avatar-url-tab"
							class:avatar-tab--active={avatarTab === 'url'}
							onclick={() => (avatarTab = 'url')}
						>
							{t('profile.photo_tab_url', 'URL')}
						</button>
						<button
							class="avatar-tab"
							data-testid="profile-avatar-upload-tab"
							class:avatar-tab--active={avatarTab === 'upload'}
							onclick={() => (avatarTab = 'upload')}
						>
							{t('profile.photo_tab_upload', 'Upload')}
						</button>
					</div>

					{#if avatarTab === 'url'}
						<input
							type="url"
							data-testid="profile-avatar-url-input"
							bind:value={avatarUrl}
							placeholder="https://example.com/photo.jpg"
						/>
						<small class="muted">
							{t('profile.photo_url_hint', 'https://, http://, or data:image/…;base64,… accepted')}
						</small>
					{:else}
						<label class="avatar-file-label btn btn-secondary">
							<Icon name="user-plus" />
							<span>{t('profile.photo_choose_file', 'Choose a photo (PNG, JPEG, WebP)')}</span>
							<input
								type="file"
								data-testid="profile-avatar-file-input"
								accept="image/png,image/jpeg,image/webp"
								hidden
								onchange={onAvatarFile}
							/>
						</label>
						{#if avatarPreview}
							<img class="avatar-preview" src={avatarPreview} alt={t('profile.avatar', 'Avatar')} />
						{/if}
						<small class="muted">
							{t(
								'profile.photo_resize_note',
								'Images larger than 512 × 512 px are automatically resized.'
							)}
						</small>
					{/if}

					<div class="avatar-edit-actions section-card__actions">
						<button
							class="btn btn-primary"
							data-testid="profile-avatar-save-btn"
							disabled={avatarBusy}
							onclick={saveAvatar}
						>
							{t('profile.photo_save', 'Save')}
						</button>
						{#if session.user.image}
							<button
								class="btn link-btn link-btn--danger"
								data-testid="profile-avatar-remove-btn"
								disabled={avatarBusy}
								onclick={() => commitAvatar(null)}
							>
								{t('profile.photo_remove', 'Remove photo')}
							</button>
						{/if}
						<button
							class="btn btn-secondary"
							data-testid="profile-avatar-cancel-btn"
							disabled={avatarBusy}
							onclick={closeAvatarEdit}
						>
							{t('common.cancel', 'Cancel')}
						</button>
					</div>
				</div>
			{/if}
		</div>

		<!-- Account details -->
		<div class="card">
			<h2><Icon name="id-card" /> {t('profile.account_details', 'Account Details')}</h2>
			<div class="info-grid">
				<div class="info-item">
					<div class="info-label"><Icon name="user" /> {t('profile.username', 'Username')}</div>
					<div class="info-value">{session.user.username || '—'}</div>
				</div>
				<div class="info-item">
					<div class="info-label"><Icon name="envelope" /> {t('profile.email', 'Email')}</div>
					<div class="info-value">{session.user.email}</div>
				</div>
				<div class="info-item">
					<div class="info-label"><Icon name="shield-alt" /> {t('profile.role', 'Role')}</div>
					<div class="info-value">
						{isAdmin ? t('profile.role_admin', 'Administrator') : t('profile.role_user', 'User')}
					</div>
				</div>
				<div class="info-item">
					<div class="info-label">
						<Icon name="clock" />
						{t('profile.last_login', 'Last Login')}
					</div>
					<div class="info-value">{lastSeenAgo(session.me?.full.last_login_at)}</div>
				</div>
			</div>
		</div>

		<!-- Storage -->
		<div class="card">
			<h2><Icon name="hdd" /> {t('profile.storage', 'Storage')}</h2>
			<div class="storage-stats">
				<div class="storage-stat">
					<div class="stat-value">{formatBytes(session.me?.full.storage_used_bytes ?? 0)}</div>
					<div class="muted">{t('profile.used', 'Used')}</div>
				</div>
				<div class="storage-stat">
					<div class="stat-value">
						{(session.me?.full.storage_quota_bytes ?? 0) > 0
							? formatBytes(session.me?.full.storage_quota_bytes ?? 0)
							: '∞'}
					</div>
					<div class="muted">{t('profile.quota', 'Quota')}</div>
				</div>
				<div class="storage-stat">
					<div class="stat-value">
						{(session.me?.full.storage_quota_bytes ?? 0) > 0 ? `${storagePct}%` : '—'}
					</div>
					<div class="muted">{t('profile.usage', 'Usage')}</div>
				</div>
			</div>
			<div class="bar">
				<div class={`bar__fill ${storageBarClass}`} style:width="{storagePct}%"></div>
			</div>
		</div>

		<!-- Edit profile (hidden for OIDC users) -->
		<div class="card">
			<h2><Icon name="id-badge" /> {t('profile.edit_profile', 'Edit Profile')}</h2>
			{#if isOidc}
				<div class="alert alert--info">
					<Icon name="info-circle" />
					<span>
						{t(
							'profile.edit_oidc_managed',
							'To change your information (name, profile picture, …), please update it at your identity provider. Your changes will appear on your next sign-in.'
						)}
					</span>
				</div>
			{:else}
				<form data-testid="profile-edit-form" onsubmit={saveProfile}>
					<label>
						<span>{t('profile.username', 'Username')}</span>
						<input
							data-testid="profile-username-input"
							bind:value={username}
							maxlength="64"
							autocomplete="username"
							disabled={usernameClaimed}
						/>
						<small class="muted">
							{usernameClaimed
								? t('profile.username_already_claimed', "Username can't be changed once set.")
								: t(
										'profile.username_claim_hint',
										"2–64 characters. Once chosen, the username can't be changed."
									)}
						</small>
					</label>
					<label>
						<span>{t('profile.given_name', 'First name')}</span>
						<input
							data-testid="profile-given-name-input"
							bind:value={givenName}
							maxlength="128"
							autocomplete="given-name"
						/>
					</label>
					<label>
						<span>{t('profile.family_name', 'Last name')}</span>
						<input
							data-testid="profile-family-name-input"
							bind:value={familyName}
							maxlength="128"
							autocomplete="family-name"
						/>
					</label>
					<label>
						<span>{t('profile.language', 'Language')}</span>
						<LanguageSelect
							value={preferredLocale}
							onchange={(loc) => (preferredLocale = loc)}
							automaticLabel={t('profile.language_auto', 'Automatic')}
							testid="profile-language-select"
						/>
					</label>
					<label class="checkbox">
						<input
							type="checkbox"
							data-testid="profile-notify-on-share-checkbox"
							bind:checked={notifyOnShare}
						/>
						<span>{t('profile.notify_on_share', 'Email me when someone shares with me')}</span>
					</label>
					<label class="checkbox">
						<input
							type="checkbox"
							data-testid="profile-hide-dotfiles-checkbox"
							bind:checked={hideDotfiles}
						/>
						<span
							>{t(
								'profile.hide_dotfiles',
								'Hide files whose name starts with a dot (.env, .git, …)'
							)}</span
						>
					</label>
					<div class="section-card__actions">
						<button type="submit" data-testid="profile-save-btn" disabled={savingProfile}
							>{t('profile.save_profile', 'Save changes')}</button
						>
					</div>
				</form>
			{/if}
		</div>
	{:else}
		<p>{t('common.loading', 'Loading…')}</p>
	{/if}
</ContentSection>

<style>
	/* Matches `.section-page`: a flex column with a gap token, and nothing
	   else. `.content-area` in `AppShell` already owns the padding
	   (`var(--space-5) var(--gutter)`) and the scrollport, so the
	   `padding: 1.5rem 1rem` that stood here was a second helping of it.
	   The `max-width: 40rem` cap went with it — the credential table is
	   seven columns wide now and was being squeezed into a column sized
	   for a login form. */
	.profile {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}

	.card {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
		padding: 1.5rem;
		background: var(--color-bg-surface);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-lg);
	}

	/*
	 * Mandatory-mode: hide every card except the identity header
	 * (`.avatar-card` keeps context — who am I?) and the password
	 * form. Backend blocks non-allowlisted endpoints with 403 anyway;
	 * this is the UX side of that lock so the user sees exactly one
	 * form to fill in. Ergonomically loud banner + a single card.
	 */
	.profile--mandatory :global(.card):not(.avatar-card, .password-card) {
		display: none;
	}

	.mandatory-banner {
		display: flex;
		align-items: flex-start;
		gap: 0.75rem;
		padding: 1rem 1.25rem;
		background: var(--color-bg-warning-subtle, var(--color-bg-surface));
		border: 1px solid var(--color-border-warning, var(--color-border));
		border-left: 4px solid var(--color-accent-warning, var(--color-accent));
		border-radius: var(--radius-md, var(--radius-lg));
		color: var(--color-text);
	}

	.card h2 {
		margin: 0 0 0.25rem;
		font-size: 1.125rem;
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}

	.avatar-section {
		display: flex;
		align-items: center;
		gap: 1.25rem;
	}

	.avatar-lg {
		width: 72px;
		height: 72px;
		border-radius: 50%;
		object-fit: cover;
		flex: none;
	}

	.avatar-lg--initials {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		background: var(--color-accent-gradient, var(--color-accent));
		color: var(--color-on-accent);
		font-size: 1.5rem;
		font-weight: var(--weight-bold);
	}

	.avatar-info {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
		flex: 1;
		min-width: 0;
	}

	.avatar-info h2 {
		margin: 0;
		font-size: 1.25rem;
	}

	.avatar-edit-btn {
		align-self: flex-start;
		flex: none;
	}

	.role-badge {
		display: inline-flex;
		align-items: center;
		gap: 0.375rem;
		align-self: flex-start;
		padding: 0.1rem 0.55rem;
		border-radius: var(--radius-full);
		font-size: var(--text-sm);
		font-weight: var(--weight-semibold, 600);
		background: var(--color-bg-muted);
		color: var(--color-text);
	}

	.role-badge--admin {
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
	}

	.avatar-edit {
		display: flex;
		flex-direction: column;
		gap: 0.5rem;
		padding-top: 1rem;
		border-top: 1px solid var(--color-border);
	}

	.avatar-tabs {
		display: flex;
		gap: 0.5rem;
	}

	.avatar-tab {
		padding: 0.35rem 0.75rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-surface);
		color: var(--color-text-muted);
		cursor: pointer;
	}

	.avatar-tab--active {
		background: var(--color-bg-hover);
		color: var(--color-text);
	}

	.avatar-file-label {
		display: inline-flex;
		align-items: center;
		gap: 0.5rem;
		align-self: flex-start;
		cursor: pointer;
	}

	.avatar-preview {
		width: 96px;
		height: 96px;
		border-radius: 50%;
		object-fit: cover;
	}

	.info-grid {
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 1rem;
	}

	.info-item {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
	}

	.info-label {
		display: flex;
		align-items: center;
		gap: 0.375rem;
		color: var(--color-text-muted);
		font-size: var(--text-sm);
	}

	.info-value {
		font-weight: var(--weight-medium, 500);
		overflow-wrap: break-word;
	}

	.storage-stats {
		display: grid;
		grid-template-columns: repeat(3, 1fr);
		gap: 0.5rem;
		text-align: center;
	}

	.storage-stat {
		display: flex;
		flex-direction: column;
		gap: 0.125rem;
		padding: 0.75rem 0.5rem;
		background: var(--color-bg-muted);
		border-radius: var(--radius-md);
	}

	.stat-value {
		font-size: 1.25rem;
		font-weight: var(--weight-bold, 700);
	}

	.bar {
		height: 8px;
		background: var(--color-bg-muted);
		border-radius: var(--radius-full);
		overflow: hidden;
	}

	.bar__fill {
		height: 100%;
	}

	.bar__fill--green {
		background: var(--color-success-text, var(--color-accent));
	}

	.bar__fill--orange {
		background: var(--color-warning-text);
	}

	.bar__fill--red {
		background: var(--color-danger-text);
	}

	.muted {
		color: var(--color-text-muted);
		font-size: var(--text-sm);
		margin: 0;
	}

	.alert {
		display: flex;
		align-items: flex-start;
		gap: 0.5rem;
		padding: 0.75rem 1rem;
		border-radius: var(--radius-md);
	}

	.alert--info {
		background: var(--color-info-bg);
		color: var(--color-info-text);
	}

	.app-pw-create {
		display: flex;
		gap: 0.5rem;
		flex-wrap: wrap;
		/* Right-aligned: the primary action sits where one is looked for,
		   and the card's text stays left-anchored. */
		justify-content: flex-end;
	}

	/* Secondary lines under the timestamp: device, then address. */
	/* One line per level, so a mixed credential reads as two short lines
	   rather than one long one. */
	.pw-table__scopes {
		display: flex;
		align-items: baseline;
		gap: 0.3rem;
	}

	.pw-table__sub {
		display: block;
		color: var(--text-secondary);
		font-size: 0.75rem;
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

	.pw-table {
		width: 100%;
		border-collapse: collapse;
		font-size: var(--text-sm);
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

	.app-pw-auto {
		padding-top: 0.5rem;
		border-top: 1px solid var(--color-border);
	}

	.app-pw-auto__toggle {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		background: none;
		border: none;
		color: var(--color-text);
		cursor: pointer;
		font-size: 1rem;
		padding: 0.25rem 0;
	}

	form {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
	}

	label {
		display: flex;
		flex-direction: column;
		gap: 0.375rem;
		font-size: 0.875rem;
		color: var(--color-text);
	}

	label.checkbox {
		flex-direction: row;
		align-items: center;
		gap: 0.5rem;
	}

	input {
		padding: 0.5rem 0.625rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-input);
		color: var(--color-text);
		font-size: 1rem;
	}

	label.checkbox input {
		width: auto;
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

	.btn-secondary {
		background: var(--color-bg-hover);
	}

	.btn-primary {
		background: var(--color-primary);
		color: var(--color-text-light);
		border-color: transparent;
	}

	.btn-action {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		padding: 0.3rem;
		border: none;
		border-radius: var(--radius-md);
		background: none;
		color: var(--color-text-muted);
		cursor: pointer;
	}

	.btn-action--danger {
		color: var(--color-danger-alt);
	}

	button[type='submit'] {
		align-self: flex-start;
		padding: 0.5rem 1.25rem;
		border: none;
		border-radius: var(--radius-md);
		background: var(--color-primary);
		color: var(--color-text-light);
		cursor: pointer;
	}

	.link-btn {
		background: none;
		border: none;
		color: var(--color-primary);
		cursor: pointer;
		font-size: 0.8125rem;
	}

	.link-btn--danger {
		color: var(--color-danger-alt);
	}

	@media (width <= 32rem) {
		.info-grid {
			grid-template-columns: 1fr;
		}
	}

	@media (width <= 48rem) {
		.card button:not(.avatar-edit-btn, .avatar-tab, .btn-action, .app-pw-auto__toggle),
		.card .avatar-file-label {
			width: 100%;
		}
	}

	.pw-table__btn {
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

	.pw-table__btn:hover:not(:disabled) {
		background: var(--color-accent-bg);
	}

	.pw-table__btn:disabled {
		opacity: 0.5;
		cursor: default;
	}

	/* Restrictive half of the pair. Delete in the same cell is also red,
	   but it is icon-only — the label is what tells these apart. */
	.pw-table__btn--danger {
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
	.pw-table__btn--danger:hover:not(:disabled) {
		background: var(--color-danger-bg-hover);
		border-color: var(--color-danger-bg-hover);
		color: var(--color-danger-text);
	}

	/* NOT `display: flex` on the `<td>`. A table cell given a flex display
	   leaves the table's row-height algorithm, so it stops stretching to
	   the row and the last column rendered shorter than its neighbours.
	   The cell stays a `table-cell`; an inner wrapper does the flexing. */
	.pw-table__actions {
		white-space: nowrap;
	}

	.pw-table__actions-inner {
		display: flex;
		align-items: center;
		gap: 0.375rem;
	}

	.pw-table__prefix {
		display: block;
		color: var(--text-secondary);
		font-size: 0.75rem;
	}
</style>
