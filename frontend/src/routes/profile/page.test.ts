import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

// Test-double session store. Post the three-layer UserDto refactor
// (docs/plan/userdto-refactor.md), production `session.user` is a
// derived accessor over `session.me.full.user`. The stub here mirrors
// that shape: `me` carries the whole SelfUser tree, and `user` mirrors
// `me.full.user` so any legacy `session.user.foo` read on the tested
// page keeps working through the mock without reproducing the derived
// mechanism.
const buildSelfMe = () => ({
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
});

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
		session: {
			loaded: true,
			load: vi.fn(),
			me,
			user: me.full.user
		},
		ui: { notify: vi.fn() }
	};
});
vi.mock('$lib/stores/session.svelte', () => ({ session }));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$lib/stores/dialogs.svelte', () => ({ confirmDialog: vi.fn() }));
vi.mock('$lib/utils/errors', () => ({ errorToast: vi.fn() }));
// The profile page now reads OIDC + auth-method state from
// `serverConfig.auth.*` (post-/api/auth/oidc/providers retirement),
// so the test file no longer needs to mock any auth-endpoint
// function — the default `serverConfig` singleton defaults match
// what these tests expect (`password.enabled: true`, OIDC off).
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
	// Reset the shared session each test (handlers may mutate session.me
	// on save / refresh). `me` is the SelfUser tree; `user` mirrors
	// `me.full.user` for legacy `session.user.foo` reads.
	session.loaded = true;
	const me = buildSelfMe();
	session.me = me;
	session.user = me.full.user;
	m(profile.listAppPasswords).mockResolvedValue([]);
	m(profile.updateProfile).mockResolvedValue(undefined);
});

it('renders and saves the profile form', async () => {
	m(profile.updateProfile).mockResolvedValue(undefined);
	render(ProfilePage);
	await screen.findByTestId('profile-edit-form');
	await fireEvent.input(screen.getByTestId('profile-given-name-input'), {
		target: { value: 'New' }
	});
	await fireEvent.click(screen.getByTestId('profile-save-btn'));
	await waitFor(() => expect(profile.updateProfile).toHaveBeenCalled());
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

it('rejects a mismatched password change without calling the API', async () => {
	render(ProfilePage);
	await screen.findByTestId('profile-password-form');
	await fireEvent.input(screen.getByTestId('profile-current-password-input'), {
		target: { value: 'old' }
	});
	await fireEvent.input(screen.getByTestId('profile-new-password-input'), {
		target: { value: 'new1' }
	});
	await fireEvent.input(screen.getByTestId('profile-confirm-password-input'), {
		target: { value: 'new2' }
	});
	await fireEvent.click(screen.getByTestId('profile-update-password-btn'));
	expect(profile.changePassword).not.toHaveBeenCalled();
});

it('changes the password when the confirmation matches', async () => {
	m(profile.changePassword).mockResolvedValue(undefined);
	render(ProfilePage);
	await screen.findByTestId('profile-password-form');
	await fireEvent.input(screen.getByTestId('profile-current-password-input'), {
		target: { value: 'OldPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('profile-new-password-input'), {
		target: { value: 'NewPassword1!' }
	});
	await fireEvent.input(screen.getByTestId('profile-confirm-password-input'), {
		target: { value: 'NewPassword1!' }
	});
	await fireEvent.click(screen.getByTestId('profile-update-password-btn'));
	await waitFor(() => expect(profile.changePassword).toHaveBeenCalled());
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
