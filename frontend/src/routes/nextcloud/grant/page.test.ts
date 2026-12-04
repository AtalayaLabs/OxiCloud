import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

/**
 * The consent step had NINE `data-testid`s and nothing referenced one, so
 * every fault on it this session was found by a person looking at the
 * screen. Layout is not what these cover — a test would not have caught
 * the missing button class or the blocked scroll. The WIRING is: a Deny
 * pointing at the wrong call, a refused branch that cannot be reached, a
 * Grant enabled when it must not be, and above all the drive argument,
 * which already shipped a credential that authenticated and was refused
 * on every request.
 */
const { goto, pageState } = vi.hoisted(() => ({
	goto: vi.fn(),
	pageState: { url: new URL('http://localhost/nextcloud/grant?flow=deadbeef') } as {
		url: URL;
	}
}));
vi.mock('$app/navigation', () => ({ goto }));
vi.mock('$app/state', () => ({ page: pageState }));

// Real error classes: the page branches with `instanceof`, so a mock that
// returned plain objects would send every failure down the generic path
// and quietly pass.
const { pendingFlowOptions, grantPendingFlow, denyPendingFlow } = vi.hoisted(() => ({
	pendingFlowOptions: vi.fn(),
	grantPendingFlow: vi.fn(),
	denyPendingFlow: vi.fn()
}));
vi.mock('$lib/api/endpoints/pendingFlow', async () => {
	const real = await vi.importActual<typeof import('$lib/api/endpoints/pendingFlow')>(
		'$lib/api/endpoints/pendingFlow'
	);
	return {
		...real,
		pendingFlowOptions,
		grantPendingFlow,
		denyPendingFlow
	};
});
vi.mock('$lib/auth/logout', () => ({
	performLogout: vi.fn(),
	clearLocalSession: vi.fn().mockResolvedValue({})
}));

import { serverConfig } from '$lib/stores/serverConfig.svelte';
import GrantPage from './+page.svelte';

const HOME = { id: 'home-uuid', name: 'Home', is_home: true };
const SHARED = { id: 'shared-uuid', name: 'Team', is_home: false };

function options(patch: Record<string, unknown> = {}) {
	return {
		drives: [HOME, SHARED],
		suggested_scopes: 'oxicloud:files:rw,oxicloud:sharing:ro',
		client_name: 'Nextcloud desktop (macOS)',
		client_user_agent: 'mirall/35.0.3',
		browser_matches: true,
		expires_in_secs: 600,
		...patch
	};
}

beforeEach(() => {
	vi.clearAllMocks();
	pageState.url = new URL('http://localhost/nextcloud/grant?flow=deadbeef');
	serverConfig.auth = {
		...serverConfig.auth,
		credential_scopes: {
			app_password: [
				{ area: 'files', max_access: 'rw', token: 'oxicloud:files:rw' },
				{ area: 'sharing', max_access: 'ro', token: 'oxicloud:sharing:ro' }
			]
		}
	};
	pendingFlowOptions.mockResolvedValue(options());
	grantPendingFlow.mockResolvedValue({ login_name: 'admin', scopes: 'oxicloud:files:rw' });
	denyPendingFlow.mockResolvedValue(undefined);
});

it('names the client asking for access', async () => {
	render(GrantPage);
	const who = await screen.findByTestId('nextcloud-grant-client');
	// From the agent captured on the BACKCHANNEL, not this browser's.
	expect(who.textContent).toContain('Nextcloud desktop (macOS)');
});

it('starts with the scopes folded into a summary', async () => {
	render(GrantPage);
	await screen.findByTestId('nextcloud-grant-scope-summary');
	// Folded still STATES the grant — hiding it would make this a consent
	// screen that does not say what it consents to.
	expect(screen.getByTestId('nextcloud-grant-scope-summary').textContent).toMatch(/Files/i);
	// And the picker is not rendered until asked for.
	expect(screen.queryByTestId('scope-files-choice')).toBeNull();
});

it('unfolds the picker on Change', async () => {
	render(GrantPage);
	await fireEvent.click(await screen.findByTestId('nextcloud-grant-scope-edit'));
	await screen.findByTestId('scope-files-choice');
});

/**
 * **The regression that shipped.** A drive id puts a `~{uuid}` chroot
 * marker in the Basic-auth login name, and a real client asks for
 * `/remote.php/dav/files/<user>/` with the plain name — so marking the
 * DEFAULT drive mints a credential that authenticates, resolves its
 * chroot, and is then refused 403 on every request. Home must send
 * NOTHING.
 */
it('omits the drive for the home drive, and sends it for any other', async () => {
	render(GrantPage);
	await fireEvent.click(await screen.findByTestId('nextcloud-grant-btn'));
	await waitFor(() => expect(grantPendingFlow).toHaveBeenCalled());
	expect(grantPendingFlow.mock.calls[0][1].driveId).toBeUndefined();

	grantPendingFlow.mockClear();
	await fireEvent.click(screen.getByTestId(`nextcloud-grant-drive-${SHARED.id}`));
	await fireEvent.click(screen.getByTestId('nextcloud-grant-btn'));
	await waitFor(() => expect(grantPendingFlow).toHaveBeenCalled());
	expect(grantPendingFlow.mock.calls[0][1].driveId).toBe(SHARED.id);
});

/**
 * Deny must REVOKE, not navigate away: a refused flow left live is
 * completable by anyone still holding the token.
 */
it('revokes on Deny and shows the refused outcome', async () => {
	render(GrantPage);
	await fireEvent.click(await screen.findByTestId('nextcloud-deny-btn'));
	await waitFor(() => expect(denyPendingFlow).toHaveBeenCalledWith('deadbeef'));
	// The form is replaced by the outcome, with the terminal actions.
	await screen.findByTestId('nextcloud-grant-refused');
	expect(screen.getByTestId('nextcloud-refused-continue-btn')).toBeTruthy();
	expect(screen.getByTestId('nextcloud-refused-signout-btn')).toBeTruthy();
	expect(screen.queryByTestId('nextcloud-grant-btn')).toBeNull();
});

/**
 * Whoever holds the token can be granted, so a link opened in another
 * browser must not complete on one click. The confirmation gates it.
 */
it('blocks Grant until a foreign browser is confirmed', async () => {
	pendingFlowOptions.mockResolvedValue(options({ browser_matches: false }));
	render(GrantPage);
	const btn = (await screen.findByTestId('nextcloud-grant-btn')) as HTMLButtonElement;
	expect(btn.disabled).toBe(true);

	const box = screen
		.getByTestId('nextcloud-grant-confirm')
		.querySelector('input') as HTMLInputElement;
	await fireEvent.click(box);
	await waitFor(() => expect(btn.disabled).toBe(false));
});

/**
 * At zero the server refuses anyway; saying so stops the user filling the
 * form and losing the work to a 404 they cannot act on.
 */
it('disables Grant once the deadline has passed', async () => {
	pendingFlowOptions.mockResolvedValue(options({ expires_in_secs: 0 }));
	render(GrantPage);
	const btn = (await screen.findByTestId('nextcloud-grant-btn')) as HTMLButtonElement;
	await waitFor(() => expect(btn.disabled).toBe(true));
	expect(screen.getByTestId('nextcloud-grant-deadline').textContent).toMatch(/expired/i);
});

/** An expired flow cannot be retried here: the client polls the old token. */
it('tells the user to start again when the flow is gone', async () => {
	pendingFlowOptions.mockRejectedValue(new Error('404'));
	render(GrantPage);
	const err = await screen.findByTestId('nextcloud-grant-error');
	expect(err.textContent).toMatch(/expired/i);
});
