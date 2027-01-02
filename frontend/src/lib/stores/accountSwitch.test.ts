import { beforeEach, describe, expect, it, vi } from 'vitest';
import log from 'loglevel';
import type { SelfUser } from '$lib/api/types';

// #969: switching accounts in one tab. Logout → login is SPA navigation, so
// every module-level per-user cache must be dropped by the session store.
// `server` answers each request as whoever is signed in; 'dead' is the window
// between logout and login, where the client aborts every request.
const server = vi.hoisted(() => {
	const s = {
		user: 'alice' as 'alice' | 'bob' | 'dead',
		calls: [] as string[],
		/** Set to hold answers back; call each to release it. */
		held: null as Array<() => void> | null,
		me: null as unknown
	};
	function body(user: string, url: string): unknown {
		if (url.startsWith('/api/drives')) {
			return [{ id: `d-${user}`, root_folder_id: `root-${user}`, name: user, default_for_user: 1 }];
		}
		if (url.startsWith('/api/address-books/')) return [{ id: 'c1', full_name: `${user}-contact` }];
		if (url.startsWith('/api/groups/')) return [{ id: 'g1', name: `${user}-group` }];
		if (url.startsWith('/api/notifications')) {
			const created_at = '2026-01-01T00:00:00Z';
			return {
				items: [{ id: `n-${user}`, kind: 'x', payload: {}, created_at, read_at: null }],
				unread_count: 1
			};
		}
		return { id: 'x', username: `${user}-view`, email: '', is_external: false, name: `${user}-f` };
	}
	async function respond(url: string): Promise<unknown> {
		const user = s.user;
		s.calls.push(`${user} ${url.split('?')[0]}`);
		if (user === 'dead') throw new DOMException('Session terminated', 'AbortError');
		if (s.held) await new Promise<void>((r) => s.held?.push(r));
		// Only alice may open the folder.
		if (url === '/api/folders/f1' && user !== 'alice') throw new Error('404');
		return body(user, url);
	}
	return Object.assign(s, { respond });
});

vi.mock('$lib/api/client', async (original) => ({
	...(await original<Record<string, unknown>>()),
	apiJson: (url: string) => server.respond(url),
	apiFetch: async (url: string) => {
		const data = await server.respond(url);
		return { ok: true, status: 200, json: async () => data };
	}
}));
vi.mock('$lib/api/endpoints/drives', () => ({ listDrives: () => server.respond('/api/drives') }));
vi.mock('$lib/api/endpoints/auth', () => ({
	fetchMe: async () => {
		const me = server.me;
		if (server.held) await new Promise<void>((r) => server.held?.push(r));
		return me;
	},
	tryRefresh: vi.fn(async () => false),
	bindDpopIfPossible: vi.fn(async () => false)
}));

import { session } from './session.svelte';
import { drives } from './drives.svelte';
import { files } from './files.svelte';
import { pendingUpload } from './pendingUpload.svelte';
import { player } from './player.svelte';
import { ui } from './ui.svelte';
import { notifications } from '$lib/composables/useNotifications.svelte';
import { getUserAdmin } from '$lib/api/endpoints/admin';
import { ensureResolvers, isDirectoryAvailable, resolveLabel } from '$lib/api/endpoints/recipients';
import { resolveUser } from '$lib/api/endpoints/users';
import { folderAccessCached, probeFolderAccess } from '$lib/utils/folderAccess';
import { getFolderName, rememberFolderName } from '$lib/utils/folderCache';
import { resolveOwnerName } from '$lib/utils/ownerName';

const me = (id: string) =>
	({ full: { user: { id, is_external: false } }, ui_preferences: {} }) as unknown as SelfUser;

function login(user: 'alice' | 'bob') {
	server.user = user;
	server.me = me(user);
	session.setUser(me(user));
}
function logout() {
	server.user = 'dead';
	session.reset();
}

/** Every fetched cache: how to fill it, and what `user` must get from it. */
const fetched: Array<[string, () => Promise<unknown>, (user: string) => unknown]> = [
	['home folder', () => session.loadHomeFolder(), (u) => `root-${u}`],
	['drives', async () => (await drives.load()).map((d) => d.id), (u) => [`d-${u}`]],
	['resolveUser', async () => (await resolveUser('x'))?.name, (u) => `${u}-view`],
	['resolveOwnerName', () => resolveOwnerName('x'), (u) => `${u}-view`],
	[
		'getUserAdmin',
		async () => ((await getUserAdmin('x')) as unknown as { username: string } | null)?.username,
		(u) => `${u}-view`
	],
	['folder access', () => probeFolderAccess('f1'), (u) => u === 'alice'],
	[
		'recipient labels',
		async () => {
			await ensureResolvers();
			return [resolveLabel('user', 'c1'), resolveLabel('group', 'g1'), isDirectoryAvailable()];
		},
		(u) => [`${u}-contact`, `${u}-group`, true]
	],
	[
		'notifications',
		async () => {
			await notifications.refresh();
			return notifications.items.map((n) => n.id);
		},
		(u) => [`n-${u}`]
	]
];

// The dead-session window makes the bell log its failed refresh.
log.getLogger('oxi:notifications').setLevel('silent', false);

beforeEach(() => {
	server.held = null;
	localStorage.clear();
	logout();
	login('alice');
	server.calls = [];
});

describe.each(fetched)('account switch: %s', (_name, load, expected) => {
	it('fetches again for the next user', async () => {
		expect(await load()).toEqual(expected('alice'));
		logout();
		login('bob');
		expect(await load()).toEqual(expected('bob'));
		expect(server.calls.some((c) => c.startsWith('bob '))).toBe(true);
	});

	// The reported bug: logout re-mounts the current page, whose loads fail
	// against the dead session. The cached failure was then served after login.
	it('does not serve a failure cached between logout and login', async () => {
		logout();
		await load();
		login('bob');
		expect(await load()).toEqual(expected('bob'));
	});

	it('switches without a logout in between', async () => {
		await load();
		login('bob');
		expect(await load()).toEqual(expected('bob'));
	});

	it('ignores an answer to the previous user that arrives after the switch', async () => {
		const held: Array<() => void> = (server.held = []);
		const late = load();
		await vi.waitFor(() => expect(held.length).toBeGreaterThan(0));
		server.held = null;
		logout();
		login('bob');
		const own = load();
		held.forEach((release) => release());
		await late;
		expect(await own).toEqual(expected('bob'));
		// Read again: the late answer must not have replaced bob's either.
		if (_name !== 'notifications') expect(await load()).toEqual(expected('bob'));
		else expect(notifications.items.map((n) => n.id)).toEqual(['n-bob']);
	});
});

describe('account switch: local state', () => {
	it('drops what the previous user left in memory', async () => {
		await probeFolderAccess('f1');
		rememberFolderName('f1', 'Alice private');
		files.currentFolder = 'f1';
		ui.notify('Uploaded alice-secret.pdf');
		pendingUpload.stage({ targetFolderId: 'shared', tree: null, files: [] });
		player.play([{ id: 't', file_id: 't', title: 'Alice song' } as never]);
		logout();
		login('bob');
		expect(folderAccessCached('f1')).toBeUndefined();
		expect(getFolderName('f1')).toBeUndefined();
		expect(files.currentFolder).toBeNull();
		expect(ui.notifications).toEqual([]);
		expect(pendingUpload.targetFolderId).toBeNull();
		expect(player.queue).toEqual([]);
	});

	it('lets the same user resume the player after signing back in', () => {
		player.restore();
		player.play([{ id: 't', file_id: 't', title: 'Alice song' } as never]);
		logout();
		player.onPause(); // fired by the unmounting <audio>
		login('alice');
		player.restore();
		expect(player.current?.id).toBe('t');
	});

	// `MusicPlayer` stays mounted when `refresh()` adopts another user, so no
	// `restore()` runs before the new user plays and clears a queue.
	it('forgets a queue the next user cleared without a remount', async () => {
		player.restore();
		server.user = 'bob';
		server.me = me('bob');
		await session.refresh();
		player.play([{ id: 't', file_id: 't', title: 'Bob song' } as never]);
		expect(localStorage.getItem('oxi-player-state')).not.toBeNull();
		player.clear();
		expect(localStorage.getItem('oxi-player-state')).toBeNull();
	});

	// Upgrading keeps the id, but the guest's drive list has no home in it.
	it('finds the home folder after a guest upgrades to internal', async () => {
		logout();
		server.user = 'dead'; // stands in for the guest's empty drive list
		const guest = me('bob');
		guest.full.user.is_external = true;
		session.setUser(guest);
		expect(await drives.load()).toEqual([]);
		login('bob');
		expect(await session.loadHomeFolder()).toBe('root-bob');
	});

	it('does not sign the previous user back in from a late /me', async () => {
		const held: Array<() => void> = (server.held = []);
		const late = session.refresh();
		await vi.waitFor(() => expect(held.length).toBe(1));
		logout();
		held.forEach((release) => release());
		await late;
		expect(session.me).toBeNull();
	});
});

// A reload keeps the interrupted-upload notice raised just before `/me`
// answers: nobody was signed in on this page yet, so nothing is dropped.
it('keeps state raised before the first login of the page', async () => {
	vi.resetModules();
	const fresh = await import('./session.svelte');
	const freshUi = (await import('./ui.svelte')).ui;
	freshUi.notify('Upload interrupted');
	fresh.session.setUser(me('alice'));
	expect(freshUi.notifications).toHaveLength(1);
});
