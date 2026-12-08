import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { buildSelfMe } from '../profileTestFixtures';

// `vi.mock` / `vi.hoisted` are hoisted per module, so the mock wiring stays
// in each spec; only the session SHAPE is shared (see profileTestFixtures).
const { session, ui } = vi.hoisted(() => {
	const me = {
		full: {
			user: {
				id: '1',
				username: 'admin',
				email: 'a@x.test',
				given_name: 'A',
				family_name: 'B',
				role: 'admin',
				is_external: false
			},
			storage_used_bytes: 100,
			storage_quota_bytes: 1000,
			has_password: true
		}
	};
	return {
		session: { loaded: true, load: vi.fn(), me, user: me.full.user },
		ui: { notify: vi.fn() }
	};
});
vi.mock('$lib/stores/session.svelte', () => ({ session }));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$lib/stores/dialogs.svelte', () => ({ confirmDialog: vi.fn() }));
vi.mock('$lib/utils/errors', () => ({ errorToast: vi.fn() }));
// Auth-method state is read from `serverConfig.auth.*`, whose singleton
// defaults already match what these specs expect (`password.enabled: true`,
// OIDC off) — so no auth-endpoint behaviour needs mocking, only the module.
vi.mock('$lib/api/endpoints/auth', () => ({
	fetchMe: vi.fn(),
	startOidcLink: vi.fn(),
	unlinkOidc: vi.fn()
}));
vi.mock('$lib/api/endpoints/profile', () => ({
	changePassword: vi.fn(),
	createAppPassword: vi.fn(),
	isAutoAppPassword: () => false,
	listAppPasswords: vi.fn(),
	deleteAppPassword: vi.fn(),
	updateAvatar: vi.fn(),
	updateProfile: vi.fn()
}));

import * as profile from '$lib/api/endpoints/profile';
import ProfilePage from './+page.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

beforeEach(() => {
	vi.clearAllMocks();
	session.loaded = true;
	const me = buildSelfMe();
	session.me = me;
	session.user = me.full.user;
	m(profile.listAppPasswords).mockResolvedValue([]);
	m(profile.updateProfile).mockResolvedValue(undefined);
});

it('generates an app password', async () => {
	m(profile.createAppPassword).mockResolvedValue({ id: 'ap1', secret: 'xyz', label: 'tok' });
	render(ProfilePage);

	// Creation is a dialog now: [Add] opens it, the label and the scope
	// picker live inside, and a second button commits. Driving it through
	// the dialog is also what pins that the commit button is REACHABLE
	// when `/api/config` has not loaded — the ceiling is empty here, and an
	// earlier version disabled the button on an empty selection, which made
	// the dialog unusable in exactly this state.
	await fireEvent.click(await screen.findByTestId('profile-app-pw-generate-btn'));
	await fireEvent.input(await screen.findByTestId('profile-app-pw-label-input'), {
		target: { value: 'tok' }
	});
	await fireEvent.click(screen.getByTestId('profile-app-pw-dialog-save'));
	await waitFor(() =>
		// Second argument is `undefined` because the ceiling is empty in this
		// harness, so the picker selects nothing. That is the "no ceiling
		// known" case, NOT "the user chose nothing": the wrapper omits
		// `scopes` and the server applies its own default rather than this
		// client inventing one.
		expect(profile.createAppPassword).toHaveBeenCalledWith('tok', undefined)
	);
});

it('hands the new secret over in the dialog, not just the card', async () => {
	m(profile.createAppPassword).mockResolvedValue('s3cr3t-value');
	render(ProfilePage);

	await fireEvent.click(await screen.findByTestId('profile-app-pw-generate-btn'));
	await fireEvent.input(await screen.findByTestId('profile-app-pw-label-input'), {
		target: { value: 'tok' }
	});
	await fireEvent.click(screen.getByTestId('profile-app-pw-dialog-save'));

	// The dialog STAYS OPEN and shows the secret. It is displayed exactly
	// once, so closing and relying on the card below being noticed is the
	// failure this pins — a user who scrolled, or whose list is long, would
	// never see it.
	const secret = await screen.findByTestId('profile-app-pw-dialog-secret');
	expect(secret.textContent).toContain('s3cr3t-value');

	// And the acknowledgement is explicit rather than a generic close, so
	// dismissing it is a decision.
	expect(screen.getByTestId('profile-app-pw-dialog-done')).toBeTruthy();

	// The secret is NOT also dumped onto the page. It lives exactly as long
	// as the dialog that hands it over, so there is nothing left behind
	// after dismissal and one place it can be read from.
	expect(screen.queryByTestId('profile-app-pw-copy-btn')).toBeNull();
});

it('reports a dialog error inside the dialog, not as a toast', async () => {
	render(ProfilePage);
	await fireEvent.click(await screen.findByTestId('profile-app-pw-generate-btn'));

	// Commit with no label. The complaint has to appear IN the dialog: a
	// toast fires behind the modal backdrop, so the user would be left
	// looking at a dialog that simply did nothing.
	await fireEvent.click(screen.getByTestId('profile-app-pw-dialog-save'));

	const err = await screen.findByTestId('profile-app-pw-dialog-error');
	expect(err.textContent).toBeTruthy();
	// And nothing was sent.
	expect(profile.createAppPassword).not.toHaveBeenCalled();
});

it('deletes an existing app password on the second click', async () => {
	// `status` is explicit here because the page now tests
	// `p.status === 'active'`. The previous check was
	// `p.active !== false`, which rendered the button for a fixture that
	// declared no state at all — so this fixture passed by omission. A
	// total enum cannot be satisfied by absence, which is the point of it.
	m(profile.listAppPasswords).mockResolvedValue([
		{
			id: 'ap1',
			label: 'CLI token',
			created_at: '2024-01-01T00:00:00Z',
			status: 'active'
		}
	]);
	m(profile.deleteAppPassword).mockResolvedValue(undefined);
	render(ProfilePage);
	const revoke = await screen.findByTestId('profile-app-pw-revoke-ap1');
	await fireEvent.click(revoke);
	expect(profile.deleteAppPassword).not.toHaveBeenCalled();
	await fireEvent.click(revoke);
	await waitFor(() => expect(profile.deleteAppPassword).toHaveBeenCalledWith('ap1'));
});

// The stacked-cell grammar: WHEN, then WHERE, then WHAT, shared with the
// sessions tables (docs/architecture/ui-conventions.md). Order is
// load-bearing rather than cosmetic — both time cells are top-aligned so
// their lines register across, which only puts the addresses on one row
// while the address is the second line in each.
//
// Unlike a session, every fact here IS a last-used fact: `last_used_ua` is
// re-sampled per use, where a session's agent is stamped once at creation
// and therefore lives in its Created cell. Same grammar, different cell —
// by necessity, not inconsistency.
it('orders the last-used cell when, where, what', async () => {
	m(profile.listAppPasswords).mockResolvedValue([
		{
			id: 'ap1',
			label: 'tok',
			created_at: '2026-11-01T10:00:00Z',
			last_used_at: new Date(Date.now() - 5 * 60_000).toISOString(),
			last_used_ip: { ip: '203.0.113.9' },
			last_used_ua: 'Mozilla/5.0 (Macintosh) Chrome/140',
			active: true,
			status: 'active'
		}
	]);

	render(ProfilePage);
	await screen.findByText('tok');

	const cells = [...document.querySelectorAll('tbody td')];
	const lastUsed = cells.find((td) => td.textContent?.includes('203.0.113.9'));
	const lines = [...(lastUsed?.querySelectorAll('span, small') ?? [])].map((el) =>
		el.textContent?.trim()
	);
	// "5 minutes ago" — this list formats with `lastSeenAgo`
	// (Intl.RelativeTimeFormat), while the sessions tables use
	// `coarseTimeAgo` ("5 min ago"). Same grammar, different wording; see
	// the note in ui-conventions.
	expect(lines[0]).toMatch(/ago/);
	expect(lines[1]).toBe('203.0.113.9');
	expect(lines[2]).toContain('Chrome');
});
