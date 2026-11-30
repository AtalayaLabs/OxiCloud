<script lang="ts">
	import { errorMessage, errorToast } from '$lib/utils/errors';
	import { resolveDynamic, safeRedirectTarget } from '$lib/utils/appPath';
	import { relativeTimeAgo } from '$lib/utils/time';
	import { onMount, tick } from 'svelte';
	import { goto } from '$app/navigation';
	import type { Pathname } from '$app/types';
	import { page } from '$app/state';
	import { ApiError } from '$lib/api/client';
	import {
		changePassword,
		createAppPassword,
		listAppPasswords,
		deleteAppPassword,
		updateAppPassword,
		updateAvatar,
		updateProfile
	} from '$lib/api/endpoints/profile';
	import { deviceLabel } from '$lib/utils/deviceIdentity';
	import {
		ceilingByArea,
		parseScopes,
		toScopeString,
		type ParsedScope
	} from '$lib/utils/scopeAreas';
	import ScopePicker from '$lib/components/ScopePicker.svelte';
	import Modal from '$lib/components/Modal.svelte';
	import { accessLabel, groupScopesByAccess } from '$lib/utils/scopeAreas';
	// Phase-4 cleanup: the two types we need come from the generated
	// SDK directly, NOT re-exported through the wrapper. Pass-through
	// re-exports hide drift — if the backend DTO shape changes, the
	// SDK regen catches it only when callers consume the SDK type
	// at their own import site. See `feedback_no_passthrough_reexports`
	// memory.
	import type {
		AppPasswordSummaryDto,
		UpdateProfileDto
	} from '$lib/api/generated/openapi/types.gen';
	import { fetchMe, startOidcLink, unlinkOidc } from '$lib/api/endpoints/auth';
	import { setLocale, t, type Locale } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import LanguageSelect from '$lib/components/LanguageSelect.svelte';
	import { confirmDialog } from '$lib/stores/dialogs.svelte';
	import ConfirmButton from '$lib/components/ConfirmButton.svelte';
	import { preferences } from '$lib/stores/preferences.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { isAtLeastAdmin } from '$lib/utils/roles';
	import { ui } from '$lib/stores/ui.svelte';
	import { formatBytes } from '$lib/utils/format';
	import { formatDate } from '$lib/utils/display';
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

	let currentPw = $state('');
	let newPw = $state('');
	let confirmPw = $state('');

	let savingProfile = $state(false);
	let savingPassword = $state(false);

	let avatarBusy = $state(false);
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

	// Avatar edit panel.
	let avatarEditOpen = $state(false);
	let avatarTab = $state<'url' | 'upload'>('url');
	let avatarUrl = $state('');
	let avatarPreview = $state<string | null>(null);
	let uploadedDataUrl = $state<string | null>(null);
	let avatarImgFailed = $state(false);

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

	const isOidc = $derived(session.me?.full.federation_kind === 'oidc');
	const isLocal = $derived(!session.me?.full.federation_kind);
	const usernameClaimed = $derived(!!session.user?.username);
	const isAdmin = $derived(isAtLeastAdmin(session.user?.role));
	const canEditImage = $derived(session.me?.can_edit_image === true && isLocal);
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
	const timeAgo = (value: string | null | undefined): string =>
		relativeTimeAgo(value, { empty: t('profile.never', 'Never'), invalidAsString: true });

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
		hydrate();
		void loadAppPasswords();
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

<div class="profile" class:profile--mandatory={mandatoryMode}>
	<h1>{t('nav.profile', 'Profile')}</h1>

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
					{#if isOidc && session.user.image}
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

					<div class="avatar-edit-actions">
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
					<div class="info-value">{timeAgo(session.me?.full.last_login_at)}</div>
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
					<button type="submit" data-testid="profile-save-btn" disabled={savingProfile}
						>{t('profile.save_profile', 'Save changes')}</button
					>
				</form>
			{/if}
		</div>

		<!-- App passwords -->
		{#if !appPwLoadFailed}
			<div class="card">
				<h2><Icon name="key" /> {t('profile.app_passwords', 'App Passwords')}</h2>
				<p class="muted">
					{t(
						'profile.app_pw_desc',
						'Generate passwords for WebDAV, CalDAV, and CardDAV clients. Each password is shown only once.'
					)}
				</p>

				<div class="app-pw-create">
					<button
						class="btn btn-primary"
						data-testid="profile-app-pw-generate-btn"
						onclick={openCreateDialog}
					>
						<Icon name="plus" />
						{t('profile.add', 'Add')}
					</button>
				</div>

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
					<table class="pw-table">
						<thead>
							<tr>
								<th>{t('profile.col_label', 'Label')}</th>
								<th>{t('profile.col_access', 'Access')}</th>
								<th>{t('profile.col_created', 'Created')}</th>
								<th>{t('profile.col_last_used', 'Last Used')}</th>
								<th>{t('profile.col_status', 'Status')}</th>
								<th></th>
							</tr>
						</thead>
						<tbody>
							{#each appPasswords as p (p.id)}
								<tr>
									<td>
										{p.label}
										<!--
											The prefix is in the DTO and was shown nowhere. It is
											what disambiguates several identically labelled rows,
											which a user must be able to do before deleting one.
										-->
										<small class="pw-table__prefix">{p.prefix}</small>
										{#if p.origin !== 'user'}
											<span class="badge badge--count">{t('profile.origin_client', 'client')}</span>
										{/if}
									</td>

									<td>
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
											<span class="pw-table__scopes" title={accessLabel(group.access)}>
												<Icon name={group.icon} />
												{group.areas.join(', ')}
											</span>
										{/each}
										{#if groupScopesByAccess(p.scopes).length === 0}
											<span class="muted">{t('profile.scopes_none', 'Nothing')}</span>
										{/if}
									</td>
									<td>{formatDate(p.created_at)}</td>
									<!--
										Three lines — when, as what, from where — in one cell,
										because all three are written by the SAME touch. Separate
										columns implied they were independent measurements; they
										are one sample taken on an auth-cache miss, not a history.
									-->
									<td>
										{#if p.last_used_at}
											<span>{timeAgo(p.last_used_at)}</span>
											{#if deviceLabel(p.last_used_ua)}
												<!-- `title` carries the full agent; the line shows the
												     recognisable short form. Client-controlled text,
												     escaped by Svelte on interpolation. -->
												<small class="pw-table__sub" title={p.last_used_ua ?? ''}>
													{deviceLabel(p.last_used_ua)}
												</small>
											{/if}
											{#if p.last_used_ip}
												<small class="pw-table__sub">{p.last_used_ip}</small>
											{/if}
										{:else}
											<span class="muted">{t('profile.never', 'Never')}</span>
										{/if}
									</td>
									<td>
										{#if p.status === 'active'}
											<span class="badge badge--active">{t('profile.active', 'Active')}</span>
										{:else if p.status === 'disabled'}
											<span class="badge badge--revoked">{t('profile.disabled', 'Disabled')}</span>
										{:else}
											<span class="badge badge--revoked">{t('profile.expired', 'Expired')}</span>
										{/if}
									</td>
									<td class="pw-table__actions">
										<div class="pw-table__actions-inner">
											<!--
											Enable/disable is a plain button: it is reversible and
											keeps the secret, so it needs no confirmation. Delete
											is a ConfirmButton because it is permanent now — a
											second DELETE answers 404.
										-->
											{#if p.status !== 'expired'}
												<!--
												Icon + label, never icon alone: these are opposed
												actions, and the label is what disambiguates them.
												The icons name the ACTION, not the state — a
												`toggle-on` glyph beside a "Disable" label would
												have the icon describing what is and the label
												describing what happens, leaving the user to pick
												which to trust.

												`ban` already means "blocked / refused" elsewhere
												in this app (upload skip, revoked share), so it
												carries the right meaning rather than borrowing a
												new one. `play` was avoided because it already
												means playback.

												Red for the restrictive action, accent for the
												permissive one — never green.
											-->
												<button
													class="pw-table__btn"
													class:pw-table__btn--danger={p.status === 'active'}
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
											<!--
												Opens the same picker the create form uses. A button
												rather than inline controls, so the row stays
												scannable and the areas get room for their help text.
											-->
											<button
												class="pw-table__btn"
												data-testid={`profile-app-pw-scopes-${p.id}`}
												onclick={() => openScopeEditor(p)}
											>
												<Icon name="sliders-h" />
												<span>{t('profile.scopes_edit', 'Scopes')}</span>
											</button>
											<ConfirmButton
												icon="trash-alt"
												variant="icon"
												data-testid={`profile-app-pw-revoke-${p.id}`}
												title={t('profile.delete_title', 'Delete')}
												onconfirm={() => revokePw(p)}
											/>
										</div>
									</td>
								</tr>
							{/each}
						</tbody>
					</table>
				{/if}
			</div>
		{/if}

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
				<button type="submit" data-testid="profile-update-password-btn" disabled={savingPassword}>
					{t('profile.update_password', 'Update Password')}
				</button>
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
				<button type="submit" data-testid="profile-sso-connect-btn" disabled={ssoBusy}>
					{t(
						'profile.sso_connect_button',
						{ provider: oidcProviderName },
						'Connect with {{provider}}'
					)}
				</button>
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
				<button type="submit" data-testid="profile-sso-disconnect-btn" disabled={ssoBusy}>
					{t('profile.sso_disconnect_button', 'Disconnect Single Sign-On')}
				</button>
			</form>
		{/if}
	{:else}
		<p>{t('common.loading', 'Loading…')}</p>
	{/if}
</div>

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

	.avatar-edit-actions {
		display: flex;
		gap: 0.5rem;
		flex-wrap: wrap;
		align-items: center;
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

	.pw-table th,
	.pw-table td {
		text-align: left;
		padding: 0.4rem 0.5rem;
		border-bottom: 1px solid var(--color-border);
	}

	.pw-table th {
		color: var(--color-text-muted);
		font-weight: var(--weight-semibold, 600);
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
