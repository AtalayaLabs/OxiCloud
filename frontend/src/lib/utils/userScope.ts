/**
 * Per-user module state: the one place that knows the account behind this tab
 * changed.
 *
 * Logout and login are SPA navigations, so anything cached at module scope
 * outlives the user it was fetched for. A module holding such state registers
 * a reset here; the session store runs them all on every switch. No imports,
 * so any module can use it without a cycle.
 */
const resets: Array<() => void> = [];
let epoch = 0;

/** Register a module's reset. Call once, at module scope. */
export function onUserSwitch(reset: () => void): void {
	resets.push(reset);
}

/** Changes on every switch. Compare across an `await` before writing to a
 *  cache: a response the previous user asked for must not land in it. */
export function userEpoch(): number {
	return epoch;
}

/** Called by the session store only. */
export function dropUserState(): void {
	epoch++;
	for (const reset of resets) reset();
}
