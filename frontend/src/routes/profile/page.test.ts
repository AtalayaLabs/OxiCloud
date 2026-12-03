import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { buildSelfMe } from './profileTestFixtures';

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

// The avatar affordance follows the SERVER's `can_edit_image`, with no
// client-side federation test of its own.
//
// It used to be `can_edit_image && isLocal`, which re-implemented the old
// server rule in the client. The server now says false for a federated
// account only while the IdP actually sends a `picture` claim — so an OIDC
// user whose provider sends none owns their avatar, and the stale `isLocal`
// conjunction would have withheld an affordance the server permits. These
// two tests are what makes that conjunction impossible to reintroduce
// without going red.
it('offers the avatar editor to a federated account the server permits', async () => {
	// Spread into a variable rather than casting through `Record`: the
	// session double's type is inferred from the hoisted fixture, and a
	// cast to `Record<string, unknown>` is not assignable back to it.
	const base = buildSelfMe();
	const me = {
		...base,
		full: { ...base.full, federation_kind: 'oidc' },
		can_edit_image: true
	};
	session.me = me;
	session.user = base.full.user;

	render(ProfilePage);

	expect(await screen.findByTestId('profile-avatar-edit-btn')).toBeTruthy();
	// …and does not simultaneously claim the provider is managing it.
	expect(screen.queryByText(/managed by your identity provider/i)).toBeNull();
});

it('withholds it, and says why, when the provider supplies the picture', async () => {
	// Spread into a variable rather than casting through `Record`: the
	// session double's type is inferred from the hoisted fixture, and a
	// cast to `Record<string, unknown>` is not assignable back to it.
	const base = buildSelfMe();
	const me = {
		...base,
		full: { ...base.full, federation_kind: 'oidc' },
		can_edit_image: false
	};
	session.me = me;
	session.user = base.full.user;

	render(ProfilePage);

	// Not `profile-edit-form` as the anchor: the Edit Profile card is
	// hidden for a federated account, so waiting on it would never resolve.
	expect(await screen.findByText(/managed by your identity provider/i)).toBeTruthy();
	expect(screen.queryByTestId('profile-avatar-edit-btn')).toBeNull();
});
