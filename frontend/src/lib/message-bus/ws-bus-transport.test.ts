// `WsBusTransport` coverage — reconnect state machine + the port-
// mediated ticket flow (Gate 2c). The worker never makes HTTP; the
// tab provides tickets via `provideTicket(subprotocol, nonce)` and
// the transport asks for fresh ones via `onNeedTicket(cb)`.

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { allowConsole } from '$lib/testing/allowConsole';

// The reconnect state machine and the breaker are the subject here, and both
// warn as they work: need-ticket timeouts, scheduled reconnects with their
// backoff, breaker trips. See the console gate in `vitest-setup.ts`.
allowConsole('warn', 'need-ticket timeouts, reconnect scheduling and breaker trips');

import { MessageChannel as NodeMessageChannel } from 'node:worker_threads';
import { WsBusTransport } from './ws-bus-transport';
import { WorkerCore } from './worker-core';
import type { PortWorkerToTabMessage } from './port-protocol';
import type { ConnectionState } from './client-interface';

// ============================================================
// Fakes
// ============================================================

type MessageHandler = (ev: MessageEvent) => void;
type OpenHandler = () => void;
type CloseHandler = (ev: CloseEvent) => void;
type ErrorHandler = (ev: Event) => void;

class FakeSocket {
	static readonly instances: FakeSocket[] = [];
	readyState = 0; // CONNECTING
	binaryType = '';
	onopen: OpenHandler | null = null;
	onmessage: MessageHandler | null = null;
	onerror: ErrorHandler | null = null;
	onclose: CloseHandler | null = null;
	readonly sent: Array<string | ArrayBuffer> = [];
	readonly url: string;
	readonly protocols: string | string[] | undefined;
	closed = false;

	constructor(url: string, protocols?: string | string[]) {
		this.url = url;
		this.protocols = protocols;
		FakeSocket.instances.push(this);
	}
	send(data: string | ArrayBuffer): void {
		this.sent.push(data);
	}
	close(): void {
		this.closed = true;
		this.readyState = 3;
		queueMicrotask(() => this.onclose?.({ code: 1000, reason: 'closed' } as CloseEvent));
	}

	fireOpen(): void {
		this.readyState = 1;
		this.onopen?.();
	}
	fireMessage(data: string | ArrayBuffer): void {
		this.onmessage?.({ data } as MessageEvent);
	}
	fireClose(code = 1006, reason = 'abnormal'): void {
		this.readyState = 3;
		this.onclose?.({ code, reason } as CloseEvent);
	}
}

function makeTransport(): {
	t: WsBusTransport;
	needs: number[];
	states: ConnectionState[];
} {
	const t = new WsBusTransport({
		wsUrl: 'ws://test/rt',
		WebSocketCtor: FakeSocket as unknown as typeof WebSocket
	});
	const needs: number[] = [];
	t.onNeedTicket((nonce) => needs.push(nonce));
	const states: ConnectionState[] = [];
	t.onStateChange((s) => states.push(s));
	return { t, needs, states };
}

const flush = () => new Promise((r) => setTimeout(r, 0));

async function flushN(n = 5) {
	for (let i = 0; i < n; i++) await flush();
}

beforeEach(() => {
	FakeSocket.instances.length = 0;
	vi.useFakeTimers({ shouldAdvanceTime: true });
});

afterEach(() => {
	vi.useRealTimers();
});

// ============================================================
// Tests
// ============================================================

describe('WsBusTransport — initial state', () => {
	it('starts idle', () => {
		const { t, states } = makeTransport();
		expect(t.state).toBe('idle');
		// onStateChange fires immediately with current state (idle).
		expect(states).toEqual(['idle']);
	});

	it('makes no HTTP calls — the worker is HTTP-free', () => {
		// Negative control for Gate 2c: there is no `fetchFn` option on
		// the transport anymore. If this file ever adds one back, the
		// pin here needs an opposite assertion.
		const t = new WsBusTransport({
			wsUrl: 'ws://test/rt',
			WebSocketCtor: FakeSocket as unknown as typeof WebSocket
		});
		expect(t.state).toBe('idle');
	});
});

describe('WsBusTransport — port-mediated ticket flow', () => {
	it('subscribe asks for a ticket via onNeedTicket + opens WS on provideTicket', async () => {
		const { t, needs } = makeTransport();
		const sub = t.subscribe('folder:X');
		await flushN();

		// Need-ticket fired with a nonce.
		expect(needs).toHaveLength(1);
		expect(needs[0]).toBeGreaterThan(0);
		// WS not yet constructed — no ticket provided yet.
		expect(FakeSocket.instances).toHaveLength(0);

		// Tab provides the ticket (echoing the nonce).
		t.provideTicket('oxi.ticket.uuid-1', needs[0]!);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(1);
		const ws = FakeSocket.instances[0]!;
		expect(ws.protocols).toEqual(['oxi.ticket.uuid-1']);

		// Open socket + ack subscribe.
		ws.fireOpen();
		await flushN();
		const sentFrame = JSON.parse(ws.sent[0] as string) as {
			id: number;
			method: string;
			params: { topic: string };
		};
		ws.fireMessage(
			JSON.stringify({
				jsonrpc: '2.0',
				id: sentFrame.id,
				result: { subscribed: 'folder:X' }
			})
		);
		const ack = await sub;
		expect(ack).toEqual({ subscribed: 'folder:X' });
	});

	it('ignores a provideTicket with a stale nonce', async () => {
		// Pin: late reply from a port after another port already served
		// this reconnect round must not open a second WS.
		const { t, needs } = makeTransport();
		void t.subscribe('t').catch(() => {});
		await flushN();
		const liveNonce = needs[0]!;
		t.provideTicket('oxi.ticket.live', liveNonce);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(1);
		// A delayed reply with the SAME nonce — should be a no-op (we're
		// already connecting with a WS for this round).
		t.provideTicket('oxi.ticket.late', liveNonce);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(1);
		// A reply with a BOGUS (older) nonce — must be ignored.
		t.provideTicket('oxi.ticket.ancient', liveNonce - 1);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(1);
	});

	it('accepts a nonce === 0 provideTicket from the eager hello-time primer', async () => {
		// Pin the hello-time primer path: the bridge provides a ticket
		// unsolicited (no `need-ticket` has fired yet). nonce === 0 is
		// the convention; the transport honours it when idle.
		const { t } = makeTransport();
		// Trigger connecting state first — the primer only lands if the
		// transport is in a connect window. Without an active subscribe,
		// a primer provideTicket is dropped (nothing wants a WS yet).
		void t.subscribe('t').catch(() => {});
		await flushN();
		// Clear the FakeSocket slate; the subscribe triggered a
		// need-ticket but no provideTicket yet.
		expect(FakeSocket.instances).toHaveLength(0);
		t.provideTicket('oxi.ticket.primer', 0);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(1);
	});

	it('re-asks for a ticket on WS drop + reconnect', async () => {
		const { t, needs } = makeTransport();
		void t.subscribe('folder:A').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();

		// Drop the socket. Backoff schedules a reconnect; need-ticket
		// fires with a NEW nonce.
		ws.fireClose(1006, 'abnormal');
		vi.advanceTimersByTime(1_000);
		await flushN();
		expect(needs.length).toBeGreaterThanOrEqual(2);
		expect(needs[1]).toBeGreaterThan(needs[0]!);
		expect(FakeSocket.instances).toHaveLength(1); // no new WS yet

		t.provideTicket('sp-2', needs[1]!);
		await flushN();
		expect(FakeSocket.instances).toHaveLength(2);
		expect(FakeSocket.instances[1]!.protocols).toEqual(['sp-2']);
	});

	it('trips the circuit breaker after N need-ticket timeouts', async () => {
		// If no tab ever answers need-ticket (the port set empties, or
		// every tab's apiFetch keeps failing), the transport eventually
		// flips to `unavailable` so the UI stops promising reconnection.
		const { t, needs } = makeTransport();
		void t.subscribe('t').catch(() => {});
		await flushN();
		expect(needs).toHaveLength(1);

		// Advance past 10 full cycles of (need-ticket-timeout +
		// backoff). The transport bumps consecutiveFailures each time.
		for (let i = 0; i < 11; i++) {
			vi.advanceTimersByTime(60_000);
			await flushN();
		}
		expect(t.state).toBe('unavailable');
	});
});

describe('WsBusTransport — subscribe + event dispatch', () => {
	it('fans event frames to onEvent listeners with topic extracted from params', async () => {
		const { t, needs } = makeTransport();
		const events: Array<[string, unknown]> = [];
		t.onEvent((topic, params) => events.push([topic, params]));
		void t.subscribe('folder:X').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();
		ws.fireMessage(
			JSON.stringify({
				jsonrpc: '2.0',
				method: 'rt.event',
				params: { topic: 'folder:X', payload: { x: 1 } }
			})
		);
		await flushN();
		expect(events).toHaveLength(1);
		expect(events[0][0]).toBe('folder:X');
	});

	it('revoked drops topic from active replay set', async () => {
		const { t, needs } = makeTransport();
		const revoked: string[] = [];
		t.onRevoked((topic) => revoked.push(topic));
		void t.subscribe('folder:A').catch(() => {});
		void t.subscribe('folder:B').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();
		ws.fireMessage(
			JSON.stringify({
				jsonrpc: '2.0',
				method: 'rt.revoked',
				params: { topic: 'folder:A', reason: 'topic_forbidden' }
			})
		);
		await flushN();
		expect(revoked).toEqual(['folder:A']);

		ws.fireClose(1006);
		vi.advanceTimersByTime(1_000);
		await flushN();
		expect(needs.length).toBeGreaterThan(1);
		t.provideTicket('sp-2', needs[needs.length - 1]!);
		await flushN();
		const ws2 = FakeSocket.instances.at(-1)!;
		expect(ws2).not.toBe(ws);
		ws2.fireOpen();
		await flushN();

		const subscribeTopics = ws2.sent
			.filter((s): s is string => typeof s === 'string')
			.map((s) => JSON.parse(s) as { method: string; params?: { topic?: string } })
			.filter((f) => f.method === 'rt.subscribe')
			.map((f) => f.params?.topic);
		expect(subscribeTopics).toContain('folder:B');
		expect(subscribeTopics).not.toContain('folder:A');
	});
});

describe('WsBusTransport — replay acks are delivered, not dropped', () => {
	// THE bug: after a reconnect the transport replays `#activeTopics` and the
	// server re-acks each one with freshly computed contents. Nobody is
	// awaiting those — the original `subscribe()` promise resolved long ago —
	// so the success branch found no waiter, logged `subscribe replay acked`
	// and discarded the frame.
	//
	// Anything a consumer had derived from the FIRST ack was therefore frozen
	// for the life of the worker. For a collab topic that is
	// `capabilities.can_write`: a grant toggled while the socket was down
	// never reached the editor, which read-only'd a file its owner could
	// write and only a worker restart cleared.
	it('hands a reconnect replay ack to onSubscribeRefresh', async () => {
		const { t, needs } = makeTransport();
		const refreshed: Array<[string, unknown]> = [];
		t.onSubscribeRefresh((topic, ack) => refreshed.push([topic, ack]));

		// First connection: a real subscribe with a real waiter.
		void t.subscribe('collab:f1').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();
		const firstId = ws.sent
			.filter((s): s is string => typeof s === 'string')
			.map((s) => JSON.parse(s) as { id: number; method: string })
			.find((f) => f.method === 'rt.subscribe')!.id;
		ws.fireMessage(
			JSON.stringify({
				jsonrpc: '2.0',
				id: firstId,
				result: { subscribed: 'collab:f1', capabilities: { can_write: false } }
			})
		);
		await flushN();
		// That one answered a caller, so it is NOT a refresh.
		expect(refreshed).toHaveLength(0);

		// Drop the socket; the transport reconnects and replays the topic.
		ws.fireClose(1006);
		vi.advanceTimersByTime(1_000);
		await flushN();
		t.provideTicket('sp-2', needs[needs.length - 1]!);
		await flushN();
		const ws2 = FakeSocket.instances.at(-1)!;
		ws2.fireOpen();
		await flushN();
		const replayId = ws2.sent
			.filter((s): s is string => typeof s === 'string')
			.map((s) => JSON.parse(s) as { id: number; method: string; params?: { topic?: string } })
			.find((f) => f.method === 'rt.subscribe' && f.params?.topic === 'collab:f1')!.id;

		// The server's answer to the replay — note the CHANGED capability,
		// which is the whole point: someone was granted Update meanwhile.
		ws2.fireMessage(
			JSON.stringify({
				jsonrpc: '2.0',
				id: replayId,
				result: { subscribed: 'collab:f1', capabilities: { can_write: true } }
			})
		);
		await flushN();

		expect(refreshed).toHaveLength(1);
		expect(refreshed[0][0]).toBe('collab:f1');
		expect(refreshed[0][1]).toEqual({
			subscribed: 'collab:f1',
			capabilities: { can_write: true }
		});
	});
});

describe('WsBusTransport — binary dispatch', () => {
	it('extracts fileId from bytes [1..17] and fans to onBinary listeners', async () => {
		const { t, needs } = makeTransport();
		const received: Array<[string, number]> = [];
		t.onBinary((fileId, bytes) => received.push([fileId, bytes.byteLength]));
		void t.subscribe('collab:X').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();

		const buf = new ArrayBuffer(21);
		const u8 = new Uint8Array(buf);
		u8[0] = 0x01;
		const uuidBytes = [
			0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff
		];
		for (let i = 0; i < 16; i++) u8[1 + i] = uuidBytes[i]!;

		ws.fireMessage(buf);
		await flushN();
		expect(received).toHaveLength(1);
		expect(received[0]![0]).toBe('00112233-4455-6677-8899-aabbccddeeff');
	});
});

describe('WsBusTransport — sendBinary gating', () => {
	it('returns false when the WS is not open', () => {
		const { t } = makeTransport();
		expect(t.sendBinary(new ArrayBuffer(4))).toBe(false);
	});

	it('returns true on an open WS', async () => {
		const { t, needs } = makeTransport();
		void t.subscribe('t').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws = FakeSocket.instances[0]!;
		ws.fireOpen();
		await flushN();
		expect(t.sendBinary(new ArrayBuffer(4))).toBe(true);
	});
});

describe('WsBusTransport — sessionRefreshed recovery', () => {
	// Regression pin for the "ticket fetch failed (fast-path)" scenario
	// Ed hit in production: once the breaker trips, the worker stops
	// asking for tickets, so the bus stays `unavailable` until a page
	// reload reinits the worker. A successful 401→refresh→retry in any
	// tab fires `onSessionRefreshed`, which the bridge forwards here as
	// `sessionRefreshed()` — the breaker must drop to zero and, if it
	// had tripped, the transport must try to reconnect immediately so
	// topics come back without a reload. The matching layer tests live
	// at `transport.test.ts` (fires on 401 recovery) and
	// `port-protocol.test.ts` (envelope roundtrips).

	it('no-op when the breaker is healthy', async () => {
		// Healthy sessions fire `onSessionRefreshed` on every proactive
		// refresh too; we must not churn state or schedule a connect.
		const { t, states } = makeTransport();
		const stateCountBefore = states.length;
		t.sessionRefreshed();
		await flushN();
		expect(t.state).toBe('idle');
		expect(states.length).toBe(stateCountBefore);
		expect(FakeSocket.instances).toHaveLength(0);
	});

	it('reconnects from `unavailable` when there are active topics', async () => {
		const { t, needs, states } = makeTransport();
		void t.subscribe('folder:X').catch(() => {});
		await flushN();

		// Trip the breaker — 11 cycles of nobody answering need-ticket.
		for (let i = 0; i < 11; i++) {
			vi.advanceTimersByTime(60_000);
			await flushN();
		}
		expect(t.state).toBe('unavailable');
		expect(FakeSocket.instances).toHaveLength(0);
		const needCountBeforeRefresh = needs.length;

		t.sessionRefreshed();
		await flushN();

		// Immediate transition out of `unavailable`, then a connect
		// attempt fires because `activeTopics` still holds `folder:X`.
		expect(states).toContain('disconnected');
		expect(t.state).not.toBe('unavailable');
		// The reconnect schedule asks for a fresh ticket immediately
		// (delay 0), so needs grows without having to wait on timers.
		await flushN();
		expect(needs.length).toBeGreaterThan(needCountBeforeRefresh);
	});

	it('short-circuits a stale backoff so the next reconnect fires immediately', async () => {
		// Regression pin for Ed's observation on 2026-11-02: resetting
		// `#consecutiveFailures` alone was not enough — the exponential
		// `#backoffMs` had already doubled toward the 30 s cap during
		// the outage, so after sessionRefreshed() the UI stayed on
		// "disconnected" for up to 30 s waiting out the stale timer.
		// The fix resets backoff to RECONNECT_MIN_MS AND reschedules an
		// in-flight reconnect at delay 0. Pin: after a dropped WS +
		// scheduled reconnect with a grown backoff, sessionRefreshed()
		// must issue a fresh need-ticket within the test's microtask
		// window — not after advanceTimersByTime of hundreds of ms.
		const { t, needs } = makeTransport();
		void t.subscribe('folder:X').catch(() => {});
		await flushN();
		t.provideTicket('sp-1', needs[0]!);
		await flushN();
		const ws1 = FakeSocket.instances[0]!;
		ws1.fireOpen();
		await flushN();

		// Drop + let backoff grow across a few cycles.
		for (let i = 0; i < 4; i++) {
			FakeSocket.instances.at(-1)!.fireClose(1006, 'abnormal');
			// Enough to pass one jittered backoff tick without opening.
			vi.advanceTimersByTime(60_000);
			await flushN();
			const n = needs.at(-1)!;
			t.provideTicket(`sp-cycle-${i}`, n);
			await flushN();
		}
		// Now in a connecting/connected cycle but with a large #backoffMs.
		// Drop once more so a reconnect is SCHEDULED (not yet fired).
		FakeSocket.instances.at(-1)!.fireClose(1006, 'abnormal');
		await flushN();
		const needCountBeforeRefresh = needs.length;

		t.sessionRefreshed();
		await flushN();

		// The in-flight schedule should have been collapsed to 0 —
		// a need-ticket fires on the next microtask, not after the
		// stale (seconds-long) backoff.
		expect(needs.length).toBeGreaterThan(needCountBeforeRefresh);
	});

	it('does NOT reconnect from `unavailable` when no topics are active', async () => {
		// If every tab has unsubscribed, there's nothing to replay —
		// the breaker reset is still correct, but opening a WS would
		// be pointless churn.
		const { t, needs } = makeTransport();
		const sub = t.subscribe('folder:X');
		await flushN();
		// Discard the pending subscribe so unsubscribe can run without
		// a dangling promise warning.
		sub.catch(() => {});

		for (let i = 0; i < 11; i++) {
			vi.advanceTimersByTime(60_000);
			await flushN();
		}
		expect(t.state).toBe('unavailable');

		t.unsubscribe('folder:X');
		await flushN();
		const needCountBeforeRefresh = needs.length;

		t.sessionRefreshed();
		await flushN();

		// Breaker is reset and state leaves `unavailable`, but no new
		// ticket request is issued — there's nothing to connect for.
		expect(t.state).not.toBe('unavailable');
		expect(needs.length).toBe(needCountBeforeRefresh);
		expect(FakeSocket.instances).toHaveLength(0);
	});
});

// An editor that mounts twice did this. The server was left without the
// subscription: no edits from others, and the idle sweep ended the session.
it('subscribes again after an unsubscribe that overtook the first answer', async () => {
	const { t, needs } = makeTransport();
	void t.subscribe('folder:A').catch(() => {});
	await flushN();
	t.provideTicket('sp-1', needs[0]!);
	await flushN();
	const ws = FakeSocket.instances[0]!;
	ws.fireOpen();
	await flushN();

	void t.subscribe('collab:f1').catch(() => {});
	void t.unsubscribe('collab:f1');
	void t.subscribe('collab:f1').catch(() => {});
	await flushN();
	const sent = ws.sent
		.map((s) => JSON.parse(s as string) as { method: string; params: { topic: string } })
		.filter((f) => f.params.topic === 'collab:f1')
		.map((f) => f.method);
	expect(sent).toEqual(['rt.subscribe', 'rt.unsubscribe', 'rt.subscribe']);
});

// Access withdrawn while the socket was down: the refusal was only logged, so
// the editor went on as if nothing had happened.
it('reports a refused replay as revoked', async () => {
	const { t, needs } = makeTransport();
	const revoked: unknown[] = [];
	t.onRevoked((_topic, params) => revoked.push(params));
	void t.subscribe('collab:f1').catch(() => {});

	/** Open the next socket and answer its subscribe. */
	async function connect(answer: object) {
		await flushN();
		t.provideTicket('sp', needs.at(-1)!);
		await flushN();
		const ws = FakeSocket.instances.at(-1)!;
		ws.fireOpen();
		await flushN();
		const { id } = JSON.parse(ws.sent[0] as string) as { id: number };
		ws.fireMessage(JSON.stringify({ jsonrpc: '2.0', id, ...answer }));
		await flushN();
		return ws;
	}

	const first = await connect({ result: { subscribed: 'collab:f1' } });
	first.fireClose(1006);
	vi.advanceTimersByTime(1_000);
	const second = await connect({ error: { code: -32001, message: 'no_read' } });
	expect(revoked).toEqual([{ topic: 'collab:f1', reason: 'subscribe_denied' }]);

	// And it is not asked for again: another topic goes out alone.
	void t.subscribe('folder:A').catch(() => {});
	second.fireClose(1006);
	vi.advanceTimersByTime(1_000);
	const third = await connect({ result: { subscribed: 'folder:A' } });
	expect(third.sent).toHaveLength(1);
	expect(third.sent[0]).toContain('folder:A');
});

// With the real worker on top: it forgot the topic when the first connection
// failed, so the tab looked connected and never got another event or notice.
describe('WsBusTransport + WorkerCore — first connection fails', () => {
	const closers: Array<() => void> = [];
	afterEach(() => closers.splice(0).forEach((close) => close()));

	function setup() {
		const { t, needs } = makeTransport();
		const core = new WorkerCore(t, 'test');
		return {
			t,
			tab() {
				const ch = new NodeMessageChannel();
				const got: PortWorkerToTabMessage[] = [];
				ch.port1.on('message', (m) => got.push(m as PortWorkerToTabMessage));
				closers.push(() => ch.port1.close());
				const port = ch.port2 as unknown as MessagePort;
				core.registerPort(port);
				return {
					kinds: () => got.map((m) => m.kind),
					nack: () => got.find((m) => m.kind === 'nack')?.error.message,
					subscribe: () =>
						void core.handlePortMessage(port, { kind: 'subscribe', reqId: 1, topic: 'folder:A' }),
					unsubscribe: () =>
						void core.handlePortMessage(port, { kind: 'unsubscribe', topic: 'folder:A' })
				};
			},
			async socket() {
				await flushN();
				t.provideTicket('sp', needs.at(-1)!);
				await flushN();
				return FakeSocket.instances.at(-1)!;
			},
			async drop(ws: FakeSocket) {
				const asked = needs.length;
				ws.fireClose(1006);
				await flushN();
				// No further: the worker drops tabs that stay silent for minutes.
				while (needs.length === asked) vi.advanceTimersByTime(100);
			},
			async answer(ws: FakeSocket, body: object) {
				ws.fireOpen();
				await flushN();
				const { id } = JSON.parse(ws.sent[0] as string) as { id: number };
				ws.fireMessage(JSON.stringify({ jsonrpc: '2.0', id, ...body }));
				await flushN();
			},
			async notify(ws: FakeSocket) {
				for (const [method, params] of [
					['rt.event', { topic: 'folder:A', event: 'x' }],
					['rt.revoked', { topic: 'folder:A', reason: 'grant_revoked' }]
				])
					ws.fireMessage(JSON.stringify({ jsonrpc: '2.0', method, params }));
				await flushN();
			}
		};
	}
	const ACK = { result: { subscribed: 'folder:A' } };

	it.each([
		['before it opened', false, 1],
		['before the answer', true, 1],
		['several times in a row', false, 4]
	])('events and notices reach every tab when it drops %s', async (_, opened, times) => {
		const bus = setup();
		const first = bus.tab();
		const second = bus.tab();
		first.subscribe();
		for (let i = 0; i < times; i++) {
			const ws = await bus.socket();
			if (opened) ws.fireOpen();
			await bus.drop(ws);
		}
		expect(first.nack()).toBe('ws_closed');
		second.subscribe();
		await flushN();
		// Joined during the outage: told to wait, like the first one.
		expect(second.nack()).toBe('ws_closed');

		const ws = await bus.socket();
		await bus.answer(ws, ACK);
		await bus.notify(ws);
		for (const tab of [first, second])
			expect(tab.kinds()).toEqual(
				expect.arrayContaining(['subscribe-refresh', 'event', 'revoked'])
			);
	});

	it('both tabs hear a refusal', async () => {
		const bus = setup();
		const tabs = [bus.tab(), bus.tab()];
		for (const tab of tabs) tab.subscribe();
		const ws = await bus.socket();
		await bus.answer(ws, { error: { code: -32001, message: 'no_read' } });
		for (const tab of tabs) expect(tab.nack()).toBe('no_read');
	});

	it('a tab that left during the outage is not subscribed again', async () => {
		const bus = setup();
		const tab = bus.tab();
		tab.subscribe();
		await bus.drop(await bus.socket());
		tab.unsubscribe();
		void bus.t.subscribe('folder:B').catch(() => {});
		const ws = await bus.socket();
		ws.fireOpen();
		await flushN();
		expect(ws.sent.join()).toContain('folder:B');
		expect(ws.sent.join()).not.toContain('folder:A');
	});
});
