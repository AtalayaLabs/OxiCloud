import { describe, expect, it, vi, beforeEach } from 'vitest';
import { allowConsole } from '$lib/testing/allowConsole';

// Revocation is one of the behaviours under test here, and the store warns
// when a subscription is revoked — see the console gate in `vitest-setup.ts`.
allowConsole('warn', 'collab subscription revocation, which warns by design');

const { bus } = vi.hoisted(() => {
	let release: (() => void) | null = null;
	let reconnect: (() => void) | null = null;
	return {
		bus: {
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
			registerBinaryHandler: vi.fn(() => () => {}),
			registerWriteDeniedHandler: vi.fn(() => () => {}),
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

import { CollabDoc } from './collabDoc';
import { KIND_AWARENESS, KIND_SYNC, decodeFrame } from './wireCodec';

beforeEach(() => {
	bus.sent.length = 0;
	bus.revokes.length = 0;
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
		const doc = new CollabDoc({ fileId: FILE, onExternalWriteConflict: conflict });
		bus.collabCapabilities.mockResolvedValue({ canWrite: true });
		void doc.connect();
		await bus.open();
		await flushMicrotasks();
		return { doc, conflict, revoke: bus.revoke, type: (t: string) => doc.yText().insert(0, t) };
	}
	const settle = () => new Promise((r) => setTimeout(r, SETTLE));

	it('is none when nothing was typed, or the server answered since', async () => {
		const { doc, conflict, revoke, type } = await connected();
		type('received');
		await settle();
		bus.reopen();
		revoke('external_write_conflict');
		expect(conflict).toHaveBeenCalledExactlyOnceWith(false);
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
		const { doc, conflict, revoke, type } = await connected();
		const denied = (
			bus.registerWriteDeniedHandler.mock.calls.at(-1) as unknown as [
				string,
				(p: { file_id: string; reason: string }) => void
			]
		)[1];
		type('refused');
		denied({ file_id: FILE, reason: 'no_edit' });
		await settle();
		revoke('external_write');
		expect(conflict).toHaveBeenCalledExactlyOnceWith(true);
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
