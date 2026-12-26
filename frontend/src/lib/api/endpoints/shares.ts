/** Public share-link endpoints (/api/shares) — ported from features/sharing. */
import { apiErrorFromResponse, apiFetch } from '$lib/api/client';
import { getCsrfHeaders } from '$lib/api/csrf';
import type { ItemType, ShareItem } from '$lib/api/types';
import { expiryToIso } from '$lib/utils/dateInput';

const JSON_HEADERS = { 'Content-Type': 'application/json' };

export interface CreateShareInput {
	itemId: string;
	/** Optional human-readable link name (stored as `item_name`). */
	itemName?: string | null;
	itemType: ItemType;
	password?: string | null;
	/** YYYY-MM-DD or null; the link lasts until that day ends locally. */
	expiresAt?: string | null;
	/** Optional cap on content downloads. Omit or null for unlimited. */
	maxDownloads?: number | null;
}

export async function createShare(input: CreateShareInput): Promise<ShareItem> {
	const body = {
		item_id: input.itemId,
		item_name: input.itemName ?? null,
		item_type: input.itemType,
		password: input.password || null,
		expires_at: expiryToIso(input.expiresAt),
		max_downloads: input.maxDownloads ?? null
	};
	const res = await apiFetch('/api/shares', {
		method: 'POST',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify(body)
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
	return (await res.json()) as ShareItem;
}

export async function listSharesForItem(itemId: string, itemType: ItemType): Promise<ShareItem[]> {
	const params = new URLSearchParams({ item_id: itemId, item_type: itemType });
	const res = await apiFetch(`/api/shares?${params}`, { credentials: 'same-origin' });
	if (!res.ok) return [];
	const data = (await res.json()) as ShareItem[] | { items?: ShareItem[] };
	return Array.isArray(data) ? data : (data.items ?? []);
}

/** Fetch a single share by its UUID (used to resolve a token's URL on demand). */
export async function getShareById(shareId: string): Promise<ShareItem> {
	const res = await apiFetch(`/api/shares/${encodeURIComponent(shareId)}`, {
		credentials: 'same-origin'
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
	return (await res.json()) as ShareItem;
}

export interface UpdateShareInput {
	/** `null` clears the password; omit to leave it unchanged. */
	password?: string | null;
	/** YYYY-MM-DD sets, `null` clears; omit to leave it unchanged. */
	expiresAt?: string | null;
	/** Number sets the cap, `null` removes it; omit to leave it unchanged. */
	maxDownloads?: number | null;
}

/**
 * Edit an existing public link's password and/or expiry.
 * `PUT /api/shares/{id}` with `{ password, expires_at }`.
 */
export async function updateShare(shareId: string, input: UpdateShareInput): Promise<ShareItem> {
	const body: {
		password?: string;
		expires_at?: string | null;
		max_downloads?: number | null;
	} = {};
	// The server removes the password on '' and ignores `null`.
	if (input.password !== undefined) body.password = input.password ?? '';
	if (input.expiresAt !== undefined) body.expires_at = expiryToIso(input.expiresAt);
	if (input.maxDownloads !== undefined) body.max_downloads = input.maxDownloads;
	const res = await apiFetch(`/api/shares/${encodeURIComponent(shareId)}`, {
		method: 'PUT',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify(body)
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
	return (await res.json()) as ShareItem;
}

export async function deleteShare(shareId: string): Promise<void> {
	const res = await apiFetch(`/api/shares/${shareId}`, {
		method: 'DELETE',
		credentials: 'same-origin',
		headers: getCsrfHeaders()
	});
	if (!res.ok && res.status !== 204) throw await apiErrorFromResponse(res);
}

/**
 * Copy a share URL to the clipboard, resolving it against the current origin.
 * Shared by the dialog and My Shares so copy-link logic lives in one place.
 * Returns `true` on success.
 */
export async function copyShareLink(url: string): Promise<boolean> {
	try {
		const absolute = typeof location !== 'undefined' ? new URL(url, location.origin).href : url;
		await navigator.clipboard.writeText(absolute);
		return true;
	} catch {
		return false;
	}
}
