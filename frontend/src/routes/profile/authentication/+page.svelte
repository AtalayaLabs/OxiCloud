<script lang="ts">
	import { errorToast } from '$lib/utils/errors';
	import { resolveDynamic, safeRedirectTarget } from '$lib/utils/appPath';
	import { onMount, tick } from 'svelte';
	import { goto } from '$app/navigation';
	import type { Pathname } from '$app/types';
	import { page } from '$app/state';
	import { ApiError } from '$lib/api/client';
	import { changePassword } from '$lib/api/endpoints/profile';
	import {} from '$lib/utils/scopeAreas';
	import ContentSection from '$lib/components/ContentSection.svelte';
	// Phase-4 cleanup: the two types we need come from the generated
	// SDK directly, NOT re-exported through the wrapper. Pass-through
	// re-exports hide drift — if the backend DTO shape changes, the
	// SDK regen catches it only when callers consume the SDK type
	// at their own import site. See `feedback_no_passthrough_reexports`
	// memory.
	import type {} from '$lib/api/generated/openapi/types.gen';
	import { fetchMe, startOidcLink, unlinkOidc } from '$lib/api/endpoints/auth';
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import { confirmDialog } from '$lib/stores/dialogs.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { ui } from '$lib/stores/ui.svelte';

	let currentPw = $state('');
	let newPw = $state('');
	let confirmPw = $state('');

	let savingPassword = $state(false);

	// Auth-method state for the SSO link/unlink card + the
	// change-password card gate. All three come from
	// `/api/config.auth.*` (hydrated by `serverConfig.load()` at
	// boot) — the pre-consolidation `getOidcProviders()` second
	// fetch is retired. `$derived` so a late `/api/config` arrival
	// or a `ServerStatusChanged` refetch re-evaluates the UI matrix.
	const passwordLoginEnabled = $derived(serverConfig.auth.password.enabled);
	const oidcEnabled = $derived(serverConfig.auth.oidc.enabled);
	const oidcProviderName = $derived(serverConfig.auth.oidc.providers[0]?.provider_name || 'SSO');
	let ssoBusy = $state(false);

	// Show the change-password card when the user CAN change their
	// local password: they have `password_hash` on file AND the
	// deployment offers password login (backend `change_password`
	// refuses on either count — see `AuthApplicationService::change_password`).
	// Distinct from the OLD `isLocal && passwordLoginEnabled` gate,
	// which refused any SSO-linked account regardless of whether they
	// carried a local password. Hybrid accounts (OIDC + local
	// password) are a legitimate posture and MUST be able to rotate
	// their local credential; the new gate lets them, and the backend
	// refusal covers the pure-SSO case where has_password is false.
	const showPasswordCard = $derived(
		(session.me?.full.has_password ?? false) && passwordLoginEnabled
	);

	// SSO card gates — see docs/plan/oidc-account-linking.md.
	// Connect: only when OIDC is enabled AND the user isn't already linked.
	// Disconnect: only when currently OIDC-linked AND the user has an
	// alternative auth method (password or OPAQUE-registered) — else
	// unlinking would lock them out.
	const canConnectSso = $derived(oidcEnabled && !session.me?.full.federation_kind);
	// Show the disconnect button whenever the user is OIDC-linked.
	// The backend guard (`AuthApplicationService::unlink_oidc`) is the
	// source of truth for the "no alternative auth" refusal — it also
	// checks `opaque_registered`, which isn't exposed on UserDto today
	// (deliberately kept off `/api/auth/me` to avoid leaking OPAQUE
	// adoption status through user-directory endpoints). The UI shows
	// the button unconditionally and surfaces the backend's 403 as a
	// user-facing "set a password first" prompt.
	const canDisconnectSso = $derived(session.me?.full.federation_kind === 'oidc');

	/**
	 * Mandatory change-password mode. TRUE when the backend has
	 * flagged the account (`session.mustChangePassword`) OR the URL
	 * carries `?forcePasswordChange=1` (arrived here from the login
	 * form / layout guard). Either signal locks the page into a
	 * single-purpose form: banner + password card only, other cards
	 * hidden. The URL param is a belt-and-braces alongside the store
	 * — a stale-tab session that lost the flag momentarily still
	 * shows the mandatory UI if the URL says so, and the layout guard
	 * will bounce a non-flagged user back off `/profile` naturally.
	 */
	const forceModeQueryParam = $derived(page.url.searchParams.get('forcePasswordChange') === '1');
	const mandatoryMode = $derived(session.mustChangePassword || forceModeQueryParam);
	/**
	 * Destination to bounce back to after a successful change. Only
	 * consulted in mandatory mode; caller-supplied via `?next=<encoded>`
	 * (added by the layout guard). Falls back to `/files` — the
	 * standard SPA landing point — when absent or when the value
	 * isn't a same-origin path (`startsWith('/')`).
	 */
	const nextAfterChange = $derived.by(
		// Same validator as the login page. The hand-rolled
		// `startsWith('/')` here accepted `//evil.com`, which is
		// cross-origin — one shared check rather than two that drift.
		() => safeRedirectTarget(page.url.searchParams.get('next')) ?? '/files'
	);

	async function savePassword(e: SubmitEvent) {
		e.preventDefault();
		if (newPw !== confirmPw) {
			ui.notify(t('profile.password_mismatch', 'Passwords do not match'), 'error');
			return;
		}
		// Client-side length gate against the server's advertised
		// `AuthConfig::min_password_length` — matches the same rule
		// setup / register / upgrade honour, so operator overrides via
		// `OXICLOUD_AUTH_MIN_PASSWORD_LENGTH` take effect uniformly.
		const minLen = serverConfig.auth.min_password_length;
		if (newPw.length < minLen) {
			ui.notify(
				t(
					'auth.password_too_short',
					{ min: String(minLen) },
					'Password must be at least {{min}} characters long'
				),
				'error'
			);
			return;
		}
		if (newPw === currentPw) {
			// Fast client-side reject — the backend also enforces this
			// (400 `PasswordUnchanged`) but the SPA can save the round-
			// trip. Load-bearing in mandatory mode: silently accepting
			// same-as-current would clear the force flag without a real
			// rotation, defeating the "temporary password" pattern.
			ui.notify(
				t('profile.password_unchanged', 'New password must differ from the current one.'),
				'error'
			);
			return;
		}
		savingPassword = true;
		try {
			await changePassword(currentPw, newPw);
			currentPw = newPw = confirmPw = '';
			ui.notify(t('profile.password_updated', 'Password updated'), 'success');

			// If we're in mandatory mode, the backend just cleared the
			// force flag AND revoked all sessions. Refresh the session
			// so the layout guard lifts, then bounce to the intended
			// destination the layout captured on entry. Refresh order
			// matters: goto() before the session refresh would race
			// the layout's `mustChangePassword` derived and re-redirect
			// us right back to /profile.
			if (mandatoryMode) {
				try {
					const me = await fetchMe();
					if (me) session.setUser(me);
				} catch {
					/* stale session state is recoverable — the next request refreshes it */
				}
				// `resolveDynamic` IS `resolve` with the cast a runtime-chosen route
				// needs; the rule cannot follow a helper. See its doc in appPath.ts.
				// eslint-disable-next-line svelte/no-navigation-without-resolve
				await goto(resolveDynamic(nextAfterChange as Pathname), { replaceState: true });
			}
		} catch (err) {
			// Remap the backend's `PasswordUnchanged` error_type to a
			// specific, translatable message — the generic errorToast
			// would show the raw server string. Every other error
			// path still flows through errorToast.
			if (err instanceof ApiError && err.errorType === 'PasswordUnchanged') {
				ui.notify(
					t('profile.password_unchanged', 'New password must differ from the current one.'),
					'error'
				);
			} else {
				errorToast(err);
			}
		} finally {
			savingPassword = false;
		}
	}

	// In mandatory mode, focus the current-password input as soon as
	// the DOM is ready so the user can type without scrolling / clicking
	// around to find the form. `tick()` waits for the reactive render;
	// the null-check tolerates the (rare) case where the form isn't
	// mounted yet on first paint.
	onMount(async () => {
		if (!mandatoryMode) return;
		await tick();
		const el = document.querySelector<HTMLInputElement>(
			'[data-testid="profile-current-password-input"]'
		);
		el?.focus();
	});

	onMount(async () => {
		if (!session.loaded) await session.load();
		// Auth-method state is read reactively from `serverConfig.auth.*`
		// — no second fetch needed on this mount.

		// Toast handling for the OIDC-link callback redirect. The
		// backend redirects here with `?linked=1` on success or
		// `?link_error=<reason>` on refusal (see plan doc for the
		// stable reason keys). Show a translated toast and strip the
		// query params via history.replaceState so a page reload
		// doesn't re-fire the toast.
		const params = page.url.searchParams;
		const linked = params.get('linked');
		const linkError = params.get('link_error');
		if (linked === '1') {
			ui.notify(t('profile.sso_linked_success', 'Single sign-on connected successfully.'), 'info');
			// Session's federation_kind may still be stale from before
			// the round-trip; re-fetch to pick up the fresh columns
			// (federation_kind should now be 'oidc').
			try {
				const me = await fetchMe();
				if (me) session.me = me;
			} catch {
				/* stale session is recoverable — next request refreshes */
			}
		} else if (linkError) {
			// Map the stable reason keys to translated messages. Falls
			// back to a generic message for keys we don't recognise
			// (forward-compatible with new refusal reasons).
			// 10 s dwell (vs the 4 s default) — the copy is long enough
			// that the default vanishes before the user finishes reading.
			const msg = ssoLinkErrorMessage(linkError);
			ui.notify(msg, 'error', 10000);
		}
		if (linked !== null || linkError !== null) {
			const stripped = new URL(page.url);
			stripped.searchParams.delete('linked');
			stripped.searchParams.delete('link_error');
			window.history.replaceState(
				window.history.state,
				'',
				stripped.pathname + stripped.search + stripped.hash
			);
		}
	});

	function ssoLinkErrorMessage(key: string): string {
		// Keys match the `reason` field of `federation.link_refused`
		// audit events — see docs/plan/oidc-account-linking.md.
		switch (key) {
			case 'email_mismatch':
				return t(
					'profile.sso_link_error_email_mismatch',
					"The email from your SSO provider doesn't match your OxiCloud account email."
				);
			case 'email_not_provided':
				return t(
					'profile.sso_link_error_email_not_provided',
					"Your SSO provider didn't return an email address, so we can't verify the link."
				);
			case 'already_linked_elsewhere':
				return t(
					'profile.sso_link_error_already_linked_elsewhere',
					'This SSO identity is already linked to a different OxiCloud account.'
				);
			case 'already_linked':
				return t(
					'profile.sso_link_error_already_linked',
					'Your account is already linked to a different SSO identity. Disconnect first.'
				);
			case 'session_expired':
				return t(
					'profile.sso_link_error_session_expired',
					'Your session expired during the SSO round-trip. Please sign in again.'
				);
			default:
				return t('profile.sso_link_error_generic', 'SSO link failed. Please try again.');
		}
	}

	async function onConnectSso(e: SubmitEvent) {
		e.preventDefault();
		ssoBusy = true;
		try {
			const url = await startOidcLink();
			// Full-page navigation so the browser leaves the SPA and
			// hits the IdP; the callback lands back on /profile via
			// the extended callback dispatch. `goto()` would stay in
			// the SPA and never leave.
			window.location.assign(url);
		} catch (err) {
			ssoBusy = false;
			errorToast(err);
		}
	}

	async function onDisconnectSso(e: SubmitEvent) {
		e.preventDefault();
		const ok = await confirmDialog({
			title: t('profile.sso_disconnect_confirm_title', 'Disconnect Single Sign-On?'),
			message: t(
				'profile.sso_disconnect_confirm_message',
				"You'll only be able to sign in with your password or OPAQUE credential after this."
			),
			confirmText: t('profile.sso_disconnect_confirm_button', 'Disconnect'),
			danger: true
		});
		if (!ok) return;
		ssoBusy = true;
		try {
			await unlinkOidc();
			const me = await fetchMe();
			if (me) session.me = me;
			ui.notify(t('profile.sso_unlinked_success', 'Single sign-on disconnected.'), 'info');
		} catch (err) {
			if (err instanceof ApiError && err.errorType === 'NoAlternativeAuth') {
				ui.notify(
					t(
						'profile.sso_unlink_no_alt_auth',
						'Set a password first — otherwise you would be locked out.'
					),
					'error',
					10000
				);
			} else {
				errorToast(err);
			}
		} finally {
			ssoBusy = false;
		}
	}
</script>

<svelte:head><title>{t('nav.profile', 'Profile')} · OxiCloud</title></svelte:head>

<ContentSection title={t('profile.section_authentication', 'Authentication')}>
	{#if mandatoryMode}
		<!--
				Mandatory-mode banner. Rendered above every other section
				whenever `session.mustChangePassword` is TRUE or the URL
				carries `?forcePasswordChange=1`. Explains WHY the user
				landed here (an admin picked a temporary password) and
				what they need to do (rotate before continuing). Backend
				also refuses every non-allowlisted endpoint with 403
				PasswordChangeRequired — so a user who dismisses the
				banner via URL manipulation still can't reach any file /
				DAV / admin endpoint until the change lands.
			-->
		<div
			class="mandatory-banner"
			role="alert"
			data-testid="profile-mandatory-change-password-banner"
		>
			<Icon name="shield-alt" />
			<div class="mandatory-banner__body">
				<strong>
					{t('profile.mandatory_change_title', 'Please change your password to continue.')}
				</strong>
				<p>
					{t(
						'profile.mandatory_change_body',
						'An administrator has set a temporary password for your account. Choose your own password below before you can access the rest of the application.'
					)}
				</p>
			</div>
		</div>
	{/if}

	{#if session.user}
		<!-- Change password -->
		{#if showPasswordCard}
			<form class="card password-card" data-testid="profile-password-form" onsubmit={savePassword}>
				<h2><Icon name="key" /> {t('profile.change_password', 'Change Password')}</h2>
				<label>
					<span>{t('profile.current_password', 'Current Password')}</span>
					<input
						type="password"
						data-testid="profile-current-password-input"
						bind:value={currentPw}
						autocomplete="current-password"
					/>
				</label>
				<label>
					<span>{t('profile.new_password', 'New Password')}</span>
					<input
						type="password"
						data-testid="profile-new-password-input"
						bind:value={newPw}
						minlength="8"
						autocomplete="new-password"
					/>
					<small class="muted">{t('profile.min_8_chars', 'At least 8 characters')}</small>
				</label>
				<label>
					<span>{t('profile.confirm_password', 'Confirm New Password')}</span>
					<input
						type="password"
						data-testid="profile-confirm-password-input"
						bind:value={confirmPw}
						minlength="8"
						autocomplete="new-password"
					/>
				</label>
				<div class="section-card__actions">
					<button type="submit" data-testid="profile-update-password-btn" disabled={savingPassword}>
						{t('profile.update_password', 'Update Password')}
					</button>
				</div>
			</form>
		{/if}

		<!--
				OIDC identity link / unlink card. See
				docs/plan/oidc-account-linking.md § UX flow.

				Two mutually-exclusive states: Connect (no federation yet) or
				Disconnect (currently OIDC-linked). The Connect button
				navigates to the IdP; the Disconnect button unlinks and
				refreshes the session. Backend enforces safety checks —
				email-match on link, no-alternative-auth refusal on unlink.
			-->
		{#if canConnectSso}
			<form class="card sso-card" data-testid="profile-sso-connect-card" onsubmit={onConnectSso}>
				<h2><Icon name="link" /> {t('profile.sso_connect_title', 'Connect Single Sign-On')}</h2>
				<p>
					{t(
						'profile.sso_connect_description',
						{ provider: oidcProviderName },
						'Link your account to {{provider}} so you can sign in with SSO instead of your password.'
					)}
				</p>
				<div class="section-card__actions">
					<button type="submit" data-testid="profile-sso-connect-btn" disabled={ssoBusy}>
						{t(
							'profile.sso_connect_button',
							{ provider: oidcProviderName },
							'Connect with {{provider}}'
						)}
					</button>
				</div>
			</form>
		{:else if canDisconnectSso}
			<form
				class="card sso-card"
				data-testid="profile-sso-disconnect-card"
				onsubmit={onDisconnectSso}
			>
				<h2><Icon name="link" /> {t('profile.sso_disconnect_title', 'Single Sign-On')}</h2>
				<p>
					{t(
						'profile.sso_disconnect_description',
						{ provider: oidcProviderName },
						'Your account is connected to {{provider}}. Disconnecting will require you to sign in with your password from now on.'
					)}
				</p>
				<div class="section-card__actions">
					<button type="submit" data-testid="profile-sso-disconnect-btn" disabled={ssoBusy}>
						{t('profile.sso_disconnect_button', 'Disconnect Single Sign-On')}
					</button>
				</div>
			</form>
		{/if}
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

	.card {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
		padding: 1.5rem;
		background: var(--color-bg-surface);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-lg);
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

	.mandatory-banner__body strong {
		display: block;
		margin-bottom: 0.25rem;
	}

	.mandatory-banner__body p {
		margin: 0;
		font-size: 0.9rem;
		color: var(--color-text-muted);
	}

	.card h2 {
		margin: 0 0 0.25rem;
		font-size: 1.125rem;
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}

	.muted {
		color: var(--color-text-muted);
		font-size: var(--text-sm);
		margin: 0;
	}

	/* Secondary lines under the timestamp: device, then address. */
	/* One line per level, so a mixed credential reads as two short lines
	   rather than one long one. */

	/* The dialog's label field. The row's old `input` rule went with the
	   inline create form it styled. */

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

	input {
		padding: 0.5rem 0.625rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-input);
		color: var(--color-text);
		font-size: 1rem;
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

	@media (width <= 48rem) {
		.card button:not(.avatar-edit-btn, .avatar-tab, .btn-action, .app-pw-auto__toggle) {
			width: 100%;
		}
	}

	/* Restrictive half of the pair. Delete in the same cell is also red,
	   but it is icon-only — the label is what tells these apart. */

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

	/* NOT `display: flex` on the `<td>`. A table cell given a flex display
	   leaves the table's row-height algorithm, so it stops stretching to
	   the row and the last column rendered shorter than its neighbours.
	   The cell stays a `table-cell`; an inner wrapper does the flexing. */
</style>
