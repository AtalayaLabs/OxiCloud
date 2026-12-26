import { describe, expect, it, vi, beforeEach } from 'vitest';
import { allowConsole } from '$lib/testing/allowConsole';

// Revocation is one of the behaviours under test here, and the store warns
// when a subscription is revoked — see the console gate in `vitest-setup.ts`.
allowConsole('warn', 'collab subscription revocation, which warns by design');

const { bus } = vi.hoisted(() => {
	let release: (() => void) | null = null;
	let reconnect: (() => void) | null = null;
	let onBytes: ((bytes: Uint8Array) => void) | null = null;
	return {
		bus: {
			state: 'connected',
			sent: [] as Uint8Array[],
			/** Revoked callbacks the docs registered, so a test can
			 *  play the server evicting a session. */
			revokes: [] as ((r: { reason: string }) => void)[],
			subscribe: vi.fn(
				(_topic: string, _onEvent: unknown, onRevoked?: (r: { reason: string }) => void) => {
					if (onRevoked) bus.revokes.push(onRevoked);
					return () => {};
				}
			),
			registerBinaryHandler: vi.fn((_id: string, cb: (bytes: Uint8Array) => void) => {
				onBytes = cb;
				return () => {};
			}),
			deliver: (bytes: Uint8Array) => onBytes?.(bytes),
			/** Play the server refusing an update. */
			refuse: null as ((r: { reason: string }) => void) | null,
			registerWriteDeniedHandler: vi.fn((_id: string, cb: (r: { reason: string }) => void) => {
				bus.refuse = cb;
				return () => {};
			}),
			collabFlush: vi.fn(async () => {}),
			/** Write permission comes from HERE now, not from the subscribe
			 *  ack — `CollabDoc` asks on its own behalf because an ack is
			 *  cached per topic and replayed to later subscribers. Defaults
			 *  to writable; the permission tests below override it,
			 *  including with `null` for the transport-failed case, hence
			 *  the explicit return type. */
			collabCapabilities: vi.fn<(fileId: string) => Promise<{ canWrite: boolean } | null>>(
				async () => ({ canWrite: true })
			),
			sendBinary: vi.fn((bytes: Uint8Array) => {
				bus.sent.push(bytes);
				return true;
			}),
			whenConnected: vi.fn(() => new Promise<void>((resolve) => (release = resolve))),
			onReconnect: vi.fn((cb: () => void) => {
				reconnect = cb;
				return () => {
					reconnect = null;
				};
			}),
			/** Let the pending `whenConnected()` resolve. */
			open: async () => {
				release?.();
				release = null;
				await Promise.resolve();
			},
			/** Fire the bus's reconnect hook. */
			reopen: () => reconnect?.(),
			/** Play a server-initiated eviction on the collab topic. */
			revoke: (reason: string) => {
				for (const r of [...bus.revokes]) r({ reason });
			}
		}
	};
});
vi.mock('$lib/message-bus/client.svelte', () => ({ messageBus: bus }));

import { CollabDoc, type CollabDocOpts } from './collabDoc';
import * as Y from 'yjs';
import { KIND_AWARENESS, KIND_SYNC, KIND_UPDATE, decodeFrame, encodeFrame } from './wireCodec';

beforeEach(() => {
	bus.sent.length = 0;
	bus.revokes.length = 0;
	bus.state = 'connected';
	vi.clearAllMocks();
	bus.collabCapabilities.mockResolvedValue({ canWrite: true });
});

/** Let an `await`-chain inside the doc settle.
 *
 *  `#refreshCapabilities` awaits a promise and then publishes, so a single
 *  `await Promise.resolve()` lands between the two and the assertion reads
 *  the pre-answer state. Several ticks is the cheap, honest way to wait for
 *  "whatever that chain was".
 */
async function flushMicrotasks(n = 4): Promise<void> {
	for (let i = 0; i < n; i++) await Promise.resolve();
}

describe('sync-step-1 handshake', () => {
	// The frame carries the state vector the server diffs against, and nobody
	// retries it. Sending it into a socket that is still connecting drops it
	// silently — the editor then shows an empty document with no failed
	// request to point at.
	it('waits for the socket instead of firing into a connecting one', async () => {
		const doc = new CollabDoc({ fileId: '11111111-2222-3333-4444-555555555555' });
		doc.connect();
		expect(bus.sendBinary).not.toHaveBeenCalled();

		await bus.open();
		expect(bus.sent).toHaveLength(1);
		expect(decodeFrame(bus.sent[0])?.kind).toBe(KIND_SYNC);
		doc.destroy();
	});

	// The bus replays subscribes on reconnect but not binary frames, so
	// without this a socket that dropped mid-session comes back subscribed to
	// a document nobody re-synced.
	it('re-syncs after a reconnect', async () => {
		const doc = new CollabDoc({ fileId: '11111111-2222-3333-4444-555555555555' });
		doc.connect();
		await bus.open();
		bus.reopen();
		expect(bus.sent).toHaveLength(2);
		expect(decodeFrame(bus.sent[1])?.kind).toBe(KIND_SYNC);
		doc.destroy();
	});

	it('sends no handshake once destroyed', async () => {
		const doc = new CollabDoc({ fileId: '11111111-2222-3333-4444-555555555555' });
		doc.connect();
		doc.destroy();
		await bus.open();
		// Scoped to SYNC rather than "nothing at all": `destroy()`
		// legitimately emits one AWARENESS frame retracting this
		// client's presence (see the departure suite below). The
		// handshake is what must not fire on a doc nobody is holding.
		expect(bus.sent.filter((b) => decodeFrame(b)?.kind === KIND_SYNC)).toHaveLength(0);
	});
});

// A reloaded tab returns with a brand-new awareness clientID. The old
// one only leaves its peers' registries if somebody announces it — and
// nobody did, so every refresh added a phantom person to everyone
// else's presence badge.
describe('departure announcement', () => {
	const FILE = '11111111-2222-3333-4444-555555555555';
	const departures = () =>
		bus.sent.map((b) => decodeFrame(b)).filter((f) => f?.kind === KIND_AWARENESS);

	it('reaches the wire while the send path is still wired', async () => {
		const doc = new CollabDoc({ fileId: FILE });
		doc.connect();
		await bus.open();
		// Publish some presence so there is a state to retract.
		doc.awareness.setLocalStateField('user', { name: 'ed' });
		bus.sent.length = 0;

		doc.destroy();

		// `destroy()` used to detach the awareness update handler BEFORE
		// calling `awareness.destroy()`, so the "I'm gone" tick was
		// emitted into a void.
		expect(departures()).toHaveLength(1);
	});

	it('happens only once across pagehide and destroy', async () => {
		const doc = new CollabDoc({ fileId: FILE });
		doc.connect();
		await bus.open();
		doc.awareness.setLocalStateField('user', { name: 'ed' });
		bus.sent.length = 0;

		// Both hooks fire on a normal reload; either may win.
		doc.announceDeparture();
		doc.destroy();

		expect(departures()).toHaveLength(1);
	});
});

// A conflicted flush is terminal: the file was replaced from outside
// the session while this doc still held unflushed text, and the
// baseline can never match again. The server says so with a reason
// distinct from a plain external write, and the editor uses it to
// rescue the buffer into a conflict copy.
describe('write permission', () => {
	const FILE = '11111111-2222-3333-4444-555555555555';

	// THE bug (Ed, 2026-11-14): an editor opened read-only and stayed that
	// way through reloads until the SharedWorker was killed. Permission used
	// to come off the subscribe ack — which the worker computes ONCE per
	// topic, caches, and replays to every later subscriber. So a second tab,
	// or the same tab after the grant changed, was told what the FIRST
	// subscriber was allowed to do, and nothing ever re-asked.
	//
	// `CollabDoc` now asks `rt.collab_capabilities` on its own behalf, which
	// no cache can answer for.
	it('asks the server for its own permission rather than reading the ack', async () => {
		const onCapabilities = vi.fn();
		bus.collabCapabilities.mockResolvedValue({ canWrite: true });
		const doc = new CollabDoc({ fileId: FILE, onCapabilities });
		doc.connect();
		await bus.open();
		await flushMicrotasks();

		expect(bus.collabCapabilities).toHaveBeenCalledWith(FILE);
		expect(onCapabilities).toHaveBeenCalledWith({ canWrite: true });
		expect(doc.canWrite).toBe(true);
		doc.destroy();
	});

	// A Viewer. The editor gate reads `canWrite`, so a wrong answer here is
	// either an editable-looking editor whose every keystroke is refused, or
	// a read-only one for someone who owns the file.
	it('stays read-only when the server says so', async () => {
		const onCapabilities = vi.fn();
		bus.collabCapabilities.mockResolvedValue({ canWrite: false });
		const doc = new CollabDoc({ fileId: FILE, onCapabilities });
		doc.connect();
		await bus.open();
		await flushMicrotasks();

		expect(doc.canWrite).toBe(false);
		// Nothing announced: `false` is already the fail-closed default, and
		// firing on an unchanged value churns the editor's compartment.
		expect(onCapabilities).not.toHaveBeenCalled();
		doc.destroy();
	});

	// "Could not ask" must read as "may not write". The opposite default
	// would let a transport blip hand someone an editor they cannot save.
	it('fails closed when the capability call fails', async () => {
		bus.collabCapabilities.mockResolvedValue(null);
		const doc = new CollabDoc({ fileId: FILE });
		doc.connect();
		await bus.open();
		await flushMicrotasks();

		expect(doc.canWrite).toBe(false);
		doc.destroy();
	});

	// And the self-heal: a reconnect is the one moment we know the server
	// re-authorized everything, so a grant that changed while the socket was
	// down takes effect without reopening the file. This is what the old
	// ack-derived path CLAIMED to do in its own comment and never did.
	it('re-asks after a reconnect, so a new grant takes effect', async () => {
		const onCapabilities = vi.fn();
		bus.collabCapabilities.mockResolvedValue({ canWrite: false });
		const doc = new CollabDoc({ fileId: FILE, onCapabilities });
		doc.connect();
		await bus.open();
		await flushMicrotasks();
		expect(doc.canWrite).toBe(false);

		// Someone grants Update while we are connected; the socket blips.
		bus.collabCapabilities.mockResolvedValue({ canWrite: true });
		bus.reopen();
		await flushMicrotasks();

		expect(doc.canWrite).toBe(true);
		expect(onCapabilities).toHaveBeenLastCalledWith({ canWrite: true });
		doc.destroy();
	});
});

describe('external-write conflict', () => {
	const FILE = '11111111-2222-3333-4444-555555555555';

	it('signals a conflict when the server says work is unsaved', async () => {
		const onExternalWriteConflict = vi.fn();
		const doc = new CollabDoc({ fileId: FILE, onExternalWriteConflict });
		doc.connect();
		await bus.open();

		doc.yText().insert(0, 'typed');
		bus.revoke('external_write_conflict');

		// Miss this and the user's edits are gone on the next reload,
		// with nothing on screen to say so.
		expect(onExternalWriteConflict).toHaveBeenCalledTimes(1);
		doc.destroy();
	});

	it('does not signal a conflict for an ordinary eviction', async () => {
		const onExternalWriteConflict = vi.fn();
		const doc = new CollabDoc({ fileId: FILE, onExternalWriteConflict });
		doc.connect();
		await bus.open();

		// A plain external write (nothing of ours pending), a revoked
		// grant, a deleted file. Rescuing a copy on these would litter
		// the folder with duplicates of content already safely saved.
		bus.revoke('external_write');
		bus.revoke('grant_revoked');
		bus.revoke('resource_deleted');

		expect(onExternalWriteConflict).not.toHaveBeenCalled();
		doc.destroy();
	});
});

// A laptop that wakes up after the file was changed elsewhere left a copy of
// the old text every time, although nothing had been typed on it.
describe('text the server may not have', () => {
	const FILE = '11111111-2222-3333-4444-555555555555';
	const SETTLE = 1_300;
	async function connected() {
		const conflict = vi.fn<(unsent: boolean) => void>();
		const unsaved = vi.fn();
		const stale = vi.fn();
		const doc = new CollabDoc({
			fileId: FILE,
			onExternalWriteConflict: conflict,
			onUnsaved: unsaved,
			onStale: stale
		});
		bus.collabCapabilities.mockResolvedValue({ canWrite: true });
		void doc.connect();
		await bus.open();
		await flushMicrotasks();
		return {
			doc,
			conflict,
			unsaved,
			stale,
			revoke: bus.revoke,
			type: (t: string) => doc.yText().insert(0, t)
		};
	}
	const settle = () => new Promise((r) => setTimeout(r, SETTLE));

	it('is none when nothing was typed, or the server answered since', async () => {
		const { doc, conflict, stale, revoke, type } = await connected();
		type('received');
		await settle();
		bus.reopen();
		revoke('external_write_conflict');
		// Opened again, which also offers what the server kept.
		expect(stale).toHaveBeenCalledOnce();
		expect(conflict).not.toHaveBeenCalled();
		doc.destroy();
	});

	it('is what was typed just now, also when the server saw no conflict', async () => {
		const { doc, conflict, revoke, type } = await connected();
		type('on its way');
		revoke('external_write');
		expect(conflict).toHaveBeenCalledExactlyOnceWith(true);
		doc.destroy();
	});

	it('is what was typed while disconnected, whatever is answered later', async () => {
		const { doc, conflict, revoke, type } = await connected();
		bus.collabCapabilities.mockResolvedValue(null);
		type('offline');
		await settle();
		bus.collabCapabilities.mockResolvedValue({ canWrite: true });
		bus.reopen();
		type('online again');
		await settle();
		revoke('external_write_conflict');
		expect(conflict).toHaveBeenCalledExactlyOnceWith(true);
		doc.destroy();
	});

	it('is what the server refused, although it answers', async () => {
		const { doc, conflict, unsaved, revoke, type } = await connected();
		const denied = (
			bus.registerWriteDeniedHandler.mock.calls.at(-1) as unknown as [
				string,
				(p: { file_id: string; reason: string }) => void
			]
		)[1];
		type('refused');
		denied({ file_id: FILE, reason: 'no_edit' });
		expect(unsaved).toHaveBeenCalledOnce();
		// Handed over: the next notice must not make a second copy.
		await settle();
		revoke('external_write');
		expect(conflict).not.toHaveBeenCalled();
		doc.destroy();
	});
});

// Two tabs share one socket. The one still showing the replaced document took
// the other's sync reply for its own and showed both texts as one.
it('takes nothing from the wire once revoked', async () => {
	const unregister = vi.fn();
	bus.registerBinaryHandler.mockReturnValueOnce(unregister);
	const onCapabilities = vi.fn();
	const doc = new CollabDoc({
		fileId: '11111111-2222-3333-4444-555555555555',
		onCapabilities
	});
	let answer: (caps: { canWrite: boolean }) => void = () => {};
	bus.collabCapabilities.mockReturnValueOnce(new Promise((r) => (answer = r)));
	void doc.connect();
	await bus.open();
	bus.revoke('external_write');
	expect(unregister).toHaveBeenCalledOnce();
	// Asked before the end, answered after it.
	answer({ canWrite: true });
	await flushMicrotasks();
	expect(onCapabilities).not.toHaveBeenCalled();
	expect(doc.canWrite).toBe(false);
	doc.destroy();
});

// Text typed while the socket was down was never sent, and everything typed
// later built on it, so the server parked that too: all of it was lost.
describe('edits made offline', () => {
	const FILE = '11111111-2222-3333-4444-555555555555';

	/** Enough of the server: one document, answering SYNC, applying UPDATE. */
	function serverWith(text: string) {
		const doc = new Y.Doc();
		doc.getText('content').insert(0, text);
		const updates: Uint8Array[] = [];
		return {
			updates,
			text: () => doc.getText('content').toString(),
			doc,
			/** Work off what the client sent since the last call. */
			serve() {
				for (const bytes of bus.sent.splice(0)) {
					const frame = decodeFrame(bytes);
					if (frame?.kind === KIND_UPDATE) {
						updates.push(frame.payload);
						Y.applyUpdate(doc, frame.payload);
					} else if (frame?.kind === KIND_SYNC) {
						// As the real server: nothing in common is another document.
						const theirs = [...Y.decodeStateVector(frame.payload).keys()];
						const ours = Y.decodeStateVector(Y.encodeStateVector(doc));
						if (theirs.length > 0 && !theirs.some((id) => ours.has(id))) {
							bus.revoke('external_write_conflict');
							continue;
						}
						const reply = Y.encodeStateAsUpdate(doc, frame.payload);
						bus.deliver(encodeFrame(KIND_SYNC, FILE, reply));
					}
				}
			}
		};
	}

	/** What `serverWith` started from, without anybody's edits. */
	function seedOf(doc: Y.Doc) {
		const seed = new Y.Doc();
		seed.clientID = doc.clientID;
		seed.getText('content').insert(0, 'one');
		return Y.encodeStateAsUpdate(seed);
	}

	async function openDoc(server: ReturnType<typeof serverWith>, opts: Partial<CollabDocOpts> = {}) {
		const doc = new CollabDoc({ fileId: FILE, ...opts });
		doc.connect();
		await bus.open();
		await flushMicrotasks();
		server.serve();
		return doc;
	}

	function type(doc: CollabDoc, text: string) {
		doc.yText().insert(doc.yText().length, text);
	}

	function typeOffline(doc: CollabDoc, text: string) {
		bus.state = 'disconnected';
		type(doc, text);
		bus.sent.length = 0; // no socket, nothing arrives
		bus.state = 'connected';
	}

	/** The server works off sync and permission in order, then the rest. */
	async function reconnect(server: ReturnType<typeof serverWith>) {
		bus.reopen();
		server.serve();
		await flushMicrotasks();
		server.serve();
	}

	it('reach the server after the reconnect, once', async () => {
		const server = serverWith('one');
		const doc = await openDoc(server);
		typeOffline(doc, ' two');
		type(doc, ' three');
		server.serve();
		expect(server.text()).toBe('one');

		await reconnect(server);
		expect(server.text()).toBe('one two three');
		expect(doc.yText().toString()).toBe('one two three');

		// Sending it again changes nothing.
		await reconnect(server);
		expect(server.text()).toBe('one two three');
		doc.destroy();
	});

	it('merge with what others typed meanwhile', async () => {
		const server = serverWith('x'.repeat(5000));
		const doc = await openDoc(server);
		typeOffline(doc, ' mine');
		doc.yText().delete(0, 10);
		bus.sent.length = 0;
		server.doc.getText('content').insert(0, 'theirs ');

		await reconnect(server);
		expect(server.text()).toBe(`theirs ${'x'.repeat(4990)} mine`);
		expect(doc.yText().toString()).toBe(server.text());
		doc.destroy();
	});

	// The server adds every received byte to the size of the document, so
	// sending a large text it already had ended in "document too large".
	it('are the only thing sent, unless the server lost more', async () => {
		const server = serverWith('one');
		const doc = await openDoc(server);
		type(doc, 'x'.repeat(5000));
		server.serve();
		typeOffline(doc, ' two');
		server.updates.length = 0;
		await reconnect(server);
		expect(server.updates).toHaveLength(1);
		expect(server.updates[0].length).toBeLessThan(200);

		// Back from a crash without anything typed here.
		const crashed = serverWith('');
		Y.applyUpdate(crashed.doc, seedOf(server.doc));
		await reconnect(crashed);
		expect(crashed.text()).toBe(doc.yText().toString());
		doc.destroy();
	});

	// All tabs of a file get each other's sync answers. One for a tab opened
	// after the file was replaced made this one send its text into the new file.
	it('are not sent because of the answer another tab got', async () => {
		const onExternalWriteConflict = vi.fn();
		const doc = await openDoc(serverWith(''), { onExternalWriteConflict });
		typeOffline(doc, 'mine');
		const fresh = serverWith('replaced');
		bus.reopen();
		bus.deliver(encodeFrame(KIND_SYNC, FILE, Y.encodeStateAsUpdate(fresh.doc)));
		type(doc, '!');
		expect(bus.sent.map((b) => decodeFrame(b)?.kind)).not.toContain(KIND_UPDATE);
		fresh.serve();
		await flushMicrotasks();
		fresh.serve();
		expect(fresh.text()).toBe('replaced');
		expect(doc.yText().toString()).toBe('mine!');
		expect(onExternalWriteConflict).toHaveBeenCalledExactlyOnceWith(true);
		doc.destroy();
	});

	/** Permission questions, answered by hand in the order they were asked. */
	function questions() {
		const asked: ((a: { canWrite: boolean } | null) => void)[] = [];
		bus.collabCapabilities.mockImplementation((() => new Promise((r) => asked.push(r))) as never);
		return asked;
	}

	it('are sent later when the permission could not be read at first', async () => {
		vi.useFakeTimers();
		const server = serverWith('one');
		const doc = await openDoc(server);
		typeOffline(doc, ' two');
		const asked = questions();
		bus.reopen();
		server.serve();
		asked[0](null);
		await flushMicrotasks();
		server.serve();
		expect(server.text()).toBe('one');

		await vi.advanceTimersByTimeAsync(2_000);
		server.serve();
		asked.at(-1)!({ canWrite: true });
		await flushMicrotasks();
		server.serve();
		expect(server.text()).toBe('one two');
		doc.destroy();
		vi.useRealTimers();
	});

	it('are handed over when write access is gone', async () => {
		const server = serverWith('one');
		const onUnsaved = vi.fn();
		const doc = await openDoc(server, { onUnsaved });
		typeOffline(doc, ' two');
		bus.collabCapabilities.mockResolvedValue({ canWrite: false });
		bus.reopen();
		await flushMicrotasks();
		expect(onUnsaved).toHaveBeenCalledTimes(1);
		expect(doc.yText().toString()).toBe('one two');
		doc.destroy();
	});

	it('are handed over when the server refuses the update or the subscription', async () => {
		for (const refuse of [
			() => bus.refuse?.({ reason: 'doc_too_large' }),
			() => bus.revoke('subscribe_denied')
		]) {
			const onUnsaved = vi.fn();
			const doc = await openDoc(serverWith('one'), { onUnsaved });
			typeOffline(doc, ' two');
			refuse();
			refuse();
			expect(onUnsaved).toHaveBeenCalledTimes(1);
			doc.destroy();
			bus.revokes.length = 0;
		}
	});

	// Confirmed only means that the server had them in memory. After a restart
	// with a lower limit this doc is the only copy.
	it('are handed over when a reconnect finds the file too large', async () => {
		vi.useFakeTimers();
		const onUnsaved = vi.fn();
		const onTooLarge = vi.fn();
		const server = serverWith('one');
		const doc = await openDoc(server, { onUnsaved, onTooLarge });
		type(doc, ' two');
		server.serve();
		await vi.advanceTimersByTimeAsync(5_000);
		bus.reopen();
		bus.revoke('doc_too_large');
		expect(onUnsaved).toHaveBeenCalledTimes(1);
		expect(onTooLarge).toHaveBeenCalledTimes(1);
		doc.destroy();
		vi.useRealTimers();
	});

	it('leaves a reader alone', async () => {
		bus.collabCapabilities.mockResolvedValue({ canWrite: false });
		const onUnsaved = vi.fn();
		const doc = await openDoc(serverWith('one'), { onUnsaved });
		bus.reopen();
		await flushMicrotasks();
		bus.revoke('subscribe_denied');
		expect(onUnsaved).not.toHaveBeenCalled();
		doc.destroy();
	});

	// Seeded again from the file, the same text has other ids: merging doubles it.
	it('never merges into a document the server started afresh', async () => {
		const onExternalWriteConflict = vi.fn();
		const onStale = vi.fn();
		const doc = await openDoc(serverWith('one'), { onExternalWriteConflict, onStale });
		typeOffline(doc, ' two');
		const fresh = serverWith('replaced');
		bus.reopen();
		fresh.serve();
		fresh.serve();
		expect(fresh.text()).toBe('replaced');
		expect(doc.yText().toString()).toBe('one two');
		expect(onExternalWriteConflict).toHaveBeenCalledExactlyOnceWith(true);
		expect(onStale).not.toHaveBeenCalled();
		doc.destroy();
	});

	// Without the author of a seed in it, the check that spots a replaced file
	// must not be skipped.
	it('never merges into a replaced file when the document started empty', async () => {
		const onExternalWriteConflict = vi.fn();
		const doc = await openDoc(serverWith(''), { onExternalWriteConflict });
		typeOffline(doc, 'mine');
		const fresh = serverWith('replaced');
		bus.reopen();
		fresh.serve();
		fresh.serve();
		expect(fresh.text()).toBe('replaced');
		expect(onExternalWriteConflict).toHaveBeenCalledExactlyOnceWith(true);
		doc.destroy();
	});

	// Edits on top of refused text were parked by the server and counted as saved.
	it('ends the document after a refusal, whatever the permission says later', async () => {
		const onUnsaved = vi.fn();
		const onCapabilities = vi.fn();
		const server = serverWith('one');
		const doc = await openDoc(server, { onUnsaved, onCapabilities });
		type(doc, ' two');
		bus.sent.length = 0;
		bus.refuse?.({ reason: 'doc_too_large' });
		expect(onUnsaved).toHaveBeenCalledTimes(1);
		bus.reopen();
		await flushMicrotasks();
		expect(bus.sent).toHaveLength(0);
		expect(onCapabilities).toHaveBeenLastCalledWith({ canWrite: false });
		doc.destroy();
	});

	// The question was asked before the text was sent again, the answer came after.
	it('are not taken for received because of an older answer', async () => {
		vi.useFakeTimers();
		const onUnsaved = vi.fn();
		const server = serverWith('one');
		const doc = await openDoc(server, { onUnsaved });
		typeOffline(doc, ' two');
		const asked = questions();
		bus.reopen();
		server.serve();
		await vi.advanceTimersByTimeAsync(1_000);
		expect(asked).toHaveLength(2);
		asked[0]({ canWrite: true });
		await flushMicrotasks();
		asked[1]({ canWrite: true });
		await flushMicrotasks();
		bus.refuse?.({ reason: 'doc_too_large' });
		expect(onUnsaved).toHaveBeenCalledTimes(1);
		doc.destroy();
		vi.useRealTimers();
	});

	it('opens the current file when another tab ended this document', async () => {
		const onStale = vi.fn();
		const doc = await openDoc(serverWith('replaced'), { onStale });
		bus.revoke('external_write_conflict');
		expect(onStale).toHaveBeenCalledTimes(1);
		doc.destroy();
	});

	it('opens a replaced file again when nothing is at risk', async () => {
		const onExternalWriteConflict = vi.fn();
		const onStale = vi.fn();
		const doc = await openDoc(serverWith('one'), { onExternalWriteConflict, onStale });
		const fresh = serverWith('replaced');
		bus.reopen();
		fresh.serve();
		expect(onStale).toHaveBeenCalledTimes(1);
		expect(onExternalWriteConflict).not.toHaveBeenCalled();
		expect(fresh.text()).toBe('replaced');
		doc.destroy();
	});
});
