import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

const { session, ui, pageState } = vi.hoisted(() => ({
	// `load` + `isAuthenticated`: the message bus probes the session
	// before asking for a WS ticket, so any stub reachable from a
	// component that subscribes needs both.
	session: {
		user: { id: '1', username: 'admin', role: 'admin' },
		isAuthenticated: true,
		load: async () => null
	},
	ui: { notify: vi.fn() },
	// Mock of SvelteKit's `$app/state` `page` — post-URL-routing
	// the admin page reads `page.params.tab` to derive which
	// section to render. Tests set the tab via `setTab(...)`
	// BEFORE `render(AdminPage)`; the derived picks it up on
	// initial mount. Previously the tab was chosen by clicking a
	// horizontal-tab button that no longer exists.
	pageState: {
		page: {
			url: new URL('http://localhost/admin'),
			params: {} as Record<string, string | undefined>,
			route: { id: '/admin/[[tab]]' },
			status: 200,
			error: null,
			data: {},
			form: null,
			state: {}
		}
	}
}));
vi.mock('$lib/stores/session.svelte', () => ({ session }));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$app/state', () => pageState);
vi.mock('$app/navigation', () => ({ goto: vi.fn() }));
vi.mock('$app/paths', () => ({ base: '', resolve: (r: string) => r }));

/**
 * Set the current tab BEFORE calling `render(AdminPage)`. The
 * admin page reads the URL-derived tab in a `$derived`, which
 * captures the value at first render — mutating this mock later
 * doesn't retrigger. Tests that exercise multiple tabs render
 * once per tab (each in a fresh `render` call — @testing-library
 * unmounts between tests via its `beforeEach` cleanup).
 */
function setTab(tab: string | undefined) {
	pageState.page.params = tab ? { tab } : {};
	pageState.page.url = new URL(`http://localhost/admin${tab ? '/' + tab : ''}`);
}
vi.mock('$lib/api/endpoints/admin', () => ({
	clearPluginLogs: vi.fn(),
	createExternalMount: vi.fn(),
	createUser: vi.fn(),
	deleteExternalMount: vi.fn(),
	deletePlugin: vi.fn(),
	deleteUser: vi.fn(),
	getDashboard: vi.fn(),
	listExternalMounts: vi.fn(),
	listAllDrives: vi.fn(),
	getMigration: vi.fn(),
	getOidcSettings: vi.fn(),
	getPluginLogs: vi.fn(),
	getPluginRetention: vi.fn(),
	getSmtpInfo: vi.fn(),
	getWebhookInfo: vi.fn(),
	sendWebhookTest: vi.fn(),
	getStorageSettings: vi.fn(),
	installPlugin: vi.fn(),
	listPlugins: vi.fn(),
	listUsers: vi.fn(),
	migrationAction: vi.fn(),
	resetUserPassword: vi.fn(),
	saveOidc: vi.fn(),
	savePluginRetention: vi.fn(),
	saveStorage: vi.fn(),
	sendSmtpTest: vi.fn(),
	setPluginEnabled: vi.fn(),
	setRegistrationEnabled: vi.fn(),
	setUserActive: vi.fn(),
	setUserQuota: vi.fn(),
	setUserRole: vi.fn(),
	testOidc: vi.fn(),
	testStorage: vi.fn(),
	verifyMigration: vi.fn()
}));

import * as admin from '$lib/api/endpoints/admin';
import AdminPage from './+page.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

const dashboard = {
	total_users: 3,
	active_users: 2,
	admin_users: 1,
	server_version: '1.0',
	total_used_bytes: 100,
	total_quota_bytes: 1000,
	storage_usage_percent: 10,
	oidc_configured: false,
	active_ws_sessions: 0,
	registration_enabled: true,
	users_over_80_percent: 0,
	users_over_quota: 0
};

// FullUser fixture — post the three-layer UserDto refactor
// (docs/plan/userdto-refactor.md), /api/admin/users returns
// `Vec<FullUserDto>` where public identity nests under `.user`
// and admin-visible extras (quotas, active, has_password, OPAQUE
// flags) live at the top level.
const user = {
	user: {
		id: 'u1',
		username: 'bob',
		email: 'bob@x.test',
		role: 'user',
		is_external: false
	},
	active: true,
	is_active: true,
	storage_used_bytes: 10,
	storage_quota_bytes: 100,
	has_password: true,
	opaque_registered: false,
	opaque_migrated: false
};

const mount = {
	mount_folder_id: 'mnt-1',
	name: 'Media',
	kind: 'local_fs',
	owner_id: 'admin',
	read_only: true,
	drive_id: 'd1',
	mount_path: 'Personal/Media',
	config: { path: '/srv/media', read_only: true }
};

const mountDrive = {
	id: 'd1',
	name: 'Shared media',
	kind: 'shared',
	root_folder_id: 'root-d1',
	used_bytes: 0,
	policies: {},
	created_at: '2026-09-01T00:00:00Z',
	updated_at: '2026-09-01T00:00:00Z'
};

beforeEach(() => {
	vi.clearAllMocks();
	// Reset the tab mock so a test that sets `setTab('users')`
	// doesn't leak into the next test (default = /admin →
	// dashboard).
	setTab(undefined);
	m(admin.getDashboard).mockResolvedValue(dashboard);
	m(admin.listUsers).mockResolvedValue({ total: 1, users: [user] });
	m(admin.listPlugins).mockResolvedValue({ available: true, enabled: true, plugins: [] });
	m(admin.getOidcSettings).mockResolvedValue({
		enabled: false,
		issuer_url: '',
		client_id: '',
		scopes: null,
		auto_provision: false,
		admin_groups: null,
		groups_claim: null,
		allowed_groups: null,
		disable_password_login: false,
		provider_name: null,
		callback_url: 'http://localhost/callback',
		client_secret_set: false,
		env_overrides: []
	});
	m(admin.getStorageSettings).mockResolvedValue({});
	m(admin.getMigration).mockResolvedValue({
		status: 'idle',
		total_blobs: 0,
		migrated_blobs: 0,
		migrated_bytes: 0
	});
	m(admin.getSmtpInfo).mockResolvedValue({
		enabled: false,
		host: 'localhost',
		port: 25,
		tls: 'none',
		from: 'a@x.test',
		user_state: 'unset'
	});
	m(admin.getWebhookInfo).mockResolvedValue({
		enabled: true,
		format: 'telegram',
		// Host only — the API never returns the full URL, since a Telegram
		// endpoint carries the bot token in its path.
		host: 'https://api.telegram.org',
		target: '-1001234567890'
	});
	m(admin.listExternalMounts).mockResolvedValue([mount]);
	m(admin.listAllDrives).mockResolvedValue([mountDrive]);
});

it('loads the dashboard on mount', async () => {
	render(AdminPage);
	await waitFor(() => expect(admin.getDashboard).toHaveBeenCalled());
});

it('toggles registration from the dashboard', async () => {
	m(admin.setRegistrationEnabled).mockResolvedValue(undefined);
	render(AdminPage);
	const cb = await screen.findByTestId('admin-dashboard-registration-checkbox');
	await fireEvent.click(cb);
	await waitFor(() => expect(admin.setRegistrationEnabled).toHaveBeenCalled());
});

it('loads users when the users tab is opened and creates a user', async () => {
	m(admin.createUser).mockResolvedValue(undefined);
	setTab('users');
	render(AdminPage);
	await waitFor(() => expect(admin.listUsers).toHaveBeenCalled());
	await fireEvent.click(await screen.findByTestId('admin-users-create-btn'));
	await fireEvent.input(await screen.findByTestId('admin-create-user-username-input'), {
		target: { value: 'newbie' }
	});
	await fireEvent.input(screen.getByTestId('admin-create-user-password-input'), {
		target: { value: 'Password123!' }
	});
	await fireEvent.click(screen.getByTestId('admin-create-user-submit-btn'));
	await waitFor(() => expect(admin.createUser).toHaveBeenCalled());
});

async function fillCreateUser(username: string) {
	m(admin.createUser).mockResolvedValue(undefined);
	setTab('users');
	render(AdminPage);
	await fireEvent.click(await screen.findByTestId('admin-users-create-btn'));
	const input = await screen.findByTestId('admin-create-user-username-input');
	await fireEvent.input(input, { target: { value: username } });
	await fireEvent.input(screen.getByTestId('admin-create-user-password-input'), {
		target: { value: 'Password123!' }
	});
	return input;
}

// The admin form rejected two-character usernames already accepted by the
// service. Exercise submission as well as the browser's independent minimum.
it.each([
	['two characters', 'ab', 'ab'],
	['surrounding whitespace', '  ab  ', 'ab'],
	['64 characters', 'a'.repeat(64), 'a'.repeat(64)],
	['64 characters with whitespace', `  ${'a'.repeat(64)}  `, 'a'.repeat(64)]
])('creates a user with %s in the username', async (_case, value, expected) => {
	const input = await fillCreateUser(value);
	expect(input.getAttribute('minlength')).toBe('2');
	// Native maxlength truncates a padded 64-character name before submit can
	// trim it. Preserve the full input and validate the normalized length below.
	expect(input.getAttribute('maxlength')).toBeNull();
	await fireEvent.click(screen.getByTestId('admin-create-user-submit-btn'));
	await waitFor(() =>
		expect(admin.createUser).toHaveBeenCalledExactlyOnceWith(
			expect.objectContaining({ username: expected })
		)
	);
	expect(screen.queryByTestId('admin-create-user-form')).toBeNull();
});

// Direct submit bypasses native constraint validation, so the trimmed length
// must also be checked before calling the API (including whitespace-only input).
it.each(['', '   ', 'a', '  a  ', 'a'.repeat(65)])(
	'rejects an out-of-range username %j before calling the API',
	async (value) => {
		await fillCreateUser(value);
		await fireEvent.submit(screen.getByTestId('admin-create-user-form'));
		expect(screen.getByText('Username must be between 2 and 64 characters')).toBeTruthy();
		expect(admin.createUser).not.toHaveBeenCalled();
		expect(screen.getByTestId('admin-create-user-form')).toBeTruthy();
	}
);

it('loads OIDC settings when the OIDC tab is opened', async () => {
	setTab('oidc');
	render(AdminPage);
	await waitFor(() => expect(admin.getOidcSettings).toHaveBeenCalled());
});

// #117: multi-origin deployments must show every callback URL to register in
// the IdP. Before, the panel rendered a single `callback_url` (the comma-joined
// redirect_uri string); this pins that each entry of `callback_urls` renders as
// its own row with its own copy button. A regression collapsing back to the
// single field would drop every non-primary URL and this would go red.
it('renders every callback URL from callback_urls', async () => {
	m(admin.getOidcSettings).mockResolvedValue({
		enabled: true,
		issuer_url: 'https://idp.example',
		client_id: 'oxi',
		scopes: null,
		auto_provision: false,
		admin_groups: null,
		groups_claim: null,
		allowed_groups: null,
		disable_password_login: false,
		provider_name: null,
		callback_url: 'http://localhost:8087/api/auth/oidc/callback',
		callback_urls: [
			'http://localhost:8087/api/auth/oidc/callback',
			'http://127.0.0.1:8087/api/auth/oidc/callback'
		],
		client_secret_set: true,
		env_overrides: []
	});
	setTab('oidc');
	render(AdminPage);
	await screen.findByTestId('admin-oidc-callback-copy-btn');
	// second origin's URL gets its own indexed copy button + code cell
	expect(await screen.findByTestId('admin-oidc-callback-copy-btn-1')).toBeTruthy();
	expect(screen.getByText('http://127.0.0.1:8087/api/auth/oidc/callback')).toBeTruthy();
});

it('loads storage + migration when the storage tab is opened', async () => {
	setTab('storage');
	render(AdminPage);
	await waitFor(() => expect(admin.getStorageSettings).toHaveBeenCalled());
	await waitFor(() => expect(admin.getMigration).toHaveBeenCalled());
});

// #924: a migration poll still in flight when the admin left the Storage
// tab re-armed `setInterval` on completion — after the tab's cleanup had
// already run — so polling (every 5 s) continued on other pages. The
// control below proves the same setup DOES arm the poll while mounted, so
// the unmount pin cannot pass by never polling at all.
function runningMigration() {
	return { status: 'running', total_blobs: 2, migrated_blobs: 1, migrated_bytes: 1 };
}
const migrationPolls = (spy: { mock: { calls: unknown[][] } }) =>
	spy.mock.calls.filter((c) => c[1] === 5000).length;

it('a poll in flight while leaving the storage tab does not re-arm the timer', async () => {
	let resolve!: (v: unknown) => void;
	m(admin.getMigration).mockReturnValueOnce(new Promise((r) => (resolve = r)));
	const spy = vi.spyOn(globalThis, 'setInterval');
	setTab('storage');
	const { unmount } = render(AdminPage);
	await waitFor(() => expect(admin.getMigration).toHaveBeenCalled());
	unmount();
	resolve(runningMigration());
	await new Promise((r) => setTimeout(r, 0));
	expect(migrationPolls(spy)).toBe(0);
	spy.mockRestore();
});

it('control: the same running migration arms the poll while mounted', async () => {
	m(admin.getMigration).mockResolvedValueOnce(runningMigration());
	const spy = vi.spyOn(globalThis, 'setInterval');
	setTab('storage');
	const { unmount } = render(AdminPage);
	await waitFor(() => expect(migrationPolls(spy)).toBe(1));
	unmount();
	spy.mockRestore();
});

it('loads both transports when the Notifications tab is opened', async () => {
	setTab('notification');
	render(AdminPage);
	// One tab, two transports — loading only one would leave half the page
	// permanently showing "Loading…".
	await waitFor(() => expect(admin.getSmtpInfo).toHaveBeenCalled());
	await waitFor(() => expect(admin.getWebhookInfo).toHaveBeenCalled());
});

it('loads plugins when the plugins tab is opened', async () => {
	setTab('plugins');
	render(AdminPage);
	await waitFor(() => expect(admin.listPlugins).toHaveBeenCalled());
});

it('loads external mounts when the mounts tab is opened and lists them', async () => {
	setTab('mounts');
	render(AdminPage);
	await waitFor(() => expect(admin.listExternalMounts).toHaveBeenCalled());
	await waitFor(() => expect(admin.listAllDrives).toHaveBeenCalled());
	// The configured mount is rendered in the table.
	expect(await screen.findByText('Media')).toBeTruthy();
	expect((await screen.findAllByText('Shared media')).length).toBeGreaterThan(0);
});

it('creates a mount from the mounts form', async () => {
	// A distinct mount (new id) so the keyed {#each} doesn't collide with
	// the one already loaded by listExternalMounts.
	m(admin.createExternalMount).mockResolvedValue({
		...mount,
		mount_folder_id: 'mnt-2',
		name: 'Photos',
		read_only: false,
		mount_path: 'Personal/Photos',
		config: { path: '/srv/photos', read_only: false }
	});
	setTab('mounts');
	render(AdminPage);
	await fireEvent.input(await screen.findByTestId('mount-name'), {
		target: { value: 'Photos' }
	});
	await fireEvent.input(screen.getByTestId('mount-path'), {
		target: { value: '/srv/photos' }
	});
	await fireEvent.change(screen.getByTestId('mount-drive'), {
		target: { value: 'd1' }
	});
	await fireEvent.click(screen.getByTestId('mount-create'));
	await waitFor(() =>
		expect(admin.createExternalMount).toHaveBeenCalledWith(
			expect.objectContaining({ name: 'Photos', host_path: '/srv/photos', drive_id: 'd1' })
		)
	);
});

it('deletes a mount through the confirm modal', async () => {
	m(admin.deleteExternalMount).mockResolvedValue(undefined);
	setTab('mounts');
	render(AdminPage);
	await fireEvent.click(await screen.findByTestId('mount-delete-mnt-1'));
	// deleteMount() gates on the styled confirm modal.
	await fireEvent.click(await screen.findByTestId('admin-confirm-ok-btn'));
	await waitFor(() => expect(admin.deleteExternalMount).toHaveBeenCalledWith('mnt-1'));
});

/**
 * Row actions moved from six icon buttons into a "⋮" menu, so each one
 * costs an extra click to open. Keyed by the action's stable `key`, not
 * its label — labels go through `t()`.
 */
async function rowAction(userId: string, key: string) {
	await fireEvent.click(await screen.findByTestId(`admin-user-actions-${userId}`));
	await fireEvent.click(await screen.findByTestId(`admin-user-actions-${userId}-${key}`));
}

it("toggles a user's role through the confirm modal", async () => {
	m(admin.setUserRole).mockResolvedValue(undefined);
	setTab('users');
	render(AdminPage);
	await rowAction('u1', 'toggle-role');
	await fireEvent.click(await screen.findByTestId('admin-confirm-ok-btn'));
	await waitFor(() => expect(admin.setUserRole).toHaveBeenCalledWith('u1', 'admin'));
});

it('deactivates a user through the confirm modal', async () => {
	m(admin.setUserActive).mockResolvedValue(undefined);
	setTab('users');
	render(AdminPage);
	await rowAction('u1', 'toggle-active');
	await fireEvent.click(await screen.findByTestId('admin-confirm-ok-btn'));
	await waitFor(() => expect(admin.setUserActive).toHaveBeenCalledWith('u1', false));
});

it('saves OIDC settings from the OIDC form', async () => {
	m(admin.saveOidc).mockResolvedValue(undefined);
	setTab('oidc');
	render(AdminPage);
	await fireEvent.input(await screen.findByTestId('admin-oidc-issuer-input'), {
		target: { value: 'https://idp.test' }
	});
	await fireEvent.submit(await screen.findByTestId('admin-oidc-form'));
	await waitFor(() => expect(admin.saveOidc).toHaveBeenCalled());
});

// Cleared fields went out as null, which the backend reads as "keep", so an
// emptied group restriction survived a save the UI reported as done.
it('sends cleared OIDC fields as empty strings and shows the reloaded values', async () => {
	const stored = {
		enabled: true,
		issuer_url: 'https://idp.example',
		client_id: 'oxi',
		scopes: 'openid groups',
		auto_provision: false,
		admin_groups: 'ops',
		groups_claim: 'roles',
		allowed_groups: 'staff',
		disable_password_login: false,
		provider_name: 'Corp',
		callback_url: 'http://localhost/callback',
		client_secret_set: true,
		env_overrides: []
	};
	m(admin.getOidcSettings)
		.mockResolvedValueOnce(stored)
		.mockResolvedValue({
			...stored,
			scopes: 'openid profile email',
			admin_groups: '',
			groups_claim: 'groups',
			allowed_groups: '',
			provider_name: 'SSO'
		});
	m(admin.saveOidc).mockClear().mockResolvedValue(undefined);
	setTab('oidc');
	render(AdminPage);
	for (const field of [
		'scopes',
		'admin-groups',
		'groups-claim',
		'allowed-groups',
		'provider-name'
	]) {
		await fireEvent.input(await screen.findByTestId(`admin-oidc-${field}-input`), {
			target: { value: '' }
		});
	}
	await fireEvent.submit(screen.getByTestId('admin-oidc-form'));
	await waitFor(() => expect(admin.saveOidc).toHaveBeenCalled());
	expect(m(admin.saveOidc).mock.calls[0][0]).toMatchObject({
		scopes: '',
		admin_groups: '',
		groups_claim: '',
		allowed_groups: '',
		provider_name: '',
		// never returned by the server, so empty must stay "unchanged"
		client_secret: null
	});
	const value = (field: string) =>
		(screen.getByTestId(`admin-oidc-${field}-input`) as HTMLInputElement).value;
	await waitFor(() => expect(value('scopes')).toBe('openid profile email'));
	expect(value('allowed-groups')).toBe('');
	expect(value('admin-groups')).toBe('');
});

// The failed reload was overwritten by "Settings saved.", so the old values in
// the form passed for the ones in effect.
it('says so when the OIDC settings were saved but not reloaded', async () => {
	m(admin.saveOidc).mockClear().mockResolvedValue(undefined);
	setTab('oidc');
	render(AdminPage);
	const form = await screen.findByTestId('admin-oidc-form');
	m(admin.getOidcSettings).mockRejectedValue(new Error('offline'));
	await fireEvent.submit(form);
	expect(await screen.findByText(/loading them again failed/)).toBeTruthy();
	expect(screen.queryByText('Settings saved.')).toBeNull();
});

// #251: the enable toggle stayed editable under OXICLOUD_OIDC_ENABLED, so a
// save "succeeded" while the env value silently won.
it('locks OIDC checkboxes pinned by an env var', async () => {
	m(admin.getOidcSettings).mockResolvedValue({
		enabled: false,
		issuer_url: '',
		client_id: '',
		scopes: null,
		auto_provision: false,
		admin_groups: null,
		groups_claim: null,
		allowed_groups: null,
		disable_password_login: false,
		provider_name: null,
		callback_url: 'http://localhost/callback',
		client_secret_set: false,
		env_overrides: ['enabled']
	});
	setTab('oidc');
	render(AdminPage);
	const enabled = (await screen.findByTestId('admin-oidc-enabled-checkbox')) as HTMLInputElement;
	expect(enabled.disabled).toBe(true);
	const autoProvision = screen.getByTestId(
		'admin-oidc-auto-provision-checkbox'
	) as HTMLInputElement;
	expect(autoProvision.disabled).toBe(false);
});

it('sends an SMTP test email', async () => {
	m(admin.sendSmtpTest).mockResolvedValue({ ok: true } as never);
	setTab('notification');
	render(AdminPage);
	await fireEvent.input(await screen.findByTestId('admin-smtp-to-input'), {
		target: { value: 'to@x.test' }
	});
	await fireEvent.click(await screen.findByTestId('admin-smtp-send-btn'));
	await waitFor(() => expect(admin.sendSmtpTest).toHaveBeenCalledWith('to@x.test'));
});

it('starts a migration from the per-entry Migrate & activate button', async () => {
	// Multi-entry: no save form (retired). The storage tab lists
	// entries from GET /admin/settings/storage; each non-active row
	// has a Migrate & activate button that calls migrationAction
	// with the entry name as target.
	m(admin.getStorageSettings).mockResolvedValue({
		current_backend: 'local',
		entries: [
			{
				name: 'local_main',
				backend: 'local',
				is_active: true,
				encryption_enabled: false,
				location_hint: '/data'
			},
			{
				name: 's3_prod',
				backend: 's3',
				is_active: false,
				encryption_enabled: true,
				location_hint: 'my-bucket'
			}
		],
		active_entry_name: 'local_main',
		migration_readonly: false
	});
	m(admin.migrationAction).mockResolvedValue(undefined);
	// confirm() gates doMigrateActivate — auto-accept for the test.
	vi.spyOn(window, 'confirm').mockReturnValue(true);
	setTab('storage');
	render(AdminPage);
	await fireEvent.click(await screen.findByTestId('admin-storage-migrate-s3_prod'));
	await waitFor(() => expect(admin.migrationAction).toHaveBeenCalledWith('start', 's3_prod'));
});
