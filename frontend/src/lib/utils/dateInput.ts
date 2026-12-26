/**
 * Generic date-input helpers for `<input type="date">` plumbing.
 *
 * `expiryToIso` converts the picker's YYYY-MM-DD value into the
 * instant that day ends for the user, `isoToDate` converts back.
 * `todayIso` returns
 * today in YYYY-MM-DD form for the `min` attribute so the picker
 * won't let the user select a past date.
 *
 * Lives in `utils/` — these are picker-roundtrip helpers, not
 * display formatters (`display.ts::formatDate` handles the "render a
 * date to the user" direction) and not grant-specific (any form
 * with a `<input type="date">` can use them).
 */

/**
 * Convert a YYYY-MM-DD date (or null) to the end of that day in the local time
 * zone. The start of the day would make "today" already expired (#640).
 */
export function expiryToIso(date: string | null | undefined): string | null {
	return date ? new Date(`${date}T23:59:59`).toISOString() : null;
}

/** Local calendar day of an ISO-8601 instant, for an input's `value`. */
export function isoToDate(iso: string | null | undefined): string | null {
	return iso ? localDate(new Date(iso)) : null;
}

function localDate(date: Date): string {
	const y = date.getFullYear();
	const m = String(date.getMonth() + 1).padStart(2, '0');
	const d = String(date.getDate()).padStart(2, '0');
	return `${y}-${m}-${d}`;
}

/**
 * Today's date in YYYY-MM-DD form (local time zone). Used as the `min`
 * attribute on grant / share expiry date inputs so the native picker
 * refuses to select a past date. Callers should also validate the
 * changed value in their `onchange` handler as a belt-and-braces guard
 * (some browsers still let scripted / paste input bypass `min`).
 */
export function todayIso(): string {
	return localDate(new Date());
}
