/**
 * A ticking countdown to a deadline the server gave us.
 *
 * Shared by the two pages a pending flow passes through — the login page,
 * where a pairing can expire WHILE the user is signing in, and the grant
 * step that follows. Both need the same answer to "how long have I got",
 * and two copies of a clock is two chances for them to disagree about when
 * zero is.
 *
 * The deadline is wall-clock and set once from the server's remaining
 * seconds. It deliberately does not poll: the authoritative deadline lives
 * server-side, and this only has to be honest about roughly how much is
 * left. A machine that sleeps therefore wakes showing the real remaining
 * time rather than a frozen one — correct, though it can appear to jump.
 */
export function useCountdown() {
	let deadlineMs = $state<number | null>(null);
	let nowMs = $state(Date.now());

	// Reads `deadlineMs`, writes `nowMs`, and never reads what it writes —
	// so the effect cannot retrigger itself. Cleared on destroy and
	// whenever the deadline is replaced.
	$effect(() => {
		if (deadlineMs === null) return;
		const id = setInterval(() => {
			nowMs = Date.now();
		}, 1000);
		return () => clearInterval(id);
	});

	return {
		/** Start (or restart) the clock from a remaining-seconds figure. */
		start(secs: number) {
			deadlineMs = Date.now() + secs * 1000;
		},
		/** Seconds left, or `null` before the clock has been started. */
		get remaining(): number | null {
			return deadlineMs === null ? null : Math.max(0, Math.ceil((deadlineMs - nowMs) / 1000));
		},
		/** True only once started AND run out — never while still unknown. */
		get expired(): boolean {
			const r = this.remaining;
			return r !== null && r === 0;
		},
		/** `m:ss`, so the seconds visibly move even near the start. */
		get label(): string {
			const r = this.remaining;
			if (r === null) return '';
			return `${Math.floor(r / 60)}:${String(r % 60).padStart(2, '0')}`;
		}
	};
}
