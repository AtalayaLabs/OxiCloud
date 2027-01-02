/** Folder endpoints — ported from filesModel.js + fileOperations.js. */
import { apiErrorFromResponse, apiFetch, apiJson } from '$lib/api/client';
import { getCsrfHeaders } from '$lib/api/csrf';
import { withBase } from '$lib/utils/appPath';
import { rememberFolderName } from '$lib/utils/folderCache';
import { onUserSwitch } from '$lib/utils/userScope';
import type { FileItem, FolderAncestorsResponse, FolderItem, ItemType } from '$lib/api/types';
import type {
	ConflictPolicy,
	FolderOrderBy,
	UploadPreflightResponse
} from '$lib/api/generated/openapi/types.gen';

const JSON_HEADERS = { 'Content-Type': 'application/json' };
const NO_CACHE: RequestInit = {
	credentials: 'same-origin',
	cache: 'no-store',
	headers: { 'Cache-Control': 'no-cache, no-store, must-revalidate' }
};

export interface FolderListing {
	folders: FolderItem[];
	files: FileItem[];
	// Legacy `favoriteIds` / `sharedIds` fields are gone — the same
	// signals now live inline on every `FileItem` / `FolderItem`
	// (`is_favorite`, `is_shared`). Consumers read those directly.
}

/** Result of a (possibly conditional) listing fetch. */
export interface FolderListingResult {
	/** 200 with a fresh `listing`, or 304 → the caller should keep its cache. */
	status: number;
	listing?: FolderListing;
	etag?: string;
}

// Listing + name caches moved to `$lib/utils/folderCache`. See that
// file for the rationale; call sites that previously imported those
// helpers from `endpoints/folders` should now go to `utils/folderCache`
// directly.

// In-flight dedup (the `resolveUser` pattern): on a cold deep-link the
// breadcrumb builder and the drive-id resolver both request the same folder
// concurrently — collapse duplicates into one GET. Entries only live while
// the request is in flight, so freshness semantics are unchanged.
const folderInflight = new Map<string, Promise<FolderItem>>();

export function getFolder(id: string): Promise<FolderItem> {
	const inflight = folderInflight.get(id);
	if (inflight) return inflight;
	const request = (async () => {
		try {
			const folder = await apiJson<FolderItem>(`/api/folders/${id}`, NO_CACHE);
			rememberFolderName(folder.id, folder.name);
			return folder;
		} finally {
			folderInflight.delete(id);
		}
	})();
	folderInflight.set(id, request);
	return request;
}

// ── Ancestor chain (breadcrumb) ──────────────────────────────────────────
// Backing store + inflight dedup for `GET /api/folders/{id}/ancestors` —
// mirrors the folderInflight pattern for `getFolder`. Rapid navigation
// (files → sub → sub-sub in <1s) folds concurrent requests for the same
// leaf into one round-trip. Response also seeds `folderNames` for every
// ancestor, so subsequent `getFolderName(id)` lookups are cache-free.
const ancestorsInflight = new Map<string, Promise<FolderAncestorsResponse>>();

// Access differs per user: never join a request the previous one started.
onUserSwitch(() => {
	folderInflight.clear();
	ancestorsInflight.clear();
});

export function getFolderAncestors(id: string): Promise<FolderAncestorsResponse> {
	const inflight = ancestorsInflight.get(id);
	if (inflight) return inflight;
	const request = (async () => {
		try {
			const chain = await apiJson<FolderAncestorsResponse>(
				`/api/folders/${id}/ancestors`,
				NO_CACHE
			);
			// Prime the shared folder-name cache — the breadcrumb walk
			// happens to be the exact input that populates it.
			for (const a of chain.ancestors) rememberFolderName(a.id, a.name);
			return chain;
		} finally {
			ancestorsInflight.delete(id);
		}
	})();
	ancestorsInflight.set(id, request);
	return request;
}

/**
 * Ancestor chain PLUS every grant that reaches the folder — its own,
 * each visible ancestor's, and the drive's.
 *
 * A separate function rather than a flag on {@link getFolderAncestors},
 * for two reasons:
 *
 * 1. That one dedups in-flight requests keyed by folder id alone. A
 *    shared key across both shapes would let a breadcrumb request
 *    (grants omitted) satisfy a dialog request that needs them — a
 *    nasty, timing-dependent bug.
 * 2. It requires a different permission. `include_grants=true` raises
 *    the endpoint's requirement from Read to Share, so this call can
 *    403 where the plain breadcrumb succeeds. Callers should expect it.
 *
 * Not deduped or cached: opening a share dialog is rare and the access
 * list must be current — a stale one would misreport who can reach the
 * folder.
 */
export function getFolderAncestorsWithGrants(id: string): Promise<FolderAncestorsResponse> {
	return apiJson<FolderAncestorsResponse>(
		`/api/folders/${id}/ancestors?include_grants=true`,
		NO_CACHE
	);
}

/** One page of `/api/folders/{id}/resources`. */
export interface FolderPage {
	/**
	 * Items in the exact order the server returned them. Under `order_by=name`,
	 * `type`, `size` the server puts folders first, then files; under
	 * `modified_at` / `created_at` the two kinds interleave. Consumers that
	 * need to preserve the server sort MUST iterate this list — the split
	 * `folders` / `files` arrays lose the interleaving.
	 */
	items: (FolderItem | FileItem)[];
	/** `items` filtered to folder rows (order preserved). */
	folders: FolderItem[];
	/** `items` filtered to file rows (order preserved). */
	files: FileItem[];
	/** Opaque cursor for the next page; `undefined` on the last page. */
	nextCursor?: string;
}

/**
 * Fetch a single page of a folder's listing.
 *
 * `/files` uses this directly and drives its own pagination — the initial
 * `load()` requests page one; the ResourceList's `onloadmore` (fired by an
 * IntersectionObserver at the bottom sentinel) requests the next page with
 * the previous `nextCursor` and appends the results. `orderBy` is passed
 * through so pages come back in the requested server-side sort order; the
 * caller resets state and refetches page one on sort/group change.
 *
 * The legacy `fetchFolderListing` (below) is a thin loop over this — kept
 * for the move-dialog folder tree, which genuinely needs every child at
 * once and doesn't have an infinite-scroll surface.
 */
export async function fetchFolderPage(
	folderId: string,
	opts: {
		// §7 part 3g: the generated `FolderOrderBy` union. `/files` is the
		// hot listing and the endpoint where §2 found the keyset/ORDER BY
		// mismatch, so a stale axis here is worth catching at build time.
		orderBy?: FolderOrderBy;
		reverse?: boolean;
		cursor?: string;
		limit?: number;
		forceRefresh?: boolean;
		/** Abort the request when navigating to a different folder. */
		signal?: AbortSignal;
	} = {}
): Promise<FolderPage> {
	const params = new URLSearchParams({
		order_by: opts.orderBy ?? 'name',
		limit: String(opts.limit ?? 200)
	});
	if (opts.reverse) params.set('reverse', 'true');
	if (opts.cursor) params.set('cursor', opts.cursor);
	if (opts.forceRefresh) params.set('force_refresh', 'true');
	const res = await apiFetch(`/api/folders/${folderId}/resources?${params.toString()}`, {
		credentials: 'same-origin',
		cache: 'no-store',
		signal: opts.signal
	});
	if (res.status === 403) throw Object.assign(new Error('Forbidden'), { status: 403 });
	if (!res.ok) throw await apiErrorFromResponse(res);
	const page = (await res.json()) as {
		items?: { resource_type: ItemType; resource: FolderItem | FileItem }[];
		next_cursor?: string;
	};
	const items: (FolderItem | FileItem)[] = [];
	const folders: FolderItem[] = [];
	const files: FileItem[] = [];
	for (const it of page.items ?? []) {
		if (it.resource_type === 'folder') {
			const f = it.resource as FolderItem;
			folders.push(f);
			items.push(f);
		} else {
			const f = it.resource as FileItem;
			files.push(f);
			items.push(f);
		}
	}
	// Learn the children's names for breadcrumb resolution.
	for (const f of folders) rememberFolderName(f.id, f.name);
	return { items, folders, files, nextCursor: page.next_cursor };
}

/**
 * Fetch a folder's complete listing (sub-folders + files) by walking every
 * cursor page eagerly. Only the move-dialog tree still needs this shape —
 * `/files` switched to {@link fetchFolderPage} for lazy scroll-driven paging.
 *
 * `opts.etag` is accepted for call-site compatibility but ignored (the
 * `/resources` feed carries no whole-listing ETag). Favorite / share badge
 * sets are unpopulated by this endpoint and come back empty.
 */
export async function fetchFolderListing(
	folderId: string,
	opts: { etag?: string; forceRefresh?: boolean } = {}
): Promise<FolderListingResult> {
	const folders: FolderItem[] = [];
	const files: FileItem[] = [];
	let cursor: string | undefined;
	do {
		const page = await fetchFolderPage(folderId, {
			cursor,
			forceRefresh: opts.forceRefresh
		});
		folders.push(...page.folders);
		files.push(...page.files);
		cursor = page.nextCursor;
	} while (cursor);
	return { status: 200, listing: { folders, files } };
}

/** Non-conditional listing fetch (e.g. the move-dialog folder tree). */
export async function listFolder(folderId: string, forceRefresh = false): Promise<FolderListing> {
	const res = await fetchFolderListing(folderId, { forceRefresh });
	return res.listing ?? { folders: [], files: [] };
}

export async function createFolder(
	name: string,
	parentId: string | null,
	opts?: { onConflict?: ConflictPolicy }
): Promise<FolderItem> {
	const res = await apiFetch('/api/folders', {
		method: 'POST',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify({
			name,
			parent_id: parentId,
			...(opts?.onConflict ? { on_conflict: opts.onConflict } : {})
		})
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
	return (await res.json()) as FolderItem;
}

export const PREFLIGHT_BATCH_SIZE = 1000;

/**
 * Batch pre-upload comparison (`POST /api/folders/{id}/upload-preflight`),
 * chunking large folder trees in slices of 1,000 paths and short-circuiting
 * cleanly if the destination is an external mount (`supported: false`).
 */
export async function uploadPreflight(
	folderId: string,
	paths: string[],
	signal?: AbortSignal
): Promise<UploadPreflightResponse> {
	if (paths.length === 0) {
		return {
			supported: true,
			existing_folders: [],
			existing_files: [],
			kind_conflicts: []
		};
	}

	const existingFoldersMap = new Map<string, UploadPreflightResponse['existing_folders'][number]>();
	const existingFiles: UploadPreflightResponse['existing_files'] = [];
	const kindConflictsMap = new Map<string, UploadPreflightResponse['kind_conflicts'][number]>();

	for (let i = 0; i < paths.length; i += PREFLIGHT_BATCH_SIZE) {
		const chunk = paths.slice(i, i + PREFLIGHT_BATCH_SIZE);
		const res = await apiFetch(`/api/folders/${folderId}/upload-preflight`, {
			method: 'POST',
			credentials: 'same-origin',
			headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
			body: JSON.stringify({ paths: chunk }),
			signal
		});
		if (!res.ok) throw await apiErrorFromResponse(res);
		const data = (await res.json()) as UploadPreflightResponse;
		if (!data.supported) {
			return {
				supported: false,
				existing_folders: [],
				existing_files: [],
				kind_conflicts: []
			};
		}
		for (const folder of data.existing_folders) {
			if (!existingFoldersMap.has(folder.relative_path)) {
				existingFoldersMap.set(folder.relative_path, folder);
			}
		}
		existingFiles.push(...data.existing_files);
		for (const kc of data.kind_conflicts) {
			if (!kindConflictsMap.has(kc.relative_path)) {
				kindConflictsMap.set(kc.relative_path, kc);
			}
		}
	}

	return {
		supported: true,
		existing_folders: [...existingFoldersMap.values()],
		existing_files: existingFiles,
		kind_conflicts: [...kindConflictsMap.values()]
	};
}

export async function renameFolder(folderId: string, name: string): Promise<void> {
	const res = await apiFetch(`/api/folders/${folderId}/rename`, {
		method: 'PUT',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify({ name })
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
}

export async function moveFolder(folderId: string, targetFolderId: string | null): Promise<void> {
	const res = await apiFetch(`/api/folders/${folderId}/move`, {
		method: 'PUT',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify({ parent_id: targetFolderId || null })
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
}

export async function deleteFolder(folderId: string): Promise<void> {
	const res = await apiFetch(`/api/folders/${folderId}`, {
		method: 'DELETE',
		credentials: 'same-origin',
		headers: getCsrfHeaders()
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
}

export function folderZipUrl(folderId: string, shareId?: string | null): string {
	const base = withBase(`/api/folders/${folderId}/download?format=zip`);
	return shareId ? `${base}&share=${encodeURIComponent(shareId)}` : base;
}
