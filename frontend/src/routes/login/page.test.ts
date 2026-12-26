import { it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

const { goto, pageState, session } = vi.hoisted(() => {
	// `setUser` mirrors the real SessionStore method: sets the user and
	// runs `ensureActiveUser` (localStorage cleanup on account switch).
	// Tests don't care about the cleanup; the mock just assigns.
	const store: { user: unknown; setUser: (u: unknown) => void } = {
		user: null,
		setUser(u) {
			store.user = u;
		}
	};
	return {
		goto: vi.fn(),
		pageState: { url: new URL('http://localhost/login') } as { url: URL },
		session: store
	};
});
vi.mock('$app/navigation', () => ({ goto }));
vi.mock('$app/state', () => ({ page: pageState }));
vi.mock('$lib/stores/session.svelte', () => ({ session }));
vi.mock('$lib/api/endpoints/pendingFlow', () => ({
	describePendingFlow: vi.fn().mockResolvedValue({
		kind: 'nextcloud_pairing',
		expires_in_secs: 600
	}),
	flowDestination: (kind: string, token: string) =>
		kind === 'nextcloud_pairing' ? `/nextcloud/grant?flow=${token}` : null
}));
vi.mock('$lib/auth/logout', () => ({
	clearLocalSession: vi.fn().mockResolvedValue({}),
	performLogout: vi.fn()
}));
vi.mock('$lib/api/endpoints/auth', () => ({
	bindDpopIfPossible: vi.fn().mockResolvedValue(false),
	exchangeOidcCode: vi.fn(),
	fetchMe: vi.fn(),
	login: vi.fn(),
	register: vi.fn(),
	sendMagicLink: vi.fn(),
	setupAdmin: vi.fn()
}));

import * as auth from '$lib/api/endpoints/auth';
import * as logoutMod from '$lib/auth/logout';
import { peekStashedFlow, stashPendingFlow } from '$lib/utils/pendingFlowStash';
import { serverConfig } from '$lib/stores/serverConfig.svelte';
import LoginPage from './+page.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

// Default auth-method matrix the login page gates on. The real
// values come from `/api/config.auth.*`; the login page reads them
// reactively from the `serverConfig` singleton. Tests push values
// into `serverConfig.auth` directly (same approach `page.test.ts`
// uses for the registration-link gate) — one $state assignment
// swaps the whole matrix, no module remocking needed.
function setAuthMatrix(
	patch: Partial<{
		password: { enabled: boolean };
		magic_link: { enabled: boolean };
		registration: { enabled: boolean };
		oidc: {
			enabled: boolean;
			auto_redirect: boolean;
			providers: {
				issuer: string;
				provider_name: string;
				authorize_endpoint: string;
			}[];
		};
	}>
): void {
	serverConfig.auth = {
		...serverConfig.auth,
		password: patch.password ?? { enabled: true },
		magic_link: patch.magic_link ?? { enabled: true },
		registration: patch.registration ?? { enabled: true },
		oidc: patch.oidc ?? {
			enabled: false,
			auto_redirect: false,
			providers: []
		}
	};
}

beforeEach(() => {
	vi.clearAllMocks();
	pageState.url = new URL('http://localhost/login');
	session.user = null;
	m(auth.fetchMe).mockResolvedValue(null);
	// Default matrix: password + magic-link enabled, OIDC off,
	// registration enabled. The unified login form's magic-link
	// submit path is only reachable when `magic_link.enabled` is
	// true — without this reset the "sends a magic link" test
	// can't reach `sendMagicLink()`.
	setAuthMatrix({});
	// `setAuthMatrix` spreads the previous `auth`, so a test that flips
	// the verification policy would leak it into the next one.
	serverConfig.auth = { ...serverConfig.auth, require_verified_email: false };
	// `/api/auth/status` is retired — `initialized` now lives on
	// `serverConfig.initialized`. Reset to the "setup complete" default
	// each test; the setup-wizard tests flip to `false` locally.
	serverConfig.initialized = true;
});

// jsdom's `Location` can't be spied on in place (its setters trigger
// "not implemented" navigation errors), so swap the whole object for a
// stub around each test that needs to observe `window.location.replace`.
const originalLocation = window.location;
let replaceSpy: ReturnType<typeof vi.fn>;

beforeEach(() => {
	replaceSpy = vi.fn();
	Object.defineProperty(window, 'location', {
		configurable: true,
		value: { ...originalLocation, replace: replaceSpy }
	});
});

afterEach(() => {
	Object.defineProperty(window, 'location', { configurable: true, value: originalLocation });
});

it('logs in and redirects', async () => {
	m(auth.login).mockResolvedValue({ user: { id: '1' } });
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.input(screen.getByTestId('login-username-input'), { target: { value: 'admin' } });
	await fireEvent.input(screen.getByTestId('login-password-input'), { target: { value: 'pw' } });
	await fireEvent.click(screen.getByTestId('login-submit-btn'));
	await waitFor(() => expect(auth.login).toHaveBeenCalled());
});

it('exchanges an oidc code on mount and redirects', async () => {
	pageState.url = new URL('http://localhost/login?oidc_code=abc');
	m(auth.exchangeOidcCode).mockResolvedValue({ id: '1' });
	render(LoginPage);
	await waitFor(() => expect(auth.exchangeOidcCode).toHaveBeenCalledWith('abc'));
	await waitFor(() => expect(goto).toHaveBeenCalled());
});

it('skips the form when already authenticated', async () => {
	// The existing-session probe is gated on `hasSessionHint()` — no
	// `oxicloud_csrf` cookie ⇒ probe is skipped and no `fetchMe` fires
	// (see login/+page.svelte step 2 for the rationale). Plant the
	// cookie the backend would have set on a live session so the
	// probe path is exercised end-to-end here.
	document.cookie = 'oxicloud_csrf=test-token; Path=/';
	m(auth.fetchMe).mockResolvedValue({ id: '1' });
	render(LoginPage);
	await waitFor(() => expect(goto).toHaveBeenCalled());
	// Clean up so the following tests don't inherit the hint and
	// unexpectedly probe on their own boot.
	document.cookie = 'oxicloud_csrf=; Path=/; Max-Age=0';
});

it('enters setup mode on a fresh install', async () => {
	serverConfig.initialized = false;
	render(LoginPage);
	await screen.findByTestId('login-setup-form');
});

// #112: SSO-only fresh install showed the setup form, which minted a
// password admin that could never sign in.
it('skips setup on a fresh SSO-only install', async () => {
	serverConfig.initialized = false;
	setAuthMatrix({
		password: { enabled: false },
		magic_link: { enabled: false },
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'Acme SSO',
					authorize_endpoint: 'https://idp.test/auth'
				}
			]
		}
	});
	render(LoginPage);
	await screen.findByTestId('login-oidc-btn');
	expect(screen.queryByTestId('login-setup-form')).toBeNull();
	expect(screen.queryByTestId('login-to-setup-btn')).toBeNull();
});

it('sends a magic link when the password field is left empty', async () => {
	// Unified form: the same identifier input drives both flows. Filling
	// the identifier and leaving password empty makes `submitAsMagicLink`
	// derived resolve to true — the single submit button then dispatches
	// to `sendMagicLink` instead of `login`.
	m(auth.sendMagicLink).mockResolvedValue('sent');
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.input(screen.getByTestId('login-username-input'), {
		target: { value: 'a@b.test' }
	});
	// Password intentionally NOT filled.
	await fireEvent.click(screen.getByTestId('login-submit-btn'));
	// `undefined` for the flow: no pairing in progress on this render. The
	// argument is asserted rather than ignored so the next test's claim —
	// that a flow IS forwarded — means something; a loose matcher here
	// would pass whether or not the parameter was wired at all.
	await waitFor(() => expect(auth.sendMagicLink).toHaveBeenCalledWith('a@b.test', undefined));
	expect(auth.login).not.toHaveBeenCalled();
});

/**
 * A pairing started in a NextCloud client, continued by email.
 *
 * This is the one login path where the continuation can be lost without
 * any error: the user leaves for their mail client and returns through a
 * URL this page never sees, so if the token is not handed to the send
 * call it is gone for good — the user lands signed in on their files and
 * the client goes on polling a pairing nobody will complete.
 *
 * Pinned here, at the cheapest layer that can see it. The server half
 * (the token stored on the row, and the redemption landing on
 * `/login?flow=`) is pinned by
 * `tests/oidc/nc_pairing_via_magic_link.hurl`.
 */
it('forwards a pending flow to the magic-link send', async () => {
	// `beforeEach` resets this to a bare /login, so setting it here is
	// scoped to this test.
	pageState.url = new URL('http://localhost/login?flow=deadbeef');
	m(auth.sendMagicLink).mockResolvedValue('sent');
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.input(screen.getByTestId('login-username-input'), {
		target: { value: 'a@b.test' }
	});
	await fireEvent.click(screen.getByTestId('login-submit-btn'));
	await waitFor(() => expect(auth.sendMagicLink).toHaveBeenCalledWith('a@b.test', 'deadbeef'));
});

it('registers a new account', async () => {
	m(auth.register).mockResolvedValue(undefined);
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.click(screen.getByTestId('login-to-register-btn'));
	await fireEvent.input(screen.getByTestId('login-register-username-input'), {
		target: { value: 'u' }
	});
	await fireEvent.input(screen.getByTestId('login-register-email-input'), {
		target: { value: 'u@b.test' }
	});
	await fireEvent.input(screen.getByTestId('login-register-password-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('login-register-confirm-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.click(screen.getByTestId('login-register-submit-btn'));
	await waitFor(() => expect(auth.register).toHaveBeenCalled());
});

// Fill and submit the register form; `username` may be '' (optional).
async function submitRegistration(username: string, email: string, password: string) {
	await screen.findByTestId('login-form');
	await fireEvent.click(screen.getByTestId('login-to-register-btn'));
	await fireEvent.input(screen.getByTestId('login-register-username-input'), {
		target: { value: username }
	});
	await fireEvent.input(screen.getByTestId('login-register-email-input'), {
		target: { value: email }
	});
	await fireEvent.input(screen.getByTestId('login-register-password-input'), {
		target: { value: password }
	});
	await fireEvent.input(screen.getByTestId('login-register-confirm-input'), {
		target: { value: password }
	});
	await fireEvent.click(screen.getByTestId('login-register-submit-btn'));
	await screen.findByTestId('login-form', {}, { timeout: 1000 });
}

// Regression pin: after register the login form came up with an empty
// identifier, so the user had to retype the name they just chose. It
// is now prefilled — with the username, or with the email when the
// optional username was left blank (login dispatches on `@`). Also pins
// the highlighted "confirm your email first" line: shown only for a
// password signup on a server with `require_verified_email`, where the
// first login is refused until the address is confirmed.
it('prefills the username after register and flags required email confirmation', async () => {
	serverConfig.auth = { ...serverConfig.auth, require_verified_email: true };
	m(auth.register).mockResolvedValue(undefined);
	render(LoginPage);
	await submitRegistration('newbie', 'newbie@x.test', 'TestPassword1!');
	expect((screen.getByTestId('login-username-input') as HTMLInputElement).value).toBe('newbie');
	const hint = screen.getByTestId('login-post-register-verify-hint').textContent ?? '';
	expect(hint).toContain('Confirm your email');
	// The hint must hold whether the server mails the link at registration
	// or only on the first refused login. "Sign in once to receive the
	// link" was wrong once registration mailed it: the login inside the
	// resend cooldown sends nothing, so a user following the hint waited
	// for a mail that never came. Inbox first, signing in as the fallback.
	expect(hint).toContain('inbox');
	expect(hint).not.toContain('Sign in once to receive');
});

it('prefills the email when no username was chosen, without the confirmation hint', async () => {
	m(auth.register).mockResolvedValue(undefined);
	render(LoginPage);
	await submitRegistration('', 'anon@x.test', 'TestPassword1!');
	expect((screen.getByTestId('login-username-input') as HTMLInputElement).value).toBe(
		'anon@x.test'
	);
	expect(screen.getByTestId('login-post-register-notice')).toBeTruthy();
	expect(screen.queryByTestId('login-post-register-verify-hint')).toBeNull();
});

// Register-link visibility gate. The login page must hide the
// "Create one" button when the server advertises
// `/api/config.auth.registration.enabled: false` — the same signal
// `POST /api/auth/register` enforces on the wire. Pins both
// directions so a future refactor that drops the gate silently
// (every login page shows the link again) OR silently inverts the
// condition (hidden when enabled) trips a failing assertion.
//
// The default matrix (set by `beforeEach` via `setAuthMatrix({})`)
// has `registration.enabled: true`, so the "visible when enabled"
// case needs no per-test setup. The "hidden when disabled" case
// overrides via the same helper; `beforeEach` resets on the next test.
it('shows the register link when registration is enabled (default)', async () => {
	render(LoginPage);
	await screen.findByTestId('login-form');
	expect(screen.queryByTestId('login-to-register-btn')).toBeTruthy();
});

it('hides the register link when registration.enabled is false', async () => {
	setAuthMatrix({ registration: { enabled: false } });
	render(LoginPage);
	await screen.findByTestId('login-form');
	expect(screen.queryByTestId('login-to-register-btn')).toBeNull();
});

it('shows an error message when login fails', async () => {
	m(auth.login).mockRejectedValue(new Error('bad credentials'));
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.input(screen.getByTestId('login-username-input'), { target: { value: 'admin' } });
	await fireEvent.input(screen.getByTestId('login-password-input'), { target: { value: 'wrong' } });
	await fireEvent.click(screen.getByTestId('login-submit-btn'));
	await waitFor(() => expect(screen.getByText('bad credentials')).toBeTruthy());
});

it('rejects a registration with mismatched passwords without calling the API', async () => {
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.click(screen.getByTestId('login-to-register-btn'));
	await fireEvent.input(screen.getByTestId('login-register-username-input'), {
		target: { value: 'u' }
	});
	await fireEvent.input(screen.getByTestId('login-register-password-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('login-register-confirm-input'), {
		target: { value: 'Different1!' }
	});
	await fireEvent.click(screen.getByTestId('login-register-submit-btn'));
	expect(auth.register).not.toHaveBeenCalled();
});

// AtalayaLabs/OxiCloud#677 — client-side length gate reads
// `serverConfig.auth.min_password_length` (default 8 in unit-test
// context, since `serverConfig.load()` is never called here). A
// too-short password must be refused BEFORE any API call — pre-fix
// the request would fly out and, on the setup path specifically,
// leave a claim behind that locked the operator out.

it('rejects a registration with a too-short password without calling the API', async () => {
	render(LoginPage);
	await screen.findByTestId('login-form');
	await fireEvent.click(screen.getByTestId('login-to-register-btn'));
	await fireEvent.input(screen.getByTestId('login-register-username-input'), {
		target: { value: 'shorty' }
	});
	await fireEvent.input(screen.getByTestId('login-register-email-input'), {
		target: { value: 'shorty@x.test' }
	});
	// 7 chars — one below the default `min_password_length` of 8.
	await fireEvent.input(screen.getByTestId('login-register-password-input'), {
		target: { value: '1234567' }
	});
	await fireEvent.input(screen.getByTestId('login-register-confirm-input'), {
		target: { value: '1234567' }
	});
	await fireEvent.click(screen.getByTestId('login-register-submit-btn'));
	expect(auth.register).not.toHaveBeenCalled();
});

it('rejects an admin-setup submission with a too-short password without calling the API', async () => {
	serverConfig.initialized = false;
	m(auth.setupAdmin).mockResolvedValue(undefined);
	render(LoginPage);
	await screen.findByTestId('login-setup-form');
	await fireEvent.input(screen.getByTestId('login-setup-email-input'), {
		target: { value: 'admin@x.test' }
	});
	// 7 chars — below the min. `setupAdmin` must NOT fire: pre-fix
	// this call would have locked the operator out because the server
	// claimed initialization before it validated the password. The
	// FE gate is the defence in depth.
	await fireEvent.input(screen.getByTestId('login-setup-password-input'), {
		target: { value: '1234567' }
	});
	await fireEvent.input(screen.getByTestId('login-setup-confirm-input'), {
		target: { value: '1234567' }
	});
	await fireEvent.click(screen.getByTestId('login-setup-submit-btn'));
	expect(auth.setupAdmin).not.toHaveBeenCalled();
});

it('creates the first administrator in setup mode', async () => {
	serverConfig.initialized = false;
	m(auth.setupAdmin).mockResolvedValue(undefined);
	render(LoginPage);
	await screen.findByTestId('login-setup-form');
	await fireEvent.input(screen.getByTestId('login-setup-email-input'), {
		target: { value: 'admin@x.test' }
	});
	await fireEvent.input(screen.getByTestId('login-setup-password-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('login-setup-confirm-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.click(screen.getByTestId('login-setup-submit-btn'));
	await waitFor(() =>
		expect(auth.setupAdmin).toHaveBeenCalledWith('admin@x.test', 'TestPassword1!')
	);
});

// Regression pin: after a successful admin setup the page used to sit on
// the dead setup form for a fixed timeout (2 s, later 7 s) with the
// spinner already gone, and the success line vanished with the form.
// Now it swaps straight to the login form, keeps the success line as a
// dismissible notice there, and prefills the `admin` username. A revert
// to the timeout leaves the setup form up and fails the first wait.
it('hands off from admin setup to the login form with username prefilled', async () => {
	serverConfig.initialized = false;
	m(auth.setupAdmin).mockResolvedValue(undefined);
	render(LoginPage);
	await screen.findByTestId('login-setup-form');
	await fireEvent.input(screen.getByTestId('login-setup-email-input'), {
		target: { value: 'admin@x.test' }
	});
	await fireEvent.input(screen.getByTestId('login-setup-password-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('login-setup-confirm-input'), {
		target: { value: 'TestPassword1!' }
	});
	await fireEvent.click(screen.getByTestId('login-setup-submit-btn'));
	await screen.findByTestId('login-form', {}, { timeout: 1000 });
	expect(screen.queryByTestId('login-setup-form')).toBeNull();
	expect(screen.getByTestId('login-post-register-notice').textContent).toContain(
		'Administrator created'
	);
	expect((screen.getByTestId('login-username-input') as HTMLInputElement).value).toBe('admin');
});

it('renders an SSO sign-in link when an OIDC provider is configured', async () => {
	setAuthMatrix({
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'Acme SSO',
					authorize_endpoint: 'https://idp.test/auth'
				}
			]
		}
	});
	render(LoginPage);
	const sso = await screen.findByTestId('login-oidc-btn');
	expect(sso.getAttribute('href')).toBe('https://idp.test/auth');
});

// Auto-redirect on standalone OIDC is enforced server-side via the
// `auto_redirect_if_standalone_oidc` policy (see
// src/interfaces/web/mod.rs::oidc_standalone_login_redirect). The SPA no
// longer contains a client-side copy — a duplicate would override the admin's
// policy choice. We keep this test asserting the *negative* to lock in
// "SPA renders the click-to-continue button, no window.location.replace".
it('does not client-side auto-redirect when OIDC is the only login method', async () => {
	setAuthMatrix({
		password: { enabled: false },
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'SSO',
					authorize_endpoint: '/api/auth/oidc/authorize'
				}
			]
		}
	});
	render(LoginPage);
	await screen.findByTestId('login-oidc-btn');
	expect(replaceSpy).not.toHaveBeenCalled();
});

it('does not auto-redirect when password login is also enabled', async () => {
	setAuthMatrix({
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'SSO',
					authorize_endpoint: '/api/auth/oidc/authorize'
				}
			]
		}
	});
	render(LoginPage);
	await screen.findByTestId('login-form');
	expect(replaceSpy).not.toHaveBeenCalled();
});

it('does not auto-redirect after the IdP already returned an error (loop guard)', async () => {
	pageState.url = new URL('http://localhost/login?error=access_denied');
	setAuthMatrix({
		password: { enabled: false },
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'SSO',
					authorize_endpoint: '/api/auth/oidc/authorize'
				}
			]
		}
	});
	render(LoginPage);
	await screen.findByTestId('login-form');
	expect(replaceSpy).not.toHaveBeenCalled();
});

it('does not auto-redirect during first-run setup', async () => {
	serverConfig.initialized = false;
	// Password stays on: SSO-only installs skip setup entirely (#112).
	setAuthMatrix({
		password: { enabled: true },
		oidc: {
			enabled: true,
			auto_redirect: false,
			providers: [
				{
					issuer: 'https://idp.test/',
					provider_name: 'SSO',
					authorize_endpoint: '/api/auth/oidc/authorize'
				}
			]
		}
	});
	render(LoginPage);
	await screen.findByTestId('login-setup-form');
	expect(replaceSpy).not.toHaveBeenCalled();
});

/**
 * **The journey Ed verified by hand, pinned.**
 *
 * A pairing continues through `/login?flow=`, and twice it was lost on the
 * way: once because reading the parked token consumed it, once because the
 * carrier was a cookie that did not survive a front-channel OIDC logout.
 * `pendingFlowStash.test.ts` covers the carrier; these two cover the
 * WIRING, which is where both faults actually lived — the switch must park
 * the token, and the page must recover it.
 */
it('parks the pairing before handing the browser to an identity provider', async () => {
	sessionStorage.clear();
	pageState.url = new URL('http://localhost/login?flow=deadbeef');
	document.cookie = 'oxicloud_csrf=test-token; Path=/';
	m(auth.fetchMe).mockResolvedValue({ id: '1', username: 'admin', email: 'a@b.test' });
	// A federated session: the teardown hands back an end-session URL, and
	// following it is what loses anything held in the page.
	vi.mocked(logoutMod.clearLocalSession).mockResolvedValue({
		postLogoutUrl: 'https://idp.test/logout'
	});
	const replace = vi.fn();
	const realLocation = window.location;
	Object.defineProperty(window, 'location', {
		configurable: true,
		value: { ...realLocation, replace }
	});

	render(LoginPage);
	// Already signed in with a continuation waiting: confirm, do not
	// continue silently.
	await screen.findByTestId('login-identity-confirm');
	await fireEvent.click(screen.getByTestId('login-identity-switch'));

	await waitFor(() => expect(replace).toHaveBeenCalledWith('https://idp.test/logout'));
	// The token must be parked BEFORE the navigation, or the provider's
	// return leg has nothing to recover.
	expect(peekStashedFlow()).toBe('deadbeef');

	Object.defineProperty(window, 'location', { configurable: true, value: realLocation });
	document.cookie = 'oxicloud_csrf=; Path=/; Max-Age=0';
	sessionStorage.clear();
});

it('recovers a parked pairing when the URL carries none', async () => {
	sessionStorage.clear();
	// What the provider's post-logout redirect leaves us with: its own
	// configured URI, which cannot carry `?flow=`.
	stashPendingFlow('deadbeef');
	pageState.url = new URL('http://localhost/login');
	m(auth.fetchMe).mockResolvedValue(null);

	render(LoginPage);

	// The banner and the countdown are the user-visible proof the
	// continuation survived — Ed's "the countdown remains".
	await screen.findByTestId('login-flow-notice');
	expect(screen.getByTestId('login-flow-clock')).toBeTruthy();
	sessionStorage.clear();
});

/**
 * The identity screen is where the user DECIDES, so it is where the
 * deadline matters most — and it also has to say a pairing is waiting at
 * all, which for a while only the form did. The banner is one snippet
 * shared by both screens; this asserts the identity screen renders it,
 * because a snippet that stops being called from one place looks fine
 * from the other.
 */
it('shows the pairing banner and countdown on the identity screen', async () => {
	pageState.url = new URL('http://localhost/login?flow=deadbeef');
	document.cookie = 'oxicloud_csrf=test-token; Path=/';
	m(auth.fetchMe).mockResolvedValue({ id: '1', username: 'admin', email: 'a@b.test' });

	render(LoginPage);
	await screen.findByTestId('login-identity-confirm');
	// Both halves: that something is waiting, and how long is left.
	expect(screen.getByTestId('login-flow-notice')).toBeTruthy();
	expect(screen.getByTestId('login-flow-clock')).toBeTruthy();

	document.cookie = 'oxicloud_csrf=; Path=/; Max-Age=0';
});
