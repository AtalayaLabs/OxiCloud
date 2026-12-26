import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

const { goto, pageState, session, ui, confirmDialog, promptDialog } = vi.hoisted(() => ({
	goto: vi.fn(),
	pageState: { params: { path: '' }, url: new URL('http://localhost/files') } as {
		params: { path: string };
		url: URL;
	},
	session: {
		user: { id: 'me', username: 'admin', is_external: false },
		isExternalUser: false,
		// The message bus probes the session before requesting a WS
		// ticket — this page subscribes to folder topics, so the stub
		// has to answer.
		isAuthenticated: true,
		load: async () => null,
		loadHomeFolder: vi.fn(async () => 'home'),
		refresh: vi.fn(async () => {})
	},
	ui: {
		notify: vi.fn(),
		startProgress: vi.fn(() => 1),
		updateProgress: vi.fn(),
		finishProgress: vi.fn()
	},
	confirmDialog: vi.fn(),
	promptDialog: vi.fn()
}));
vi.mock('$app/navigation', () => ({ goto }));
vi.mock('$app/state', () => ({ page: pageState }));
vi.mock('$lib/stores/session.svelte', () => ({ session }));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$lib/stores/dialogs.svelte', () => ({ confirmDialog, promptDialog }));
vi.mock('$lib/api/client', () => ({
	ApiError: class extends Error {},
	apiFetch: vi.fn(),
	withBase: (p: string) => p
}));

// The page subscribes to its folder's topic on mount. Left real, that starts
// the message bus in a component test: the ticket exchange goes through
// `apiJson`, which this file's `$lib/api/client` mock does not export, so
// every attempt threw Vitest's "No apiJson export is defined on the mock"
// INSIDE the transport — which caught it and warned
// `ticket exchange failed — reconnect scheduled` ten times per run. Ten async
// console writes racing worker teardown (see the gate in `vitest-setup.ts`),
// and ten reconnect cycles for a bus that was never going to connect.
//
// Stubbed rather than allowed through the gate, because there is nothing to
// test here: live updates have their own coverage in
// `message-bus-folder-fanout.spec.ts` (e2e, real server) and in the transport
// and bridge unit tests. `folderTopicFor` stays faithful — it is a pure
// function and the page passes its result around.
vi.mock('$lib/composables/useFolderTopic.svelte', () => ({
	useFolderTopic: vi.fn(),
	folderTopicFor: (id: string | null | undefined) => (id ? `folder:${id}` : null)
}));
vi.mock('$lib/api/csrf', () => ({ getCsrfHeaders: () => ({}) }));
vi.mock('$lib/api/endpoints/deltaUpload', () => ({
	hashFilesPooled: vi.fn(),
	instantReplaceOwned: vi.fn(),
	instantUploadOwned: vi.fn(),
	resolveOwnedHashes: vi.fn(),
	tryDeltaUpload: vi.fn()
}));
vi.mock('$lib/api/endpoints/favorites', () => ({ addFavorite: vi.fn(), removeFavorite: vi.fn() }));
const { wopi } = vi.hoisted(() => ({
	wopi: { advertised: ['odt', 'ods', 'odp'] as string[] | null }
}));
vi.mock('$lib/api/endpoints/wopi', () => ({
	advertisedExtensions: async () => wopi.advertised,
	canEditWithWopi: () => false,
	getEditorUrlWithFallback: vi.fn()
}));
vi.mock('$lib/api/endpoints/music', () => ({
	addTracks: vi.fn(),
	createPlaylist: vi.fn(),
	listPlaylists: vi.fn(async () => [])
}));
vi.mock('$lib/api/endpoints/files', () => ({
	deleteFile: vi.fn(),
	fileDownloadUrl: () => '/dl',
	fileThumbnailUrl: () => '/thumb',
	thumbSizeForView: () => 'preview' as const,
	moveFile: vi.fn(),
	renameFile: vi.fn(),
	replaceFileContentWithProgress: vi.fn(),
	uploadFile: vi.fn(),
	uploadFileWithProgress: vi.fn()
}));
vi.mock('$lib/api/endpoints/batch', () => ({ copyItems: vi.fn() }));
vi.mock('$lib/api/endpoints/folders', () => ({
	createFolder: vi.fn(),
	deleteFolder: vi.fn(),
	fetchFolderPage: vi.fn(),
	folderZipUrl: () => '/zip',
	getFolder: vi.fn(async (id: string) => ({ id, name: id })),
	getFolderName: () => undefined,
	// Consumed by the new shared `<FolderBreadcrumb>` component that
	// `/files` mounts. Return an empty chain so the breadcrumb renders
	// nothing — tests here don't assert on breadcrumb content.
	getFolderAncestors: vi.fn(async (id: string) => ({
		ancestors: [{ id, name: id, parent_id: null, drive_id: 'test-drive' }],
		access_source: { kind: 'drive' as const }
	})),
	invalidateFolderCache: vi.fn(),
	moveFolder: vi.fn(),
	rememberFolderName: vi.fn(),
	renameFolder: vi.fn(),
	uploadPreflight: vi.fn()
}));

import {
	fetchFolderPage,
	createFolder,
	deleteFolder,
	uploadPreflight
} from '$lib/api/endpoints/folders';
import { copyItems } from '$lib/api/endpoints/batch';
import {
	deleteFile,
	moveFile,
	replaceFileContentWithProgress,
	uploadFileWithProgress
} from '$lib/api/endpoints/files';
import {
	hashFilesPooled,
	resolveOwnedHashes,
	tryDeltaUpload
} from '$lib/api/endpoints/deltaUpload';
import { apiFetch } from '$lib/api/client';
import { files as filesStore } from '$lib/stores/files.svelte';
import FilesPage from './[...path]/+page.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

function withListing() {
	// `fetchFolderPage` returns ONE page with the accumulator shape (items in
	// server order + folders/files splits). With `nextCursor` omitted the
	// caller treats it as the last page — the page's items become the whole
	// on-screen listing without triggering `loadMore`.
	const folder = folderItem('sub1', 'Sub');
	const file = fileItem('f1', 'hello.txt');
	m(fetchFolderPage).mockResolvedValue({
		items: [folder, file],
		folders: [folder],
		files: [file],
		nextCursor: undefined
	});
}

function fileItem(id: string, name: string) {
	return {
		category: 'Document',
		created_at: 0,
		id,
		mime_type: 'text/plain',
		modified_at: 0,
		name,
		created_by: 'me',
		updated_by: 'me',
		folder_id: 'home',
		path: '/' + name,
		size: 4,
		sort_date: 0,
		etag: 'e',
		content_hash: 'h'
	};
}
function folderItem(id: string, name: string) {
	return {
		category: 'Folder',
		created_at: 0,
		id,
		modified_at: 0,
		name,
		created_by: 'me',
		updated_by: 'me',
		parent_id: 'home',
		path: '/' + name,
		etag: 'e'
	};
}

beforeEach(() => {
	vi.clearAllMocks();
	m(uploadPreflight).mockResolvedValue({
		supported: true,
		existing_folders: [],
		existing_files: [],
		kind_conflicts: []
	});
	m(hashFilesPooled).mockResolvedValue(new Map());
	m(resolveOwnedHashes).mockResolvedValue(new Map());
	m(tryDeltaUpload).mockResolvedValue(null);
	// A concrete folder in the path: bare `/files` now canonicalizes to
	// `/files/<drive-root>` via goto (see the external-user test), so the
	// listing-oriented tests target a folder directly.
	pageState.params.path = 'home';
	// List view renders the select-all header + per-row checkboxes; grid hides them.
	filesStore.viewMode = 'list';
});

it('keeps aggregate upload progress exact when one file restarts', async () => {
	withListing();
	const pending = new Map<string, { report: (fraction: number) => void; resolve: () => void }>();
	m(uploadFileWithProgress).mockImplementation(
		(_folderId: string | null, file: File, report: (fraction: number) => void) =>
			new Promise<void>((resolve) => pending.set(file.name, { report, resolve }))
	);
	render(FilesPage);
	const input = await screen.findByTestId('files-upload-file-input');
	// The cold-navigation upload guard (`guardUploadFolderReady` in
	// `+page.svelte`) refuses uploads while `currentId` is null — which is
	// the initial state before `load()` runs. `load()` sets `currentId =
	// folderId` BEFORE it calls `fetchFolderPage`, so waiting on the fetch
	// mock is a stable "load() has progressed past the assignment" signal.
	await waitFor(() => expect(fetchFolderPage).toHaveBeenCalled());
	const uploads = [new File(['a'], 'a.txt'), new File(['b'], 'b.txt')];
	Object.defineProperty(input, 'files', { configurable: true, value: uploads });

	const changed = fireEvent.change(input);
	await waitFor(() => expect(pending.size).toBe(2));

	pending.get('a.txt')!.report(0.5);
	pending.get('b.txt')!.report(0.25);
	pending.get('a.txt')!.report(0);
	pending.get('a.txt')!.report(0.75);
	expect(ui.updateProgress.mock.calls.map((call) => call[1])).toEqual([25, 38, 13, 50]);

	pending.get('a.txt')!.resolve();
	await waitFor(() =>
		expect(ui.updateProgress.mock.calls.map((call) => call[1])).toEqual([25, 38, 13, 50, 63])
	);
	pending.get('b.txt')!.resolve();
	await changed;
	await waitFor(() =>
		expect(ui.updateProgress).toHaveBeenLastCalledWith(1, 100, expect.any(String))
	);
});

it('loads the home folder listing on mount and renders its contents', async () => {
	withListing();
	render(FilesPage);
	await waitFor(() => expect(fetchFolderPage).toHaveBeenCalledWith('home', expect.anything()));
	// VirtualList windows rows by viewport height (0 in jsdom), so assert the
	// surrounding chrome rendered rather than the windowed rows themselves.
	const add = await screen.findByTestId('files-add-btn');

	// Placement, not just presence. `/files` is the reference for the
	// toolbar's two clusters: `.action-buttons` acts on the page,
	// `.view-toggle` holds view state. `/recent` shipped its Clear button
	// in the wrong one and every test stayed green, because they all
	// locate by test id — so the reference page gets the pin too.
	//
	// `closest` rather than a parent check: Add sits inside
	// `.upload-dropdown`, so the cluster is a grandparent.
	expect(add.closest('.action-buttons')).toBeTruthy();
	expect(add.closest('.view-toggle')).toBeNull();
});

it('shows an error when the listing fails with no cache', async () => {
	m(fetchFolderPage).mockRejectedValue(Object.assign(new Error('nope'), { status: 500 }));
	render(FilesPage);
	await waitFor(() => expect(fetchFolderPage).toHaveBeenCalled());
});

it('redirects external users away from the home folder', async () => {
	session.isExternalUser = true;
	pageState.params.path = '';
	render(FilesPage);
	await waitFor(() => expect(goto).toHaveBeenCalledWith('/shared-with-me', { replaceState: true }));
	session.isExternalUser = false;
});

it('creates a new folder in the current directory', async () => {
	withListing();
	// `promptDialog` callers migrated to the inline-error UX pattern pass
	// `action: async (name) => createFolder(name, …)` instead of running
	// the mutation outside the await. Simulate the real `dialogs.resolve`
	// flow by invoking `opts.action` with the submitted value before
	// resolving. See `frontend/AGENTS.md § Dialog error UX`.
	promptDialog.mockImplementation(async (opts) => {
		if (opts.action) await opts.action('Reports');
		return 'Reports';
	});
	m(createFolder).mockResolvedValue({ id: 'new', name: 'Reports' });
	render(FilesPage);
	// New folder lives in the Add split-button menu.
	await fireEvent.click(await screen.findByTestId('files-add-btn'));
	await fireEvent.click(await screen.findByTestId('files-new-folder-btn'));
	await waitFor(() => expect(createFolder).toHaveBeenCalledWith('Reports', 'home'));
});

it('offers only the document kinds the editor advertises', async () => {
	withListing();
	wopi.advertised = ['odt'];
	render(FilesPage);
	await fireEvent.click(await screen.findByTestId('files-add-btn'));
	await screen.findByTestId('files-newdoc-odt-item');
	expect(screen.queryByTestId('files-newdoc-ods-item')).toBeNull();
	wopi.advertised = ['odt', 'ods', 'odp'];
});

// No WOPI client configured: creating a file nothing can open is worse than
// not offering it. Folders and uploads stay.
it('hides the document kinds when no editor is configured', async () => {
	withListing();
	wopi.advertised = null;
	render(FilesPage);
	await fireEvent.click(await screen.findByTestId('files-add-btn'));
	await screen.findByTestId('files-new-folder-btn');
	expect(screen.queryByTestId('files-newdoc-odt-item')).toBeNull();
	wopi.advertised = ['odt', 'ods', 'odp'];
});

it('creates a new text document from the bundled blank template', async () => {
	withListing();
	// Same reasoning as `creates a new folder` above — the `onNewDocument`
	// handler runs the upload inside `action` on the common (non-text-
	// ext) path. Simulate the real flow by invoking `opts.action`.
	promptDialog.mockImplementation(async (opts) => {
		if (opts.action) await opts.action('Memo');
		return 'Memo';
	});
	m(uploadFileWithProgress).mockResolvedValue(undefined);
	vi.stubGlobal(
		'fetch',
		vi.fn(async () => ({ ok: true, blob: async () => new Blob(['odf']) }))
	);
	render(FilesPage);
	await fireEvent.click(await screen.findByTestId('files-add-btn'));
	await fireEvent.click(await screen.findByTestId('files-newdoc-odt-item'));
	await waitFor(() => expect(uploadFileWithProgress).toHaveBeenCalled());
	expect(globalThis.fetch).toHaveBeenCalledWith(
		expect.stringContaining('/templates/blank.odt'),
		undefined
	);
	const uploaded = m(uploadFileWithProgress).mock.calls[0];
	expect(uploaded[0]).toBe('home');
	expect((uploaded[1] as File).name).toBe('Memo.odt');
	vi.unstubAllGlobals();
});

it('batch-deletes the whole selection on the second click', async () => {
	withListing();
	m(deleteFolder).mockResolvedValue(undefined);
	m(deleteFile).mockResolvedValue(undefined);
	render(FilesPage);
	await fireEvent.click(await screen.findByTestId('resource-list-select-all-checkbox'));
	const del = await screen.findByTestId('files-batch-delete-btn');
	// First click only arms the button — nothing is deleted until it is
	// confirmed, which is what replaced the old confirm dialog.
	await fireEvent.click(del);
	expect(deleteFolder).not.toHaveBeenCalled();
	await fireEvent.click(del);
	await waitFor(() => expect(deleteFolder).toHaveBeenCalledWith('sub1'));
	await waitFor(() => expect(deleteFile).toHaveBeenCalledWith('f1'));
});

it('batch-favorites the selection via the favorites batch endpoint', async () => {
	withListing();
	m(apiFetch).mockResolvedValue({ ok: true });
	render(FilesPage);
	await fireEvent.click(await screen.findByTestId('resource-list-select-all-checkbox'));
	await fireEvent.click(await screen.findByTestId('files-batch-favorite-btn'));
	await waitFor(() =>
		expect(apiFetch).toHaveBeenCalledWith(
			'/api/favorites/batch',
			expect.objectContaining({ method: 'POST' })
		)
	);
});

// #100: after a partly refused drop the list was stale, and the selection still
// held the finished items, so a second drop copied them twice.
it.each([
	{ copy: false, done: true },
	{ copy: false, done: false },
	{ copy: true, done: true },
	{ copy: true, done: false }
])('drop with a refused item (copy: $copy, others done: $done)', async ({ copy, done }) => {
	withListing();
	const denied = new Error('denied');
	m(copyItems).mockResolvedValue({ error: denied, copied: done });
	m(moveFile).mockImplementation(async (id: string) => {
		if (!done || id === 'f1') throw denied;
	});
	render(FilesPage);
	const all = () => screen.getByTestId<HTMLInputElement>('resource-list-select-all-checkbox');
	await waitFor(all);
	await fireEvent.click(all());
	expect(all().checked).toBe(true);
	const loads = m(fetchFolderPage).mock.calls.length;
	const items = ['f1', 'f2'].map((id) => ({ id, name: id, kind: 'file' }));
	const drop = new Event('drop', { bubbles: true, cancelable: true });
	Object.defineProperty(drop, 'dataTransfer', {
		value: { types: ['application/x-oxi-item'], getData: () => JSON.stringify(items) }
	});
	Object.defineProperty(drop, 'ctrlKey', { value: copy });
	screen.getByText('Sub').dispatchEvent(drop);
	await waitFor(() => expect(ui.notify).toHaveBeenCalledWith('denied', 'error'));
	if (done) {
		await waitFor(() => expect(all().checked).toBe(false));
		expect(m(fetchFolderPage).mock.calls.length).toBeGreaterThan(loads);
	} else {
		await new Promise((r) => setTimeout(r));
		expect(all().checked).toBe(true);
	}
});

it('auto-skips 100% identical files without opening the conflict modal or uploading bytes', async () => {
	withListing();
	const serverHash = 'b'.repeat(64);
	m(uploadPreflight).mockResolvedValue({
		supported: true,
		existing_folders: [],
		existing_files: [
			{
				relative_path: 'hello.txt',
				id: 'f1',
				folder_id: 'home',
				name: 'hello.txt',
				size: 5,
				modified_at: '2024-01-01T00:00:00Z',
				content_hash: serverHash,
				can_update: true
			}
		],
		kind_conflicts: []
	});
	const f = new File([new Uint8Array(5)], 'hello.txt', {
		type: 'text/plain',
		lastModified: 1_704_067_200_000
	});
	m(hashFilesPooled).mockResolvedValue(new Map([[f, serverHash]]));

	render(FilesPage);
	const input = await screen.findByTestId('files-upload-file-input');
	await waitFor(() => expect(fetchFolderPage).toHaveBeenCalled());
	Object.defineProperty(input, 'files', { configurable: true, value: [f] });

	await fireEvent.change(input);

	await waitFor(() =>
		expect(ui.finishProgress).toHaveBeenCalledWith(1, expect.stringContaining('1'), 'info')
	);
	expect(screen.queryByTestId('upload-conflict-dialog')).toBeNull();
	expect(uploadFileWithProgress).not.toHaveBeenCalled();
	expect(replaceFileContentWithProgress).not.toHaveBeenCalled();
});

it('opens UploadConflictDialog on conflicts and routes replace (with CAS) and keep_both actions', async () => {
	withListing();
	m(uploadPreflight).mockResolvedValue({
		supported: true,
		existing_folders: [],
		existing_files: [
			{
				relative_path: 'replace.txt',
				id: 'id-replace',
				folder_id: 'home',
				name: 'replace.txt',
				size: 100,
				modified_at: '2024-01-01T00:00:00Z',
				content_hash: 'c'.repeat(64),
				can_update: true
			},
			{
				relative_path: 'copy.txt',
				id: 'id-copy',
				folder_id: 'home',
				name: 'copy.txt',
				size: 200,
				modified_at: '2024-01-01T00:00:00Z',
				content_hash: 'd'.repeat(64),
				can_update: true
			}
		],
		kind_conflicts: []
	});
	m(replaceFileContentWithProgress).mockResolvedValue(undefined);
	m(uploadFileWithProgress).mockResolvedValue(undefined);

	render(FilesPage);
	const input = await screen.findByTestId('files-upload-file-input');
	await waitFor(() => expect(fetchFolderPage).toHaveBeenCalled());

	const fReplace = new File([new Uint8Array(10)], 'replace.txt', {
		type: 'text/plain',
		lastModified: 1_704_067_210_000
	});
	const fKeepBoth = new File([new Uint8Array(10)], 'copy.txt', {
		type: 'text/plain',
		lastModified: 1_704_067_210_000
	});
	Object.defineProperty(input, 'files', { configurable: true, value: [fReplace, fKeepBoth] });

	const changePromise = fireEvent.change(input);

	await screen.findByTestId('upload-conflict-dialog');
	const replaceButtons = await screen.findAllByTestId('upload-conflict-choice-replace');
	const keepBothButtons = await screen.findAllByTestId('upload-conflict-choice-keep-both');
	await fireEvent.click(replaceButtons[0]);
	await fireEvent.click(keepBothButtons[1]);
	await fireEvent.click(screen.getByTestId('upload-conflict-confirm'));

	await changePromise;

	expect(replaceFileContentWithProgress).toHaveBeenCalledWith(
		'id-replace',
		fReplace,
		expect.any(Function),
		expect.anything(),
		{ expectedHash: 'c'.repeat(64) }
	);
	expect(uploadFileWithProgress).toHaveBeenCalledWith(
		'home',
		fKeepBoth,
		expect.any(Function),
		expect.anything(),
		{ onConflict: 'rename' }
	);
});
