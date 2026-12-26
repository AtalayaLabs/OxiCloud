/**
 * Per-file collaborative-doc handle.
 *
 * Owns one `Y.Doc`, wires it to the message-bus WS:
 *
 *   1. `rt.subscribe collab:{fileId}` — clears the server-side
 *      `Permission::Read` gate; without this the server doesn't install
 *      a broadcast forwarder for this socket and no fan-out reaches us.
 *   2. Register a binary-frame handler keyed on `fileId` — every
 *      inbound `[kind][file_id][payload]` frame with our id lands here.
 *   3. Sync-step-1 handshake on connect — send `0x03 SYNC` with the
 *      Doc's current state vector; server replies with `0x03 SYNC`
 *      carrying the missing updates, we `Y.applyUpdate`. `Y.Doc`
 *      converges even if the reply arrives before the outbound update
 *      — CRDT semantics are idempotent. After a reconnect we then send
 *      those of our own edits it lacks, see `#resume`.
 *   4. Local updates — every `Y.Doc.on('update')` fires an `0x01 UPDATE`
 *      out with the incremental bytes. The server broadcasts to other
 *      subscribers AND flushes to the file's blob via the debouncer.
 *   5. Explicit save — `flush()` sends `rt.collab_flush {file_id}` for
 *      the "on tab close / on save" path.
 *
 * Awareness (presence cursors) is out of scope for the simple version —
 * `y-protocols/awareness` slots in as C6.
 *
 * This class is transport + lifecycle only. Editor binding
 * (`y-codemirror.next`) mounts against `yText()` in a Svelte component.
 */

import log from 'loglevel';
import * as Y from 'yjs';
import * as awarenessProtocol from 'y-protocols/awareness';

import { messageBus } from '$lib/message-bus/client.svelte';
import type { UnsubscribeHandle } from '$lib/message-bus/client.svelte';
import { KIND_AWARENESS, KIND_SYNC, KIND_UPDATE, decodeFrame, encodeFrame } from './wireCodec';

/** Caller's effective capabilities on this file, resolved by the
 *  server on the `rt.subscribe collab:<id>` ack. `canWrite` reflects
 *  `Permission::Update` at subscribe time; a mid-session grant
 *  demotion doesn't refresh this until the client reconnects (the
 *  matching server-side eviction is a follow-up slice — see
 *  memory `project_collab_authz_eviction_pending`). */
export interface CollabCapabilities {
	canWrite: boolean;
}

const collabLog = log.getLogger('oxi:collab');

/** The Y.Doc root-type name the server uses for the file's text.
 *  Must match `ROOT_TEXT_NAME` in
 *  `src/application/services/collab_session_service.rs`. */
export const ROOT_TEXT_NAME = 'content';

/** UI-visible lifecycle state of a `CollabDoc`.
 *
 *   * `idle`          — constructed, not connected yet.
 *   * `syncing`       — subscribe in flight OR sync-step-2 pending.
 *   * `synced`        — at least one incoming update was applied
 *                       (or an empty sync-step-2 came back).
 *   * `disconnected`  — was working, lost the connection. Reconnect
 *                       machinery in the bus client tries to recover.
 *   * `denied`        — subscribe was refused by the server. Terminal
 *                       for this file id: no retry will succeed
 *                       spontaneously. Covers "no Read grant" AND
 *                       "unknown file" both — the server collapses the
 *                       two to the same `no_read` wire code for
 *                       anti-enumeration, and so does this state.
 *   * `unavailable`   — bus-level circuit breaker tripped. The server
 *                       is unreachable, an explicit user action
 *                       (refresh) is required to retry.
 */
export type SyncState = 'idle' | 'syncing' | 'synced' | 'disconnected' | 'denied' | 'unavailable';

export interface CollabDocOpts {
	fileId: string;
	/** Called whenever `syncState` changes so the UI can render a
	 *  status pill without wiring a Svelte store from inside a plain
	 *  TS class. */
	onSyncStateChange?: (state: SyncState) => void;
	/** Called when the server ack'd the collab subscribe and returned
	 *  the caller's per-file capabilities. Fires once per subscribe
	 *  cycle (initial + every reconnect replay). Consumers gate the
	 *  editor on `canWrite`: `false` means the caller has Read but
	 *  not Update — CodeMirror MUST mount read-only, and outbound
	 *  UPDATE frames MUST be suppressed (server would reject them
	 *  and, today, drop the WS). */
	onCapabilities?: (caps: CollabCapabilities) => void;
	/** The file was replaced from outside this session, and text typed here
	 *  may not be in it. What the server had received it keeps, see
	 *  `getUnsavedText`. `unsent`: this doc may hold more than that, so its
	 *  text has to be stored before it is given up. */
	onExternalWriteConflict?: (unsent: boolean) => void;
	/** The server will not take text the user typed: write access is gone or
	 *  the document is too large. The local buffer is the only place that text
	 *  exists. */
	onUnsaved?: () => void;
	/** The file was replaced while we were disconnected, and nothing here is
	 *  unsaved: open it again with a new `CollabDoc`. */
	onStale?: () => void;
	/** The file is over the server's size limit for co-editing. */
	onTooLarge?: () => void;
}

/** Pause in typing after which receipt is checked. */
const CONFIRM_MS = 1_000;
/** Pause before asking again when a resync got no usable answer. */
const RETRY_MS = 2_000;

export class CollabDoc {
	readonly fileId: string;
	readonly doc: Y.Doc;
	/** Presence / awareness registry — cursor position, user handle,
	 *  colour. Passed to `yCollab(yText, awareness)` in the editor so
	 *  `y-codemirror.next` renders peer cursors with names. Emits
	 *  binary `0x02 AWARENESS` frames on local changes; applies
	 *  incoming `0x02` frames from the wire. */
	readonly awareness: awarenessProtocol.Awareness;

	#syncState: SyncState = 'idle';
	#onSyncStateChange?: (state: SyncState) => void;
	#onCapabilities?: (caps: CollabCapabilities) => void;
	#onExternalWriteConflict?: (unsent: boolean) => void;
	#onUnsaved?: () => void;
	#onStale?: () => void;
	#onTooLarge?: () => void;
	/** Reconnected, and not sure yet that this is still the server's document.
	 *  Until then its frames are held back and none of ours are sent. */
	#resyncing = false;
	#held: { kind: number; payload: Uint8Array }[] = [];
	#retryTimer: ReturnType<typeof setTimeout> | undefined;
	/** Dispose fn returned by `messageBus.registerWriteDeniedHandler`,
	 *  cleared in `destroy()`. */
	#unregisterWriteDenied: (() => void) | null = null;
	/** Effective write capability. Suppresses outbound UPDATE frames
	 *  when false — the local Y.Doc still mutates freely (the editor
	 *  handles gating), but nothing goes on the wire so the server
	 *  never has to enforce `no_edit` on this session. Server truth
	 *  wins: `false` is set from the subscribe ack, and stays false
	 *  until a reconnect that returns `can_write: true` (or a fresh
	 *  attach). Defaults to `false` — a fail-closed default matches
	 *  the server-side gate. */
	#canWrite = false;
	#unsubscribeTopic: UnsubscribeHandle | null = null;
	#unregisterHandler: (() => void) | null = null;
	#docUpdateHandler: ((update: Uint8Array, origin: unknown) => void) | null = null;
	/** Unsubscribe for the bus reconnect hook; `null` until connect(). */
	#offReconnect: (() => void) | null = null;
	#awarenessUpdateHandler:
		| ((
				changes: { added: number[]; updated: number[]; removed: number[] },
				origin: unknown
		  ) => void)
		| null = null;
	#destroyed = false;
	/** Local edits the server has not provably received yet. */
	#unconfirmed = false;
	/** Such edits when the connection changed. Until `#resume` has sent
	 *  them again, no answer proves anything about them. */
	#lost = false;
	#edits = 0;
	#revoked = false;
	#confirmTimer: ReturnType<typeof setTimeout> | undefined;
	/** Guards `announceDeparture` — `pagehide` and `destroy()` both
	 *  call it and either may fire first. A second announce would
	 *  bump the awareness clock again for a client that is already
	 *  gone. */
	#departureAnnounced = false;

	constructor(opts: CollabDocOpts) {
		this.fileId = opts.fileId;
		this.#onSyncStateChange = opts.onSyncStateChange;
		this.#onCapabilities = opts.onCapabilities;
		this.#onExternalWriteConflict = opts.onExternalWriteConflict;
		this.#onUnsaved = opts.onUnsaved;
		this.#onStale = opts.onStale;
		this.#onTooLarge = opts.onTooLarge;
		this.doc = new Y.Doc();
		this.awareness = new awarenessProtocol.Awareness(this.doc);
	}

	/** Whether the caller has Update on this file, per the last
	 *  server-side ack. Consumers gate outbound edits on this — the
	 *  local doc still mutates freely (rendering-only), but frames
	 *  won't hit the wire. */
	get canWrite(): boolean {
		return this.#canWrite;
	}

	/** Kick off the connection. Safe to call once per instance; a
	 *  second call is a no-op. Errors are logged; the syncState
	 *  transitions reflect what actually happened. */
	async connect(): Promise<void> {
		if (this.#destroyed) throw new Error('CollabDoc destroyed');
		if (this.#unsubscribeTopic) return; // already connected

		this.#setSyncState('syncing');

		// Register the binary handler BEFORE subscribing — sync-step-2
		// races with the subscribe ack, so we must be ready to receive.
		this.#unregisterHandler = messageBus.registerBinaryHandler(this.fileId, (bytes) =>
			this.#onBinary(bytes)
		);

		// Register the write-denied handler so an out-of-band grant
		// change (or a legacy client that ignored the FE gate) triggers
		// the same read-only UX the subscribe-ack path uses. Flipping
		// `#canWrite` here means the local Y.Doc origin gate stops
		// firing UPDATE frames, and the caller's `onCapabilities`
		// callback flips the editor into read-only.
		this.#unregisterWriteDenied = messageBus.registerWriteDeniedHandler(this.fileId, (params) => {
			collabLog.warn('server refused write — dropping to read-only', {
				fileId: this.fileId,
				reason: params.reason
			});
			this.#rescue();
			if (this.#canWrite) {
				this.#canWrite = false;
				this.#onCapabilities?.({ canWrite: false });
			}
		});

		// Subscribe — the message-bus client handles the reconnect
		// replay, so a socket drop + reopen re-does this without our
		// help. `subscribe` clears the AuthZ gate (Read on the file);
		// the handler here is empty because collab publishes on the
		// bus are the BINARY plane, not `rt.event` text notifications.
		this.#unsubscribeTopic = messageBus.subscribe(
			`collab:${this.fileId}`,
			() => {
				// No-op: collab events are binary, not text. This handler
				// only fires for JSON `rt.event` frames on this topic —
				// which the server doesn't publish for collab. Kept as
				// a defensive log so a future producer that DOES send
				// text on this topic is discoverable.
				collabLog.debug('unexpected text event on collab topic', { fileId: this.fileId });
			},
			(revoked) => {
				// Server evicted us. Two sub-cases:
				//   * `subscribe_denied` — synthetic reason the bus
				//     client emits when the INITIAL subscribe was
				//     refused (no Read grant or unknown file — the
				//     server collapses the two for anti-enum). This
				//     is terminal for this fileId; UI should render
				//     a "no access" state, not a "reconnecting" one.
				//   * Anything else — mid-session eviction (grant
				//     revoked, file deleted, admin kicked, session
				//     migrated). UI signals "disconnected" and the
				//     bus's reconnect machinery gives up after the
				//     server refuses subsequent attempts.
				collabLog.warn('collab subscription revoked', {
					fileId: this.fileId,
					reason: revoked.reason
				});
				// `subscribe_denied` is a client-synthetic reason emitted
				// by `MessageBusClient.#failSubscribe` — outside the
				// server-owned `RtRevokedReason` enum, so widen to
				// `string` for the compare. Consumers should always
				// treat unknown reasons defensively anyway.
				const reason: string = revoked.reason;
				this.#setSyncState(reason === 'subscribe_denied' ? 'denied' : 'disconnected');
				// This document is over. Another tab may have the file open
				// anew: syncing here would end its session, and its frames
				// would be merged into the old text here.
				this.#end();

				// Our text can never reach this file now. Fired BEFORE the
				// read-only flip below so the consumer can capture the
				// buffer while it is still exactly what the user typed. A
				// tab that merely slept through the change has nothing
				// unsent and must not leave a copy each time.
				// After a server restart, confirmed edits may be gone as well, and
				// a refused document cannot tell us.
				if (reason === 'doc_too_large' && this.#resyncing && this.#edits > 0) this.#lost = true;
				const unsent = this.#hasUnsent();
				const replaced = reason === 'external_write' || reason === 'external_write_conflict';
				// Another tab's old document can end ours, too: with nothing
				// typed here, the current file is what belongs on screen.
				const reopen =
					this.#resyncing || (this.#edits === 0 && reason === 'external_write_conflict');
				if (replaced && reopen && !unsent) {
					this.#onStale?.();
				} else if (reason === 'external_write_conflict' || (replaced && unsent)) {
					this.#onExternalWriteConflict?.(unsent);
					this.#settled();
				} else {
					this.#rescue();
					if (reason === 'doc_too_large') this.#onTooLarge?.();
				}

				// A revocation always means "you no longer have Update on
				// this file, at minimum" — flip write mode off proactively
				// so the editor drops into read-only on the SAME event
				// loop tick, before the user's next keystroke can leak an
				// UPDATE that the server would have to bounce with
				// rt.write_denied. Covers `grant_revoked`, `resource_deleted`,
				// and any future eviction reason the server might add
				// (fail-closed is the right default). No-op if canWrite
				// was already false (e.g. Viewer subscribe_denied path).
				if (this.#canWrite) {
					this.#canWrite = false;
					this.#onCapabilities?.({ canWrite: false });
				}
			},
			() => {
				// The ack is NOT where write permission comes from any
				// more, and the previous version of this comment was
				// wrong about it: it claimed a reconnect would pick up a
				// changed grant. In shared-worker mode the ack is
				// computed once per topic, cached, and replayed to every
				// later subscriber — so a second tab, or the same tab
				// after a grant changed, was told what the FIRST
				// subscriber was allowed to do, with no way to recover
				// short of killing the worker. Reconnect replays were
				// discarded entirely.
				//
				// `#refreshCapabilities` asks on this caller's own
				// behalf, below. Nothing to do here.
			}
		);

		// Local updates → wire. Filter by origin so the update we
		// apply from a peer (origin === this) doesn't echo back.
		//
		// Also gate on `canWrite`: a Viewer's local Y.Doc still applies
		// (the editor mounts read-only so this is mostly moot, but
		// programmatic mutations elsewhere in the class — e.g. seeding
		// — must not leak upward). Without this gate, sending a Viewer's
		// UPDATE gets the WS closed by the server's `no_edit` handler
		// (a hard close, not a graceful denial — the graceful path is
		// a separate follow-up slice).
		this.#docUpdateHandler = (update, origin) => {
			if (origin === this) return; // remote-applied, don't reflect
			this.#edits++;
			this.#unconfirmed = true;
			if (!this.#canWrite) return; // read-only: swallow local edits
			if (this.#resyncing) return; // `#resume` sends it
			const frame = encodeFrame(KIND_UPDATE, this.fileId, update);
			messageBus.sendBinary(frame);
			this.#confirmSoon();
		};
		this.doc.on('update', this.#docUpdateHandler);

		// Awareness → wire. Same origin-guard as CRDT updates: an
		// incoming peer awareness we've just applied would otherwise
		// echo back to the server. `y-protocols/awareness`'s change
		// signal names the client IDs whose state changed; encoding
		// against just those clients produces the minimal wire diff.
		this.#awarenessUpdateHandler = (changes, origin) => {
			if (origin === this) return;
			const changedIds = [...changes.added, ...changes.updated, ...changes.removed];
			if (changedIds.length === 0) return;
			const update = awarenessProtocol.encodeAwarenessUpdate(this.awareness, changedIds);
			const frame = encodeFrame(KIND_AWARENESS, this.fileId, update);
			messageBus.sendBinary(frame);
		};
		this.awareness.on('update', this.#awarenessUpdateHandler);

		// Sync-step-1: send our state vector, the server replies with
		// everything we're missing — which on a fresh attach is the whole
		// document. `sendBinary` DROPS frames while the socket is still
		// connecting, and on a cold page load it usually is: the subscribe
		// above only kicks the connection off. A dropped handshake is not
		// retried by anyone, so the editor sits there empty with no error
		// anywhere — no HTTP request to fail, and the drop is logged at
		// `debug`. Wait for the socket instead.
		void messageBus.whenConnected().then(() => {
			if (this.#destroyed) return;
			this.#sendSyncStep1();
			// First read of our own permission: it asks for THIS caller, so
			// no cached ack can answer for somebody else. Asked any earlier
			// the question is lost, and the editor stays read-only.
			void this.#refreshCapabilities();
		});
		// And again after every reconnect: the bus replays subscribes on
		// its own, but not binary frames, so without this a socket that
		// dropped mid-session comes back with a doc nobody re-synced.
		this.#offReconnect = messageBus.onReconnect(() => {
			if (this.#destroyed) return;
			this.#lost ||= this.#unconfirmed;
			this.#resync();
		});
	}

	/**
	 * Ask the server whether this caller may write, and publish the answer.
	 *
	 * Fail-closed on every unhappy path — a transport failure returns `null`
	 * and we treat "could not ask" as "may not write". The editor's own gate
	 * requires `canWrite` AND a synced doc, so a false negative costs a
	 * read-only moment and a false positive costs a refused write with
	 * `rt.write_denied`; the asymmetry is the whole reason to fail closed.
	 *
	 * Only announces on a CHANGE: this runs on mount and on every reconnect,
	 * and firing `onCapabilities` with an unchanged value would churn the
	 * editor's compartment reconfiguration for nothing.
	 */
	async #refreshCapabilities(): Promise<void> {
		const round = this.#held;
		const caps = await messageBus.collabCapabilities(this.fileId).catch(() => null);
		if (this.#destroyed || this.#revoked || round !== this.#held) return;
		// An explicit no. `null` only means we could not ask.
		if (caps && !caps.canWrite) this.#rescue();
		if (this.#revoked) return;
		if (this.#resyncing) this.#resume(caps?.canWrite);
		const canWrite = caps?.canWrite === true;
		if (canWrite === this.#canWrite) return;
		this.#canWrite = canWrite;
		this.#onCapabilities?.({ canWrite });
	}

	/** Ask the server for everything this doc is missing. After a reconnect also
	 *  for our own edits: its answer then tells which of them it has. */
	#sendSyncStep1(): void {
		const sv = Y.decodeStateVector(Y.encodeStateVector(this.doc));
		if (this.#resyncing && sv.has(this.doc.clientID)) sv.set(this.doc.clientID, 0);
		messageBus.sendBinary(encodeFrame(KIND_SYNC, this.fileId, Y.encodeStateVector(sv)));
	}

	#resync(): void {
		clearTimeout(this.#retryTimer);
		this.#resyncing = true;
		this.#held = [];
		this.#sendSyncStep1();
		// Re-ask what we may do, too. A reconnect is the one moment we
		// know the server has re-authorized everything — and a grant
		// toggled while the socket was down is precisely the case the
		// old ack-derived path claimed to handle and did not.
		void this.#refreshCapabilities();
	}

	/** The server answers in order, so with the answer about our permission it
	 *  has also answered our sync, or ended this document because the file was
	 *  replaced. A sync answer alone proves nothing: every tab with this file
	 *  gets the answers of the others. */
	#resume(canWrite: boolean | undefined): void {
		const answers = this.#held.filter((f) => f.kind === KIND_SYNC);
		if (canWrite === undefined || answers.length === 0) {
			this.#retryTimer = setTimeout(() => {
				if (!this.#destroyed && !this.#revoked && messageBus.state === 'connected') this.#resync();
			}, RETRY_MS);
			return;
		}
		const me = this.doc.clientID;
		const received = answers.map(
			(f) => Y.decodeStateVector(Y.encodeStateVectorFromUpdate(f.payload)).get(me) ?? 0
		);
		this.#resyncing = false;
		for (const { payload } of this.#held) Y.applyUpdate(this.doc, payload, this);
		this.#held = [];
		this.#setSyncState('synced');

		if (this.#edits === 0 || !(canWrite || this.#hasUnsent())) return;
		// What was typed while the socket was down never arrived, and a server
		// that crashed may have lost more. Only the difference: the server
		// counts every byte against the size limit.
		const has = Y.decodeStateVector(Y.encodeStateVector(this.doc));
		has.set(me, Math.max(...received));
		const missing = Y.encodeStateAsUpdate(this.doc, Y.encodeStateVector(has));
		messageBus.sendBinary(encodeFrame(KIND_UPDATE, this.fileId, missing));
		this.#lost = false;
		if (!this.#unconfirmed) return;
		// An answer already on its way is older than this frame.
		this.#edits++;
		this.#confirmSoon();
	}

	/** Take nothing from the wire any more, and ask for nothing. */
	#end(): void {
		this.#revoked = true;
		this.#offReconnect?.();
		this.#offReconnect = null;
		this.#unregisterHandler?.();
		this.#unregisterHandler = null;
	}

	/** Stop writing to, and syncing with, a document that is no longer ours. */
	#leave(): void {
		this.#end();
		if (this.#syncState !== 'denied') this.#setSyncState('disconnected');
		if (this.#canWrite) {
			this.#canWrite = false;
			this.#onCapabilities?.({ canWrite: false });
		}
	}

	#hasUnsent(): boolean {
		return this.#unconfirmed || this.#lost;
	}

	#settled(): void {
		this.#unconfirmed = false;
		this.#lost = false;
	}

	/** Hand the text to the consumer, once, if there is something to lose.
	 *  This doc is over then: edits building on text the server refused would
	 *  be parked there, unseen. */
	#rescue(): void {
		if (!this.#hasUnsent()) return;
		this.#settled();
		this.#onUnsaved?.();
		this.#leave();
	}

	#confirmSoon(): void {
		clearTimeout(this.#confirmTimer);
		this.#confirmTimer = setTimeout(() => void this.#confirmReceived(), CONFIRM_MS);
	}

	/** The server handles a socket's frames in order, so an answer to a
	 *  request sent after the edits proves that it has them. */
	async #confirmReceived(): Promise<void> {
		const edits = this.#edits;
		const answer = await messageBus.collabCapabilities(this.fileId).catch(() => null);
		// Handled is not accepted: a refusal is reported on its own.
		if (answer?.canWrite && edits === this.#edits && !this.#lost) this.#unconfirmed = false;
	}

	/** Tell peers this client is leaving, by removing its own entry
	 *  from the awareness registry.
	 *
	 *  Must run while `#awarenessUpdateHandler` is still attached AND
	 *  the topic subscription is still live — the removal reaches
	 *  peers only as an ordinary awareness update over that socket.
	 *  Hence it is the FIRST thing `destroy()` does, not part of the
	 *  teardown that follows.
	 *
	 *  Without it every page load leaks a phantom peer: the reloaded
	 *  tab comes back with a brand-new `clientID` while the old one
	 *  sits in every other client's registry unclaimed, so the "who's
	 *  here" badge counts one more person per refresh. y-protocols
	 *  does prune states that go 30 s without a heartbeat, so the
	 *  ghosts are self-limiting — but a user refreshing a few times
	 *  in a row watches the count climb, which is exactly when they
	 *  are looking at it.
	 *
	 *  Idempotent: `destroy()` and the `pagehide` hook both call it
	 *  and either may win. */
	announceDeparture(): void {
		if (this.#departureAnnounced) return;
		this.#departureAnnounced = true;
		try {
			// Encodes as this client's id with a bumped clock and a
			// `null` state — the canonical "I'm gone" awareness
			// update. `removed` flows through the update handler like
			// any other change, so no special send path is needed.
			awarenessProtocol.removeAwarenessStates(
				this.awareness,
				[this.awareness.clientID],
				'departure'
			);
		} catch (err) {
			// Best-effort: the socket may already be closing. A missed
			// announce degrades to the 30 s timeout, not to breakage.
			collabLog.debug('departure announce failed', { fileId: this.fileId, error: err });
		}
	}

	/** Dispose. Idempotent; safe from Svelte $effect cleanup. */
	destroy(): void {
		if (this.#destroyed) return;
		this.#destroyed = true;
		clearTimeout(this.#confirmTimer);
		clearTimeout(this.#retryTimer);
		// FIRST — see `announceDeparture`. Everything below detaches
		// the very machinery the announcement travels through.
		this.announceDeparture();
		if (this.#docUpdateHandler) {
			this.doc.off('update', this.#docUpdateHandler);
			this.#docUpdateHandler = null;
		}
		if (this.#offReconnect) {
			this.#offReconnect();
			this.#offReconnect = null;
		}
		if (this.#awarenessUpdateHandler) {
			this.awareness.off('update', this.#awarenessUpdateHandler);
			this.#awarenessUpdateHandler = null;
		}
		if (this.#unregisterHandler) {
			this.#unregisterHandler();
			this.#unregisterHandler = null;
		}
		if (this.#unregisterWriteDenied) {
			this.#unregisterWriteDenied();
			this.#unregisterWriteDenied = null;
		}
		if (this.#unsubscribeTopic) {
			this.#unsubscribeTopic();
			this.#unsubscribeTopic = null;
		}
		// The "remove this client" tick already went out via
		// `announceDeparture` above, while the send path was still
		// wired. This call only stops the local heartbeat interval and
		// drops listeners — its own `setLocalState(null)` reaches
		// nobody, since the update handler is detached by now. Still
		// do it BEFORE the Y.Doc: Awareness is bound to the doc's
		// clientID and needs the doc alive.
		this.awareness.destroy();
		this.doc.destroy();
	}

	/** The `Y.Text` fragment the CodeMirror binding attaches to. */
	yText(): Y.Text {
		return this.doc.getText(ROOT_TEXT_NAME);
	}

	/** Explicit flush — asks the server to materialise the CRDT to
	 *  the file's blob NOW instead of waiting for the debouncer.
	 *
	 *  Called from three places in `CollabEditor`:
	 *    * `visibilitychange → hidden` — user switched tabs / minimised
	 *      / locked screen. Idempotent + cheap when the doc is
	 *      already clean.
	 *    * `pagehide` — a more reliable "we're going away" hook than
	 *      `beforeunload`, especially for tab close on Safari.
	 *    * `$effect` cleanup on component unmount — route change,
	 *      logout, or the collab feature toggling off.
	 *
	 *  Best-effort by design: `MessageBusClient.collabFlush` returns
	 *  `null` on transport failure and this method never throws. When
	 *  the socket is already closed or the caller lost Update, the
	 *  ambient debouncer + `debounce_max` (default 60 s) still bounds
	 *  worst-case staleness — this method just tightens the common
	 *  case to sub-second latency. */
	async flush(): Promise<void> {
		if (this.#destroyed || !this.#unsubscribeTopic) return;
		// Only bother flushing when we have write capability. A Viewer
		// has nothing to flush; a session that lost `#canWrite` via a
		// grant drop or a doc-too-large denial has already been read-
		// onlied on the client, and the server would refuse the flush
		// with `no_edit` anyway.
		if (!this.#canWrite) return;
		await messageBus.collabFlush(this.fileId);
	}

	/** Reactive-friendly getter for the current sync state. */
	syncState(): SyncState {
		return this.#syncState;
	}

	#setSyncState(next: SyncState): void {
		if (next === this.#syncState) return;
		this.#syncState = next;
		this.#onSyncStateChange?.(next);
	}

	#onBinary(bytes: Uint8Array): void {
		const frame = decodeFrame(bytes);
		if (!frame) {
			collabLog.warn('unparseable binary frame', { len: bytes.length });
			return;
		}
		if (frame.fileId !== this.fileId) return; // not for us (belt-and-braces)
		switch (frame.kind) {
			case KIND_UPDATE:
			case KIND_SYNC: {
				// Both kinds carry Yjs update bytes on the s→c
				// direction; apply idempotently. Origin `this` marks
				// the update as "remote-applied" so `#docUpdateHandler`
				// doesn't reflect it back to the wire.
				try {
					if (this.#resyncing) {
						this.#held.push({ kind: frame.kind, payload: frame.payload });
						break;
					}
					Y.applyUpdate(this.doc, frame.payload, this);
					this.#setSyncState('synced');
				} catch (err) {
					collabLog.warn('applyUpdate failed', { fileId: this.fileId, error: err });
				}
				break;
			}
			case KIND_AWARENESS: {
				// Peer presence — apply into our local awareness
				// registry. Same origin-guard as CRDT updates so the
				// applied change doesn't echo back to the server.
				try {
					awarenessProtocol.applyAwarenessUpdate(this.awareness, frame.payload, this);
				} catch (err) {
					collabLog.warn('applyAwarenessUpdate failed', {
						fileId: this.fileId,
						error: err
					});
				}
				break;
			}
		}
	}
}
