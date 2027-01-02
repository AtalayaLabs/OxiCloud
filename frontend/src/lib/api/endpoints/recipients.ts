/**
 * Recipient search for the share People tab — system users (via the system
 * address book) + groups (via /api/groups/search) + a synthesized "invite by
 * email" suggestion when the query parses as an email. Ported from the original
 * shareModal recipient autocomplete (addressBook.searchContacts + _searchGroups
 * + _looksLikeEmail).
 */
import { SvelteMap } from 'svelte/reactivity';
import { apiFetch } from '$lib/api/client';
import { session } from '$lib/stores/session.svelte';
import type { SubjectType } from './grants';

export interface Recipient {
	type: Extract<SubjectType, 'user' | 'group' | 'email'>;
	/** For email recipients this is the normalised email; for users/groups, the UUID. */
	id: string;
	label: string;
	sublabel?: string;
}

interface Contact {
	id: string;
	first_name?: string;
	last_name?: string;
	full_name?: string;
	/** The user's username, which the system book puts in the vCard NICKNAME. */
	nickname?: string;
	email?: Array<{ email: string; is_primary?: boolean }>;
}

interface GroupResult {
	id: string;
	name: string;
}

/**
 * Permissive client-side email check — matches a non-whitespace local part, an
 * `@`, and a domain with a dot. The server's `normalize_email` is authoritative;
 * this just decides whether to surface the synthetic invite-by-email row.
 */
function looksLikeEmail(q: string): boolean {
	return /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(q);
}

// id → name indexes behind `resolveLabel` / `resolveRecipient`. Reactive, so a
// row rendered before its name arrives updates in place (#968).
const contactById = new SvelteMap<string, Contact>();
const groupNames = new SvelteMap<string, string>();
/** `false` once we confirm the system address book is unavailable. */
let directoryAvailable: boolean | null = null;

const loads = new Map<string, Promise<void>>();

/**
 * Fetch `url` once and hand its rows to `store` (`null` = unavailable).
 * Concurrent callers share the request. A transient failure is forgotten so the
 * next call retries; 403/404 is the server's answer and is kept.
 */
function loadOnce<T>(url: string, store: (rows: T[] | null) => void): Promise<void> {
	const pending = loads.get(url);
	if (pending) return pending;
	const load = (async () => {
		try {
			const res = await apiFetch(url, { credentials: 'same-origin' });
			if (!res.ok && res.status !== 403 && res.status !== 404) loads.delete(url);
			store(res.ok ? ((await res.json()) as T[]) : null);
		} catch {
			loads.delete(url);
			store(null);
		}
	})();
	loads.set(url, load);
	return load;
}

/**
 * Whether the system user directory is reachable. Returns `true` until proven
 * otherwise so callers degrade gracefully; call `ensureResolvers()` first to
 * get an accurate answer.
 */
export function isDirectoryAvailable(): boolean {
	return directoryAvailable !== false;
}

function contactLabel(c: Contact): { label: string; email: string } {
	const name = [c.first_name, c.last_name].filter(Boolean).join(' ') || c.full_name || '';
	const email = c.email?.find((e) => e.is_primary)?.email ?? c.email?.[0]?.email ?? '';
	return { label: name || email || c.id, email };
}

/**
 * Ask the system address book for the users matching `q`.
 *
 * Separate from {@link ensureResolvers}, which caches the whole book for
 * id → label resolution on already-granted rows: that is a fixed, repeated
 * lookup, while this is a live query whose answer changes with every
 * keystroke and must not be capped at the first page of the directory.
 *
 * A failure yields an empty list rather than throwing — the groups half of
 * the search has already been fired in parallel and an unreachable directory
 * should degrade the suggestions, not empty the dialog. `directoryAvailable`
 * carries the fact to the UI's "User directory unavailable" note.
 */
async function searchContacts(q: string, includeSelf: boolean): Promise<Contact[]> {
	const params = new URLSearchParams({ search: q, limit: '8' });
	if (includeSelf) params.set('include_self', 'true');
	try {
		const res = await apiFetch(`/api/address-books/system/contacts?${params}`, {
			credentials: 'same-origin'
		});
		if (!res.ok) {
			directoryAvailable = false;
			return [];
		}
		directoryAvailable = true;
		return (await res.json()) as Contact[];
	} catch {
		directoryAvailable = false;
		return [];
	}
}

async function searchGroups(q: string): Promise<Recipient[]> {
	try {
		const res = await apiFetch(`/api/groups/search?q=${encodeURIComponent(q)}&limit=8`, {
			credentials: 'same-origin'
		});
		if (!res.ok) return [];
		const groups = (await res.json()) as GroupResult[];
		return groups.map((g) => ({ type: 'group' as const, id: g.id, label: g.name }));
	} catch {
		return [];
	}
}

// ── Label resolution for existing grants (subject id → display name) ────────

/** Preload the user + group caches so grant rows can show names. */
export async function ensureResolvers(): Promise<void> {
	// `include_self` because this warms the id→label index, not the share
	// picker: a member list has to render the caller's own name, and the
	// default directory omits them. `=true`, not `=1`: Axum's `Query` only
	// deserialises "true"/"false" for `bool`.
	await Promise.all([
		loadOnce<Contact>('/api/address-books/system/contacts?include_self=true', (rows) => {
			directoryAvailable = rows !== null;
			for (const c of rows ?? []) contactById.set(c.id, c);
		}),
		loadOnce<GroupResult>('/api/groups/search?q=&limit=200', (rows) => {
			for (const g of rows ?? []) groupNames.set(g.id, g.name);
		})
	]);
}

/** Resolve a subject id to a display label using the preloaded caches. */
export function resolveLabel(type: 'user' | 'group', id: string): string {
	if (type === 'group') return groupNames.get(id) ?? id;
	const c = contactById.get(id);
	return c ? contactLabel(c).label : id;
}

/** Resolve a subject id to a label + sublabel (email) for member vignettes. */
export function resolveRecipient(type: 'user' | 'group', id: string): Recipient {
	if (type === 'group') {
		return { type: 'group', id, label: groupNames.get(id) ?? id };
	}
	const c = contactById.get(id);
	if (!c) return { type: 'user', id, label: id };
	const { label, email } = contactLabel(c);
	return { type: 'user', id, label, sublabel: email };
}

/**
 * Combined user + group results matching the query (case-insensitive), plus a
 * synthetic invite-by-email suggestion when the query is an email that no
 * contact already owns. Capped at 8 combined (groups, then users, then email).
 *
 * `includeSelf` defaults to `false` — the share modal excludes the current
 * caller from the picker because "you can't share with yourself". The admin
 * drive-owners surface flips it on: an admin legitimately needs to add
 * themselves (or anyone) as Owner without that personal-share restriction.
 */
export async function searchRecipients(
	query: string,
	{ includeSelf = false }: { includeSelf?: boolean } = {}
): Promise<Recipient[]> {
	const q = query.toLowerCase().trim();
	if (!q) return [];
	const currentUserId = session.user?.id ?? null;
	// The SERVER does the matching now. This used to pull the system book and
	// filter it here, which failed twice over: the book arrives with the
	// endpoint's default `limit=100`, so only the first hundred users were
	// ever searchable — fatal at the 10k-user target — and the local predicate
	// read the display name and primary e-mail only, never the username.
	// `?search=` is the trigram-backed query and spans username, e-mail, both
	// name parts and the two joined.
	const [contacts, groups] = await Promise.all([searchContacts(q, includeSelf), searchGroups(q)]);
	// Labels resolved once: the rows need them, and so does the
	// invite-by-email check below.
	const labelled = contacts.map((c) => ({ c, ...contactLabel(c) }));
	const users: Recipient[] = labelled
		.filter(({ c }) => includeSelf || c.id !== currentUserId)
		.map(({ c, label, email }) => ({ type: 'user' as const, id: c.id, label, sublabel: email }));

	const emailItems: Recipient[] = [];
	if (looksLikeEmail(q)) {
		const exists = labelled.some(({ email }) => email.toLowerCase() === q);
		if (!exists) emailItems.push({ type: 'email', id: q, label: q });
	}

	return [...groups, ...users, ...emailItems].slice(0, 8);
}
