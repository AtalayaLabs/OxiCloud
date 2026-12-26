import { describe, it, expect, vi, beforeEach } from 'vitest';
import { fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { createSubscriber } from 'svelte/reactivity';
import { tick } from 'svelte';
import { allowConsole } from '$lib/testing/allowConsole';
import { EditorView } from '@codemirror/view';
import * as Y from 'yjs';

const { bus, reactive } = vi.hoisted(() => {
	let binaryHandler: ((bytes: Uint8Array) => void) | null = null;
	let state = 'connected';
	/** Set below: makes `state` reactive, as the real client's is. */
	const reactive = { track: () => {}, changed: () => {} };
	return {
		reactive,
		bus: {
			get state() {
				reactive.track();
				return state;
			},
			setState: (next: string) => {
				state = next;
				reactive.changed();
			},
			reconnect: vi.fn(),
			subscribe: vi.fn(() => () => {}),
			registerBinaryHandler: vi.fn((_fileId: string, handler: (b: Uint8Array) => void) => {
				binaryHandler = handler;
				return () => {
					binaryHandler = null;
				};
			}),
			registerWriteDeniedHandler: vi.fn(() => () => {}),
			collabFlush: vi.fn(async () => {}),
			// `CollabDoc` asks this on mount and after every reconnect — write
			// permission no longer comes off the subscribe ack, because that
			// ack is cached per topic and replayed to later subscribers.
			collabCapabilities: vi.fn(async () => ({ canWrite: true })),
			sendBinary: vi.fn(() => bus.state === 'connected'),
			whenConnected: vi.fn(async () => void bus.state),
			onReconnect: vi.fn(() => () => {}),
			/** Deliver a server frame to the doc, as the socket would. */
			deliver: (bytes: Uint8Array) => binaryHandler?.(bytes)
		}
	};
});
vi.mock('$lib/message-bus/client.svelte', () => ({ messageBus: bus }));

const { unsaved, files } = vi.hoisted(() => ({
	unsaved: {
		getUnsavedText: vi.fn(async (): Promise<{ hash: string; text: string } | null> => null),
		confirmUnsavedText: vi.fn(async () => {})
	},
	files: {
		getFile: vi.fn(async () => ({ name: 'README.md', folder_id: 'folder' })),
		uploadFile: vi.fn(async (_folder: string, file: File) => ({ id: 'copy', name: file.name })),
		deleteFile: vi.fn(async () => {})
	}
}));
vi.mock('$lib/api/endpoints/collab', () => unsaved);
vi.mock('$lib/api/endpoints/files', async (original) => ({
	...(await original<typeof import('$lib/api/endpoints/files')>()),
	...files
}));

import CollabEditor from './CollabEditor.svelte';
import { KIND_SYNC } from '$lib/collab/wireCodec';
import { encodeFrame } from '$lib/collab/wireCodec';

const FILE_ID = '11111111-2222-3333-4444-555555555555';
const BODY = 'Ahoj z CRDT';

/** A sync-step-2 frame carrying `BODY` under the shared root name. */
function syncFrame(): Uint8Array {
	const source = new Y.Doc();
	source.getText('content').insert(0, BODY);
	return encodeFrame(KIND_SYNC, FILE_ID, Y.encodeStateAsUpdate(source));
}

reactive.track = createSubscriber((update) => {
	reactive.changed = update;
	return () => (reactive.changed = () => {});
});

beforeEach(() => {
	vi.clearAllMocks();
	bus.setState('connected');
});

describe('initial content', () => {
	// CodeMirror and `y-codemirror.next` are dynamic imports, so several
	// chunks load between `connect()` and the binding. Sync-step-2 answers
	// over an open socket in a millisecond or two and routinely wins that
	// race — and `yCollab` only applies updates that arrive after it binds.
	// Seeding `EditorState` from an empty string therefore left the editor
	// permanently blank, with no failed request to point at.
	it('shows a document that arrived before the editor bound', async () => {
		render(CollabEditor, { fileId: FILE_ID, filename: 'README.md' });
		await waitFor(() => expect(bus.registerBinaryHandler).toHaveBeenCalled());
		bus.deliver(syncFrame());

		await waitFor(() => expect(document.querySelector('.cm-content')).not.toBeNull());
		await waitFor(() => expect(document.querySelector('.cm-content')?.textContent).toContain(BODY));
	});

	it('shows a document that arrived after the editor bound', async () => {
		render(CollabEditor, { fileId: FILE_ID, filename: 'README.md' });
		await waitFor(() => expect(document.querySelector('.cm-content')).not.toBeNull());
		bus.deliver(syncFrame());

		await waitFor(() => expect(document.querySelector('.cm-content')?.textContent).toContain(BODY));
		// Seeding from the CRDT must not double up with the binding's own
		// delta when the update lands on either side of the bind.
		expect(document.querySelector('.cm-content')?.textContent?.split(BODY)).toHaveLength(2);
	});
});

// Text that lost against a change from elsewhere waits on the server. Dropping
// it before a copy was stored lost it for good.
describe('unsaved text waiting on the server', () => {
	allowConsole('warn', 'an unconfirmed text is logged');
	const waiting = { hash: 'h1', text: 'typed before the crash' };
	const banner = () => document.querySelector('[data-testid="collab-editor-conflict"]');
	const shownText = () =>
		document.querySelector<HTMLTextAreaElement>('[data-testid="collab-editor-conflict-text"]');

	/** Hands out `waiting` until it is confirmed. */
	function serverHolds() {
		let held = true;
		unsaved.getUnsavedText.mockImplementation(async () => (held ? waiting : null));
		unsaved.confirmUnsavedText.mockImplementation(async () => void (held = false));
	}
	const open = () => render(CollabEditor, { fileId: FILE_ID, filename: 'README.md' });

	it('is stored as a copy first and then confirmed by its hash', async () => {
		serverHolds();
		open();
		await waitFor(() =>
			expect(unsaved.confirmUnsavedText).toHaveBeenCalledExactlyOnceWith(FILE_ID, 'h1')
		);
		expect(files.uploadFile).toHaveBeenCalledOnce();
		const copy = files.uploadFile.mock.calls[0][1];
		expect(await copy.text()).toBe(waiting.text);
		expect(files.uploadFile.mock.invocationCallOrder[0]).toBeLessThan(
			unsaved.confirmUnsavedText.mock.invocationCallOrder[0]
		);
	});

	it('stays there and is shown when the copy cannot be stored', async () => {
		serverHolds();
		files.uploadFile.mockRejectedValue(new Error('quota exceeded'));
		const first = open();
		await waitFor(() => expect(shownText()?.value).toBe(waiting.text));
		expect(unsaved.confirmUnsavedText).not.toHaveBeenCalled();
		// Tried once per opened file, not every time write access comes back.
		const reconnected = (bus.onReconnect.mock.calls.at(-1) as unknown as [() => void])[0];
		bus.collabCapabilities.mockResolvedValueOnce({ canWrite: false });
		reconnected();
		await new Promise((r) => setTimeout(r, 20));
		reconnected();
		await new Promise((r) => setTimeout(r, 50));
		expect(unsaved.getUnsavedText.mock.calls.length).toBeGreaterThan(1);
		// Next to the file, then in the own drive.
		expect(files.uploadFile).toHaveBeenCalledTimes(2);
		await fireEvent.click(banner()!.querySelector('button')!);
		expect(banner()).toBeNull();
		first.unmount();

		// Opened again with room for the copy.
		files.uploadFile.mockImplementation(async (_folder, file) => ({ id: 'c', name: file.name }));
		open();
		await waitFor(() => expect(unsaved.confirmUnsavedText).toHaveBeenCalledOnce());
	});

	// The host then shows the plain preview, which would hide the message.
	it('is offered before a file that is too large leaves the editor', async () => {
		const refused = async (onTooLarge: () => void) => {
			const view = render(CollabEditor, { fileId: FILE_ID, filename: 'README.md', onTooLarge });
			await waitFor(() => expect(bus.subscribe).toHaveBeenCalled());
			const [, , revoke] = bus.subscribe.mock.calls.at(-1) as unknown as [
				string,
				unknown,
				(r: { reason: string }) => void
			];
			revoke({ reason: 'doc_too_large' });
			return view;
		};
		serverHolds();
		const hidden = vi.fn();
		const first = await refused(hidden);
		await waitFor(() => expect(banner()).not.toBeNull());
		await waitFor(() => expect(unsaved.confirmUnsavedText).toHaveBeenCalledOnce());
		expect(hidden).not.toHaveBeenCalled();
		// Closing the message left an empty editor.
		await fireEvent.click(screen.getByRole('button', { name: 'Close' }));
		await waitFor(() => expect(hidden).toHaveBeenCalledExactlyOnceWith(FILE_ID));
		first.unmount();

		const shown = vi.fn();
		await refused(shown);
		await waitFor(() => expect(shown).toHaveBeenCalledOnce());

		// Closed before the answer: the host may show another file by now.
		let answer = (_: null) => {};
		unsaved.getUnsavedText.mockReturnValueOnce(new Promise((r) => (answer = r)));
		const late = vi.fn();
		(await refused(late)).unmount();
		answer(null);
		await new Promise((r) => setTimeout(r, 50));
		expect(late).not.toHaveBeenCalled();
	});

	it('is not asked for without write access', async () => {
		serverHolds();
		bus.collabCapabilities.mockResolvedValueOnce({ canWrite: false });
		open();
		await waitFor(() => expect(bus.collabCapabilities).toHaveBeenCalled());
		await new Promise((r) => setTimeout(r, 50));
		expect(unsaved.getUnsavedText).not.toHaveBeenCalled();
	});
});

describe('connection loss', () => {
	async function opened() {
		render(CollabEditor, { fileId: FILE_ID, filename: 'README.md' });
		await waitFor(() => expect(document.querySelector('.cm-content')).not.toBeNull());
		bus.deliver(syncFrame());
		await waitFor(() => expect(document.querySelector('.cm-content')?.textContent).toContain(BODY));
		return document.querySelector('.cm-content');
	}

	// The mount effect read the connection state, so every drop started the
	// editor afresh and the text typed since was gone.
	it('keeps the editor and its text', async () => {
		const editor = await opened();
		for (const state of ['disconnected', 'connecting', 'connected']) {
			bus.setState(state);
			await tick();
		}
		expect(document.querySelector('.cm-content')).toBe(editor);
		expect(bus.subscribe).toHaveBeenCalledTimes(1);
	});

	// "Server unreachable" replaced the editor, and its button reloaded the page.
	it('keeps the text and offers to connect again when the bus gives up', async () => {
		const editor = await opened();
		bus.setState('unavailable');
		await fireEvent.click(await screen.findByTestId('collab-editor-reconnect-btn'));
		expect(bus.reconnect).toHaveBeenCalledTimes(1);
		expect(document.querySelector('.cm-content')).toBe(editor);
		expect(editor?.textContent).toContain(BODY);
	});

	// The flag that keeps rescued text on screen belonged to the file before.
	it('does not show the editor for the next file when access to it is denied', async () => {
		const view = render(CollabEditor, { fileId: FILE_ID, filename: 'README.md' });
		await waitFor(() => expect(document.querySelector('.cm-content')).not.toBeNull());
		bus.deliver(syncFrame());
		const revoke = (n: number) => {
			const call = bus.subscribe.mock.calls[n] as unknown as [
				string,
				unknown,
				(r: { reason: string }) => void
			];
			allowConsole('warn', 'collab subscription revoked');
			call[2]({ reason: 'subscribe_denied' });
		};
		await waitFor(() => expect(document.querySelector('.cm-content')?.textContent).toContain(BODY));
		const editor = EditorView.findFromDOM(document.querySelector<HTMLElement>('.cm-editor')!);
		editor?.dispatch({ changes: { from: 0, insert: 'mine ' } });
		revoke(0);
		await tick();
		expect(document.querySelector('.cm-content')?.textContent).toContain('mine');

		await view.rerender({ fileId: FILE_ID.replace('1', '9'), filename: 'other.md' });
		await waitFor(() => expect(bus.subscribe).toHaveBeenCalledTimes(2));
		revoke(1);
		await screen.findByText("Can't open this file");
	});
});
