<script lang="ts">
	import { fetchAsset } from '$lib/utils/assets';
	import { errorMessage, errorToast } from '$lib/utils/errors';
	import { goto } from '$app/navigation';
	import { base, resolve } from '$app/paths';
	import { page } from '$app/state';
	import { untrack } from 'svelte';
	import { SvelteSet } from 'svelte/reactivity';
	import Icon from '$lib/icons/Icon.svelte';
	import {
		createFolder,
		deleteFolder,
		fetchFolderPage,
		getFolderAncestors,
		moveFolder,
		renameFolder,
		type FolderListing
	} from '$lib/api/endpoints/folders';
	import { invalidateFolderCache, rememberFolderName } from '$lib/utils/folderCache';
	import {
		batchDownloadUrl,
		deleteFile,
		fileDownloadUrl,
		moveFile,
		renameFile,
		replaceFileContentWithProgress,
		uploadFileWithProgress
	} from '$lib/api/endpoints/files';
	import { folderZipUrl } from '$lib/api/endpoints/folders';
	import { downloadUrlPayload } from '$lib/utils/downloadUrl';
	import {
		instantReplaceOwned,
		instantUploadOwned,
		resolveOwnedHashes,
		throwFromDedupAnswer,
		tryDeltaUpload
	} from '$lib/api/endpoints/deltaUpload';
	import {
		buildExecutionPlan,
		type ConflictResolution,
		type UploadPreflightAnalysis
	} from '$lib/upload/conflictPlan';
	import { analyzeUploadCandidates } from '$lib/upload/preflight';
	import type { DroppedEntry } from '$lib/utils/droppedEntries';
	import UploadConflictDialog from '$lib/components/UploadConflictDialog.svelte';
	import {
		acquireUploadGuard,
		markUploadFinished,
		markUploadStarted,
		releaseUploadGuard
	} from '$lib/upload/interruption';
	import { emitRowFlags, toggleFavorite } from '$lib/utils/listActions';
	import {
		advertisedExtensions,
		canEditWithWopi,
		getEditorUrlWithFallback
	} from '$lib/api/endpoints/wopi';
	import { addTracks, createPlaylist, listPlaylists } from '$lib/api/endpoints/music';
	import { copyFiles, copyFolders } from '$lib/api/endpoints/batch';
	import { apiFetch, withBase } from '$lib/api/client';
	import { getCsrfHeaders } from '$lib/api/csrf';
	import { deleteConfirmLabel } from '$lib/utils/deleteConfirm';
	import { isCopyDrop, ITEM_DRAG_MIME } from '$lib/utils/dragModifiers';
	import { countHidden, filterDotfiles } from '$lib/utils/dotfileFilter';
	import { TEXTY_EXT_RE } from '$lib/utils/textyExt';
	import { preferences } from '$lib/stores/preferences.svelte';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import type { DrivePolicies, FileItem, FolderItem, ItemType } from '$lib/api/types';
	import Banner from '$lib/components/Banner.svelte';
	import ConfirmButton from '$lib/components/ConfirmButton.svelte';
	import FolderBreadcrumb from '$lib/components/FolderBreadcrumb.svelte';
	import ResourceList, {
		isFile,
		type GroupByDef as RLGroupByDef
	} from '$lib/components/ResourceList.svelte';
	import type { FolderOrderBy } from '$lib/api/generated/openapi/types.gen';
	import { lazyComponent } from '$lib/composables/lazyComponent.svelte';
	import { useFolderTopic } from '$lib/composables/useFolderTopic.svelte';
	import log from 'loglevel';
	import { t } from '$lib/i18n/index.svelte';
	import { confirmDialog, promptDialog } from '$lib/stores/dialogs.svelte';
	import { drives as drivesStore } from '$lib/stores/drives.svelte';
	import { files as filesStore } from '$lib/stores/files.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { ui } from '$lib/stores/ui.svelte';
	// Shared with the app-wide guard so "is this an OS file drag?" has one
	// definition — the check that keeps internal item drags out of the upload
	// path lives in exactly one place.
	import { isOsFileDrag } from '$lib/utils/osFileDropGuard';
	// Tells the app-wide guard that this page owns OS file drops — see the
	// `$effect` that claims it, and the store's doc for why `defaultPrevented`
	// is not enough on its own.
	import { osFileDrop } from '$lib/stores/osFileDrop.svelte';
	import { readDroppedUpload } from '$lib/utils/droppedEntries';
	// A drop the SIDEBAR took (a drive row) and this page performs — the
	// uploader with its progress bar, abort handle and reload lives here.
	import { pendingUpload } from '$lib/stores/pendingUpload.svelte';
	// Which sidebar row (nav link / drive) is armed as the destination, so this
	// page's own "it lands here" cues stand down when one is.
	import { sidebarDrop } from '$lib/stores/sidebarDrop.svelte';
	import { dateBucket, sizeBucket, typeLabel } from '$lib/stores/files.svelte';
	import { replaceSet } from '$lib/utils/sets';
	import ContextMenu, { type ContextMenuEntry } from '$lib/components/ContextMenu.svelte';

	// Message-bus logger. Users can tune with
	//   oxi.setLogLevel('oxi:message-bus', 'debug')
	// See `frontend/AGENTS.md § Logging`.
	const busLog = log.getLogger('oxi:message-bus');

	// File preview and the WOPI editor are heavy and only appear on demand, so
	// their modules load the first time the user opens one (see the effects that
	// call `.load()` when `viewerOpen` / `wopiOpen` flip true).
	const fileViewer = lazyComponent(() => import('$lib/components/FileViewer.svelte'));
	const wopiEditor = lazyComponent(() => import('$lib/components/WopiEditor.svelte'));
	const moveDialog = lazyComponent(() => import('$lib/components/MoveDialog.svelte'));
	const shareDialog = lazyComponent(() => import('$lib/components/ShareDialog.svelte'));

	// The URL rest param is the trail of folder ids from home's children down.
	// /files → home root; /files/a/b → folder b inside a inside home.
	const pathSegments = $derived((page.params.path ?? '').split('/').filter((s) => s.length > 0));

	// The drive whose content the user is currently browsing.
	//
	// Priorities (first match wins):
	//   1. `currentFolderDriveId` — set by `load()` from the ancestors
	//      response (`chain.ancestors.at(-1).drive_id`). Authoritative
	//      for deep-links too (the URL's leading segment might not be a
	//      drive root).
	//   2. `listing.folders[0]?.drive_id` — fast-path when the folder
	//      has at least one subfolder; avoids waiting on the ancestors
	//      response before the initial `applyListing`.
	//      (`FileDto` doesn't carry `drive_id` today, so we can't use
	//      files as a fallback source; folders alone.)
	//   3. `drivesStore.findByRootFolderId(pathSegments[0])` — legacy
	//      fallback for the common "sidebar picker → drive root URL"
	//      navigation, unchanged from `rootIcon` above.
	//
	// Feeds the read-only freeze banner further down: when this drive's
	// `policies.read_only` is on, mutation controls elsewhere in the app
	// will fail against the backend engine gate; the banner is the
	// affordance that tells the user why.
	let currentFolderDriveId = $state<string | null>(null);
	const currentDrive = $derived.by(() => {
		if (currentFolderDriveId) {
			const d = drivesStore.findById(currentFolderDriveId);
			if (d) return d;
		}
		const listingDriveId = listing.folders[0]?.drive_id ?? null;
		if (listingDriveId) return drivesStore.findById(listingDriveId);
		return drivesStore.findByRootFolderId(pathSegments[0] ?? null);
	});

	let listing = $state<FolderListing>({ folders: [], files: [] });
	// Server-order accumulator — items in the exact sequence the backend
	// returned across pages, honouring `sortField`+`reversed` on the wire.
	// Under order_by=name/type/size the server puts folders first then files;
	// under modified_at/created_at they interleave. `rlItems` reads this
	// directly so ResourceList renders in server order without a re-sort.
	let orderedItems = $state<Array<FileItem | FolderItem>>([]);
	// Cursor for the NEXT page. `undefined` after the final page has landed
	// (or before the first fetch). Bound to ResourceList's `hasMore`.
	let pageCursor = $state<string | undefined>(undefined);
	// Guard so a fast-firing onloadmore (double intersection tick) can't
	// enqueue two concurrent next-page fetches on the same cursor.
	let loadingMore = $state(false);

	// ── Transient "New elements" swimlane ────────────────────────────
	// Server sort is authoritative, so an uploaded file lands wherever
	// its sort key places it — possibly halfway down the list or on an
	// unloaded page. To confirm "your upload worked", we detect items
	// that appeared on the current page after a mutation (upload / new
	// folder / dropped tree) and hoist them into a first-class swimlane
	// at the top of the list. The swimlane clears on next folder nav.
	//
	// Detection strategy: caller of `reloadAndTrackNew()` snapshots the
	// current id set, runs `reload()`, and diffs the freshly-loaded
	// page 1 against the snapshot — every new id joins `newlyAdded`.
	//
	// Known limitation: server-sort places the new item on an unloaded
	// page (e.g. sort=size on a 5 000-item folder and the new file is
	// mid-size). It won't appear in the swimlane until the user scrolls
	// far enough for that page to load. Threading the returned FileItem
	// out of the 5-layer upload stack would fix this — deferred until
	// the diff approach proves insufficient.
	const newlyAdded = new SvelteSet<string>();

	// Dotfile hide filter is now applied inside `rlItems` (below) directly
	// on the server-ordered accumulator, so a single filter pass feeds
	// ResourceList. Selection / batch ops iterate ResourceList's own
	// selection set, which already excludes hidden rows. Direct lookups
	// by id (deep-links via `?file=<uuid>`) still go through
	// `listing.files` so hidden files remain reachable via their own URL
	// — same UX as macOS Finder.
	// Count of items suppressed by the filter — surfaced in the
	// empty-state hint when the folder isn't visually empty but
	// contains only dotfiles the user has hidden, so a "why is this
	// empty?" question is answerable at a glance.
	const hiddenCount = $derived(
		preferences.hideDotfiles ? countHidden(listing.folders) + countHidden(listing.files) : 0
	);
	let currentId = $state<string | null>(null);
	// Default `true` (not `false`) so the first render — before the
	// `$effect` fires `load()` — shows the "loading" arm of ResourceList
	// (skeleton, gated on 100 ms delay) instead of the "empty" arm
	// ("No elements here"). Ed's 2026-07-26 report: a brief empty-state
	// flash appeared between page mount and the first fetch landing.
	// `load()` still writes `loading = true` before its first await, so
	// mid-navigation clears work as before.
	let loading = $state(true);
	// `showSkeleton` used to sit 100 ms behind `loading` to avoid flashing
	// skeleton bars on fast loads. Retired 2026-07-26 because ResourceList
	// received `loading={showSkeleton}` (not the real `loading` state), so
	// during those 100 ms it saw `loading=false && items=[]` and rendered
	// the empty-state ("Folder is empty") — the flash Ed reported. Pass
	// the real `loading` instead; the skeleton renders instantly for
	// slow loads and instantly-disappears for fast loads (users don't
	// perceive a sub-100 ms frame flip).
	let error = $state<string | null>(null);
	let fileInput = $state<HTMLInputElement | null>(null);
	let uploading = $state(false);
	let uploadAbort: AbortController | null = null;

	interface ActionTarget {
		id: string;
		name: string;
		kind: ItemType;
	}
	let moveOpen = $state(false);
	let moveMode = $state<'move' | 'copy'>('move');
	let shareOpen = $state(false);
	let actionTarget = $state<ActionTarget | null>(null);
	let moveItems = $state<ActionTarget[] | null>(null);
	let conflictDialogOpen = $state(false);
	let conflictAnalysis = $state<UploadPreflightAnalysis | null>(null);
	let conflictResolver: ((resolutions: Record<string, ConflictResolution> | null) => void) | null =
		null;

	function promptUploadConflicts(
		analysis: UploadPreflightAnalysis,
		signal: AbortSignal
	): Promise<Record<string, ConflictResolution> | null> {
		if (signal.aborted) return Promise.resolve(null);
		return new Promise((resolve) => {
			const settle = (value: Record<string, ConflictResolution> | null) => {
				signal.removeEventListener('abort', onAbort);
				conflictDialogOpen = false;
				conflictResolver = null;
				resolve(value);
			};
			const onAbort = () => settle(null);
			signal.addEventListener('abort', onAbort, { once: true });
			conflictAnalysis = analysis;
			conflictResolver = settle;
			conflictDialogOpen = true;
		});
	}

	// Favorite / shared state now lives inline on every `FileItem` /
	// `FolderItem` DTO (`is_favorite`, `is_shared` — see
	// `frontend/src/lib/api/types.ts`). Populated by the backend
	// listing SQL (per-row `EXISTS`) and single-item enrichment
	// helper. The row-badge snippet and star gate read these
	// fields directly; the toggle path mutates the item in place
	// inside `orderedItems`. No more `SvelteSet` shadowing.

	function openMove(kind: ItemType, id: string, name: string) {
		actionTarget = { id, name, kind };
		moveItems = null;
		moveMode = 'move';
		moveOpen = true;
	}
	function openCopy(kind: ItemType, id: string, name: string) {
		actionTarget = { id, name, kind };
		moveItems = null;
		moveMode = 'copy';
		moveOpen = true;
	}
	function openShare(kind: ItemType, id: string, name: string) {
		actionTarget = { id, name, kind };
		shareOpen = true;
	}

	// Server-authoritative `is_favorite` lives on every `FileItem` /
	// `FolderItem` DTO. The flip, the server call, the revert on failure and
	// the cross-page broadcast all live in `listActions.toggleFavorite`,
	// called from `rlOnFavorite` with the row object itself — the item in
	// `orderedItems` IS the reactive state, so the helper's in-place mutation
	// is what repaints the star. There is no shadow set.

	// Bumped on every load; a stale in-flight response checks this before it
	// writes state, so a fast navigation can't be clobbered by an older fetch.
	let loadSeq = 0;

	/**
	 * Load the current folder's listing.
	 *
	 * @param reset  Fresh load (folder nav / sort change / manual reload):
	 *               clears cursor+accumulator, redoes canonicalization +
	 *               breadcrumbs, then fetches page 1.
	 *
	 *               Append (from `loadMore()` on scroll-bottom): skips
	 *               preconditions, fetches the NEXT page using the stored
	 *               cursor and appends to `listing`+`orderedItems`.
	 *
	 * Server-side sort: `orderBy=sortField, reverse=reversed` are passed on
	 * every page request so items arrive already in the requested order —
	 * client-side sort was removed and `rlItems` reads `orderedItems`
	 * verbatim. Sort/group changes trigger `load(true)` via `$effect`.
	 */
	async function load(reset: boolean = true) {
		error = null;
		const seq = ++loadSeq;

		let folderId: string;
		if (reset) {
			// External users have no home folder; send them to shared-with-me.
			if (session.isExternalUser && pathSegments.length === 0) {
				await goto(resolve('/shared-with-me'), { replaceState: true });
				return;
			}
			const home = await session.loadHomeFolder();

			// Canonicalize bare `/files` → `/files/<last-chosen-drive-root>` (or
			// the default drive's root when there's no memory yet). Keeps the URL
			// explicit, the breadcrumb populated, and the drive picker correctly
			// highlighted. The DrivePicker writes `oxi-last-drive-root` on click.
			if (pathSegments.length === 0) {
				const last =
					typeof localStorage !== 'undefined' ? localStorage.getItem('oxi-last-drive-root') : null;
				const target = last ?? home;
				if (target) {
					await goto(resolve(`/files/${target}`), { replaceState: true });
					return;
				}
			}

			const resolvedId = pathSegments.at(-1) ?? home;
			if (!resolvedId) {
				error = t('files.no_home', 'No home folder available.');
				return;
			}
			folderId = resolvedId;
			currentId = folderId;
			filesStore.currentFolder = folderId;

			// Reset paging state: previous folder's cursor is meaningless
			// on the new folder — must clear or the first append would
			// paginate the OLD folder's next-page slice.
			//
			// `listing` / `orderedItems` are deliberately NOT cleared —
			// the previous folder's rows stay on screen during the (~25 ms)
			// fetch, then the response handler swaps in the new folder's
			// content atomically. Stale-while-revalidate for the inter-
			// folder case (Ed 2026-07-26: the pre-refactor clear-then-
			// fetch-then-render sequence flashed either the SkeletonList
			// or the "Folder is empty" empty-state for the fetch window,
			// depending on which arm ResourceList happened to render for
			// the empty-loading state; neither is useful for a 25 ms
			// transition). First-mount (no previous content) still hits
			// the skeleton correctly because `orderedItems` defaults `[]`
			// and `loading` defaults `true` — the empty-loading arm
			// gates on that.
			loading = true;
			pageCursor = undefined;

			// Legacy path-chain URLs canonicalize to the single-id form on
			// load. `/files/A/B/C` still resolves (router matches `[...path]`)
			// but the URL bar and any subsequent bookmark reflects the
			// canonical `/files/C` — see 2026-07-26 URL-format discussion.
			// `replaceState` (not `pushState`) so the back button doesn't
			// gain a spurious entry.
			if (pathSegments.length > 1 && typeof window !== 'undefined') {
				window.history.replaceState({}, '', resolve(`/files/${folderId}`));
			}

			// Resolve the current folder's drive_id via the ancestors
			// response — every `FolderAncestor` carries `drive_id`, so
			// the shared `<FolderBreadcrumb>`'s in-flight call is the
			// same round-trip we'd otherwise duplicate here. The
			// `ancestorsInflight` dedup map inside `getFolderAncestors`
			// means this second caller gets the same promise, not a
			// second HTTP request — the extra `getFolder(folderId)`
			// that used to fire here is gone (2026-07-26 UX pass on
			// /files load traffic).
			void getFolderAncestors(folderId)
				.then((chain) => {
					if (seq !== loadSeq) return;
					const leaf = chain.ancestors.at(-1);
					if (leaf) currentFolderDriveId = leaf.drive_id;
				})
				.catch(() => {
					// Fallback chain in `currentDrive` still gives us a
					// best-effort drive resolution (listing.folders[0].drive_id,
					// then drivesStore lookup by root-folder id).
				});
		} else {
			// Append path: reuse `currentId`. `pageCursor === undefined` means
			// we've already reached the last page; treat as no-op.
			if (!currentId || pageCursor === undefined) return;
			folderId = currentId;
		}

		try {
			const page = await fetchFolderPage(folderId, {
				orderBy: sortField,
				reverse: reversed,
				cursor: reset ? undefined : pageCursor
			});
			if (seq !== loadSeq) return; // superseded by a newer navigation
			if (reset) {
				listing = {
					folders: page.folders,
					files: page.files
				};
				orderedItems = page.items;
			} else {
				listing = {
					folders: [...listing.folders, ...page.folders],
					files: [...listing.files, ...page.files]
				};
				orderedItems = [...orderedItems, ...page.items];
			}
			pageCursor = page.nextCursor;
			error = null;
		} catch (e) {
			if (seq !== loadSeq) return;
			const status = (e as { status?: number })?.status;
			error =
				status === 403
					? t('errors.forbidden', 'Could not load files')
					: e instanceof Error
						? e.message
						: String(e);
		} finally {
			if (seq === loadSeq && reset) {
				loading = false;
			}
		}
	}

	/**
	 * Fetch and append the next page. Invoked by ResourceList's
	 * IntersectionObserver when the bottom sentinel enters the viewport.
	 * The `loadingMore` guard collapses a double-fire (the observer can
	 * tick twice on the same intersection edge).
	 */
	async function loadMore() {
		if (loadingMore || pageCursor === undefined) return;
		loadingMore = true;
		try {
			await load(false);
		} finally {
			loadingMore = false;
		}
	}

	/** Data changed — drop cached listings and reload the current folder fresh. */
	async function reload() {
		invalidateFolderCache();
		await load(true);
	}

	/**
	 * Reload + populate the "new elements" swimlane with anything that
	 * appeared on page 1 after the mutation.
	 *
	 * Called from mutation paths that ADD items (upload / dropped tree /
	 * create-folder). Renames, deletes, moves use plain `reload()`
	 * — nothing new to hoist.
	 */
	async function reloadAndTrackNew(): Promise<void> {
		const before = new SvelteSet<string>();
		for (const it of orderedItems) before.add(it.id);
		await reload();
		// `reload()` resets `pageCursor` + fetches page 1 fresh, so
		// `orderedItems` is now the freshly-loaded page. Every id that
		// wasn't there before this reload joins the swimlane.
		newlyAdded.clear();
		for (const it of orderedItems) if (!before.has(it.id)) newlyAdded.add(it.id);
		// Scroll the page back to the top so the freshly-hoisted "New
		// elements" swimlane is visible without the user having to hunt
		// for it — the whole point of the swimlane is to confirm "your
		// upload landed". Only fires when we actually detected new items,
		// so a bare reload doesn't yank the user's scroll position.
		// Smooth scroll for the visual continuity — instant would feel
		// like the page reloaded. `scrollTo` at (0, 0) is a no-op if
		// the user was already at the top; no jitter cost.
		if (newlyAdded.size > 0 && typeof window !== 'undefined') {
			window.scrollTo({ top: 0, behavior: 'smooth' });
		}
	}

	// ── Live folder updates (message bus) ────────────────────────────
	// Subscribe to `folder:{currentId}` and refresh when THIS session's
	// tabs, another tab of the same user, or another user with a share
	// mutates something in this folder. Refetch is coalesced through
	// `reloadScheduled` so a burst of events (multi-file upload) collapses
	// to a single fetch.
	//
	// Actor-echo skip was REMOVED: previously we skipped events whose
	// `actor` equalled `session.user.id`, on the assumption "this tab
	// already updated its state via the local mutation path". That is
	// true for the ACTIVE tab, but it also silenced updates from OTHER
	// TABS of the same user. Since `reload()` is idempotent (replaces
	// `listing.files` with the same server state) the extra fetch on
	// self-authored events costs one round-trip (~30 ms locally, never
	// visible) and gains multi-tab correctness. The `reloadScheduled`
	// coalescer already prevents redundant work when the local mutation
	// path and the bus event race.
	//
	// See `docs/architecture/message-bus-and-notifications.md § D` and the `useFolderTopic`
	// composable for the wiring.
	let reloadScheduled = false;
	function scheduleLiveReload(_actor: string): void {
		if (reloadScheduled) return;
		reloadScheduled = true;
		// Coalesce a burst; 100 ms is enough for the tail of a multi-
		// event upload without feeling laggy.
		setTimeout(() => {
			reloadScheduled = false;
			void reload();
		}, 100);
	}
	useFolderTopic(() => currentId, {
		onFileCreated: (d) => scheduleLiveReload(d.actor),
		onFileRenamed: (d) => scheduleLiveReload(d.actor),
		onFileMoved: (d) => scheduleLiveReload(d.actor),
		onFileDeleted: (d) => scheduleLiveReload(d.actor),
		onFolderCreated: (d) => scheduleLiveReload(d.actor),
		onFolderRenamed: (d) => scheduleLiveReload(d.actor),
		onFolderMoved: (d) => scheduleLiveReload(d.actor),
		onFolderDeleted: (d) => {
			// Two cases fanned out from the server-side publish:
			//   * `d.folder_id !== currentId` — a SUBFOLDER of the
			//     current view was deleted. Refetch the listing so
			//     the row disappears (existing behavior).
			//   * `d.folder_id === currentId` — the VIEWED folder
			//     itself just got trashed. The FolderService trashes
			//     the subtree (soft-delete cascade); staying here
			//     would show a zombie view. Toast + navigate to
			//     `/files`, same UX as `onRevoked` for grant
			//     eviction. See `TrashService::move_to_trash` and
			//     `docs/architecture/message-bus-and-notifications.md § Status` for the
			//     dual-topic publish rationale.
			if (d.folder_id === currentId) {
				ui.notify(t('files.folder_was_deleted', 'This folder was moved to trash.'), 'warning');
				busLog.warn('viewed folder was deleted', { folder_id: d.folder_id });
				void goto(resolve('/files'));
				return;
			}
			scheduleLiveReload(d.actor);
		},
		onRevoked: (params) => {
			// The subscription is already gone server-side. Notify the
			// user and send them back to their home so they don't sit
			// on a stale folder view with no way to know why updates
			// stopped.
			ui.notify(
				t('files.folder_access_revoked', 'Your access to this folder was revoked.'),
				'warning'
			);
			busLog.warn('folder access revoked', { topic: params.topic, reason: params.reason });
			void goto(resolve('/files'));
		},
		onReconnect: () => {
			// WS reconnected after a prior disconnect — any bus events
			// published during the outage window were dropped by the
			// in-memory bus (no replay). Force a refetch so the listing
			// catches up with the server-authoritative state. Goes
			// through the same `scheduleLiveReload` coalescer as event-
			// driven refreshes so a burst of reconnects (rare, but the
			// circuit breaker can produce one) collapses to a single
			// fetch. See `project_message_bus_reconnect_gap` memory.
			busLog.warn('reconnected — refetching folder');
			scheduleLiveReload('reconnect');
		}
	});

	function openFolder(folder: FolderItem) {
		// Canonical single-id URL. Legacy `/files/A/B/C` still resolves
		// (canonicalize-on-load rewrites it inside `load()`), but new
		// navigation lands directly on `/files/{id}`.
		goto(resolve(`/files/${folder.id}`));
	}

	async function onNewFolder() {
		await promptDialog({
			title: t('files.new_folder', 'New folder'),
			placeholder: t('files.new_folder_prompt', 'New folder name'),
			confirmText: t('common.create', 'Create'),
			// Inline-error UX — e.g. "An item with that name is already
			// there" renders in the dialog and the user can edit the
			// name and retry without losing their typing. See
			// `frontend/AGENTS.md § Dialog error UX`.
			action: async (name) => {
				if (!name) return;
				await createFolder(name, currentId);
				await reloadAndTrackNew();
				// Vanish-warning: user just made a `.folder` and it's
				// already hidden by their preference — otherwise the new
				// folder would appear to have not been created. Third hook
				// point in the "creating a dotfile while hide is on" family
				// (upload + rename cover the other two).
				if (preferences.hideDotfiles && name.startsWith('.')) {
					ui.notify(
						t(
							'files.new_folder_dotfile_hidden',
							{ name },
							"Created folder '{{name}}' — hidden by your dotfile preference."
						),
						'info'
					);
				}
			}
		});
	}

	// Upload at most this many files concurrently. Kept low so we stay well under
	// the browser's ~6 connections-per-host budget — leaving headroom for the
	// session-refresh/poll requests and (for genuinely huge files) a delta worker,
	// which itself opens several connections. Over-subscribing here is what made
	// small uploads queue until the watchdog cancelled them ("stuck at N%").
	const UPLOAD_CONCURRENCY = 2;

	/** Outer backstop deadline (ms). The plain-upload path already self-aborts on
	 *  a stalled connection (see `uploadFileWithProgress`); this only catches a
	 *  wedged delta worker or by-hash request so a lane can never hang forever. */
	const FILE_BACKSTOP_MS = 4 * 60_000;

	/** Reject after `ms` if `p` hasn't settled. */
	function withTimeout<T>(p: Promise<T>, ms: number): Promise<T> {
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => reject(new Error('upload timed out')), ms);
			p.then(
				(v) => {
					clearTimeout(timer);
					resolve(v);
				},
				(e) => {
					clearTimeout(timer);
					reject(e);
				}
			);
		});
	}

	type ResolvedTransferItem =
		| {
				mode: 'create';
				file: File;
				folderId: string | null;
				onConflict: 'fail' | 'rename';
		  }
		| {
				mode: 'replace';
				file: File;
				folderId: string | null;
				fileId: string;
				expectedHash: string;
		  };

	function isNonRetryableUploadError(err: unknown): boolean {
		const typed = err as { isQuota?: boolean; status?: number } | null;
		if (!typed) return false;
		if (typed.isQuota) return true;
		return typed.status === 403 || typed.status === 409 || typed.status === 412;
	}

	/**
	 * Upload or replace one file through the best available path, returning the
	 * bytes saved by deduplication (0 when the body was sent in full). Order:
	 *   1. Instant by-hash create/replace — zero bytes when `ownedHash` is set.
	 *   2. Delta upload — sub-file CDC dedup for large files (>= 8 MB).
	 *   3. Plain byte upload / PUT `/content` — fallback when neither applies.
	 * Throws on a hard failure; `412`/`409`/`403`/`507` errors stop retries.
	 */
	async function uploadOneFile(
		item: ResolvedTransferItem,
		report: (frac: number) => void,
		ownedHash: string | null,
		signal?: AbortSignal
	): Promise<number> {
		if (signal?.aborted) throw signal.reason ?? new Error('upload cancelled');
		if (item.mode === 'replace') {
			const dedup =
				(ownedHash
					? await instantReplaceOwned(item.fileId, item.file, ownedHash, item.expectedHash)
					: null) ??
				(await tryDeltaUpload(item.file, item.folderId, (pct) => report(pct / 100), signal, {
					fileId: item.fileId,
					expectedHash: item.expectedHash
				}));
			if (signal?.aborted) throw signal.reason ?? new Error('upload cancelled');
			if (dedup) {
				if (!dedup.ok) throwFromDedupAnswer(dedup, `/api/files/${item.fileId}/content`);
				return dedup.savedBytes ?? 0;
			}
			await replaceFileContentWithProgress(item.fileId, item.file, report, signal, {
				expectedHash: item.expectedHash
			});
			return 0;
		}

		const conflictOpts =
			item.onConflict === 'rename' ? { onConflict: 'rename' as const } : undefined;
		const dedup =
			(ownedHash && item.folderId
				? await instantUploadOwned(item.folderId, item.file, ownedHash, conflictOpts)
				: null) ??
			(await tryDeltaUpload(
				item.file,
				item.folderId,
				(pct) => report(pct / 100),
				signal,
				conflictOpts
			));
		if (signal?.aborted) throw signal.reason ?? new Error('upload cancelled');
		if (dedup) {
			if (!dedup.ok) throwFromDedupAnswer(dedup, '/api/files/by-hash');
			return dedup.savedBytes ?? 0;
		}
		await uploadFileWithProgress(item.folderId, item.file, report, signal, conflictOpts);
		return 0;
	}

	/**
	 * Upload or replace one file, retrying once on a transient failure. Quota,
	 * authorization, name conflict, and CAS 412 errors are never retried.
	 */
	async function uploadWithRetry(
		item: ResolvedTransferItem,
		report: (frac: number) => void,
		ownedHash: string | null,
		signal?: AbortSignal
	): Promise<number> {
		try {
			return await withTimeout(uploadOneFile(item, report, ownedHash, signal), FILE_BACKSTOP_MS);
		} catch (e) {
			if (signal?.aborted || isNonRetryableUploadError(e)) throw e;
			report(0); // reset this file's progress for the second attempt
			return await withTimeout(uploadOneFile(item, report, ownedHash, signal), FILE_BACKSTOP_MS);
		}
	}

	/**
	 * Probe whether a file's content can actually be read. FIFOs / sockets /
	 * device files — e.g. the `supervise/control` named pipes in a copied
	 * s6/runit service tree — report a size but BLOCK FOREVER on read; uploading
	 * one would hang its lane until the watchdog (~30 s). We read only the first
	 * chunk, raced against a short timeout: a normal file (even 0-byte) yields
	 * immediately, a pipe stalls and is reported unreadable so we can skip it fast.
	 */
	async function isReadable(file: File, timeoutMs = 3000): Promise<boolean> {
		if (typeof file.stream !== 'function') return true; // can't probe → let the watchdog catch it
		let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
		let timer: ReturnType<typeof setTimeout> | undefined;
		try {
			reader = file.stream().getReader();
			const firstChunk = reader.read().then(() => true);
			const timedOut = new Promise<false>((res) => {
				timer = setTimeout(() => res(false), timeoutMs);
			});
			return await Promise.race([firstChunk, timedOut]);
		} catch {
			return false; // read threw → not a normal, uploadable file
		} finally {
			clearTimeout(timer);
			reader?.cancel().catch(() => {});
		}
	}

	/** Map `fn` over `items` with at most `limit` concurrent calls, preserving order. */
	async function mapLimit<T, R>(
		items: T[],
		limit: number,
		fn: (item: T) => Promise<R>
	): Promise<R[]> {
		const out = new Array<R>(items.length);
		let next = 0;
		const worker = async () => {
			while (next < items.length) {
				const i = next++;
				out[i] = await fn(items[i]);
			}
		};
		await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
		return out;
	}

	/** Split items into the readable ones and the unreadable (FIFO/socket/…) ones. */
	async function partitionReadable<T>(
		items: T[],
		fileOf: (item: T) => File
	): Promise<{ readable: T[]; skipped: T[] }> {
		const ok = await mapLimit(items, 24, (it) => isReadable(fileOf(it)));
		const readable: T[] = [];
		const skipped: T[] = [];
		items.forEach((it, i) => (ok[i] ? readable : skipped).push(it));
		return { readable, skipped };
	}

	/**
	 * Upload `items` ({file, folderId}) with bounded concurrency, a per-file
	 * deadline and live aggregate progress. A stuck or failing file no longer
	 * freezes the batch: it blocks only its own lane (the rest keep going), is
	 * retried once, and only then counted as failed. Quota exhaustion stops the
	 * run early. Returns the bytes deduplicated and the count of files that failed.
	 */
	async function uploadAll(
		items: ResolvedTransferItem[],
		nid: number,
		label: (done: number) => string,
		signal: AbortSignal,
		precomputedHashes?: ReadonlyMap<File, string>
	): Promise<{ savedBytes: number; failures: number; firstError: unknown; completed: number }> {
		if (signal.aborted) return { savedBytes: 0, failures: 0, firstError: undefined, completed: 0 };
		const total = items.length;
		const owned = await resolveOwnedHashes(
			items.map((it) => it.file),
			precomputedHashes
		);
		const frac = new Array<number>(total).fill(0);
		let progressSum = 0;
		let savedBytes = 0;
		let failures = 0;
		let firstError: unknown = undefined;
		let completed = 0;
		let next = 0;

		const refresh = () => {
			ui.updateProgress(
				nid,
				Math.round((progressSum / total) * 100),
				label(Math.round(progressSum))
			);
		};

		const worker = async () => {
			while (next < total) {
				if (signal.aborted) return;
				const i = next++;
				const item = items[i];
				const report = (f: number) => {
					if (!Number.isNaN(f)) {
						const updated = Math.min(1, f);
						progressSum += updated - frac[i];
						frac[i] = updated;
					}
					refresh();
				};
				try {
					savedBytes += await uploadWithRetry(item, report, owned.get(item.file) ?? null, signal);
					completed++;
				} catch (e) {
					if (signal.aborted) return;
					failures++;
					// Hold on to the first error so `finishUpload` can surface its
					// specific reason (e.g. "Not enough space.") on the bell
					// instead of a generic "Upload failed". Pre-fix the error_type
					// the server shipped was dropped at `uploadFileWithProgress`,
					// collapsing every reason into the same opaque toast.
					if (firstError === undefined) firstError = e;
					// A full disk won't recover within this batch — stop pulling new
					// work so we don't fire hundreds of doomed uploads.
					if ((e as { isQuota?: boolean } | null)?.isQuota) next = total;
				} finally {
					if (!signal.aborted) {
						progressSum += 1 - frac[i];
						frac[i] = 1;
						refresh();
					}
				}
			}
		};

		await Promise.all(Array.from({ length: Math.min(UPLOAD_CONCURRENCY, total) }, worker));
		return { savedBytes, failures, firstError, completed };
	}

	/** Resolve the upload's bell notification: success, partial, skipped, or failure.
	 *  `total` is the count of *readable* files actually attempted; `skipped` is the
	 *  non-regular files (FIFOs/sockets/…) that were filtered out before uploading;
	 *  `unchangedSkipped` counts identical/user-skipped conflict items. */
	function finishUpload(
		nid: number,
		savedBytes: number,
		failures: number,
		total: number,
		skipped = 0,
		firstError: unknown = undefined,
		unchangedSkipped = 0
	) {
		const ok = total - failures;
		if (failures === 0 && skipped === 0) {
			if (unchangedSkipped > 0) {
				ui.finishProgress(
					nid,
					t(
						'files.uploaded_with_skipped',
						{ ok, skipped: unchangedSkipped },
						'{{ok}} uploaded · {{skipped}} unchanged skipped'
					),
					'success'
				);
			} else {
				ui.finishProgress(nid, uploadDoneMessage(savedBytes), 'success');
			}
		} else if (failures === 0) {
			// Every readable file uploaded; the rest were non-regular files
			// (FIFOs/sockets/devices) that can't be read and were skipped.
			ui.finishProgress(
				nid,
				t(
					'files.uploaded_skipped',
					{ ok, skipped },
					`${ok} uploaded · ${skipped} skipped (not regular files)`
				),
				ok > 0 ? 'success' : 'warning'
			);
		} else if (ok > 0) {
			// Partial failure — show counts + the first failure's reason so a
			// user with "3 uploaded, 2 failed" sees whether it was quota, perms,
			// or something else, without having to open DevTools.
			const partialBase = t(
				'files.uploaded_partial',
				{ ok, failed: failures },
				`${ok} uploaded, ${failures} failed`
			);
			const reason = firstError === undefined ? '' : ` — ${errorMessage(firstError)}`;
			ui.finishProgress(nid, `${partialBase}${reason}`, 'warning');
		} else {
			// Full failure — surface the specific reason the server shipped
			// (`errorMessage` returns the friendly i18n copy for
			// `error_type: "QuotaExceeded"` et al, or the server's own
			// `message` for unmapped error_types). Falls back to the generic
			// "Upload failed" when no error was captured (shouldn't happen on
			// this code path, but defensive).
			const msg =
				firstError === undefined
					? t('files.upload_failed', 'Upload failed')
					: errorMessage(firstError);
			ui.finishProgress(nid, msg, 'error');
		}
	}

	/** Final bell message for a fully-successful upload, noting deduplicated bytes. */
	function uploadDoneMessage(savedBytes: number): string {
		if (savedBytes <= 0) return t('files.uploaded', 'Upload complete');
		const mb = (savedBytes / (1024 * 1024)).toFixed(1);
		return t('files.uploaded_saved', { mb }, `Upload complete — ${mb} MB deduplicated`);
	}

	function uploadCancelledMessage(done: number, total: number): string {
		return done > 0
			? t(
					'files.upload_cancelled_partial',
					{ done, total },
					`Upload cancelled — ${done} of ${total} files uploaded`
				)
			: t('files.upload_cancelled', 'Upload cancelled');
	}

	/**
	 * Upload a batch of files into the current folder, reporting aggregate
	 * progress through a single bell notification with a progress bar.
	 */
	/**
	 * Cold-navigation upload guard.
	 *
	 * `currentId` starts `null` and is only populated inside `load()` AFTER
	 * `session.loadHomeFolder()` resolves (see the `$effect` at the bottom of
	 * this file that drives `load()`, and the assignment at `currentId =
	 * folderId` inside `load()`). The hidden `<input data-testid=
	 * "files-upload-file-input">` is unconditional in the template, so it's
	 * in the DOM the moment the page shell mounts — before `load()` has
	 * awaited its first HTTP round-trip.
	 *
	 * On a slow network / cold page / Playwright cold `page.goto` immediately
	 * followed by `setInputFiles`, `onchange` can fire while `currentId` is
	 * still `null`. Without this guard, `uploadBatch` / `uploadTree` post
	 * with `folderId: null` and the file silently lands in the caller's
	 * home root instead of the intended folder — a real user hitting Ctrl+U
	 * or dropping a file within ~100 ms of navigation hits the same window.
	 *
	 * The e2e reproduction: `tests/e2e/spa/files.spec.ts::"upload a file via
	 * the hidden file input"` flakes on CI where the mount→load round-trip
	 * outruns Playwright's file-input dispatch.
	 *
	 * Returns `true` when it's safe to proceed; `false` + a user-visible
	 * toast when the folder isn't ready.
	 */
	function guardUploadFolderReady(folderId: string | null): boolean {
		if (folderId !== null) return true;
		ui.notify(
			t('files.upload_folder_not_ready', 'Folder is still loading — please try again in a moment.'),
			'warning'
		);
		return false;
	}

	async function findChildFolderId(parentId: string, name: string): Promise<string | null> {
		let cursor: string | undefined;
		do {
			const page = await fetchFolderPage(parentId, { cursor, forceRefresh: true });
			const match = page.folders.find((f) => f.name === name);
			if (match) return match.id;
			cursor = page.nextCursor;
		} while (cursor);
		return null;
	}

	/**
	 * Unified upload entrypoint for file picks, folder picks, and drag/drop trees.
	 * Runs pre-upload comparison (`analyzeUploadCandidates`), auto-skips
	 * byte-identical files silently, opens `<UploadConflictDialog>` only when real
	 * conflicts occur, creates missing folders cleanly, and transfers remaining files.
	 */
	async function uploadEntries(rawEntries: DroppedEntry[], targetId: string | null = null) {
		if (rawEntries.length === 0) return;
		const destination = targetId ?? currentId;
		if (!guardUploadFolderReady(destination)) return;
		uploading = true;
		// Arm the reload-guard + persist a "batch in flight" marker so a
		// page refresh mid-upload prompts "Leave site?" and recovers on mount.
		acquireUploadGuard();
		const batchDescription =
			rawEntries.length === 1
				? rawEntries[0].file.name
				: t('files.n_files_batch', { n: rawEntries.length }, `${rawEntries.length} files`);
		const batchHandle = markUploadStarted(batchDescription, destination);
		const ctl = new AbortController();
		uploadAbort = ctl;
		const nid = ui.startProgress(
			t(
				'files.uploading_n',
				{ done: 0, total: rawEntries.length },
				`Uploading 0/${rawEntries.length} files…`
			),
			'cloud-upload-alt',
			undefined,
			() => ctl.abort()
		);
		try {
			// Filter out non-regular files (FIFOs/sockets/devices) up front so they
			// neither create empty folders nor hang a worker lane on read.
			const { readable, skipped } = await partitionReadable(rawEntries, (e) => e.file);
			if (readable.length === 0) {
				finishUpload(nid, 0, 0, 0, skipped.length);
				return;
			}

			const analysis = await analyzeUploadCandidates(destination as string, readable, {
				signal: ctl.signal,
				onHashProgress: (done, hashTotal) => {
					ui.updateProgress(
						nid,
						0,
						t(
							'files.comparing_n',
							{ done, total: hashTotal },
							`Comparing ${done}/${hashTotal} files…`
						)
					);
				}
			});
			if (ctl.signal.aborted) {
				ui.finishProgress(nid, t('files.upload_cancelled', 'Upload cancelled'), 'warning');
				return;
			}

			// 100% unchanged: skip silently without modal or upload traffic.
			if (
				analysis.conflicts.length === 0 &&
				analysis.newEntries.length === 0 &&
				analysis.identicalEntries.length > 0
			) {
				if (skipped.length === 0) {
					ui.finishProgress(
						nid,
						t(
							'files.upload_up_to_date',
							{ n: analysis.identicalEntries.length },
							'Everything is already up to date — {{n}} unchanged file(s) skipped'
						),
						'info'
					);
				} else {
					finishUpload(nid, 0, 0, 0, skipped.length, undefined, analysis.identicalEntries.length);
				}
				return;
			}

			let resolutions: Record<string, ConflictResolution> = {};
			if (analysis.conflicts.length > 0) {
				const chosen = await promptUploadConflicts(analysis, ctl.signal);
				if (!chosen || ctl.signal.aborted) {
					ui.finishProgress(nid, t('files.upload_cancelled', 'Upload cancelled'), 'warning');
					return;
				}
				resolutions = chosen;
			}

			const plan = buildExecutionPlan(analysis, resolutions);
			const skippedUserFacing = plan.skippedIdenticalCount + plan.skippedConflictCount;
			if (plan.transfers.length === 0) {
				if (skipped.length > 0) {
					finishUpload(nid, 0, 0, 0, skipped.length, undefined, skippedUserFacing);
				} else {
					ui.finishProgress(
						nid,
						t(
							'files.upload_up_to_date',
							{ n: skippedUserFacing },
							'Everything is already up to date — {{n}} unchanged file(s) skipped'
						),
						'info'
					);
				}
				return;
			}

			// Reuse preflight-resolved existing folders and create only missing ones
			// top-down so child creations never race their parent.
			// eslint-disable-next-line svelte/prefer-svelte-reactivity
			const dirIds = new Map<string, string | null>([
				['', destination],
				...analysis.existingFolders
			]);
			for (const dir of plan.foldersToCreate) {
				if (ctl.signal.aborted) break;
				const parentId = dirIds.get(dir.parentRelDir) ?? destination;
				try {
					const created = await createFolder(
						dir.name,
						parentId,
						dir.onConflict === 'rename' ? { onConflict: 'rename' } : undefined
					);
					dirIds.set(dir.relativePath, created.id);
				} catch (err) {
					if (
						dir.onConflict === 'fail' &&
						parentId &&
						(err as { status?: number } | null)?.status === 409
					) {
						const existingId = await findChildFolderId(parentId, dir.name);
						if (existingId) {
							dirIds.set(dir.relativePath, existingId);
							continue;
						}
					}
					throw err;
				}
			}

			const resolvedTransfers: ResolvedTransferItem[] = plan.transfers.map((tr) =>
				tr.mode === 'replace'
					? {
							mode: 'replace',
							file: tr.file,
							folderId: tr.folderId,
							fileId: tr.fileId,
							expectedHash: tr.expectedHash
						}
					: {
							mode: 'create',
							file: tr.file,
							folderId: dirIds.get(tr.parentRelDir) ?? destination,
							onConflict: tr.onConflict
						}
			);

			const total = resolvedTransfers.length;
			const label = (done: number) =>
				total === 1
					? t(
							'files.uploading_file',
							{ name: resolvedTransfers[0].file.name },
							`Uploading ${resolvedTransfers[0].file.name}…`
						)
					: t('files.uploading_n', { done, total }, `Uploading ${done}/${total} files…`);

			const { savedBytes, failures, firstError, completed } = await uploadAll(
				resolvedTransfers,
				nid,
				label,
				ctl.signal,
				plan.precomputedHashes
			);
			if (ctl.signal.aborted) {
				ui.finishProgress(nid, uploadCancelledMessage(completed, total), 'warning');
			} else {
				finishUpload(
					nid,
					savedBytes,
					failures,
					total,
					skipped.length,
					firstError,
					skippedUserFacing
				);
			}
			await reloadAndTrackNew();
			// Storage usage changed server-side — pull the fresh figure so the
			// storage bar reflects the uploaded/replaced delta.
			void session.refresh();
			if (preferences.hideDotfiles) {
				const hidden = resolvedTransfers.filter((tr) => tr.file.name.startsWith('.')).length;
				if (hidden > 0) {
					ui.notify(
						t(
							'files.upload_dotfile_hidden',
							{ n: hidden },
							'{{n}} file(s) uploaded but hidden by your dotfile preference.'
						),
						'info'
					);
				}
			}
		} catch (err) {
			if (ctl.signal.aborted) {
				ui.finishProgress(nid, t('files.upload_cancelled', 'Upload cancelled'), 'warning');
			} else {
				ui.finishProgress(nid, errorMessage(err), 'error');
			}
		} finally {
			if (uploadAbort === ctl) uploadAbort = null;
			conflictDialogOpen = false;
			conflictResolver = null;
			uploading = false;
			markUploadFinished(batchHandle);
			releaseUploadGuard();
		}
	}

	async function onUpload(e: Event) {
		const input = e.target as HTMLInputElement;
		if (!input.files?.length) return;
		await uploadEntries(Array.from(input.files).map((file) => ({ file, relativePath: file.name })));
		input.value = '';
	}

	/**
	 * OS files dropped somewhere in `/files`.
	 *
	 * `targetId` is the folder the user AIMED at — a folder row or a
	 * breadcrumb crumb — and `null` means they dropped on the view at large,
	 * which lands in the current folder. That is the file-manager convention:
	 * a hovered folder is the destination, everything else is "here".
	 */
	async function onDrop(e: DragEvent, targetId: string | null = null) {
		e.preventDefault();
		const dt = e.dataTransfer;
		if (!dt) return;
		// A dropped folder isn't expanded into `.files`, so the shared reader
		// walks the dropped entry tree (webkitGetAsEntry) when one is present;
		// flat files simply become 1-segment relative paths in `uploadEntries`.
		const { tree, files } = await readDroppedUpload(dt);
		const entries = tree ?? files.map((file) => ({ file, relativePath: file.name }));
		if (entries.length) await uploadEntries(entries, targetId);
	}

	/**
	 * Page-wide OS drag/drop safety net.
	 *
	 * `ResourceList` wires system-drop handlers on `.rl-root`, so a drop
	 * on the list surface hits `onDrop` correctly. But `.rl-root` doesn't
	 * cover the whole viewport — dropping OS files on the title strip,
	 * the outer margin, or any gap around the list would either be
	 * ignored (bad UX) or opened as a top-level navigation by the
	 * browser (data-loss-esque: the tab replaces the app with the
	 * dropped file). Both `dragover` and `drop` are captured at window
	 * level here so anywhere on the `/files` page accepts the drop.
	 *
	 * The two `defaultPrevented` guards below defer to `.rl-root`'s
	 * handler when the drop lands there: ResourceList's handlers
	 * already `preventDefault`, so a bubbling window listener sees
	 * `defaultPrevented === true` and skips — no double-upload.
	 */
	function onWindowDragOver(e: DragEvent) {
		if (!e.dataTransfer?.types?.includes('Files')) return;
		if (e.defaultPrevented) return;
		// preventDefault on `dragover` is what tells the browser "this
		// element accepts drops" — without it, `drop` never fires and
		// the OS shows the "no-drop" cursor over the page's margins.
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
	}
	function onWindowDrop(e: DragEvent) {
		if (!e.dataTransfer?.types?.includes('Files')) return;
		// Force-clear the overlay counter regardless of who handles the
		// drop — .rl-root's inner handler doesn't touch the page-level
		// counter and a stray unbalanced dragenter would otherwise
		// leave the overlay stuck on.
		pageSystemDragDepth = 0;
		if (e.defaultPrevented) return;
		onDrop(e);
	}

	/**
	 * Page-wide drop-state trigger: is an OS-file drag in flight anywhere
	 * over this page?
	 *
	 * Window-level and not a counter on the list, because the area that
	 * ACCEPTS a drop is the whole page — the title strip and the outer
	 * margins upload too (see `onWindowDragOver`/`onWindowDrop` above), so
	 * a trigger scoped to `.rl-root` would leave the cue off while the
	 * drop would still work.
	 *
	 * Same enter/leave-counter shape ResourceList uses internally —
	 * dragenter/leave chatter as the pointer moves between child
	 * elements would flicker a naive boolean, so we count.
	 * `drop`/`dragend` force-zero the counter to survive an
	 * unbalanced enter (e.g. drag cancelled by the user pressing Esc).
	 */
	let pageSystemDragDepth = $state(0);
	const pageSystemDropOver = $derived(pageSystemDragDepth > 0);
	function onWindowDragEnter(e: DragEvent) {
		if (!e.dataTransfer?.types?.includes('Files')) return;
		pageSystemDragDepth++;
	}
	function onWindowDragLeave(e: DragEvent) {
		if (!e.dataTransfer?.types?.includes('Files')) return;
		if (pageSystemDragDepth > 0) pageSystemDragDepth--;
	}
	function onWindowDragEnd() {
		pageSystemDragDepth = 0;
	}

	async function renameItem(kind: 'file' | 'folder', id: string, current: string) {
		await promptDialog({
			title: t('common.rename', 'Rename'),
			defaultValue: current,
			// Pre-select the filename stem — the extension survives
			// typing. Same decision as favorites/search/recent renames;
			// `'name'` mode selects everything before the last dot
			// (`report.pdf` → `report` selected, `.pdf` preserved).
			selectOnOpen: 'name',
			confirmText: t('common.save', 'Save'),
			// Inline-error UX via `action` — see
			// `frontend/AGENTS.md § Dialog error UX`.
			action: async (name) => {
				if (!name || name === current) return;
				if (kind === 'file') await renameFile(id, name);
				else {
					await renameFolder(id, name);
					rememberFolderName(id, name); // keep breadcrumbs current immediately
					// The trail renders names from its own `/ancestors`
					// fetch, which only re-runs when the folder id changes.
					// Renaming a CRUMB (now possible from its context menu)
					// changes no id, so without this the old label sits
					// there until the next navigation.
					breadcrumbToken++;
				}
				await reload();
				// Vanish-warning: the file didn't start with `.` before but
				// does now, AND the user has hide-dotfiles on → the row is
				// about to disappear from the grid. Toast so the operation
				// doesn't feel like a silent failure. Only fires on the
				// transition (`.env` renamed to `.env2` doesn't need the
				// nudge — it was already hidden). No toast when hide is off
				// because nothing vanished.
				if (preferences.hideDotfiles && name.startsWith('.') && !current.startsWith('.')) {
					ui.notify(
						t(
							'files.rename_dotfile_hidden',
							{ name },
							"Renamed to '{{name}}' — now hidden by your preference."
						),
						'info'
					);
				}
			}
		});
	}

	async function deleteItem(kind: 'file' | 'folder', id: string) {
		try {
			if (kind === 'file') await deleteFile(id);
			else {
				await deleteFolder(id);
				// Same reason as the rename above: a deleted ANCESTOR
				// leaves a trail pointing at folders that no longer
				// exist. Refetching collapses it to what is still
				// reachable.
				breadcrumbToken++;
			}
			await reload();
			void session.refresh();
		} catch (e) {
			errorToast(e);
		}
	}

	let viewerOpen = $state(false);
	let viewerFile = $state<FileItem | null>(null);

	/**
	 * `replaceState` is for the viewer's previous / next: stepping through a
	 * folder's photos swaps the entry instead of pushing one per photo, so
	 * Back still closes the viewer rather than walking back through them.
	 */
	function openFile(file: FileItem, replaceState = false) {
		// Drive the viewer from the URL (?file=<id>) so a preview is bookmarkable,
		// reload-restorable, and Back/Forward open/close it. The effect below
		// reflects the param into viewerOpen/viewerFile.
		const url = new URL(page.url);
		url.searchParams.set('file', file.id);
		// Same-origin URL object built from page.url (already resolved); resolve()
		// only accepts a route string, so it can't type a dynamic URL instance.
		// eslint-disable-next-line svelte/no-navigation-without-resolve
		void goto(url, { keepFocus: true, noScroll: true, replaceState });
	}

	// ── File-preview deep link (?file=<id>) ──────────────────────────────────
	// URL → viewer. Runs on navigation, on popstate (Back/Forward), and once the
	// listing for an initial deep link arrives. `untrack` stops it re-firing on
	// viewer-state changes, so a user-initiated close can't be re-opened here.
	$effect(() => {
		const fileId = page.url.searchParams.get('file');
		const files = listing.files;
		untrack(() => {
			if (!fileId) {
				if (viewerOpen) viewerOpen = false;
				return;
			}
			if (viewerOpen && viewerFile?.id === fileId) return;
			const f = files.find((x) => x.id === fileId);
			if (f) {
				viewerFile = f;
				viewerOpen = true;
			}
		});
	});

	// viewer → URL: when the user closes the viewer (X / Esc / backdrop), drop the
	// `?file=` param (replaceState, so closing doesn't add a history entry). Only
	// act on a genuine open→closed transition: on a cold deep link the viewer
	// starts closed *with* the param while the listing is still loading, and
	// stripping it there would race the URL→viewer effect above and the preview
	// would never open.
	let viewerWasOpen = false;
	$effect(() => {
		const open = viewerOpen;
		const hasParam = page.url.searchParams.get('file') !== null;
		untrack(() => {
			if (viewerWasOpen && !open && hasParam) {
				const url = new URL(page.url);
				url.searchParams.delete('file');
				// Same-origin URL object (see note above); resolve() can't type it.
				// eslint-disable-next-line svelte/no-navigation-without-resolve
				void goto(url, { keepFocus: true, noScroll: true, replaceState: true });
			}
			viewerWasOpen = open;
		});
	});

	// ── Multi-select + batch ────────────────────────────────────────────────
	// After the ResourceList migration the row-level selection UX (shift-
	// range, ctrl-toggle, anchor tracking, header select-all) lives inside
	// `<ResourceList>` and mirrors state OUT via `onselectionchange`. This
	// SvelteSet is the local reflection the batch action functions consume;
	// it stays a plain in-place `SvelteSet` (per benches ROUND11 §S2) so
	// batch buttons see the same set as the row template does.
	const selected = new SvelteSet<string>();

	function clearSelection() {
		selected.clear();
	}

	/**
	 * Download the whole selection as a single zip via POST /api/batch/download —
	 * folders are included (the old per-item loop silently skipped them). A lone
	 * file still streams directly so it keeps its original name/extension.
	 */
	/** Name for a server-zipped multi-item archive (matches the legacy format). */
	function batchZipName(): string {
		const stamp = new Date().toISOString().replace('T', ' ').replace(/\..*/, '').replace(/:/g, '-');
		return `oxicloud ${stamp}.zip`;
	}

	async function batchDownload() {
		const fileIds: string[] = [];
		const folderIds: string[] = [];
		// One O(M) pass over the listing instead of an O(N·M) `some` per id.
		const folderIdSet = new Set(listing.folders.map((f) => f.id));
		const fileIdSet = new Set(listing.files.map((f) => f.id));
		for (const id of selected) {
			if (folderIdSet.has(id)) folderIds.push(id);
			else if (fileIdSet.has(id)) fileIds.push(id);
		}
		if (fileIds.length === 0 && folderIds.length === 0) return;

		// Single file, no folders → direct download (preserves the real name).
		if (fileIds.length === 1 && folderIds.length === 0) {
			const file = listing.files.find((f) => f.id === fileIds[0]);
			if (file) {
				const a = document.createElement('a');
				a.href = fileDownloadUrl(file.id);
				a.download = file.name;
				document.body.appendChild(a);
				a.click();
				a.remove();
			}
			return;
		}

		const zipName = batchZipName();
		try {
			const res = await apiFetch('/api/batch/download', {
				method: 'POST',
				credentials: 'same-origin',
				headers: { 'Content-Type': 'application/json', ...getCsrfHeaders() },
				body: JSON.stringify({ file_ids: fileIds, folder_ids: folderIds })
			});
			if (!res.ok) throw new Error(`Server returned ${res.status}`);
			const blob = await res.blob();
			const url = URL.createObjectURL(blob);
			const a = document.createElement('a');
			a.href = url;
			a.download = zipName;
			document.body.appendChild(a);
			a.click();
			a.remove();
			URL.revokeObjectURL(url);
		} catch (e) {
			errorToast(e);
		}
	}

	/** Batch add the selection to favorites — single /api/favorites/batch call. */
	async function batchFavorites() {
		// Build an id → item index so the "already favorite" filter is
		// O(1) per selection member instead of an O(N·M) scan. Reused
		// after success to flip `is_favorite` in place on each row.
		// eslint-disable-next-line svelte/prefer-svelte-reactivity -- ephemeral local index, discarded before any reactive read
		const byId = new Map<string, FileItem | FolderItem>();
		for (const it of orderedItems) byId.set(it.id, it);
		const items = selectionTargets().filter((it) => !(byId.get(it.id)?.is_favorite ?? false));
		if (items.length === 0) {
			ui.notify(t('files.already_favorites', 'All selected items are already favorites'), 'info');
			clearSelection();
			return;
		}
		try {
			const res = await apiFetch('/api/favorites/batch', {
				method: 'POST',
				credentials: 'same-origin',
				headers: { 'Content-Type': 'application/json', ...getCsrfHeaders() },
				body: JSON.stringify({
					items: items.map((it) => ({ item_id: it.id, item_type: it.kind }))
				})
			});
			if (!res.ok) throw new Error(`Server returned ${res.status}`);
			for (const it of items) {
				const row = byId.get(it.id);
				if (row) row.is_favorite = true;
				// Same announcement the single-row toggle makes, so a page
				// holding derived rows (`/changes`) follows a batch star too.
				emitRowFlags({ id: it.id, is_favorite: true });
			}
			ui.notify(t('files.added_favorites', 'Added to favorites'), 'success');
			clearSelection();
		} catch (e) {
			errorToast(e);
		}
	}

	function selectionTargets(): ActionTarget[] {
		// One O(M) index build instead of an O(N·M) `find` per selected id.
		// Folders win id collisions, matching the old folder-first probe.
		// eslint-disable-next-line svelte/prefer-svelte-reactivity -- ephemeral local index, discarded before any reactive read
		const byId = new Map<string, ActionTarget>();
		for (const f of listing.files) byId.set(f.id, { id: f.id, name: f.name, kind: 'file' });
		for (const f of listing.folders) byId.set(f.id, { id: f.id, name: f.name, kind: 'folder' });
		return [...selected]
			.map((id) => byId.get(id) ?? null)
			.filter((x): x is ActionTarget => x !== null);
	}

	function batchMove() {
		const items = selectionTargets();
		if (items.length) {
			moveItems = items;
			moveMode = 'move';
			moveOpen = true;
		}
	}

	function batchCopy() {
		const items = selectionTargets();
		if (items.length) {
			moveItems = items;
			moveMode = 'copy';
			moveOpen = true;
		}
	}

	function onKeydown(e: KeyboardEvent) {
		const tag = (e.target as HTMLElement)?.tagName;
		if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
		if (e.key === 'Escape' && selected.size) {
			clearSelection();
		} else if (e.key === 'Delete' && selected.size) {
			// Delete only — Backspace was dropped: it triggered accidental deletes.
			e.preventDefault();
			// A keypress has no button to arm, so the shortcut keeps the dialog.
			void confirmAndBatchDelete();
		}
		// Ctrl+A "select all" moved to the list-header checkbox owned by
		// ResourceList — the row-level selection UX now lives entirely
		// there, so the shortcut is served by clicking that box. Kept the
		// binding surface here for the still-page-level Escape / Delete
		// gestures that reference the local `selected` mirror.
	}

	async function confirmAndBatchDelete() {
		// Adapt the confirm copy to the deployment's trash state. When
		// trash is enabled, `DELETE /api/files/{id}` is reversible via
		// trash_service.move_to_trash; when trash is off, the same
		// endpoint hard-deletes, so the user needs the stronger warning.
		const trashOn = serverConfig.features.trash;
		const ok = await confirmDialog({
			title: t('files.batch_delete', 'Delete selected'),
			message: trashOn
				? t('files.confirm_batch_delete', { n: selected.size }, 'Move {{n}} items to trash?')
				: t(
						'files.confirm_batch_delete_permanent',
						{ n: selected.size },
						'Permanently delete {{n}} items? This cannot be undone.'
					),
			confirmText: t('common.delete', 'Delete'),
			danger: true
		});
		if (ok) await batchDelete();
	}

	async function batchDelete() {
		const ids = [...selected];
		// Bounded fan-out instead of a serial await per item: 100 deletes at
		// ~30 ms RTT collapse from ~3 s of waterfall to a few round-trip
		// windows. Failures toast individually and the rest still proceed,
		// exactly like the old serial loop.
		const folderIdSet = new Set(listing.folders.map((f) => f.id));
		await mapLimit(ids, 6, async (id) => {
			try {
				if (folderIdSet.has(id)) await deleteFolder(id);
				else await deleteFile(id);
			} catch (e) {
				errorToast(e);
			}
		});
		clearSelection();
		await reload();
		void session.refresh();
	}

	// ── Drag-to-move ─────────────────────────────────────────────────────────
	const DRAG_TYPE = ITEM_DRAG_MIME;
	let dropFolderId = $state<string | null>(null);
	/**
	 * "These files will land in the folder you are looking at."
	 *
	 * True while an OS-file drag is over the page (`pageSystemDropOver`,
	 * declared above) and nothing more specific has claimed it — a folder
	 * row or crumb (`dropFolderId`), or a sidebar drive (`sidebarDrop`).
	 * Each of those draws its own highlight, and lighting the view at the
	 * same time would claim two destinations at once — exactly the
	 * ambiguity that aiming at a folder is meant to remove.
	 *
	 * The sidebar term is not optional: the drag counter is fed by
	 * WINDOW-level events, and the sidebar is in the same document, so
	 * without it the frame and the crumb highlight stay lit while the
	 * pointer is over a drive that is about to receive the files.
	 *
	 * Two things render it, both in place rather than on top of the page:
	 * the dropzone element itself takes a frame
	 * (`.files-dropzone--drop-here`), and the current folder's breadcrumb
	 * crumb takes the same `.drop-target` highlight a hovered crumb gets —
	 * that crumb is what names the destination.
	 */
	const osDropHere = $derived(pageSystemDropOver && dropFolderId === null && !sidebarDrop.armed);
	// Per-crumb drop highlight state lived here until the breadcrumb
	// migrated to the shared `<FolderBreadcrumb>` component (2026-07-26),
	// which owns its own hover state. The `CRUMB_HOME_ID` sentinel is
	// gone too — the shared component's root icon isn't a drop target
	// (the drive root's ancestor is always the drive itself, and
	// dropping "at the drive" is ambiguous).

	// Copy-vs-move on drop.
	//
	// Cursor visual: `effectAllowed = 'copyMove'` set at dragstart AND
	// the dragover handlers touching only `preventDefault()` (no
	// `dropEffect` write) leaves the browser free to negotiate the
	// cursor glyph from OS-native modifier keys (macOS Option, Win/Linux
	// Ctrl) — arrow-with-plus for copy, plain arrow for move.
	//
	// Routing: at DROP time we read the modifier keys DIRECTLY on the
	// event (DragEvent extends MouseEvent, so `altKey`/`metaKey`/`ctrlKey`
	// are all live). This is deliberately independent of
	// `dataTransfer.dropEffect` — that value isn't reliably updated by
	// every browser for JS-initiated drags, but the raw modifier bits
	// on the drop event ARE. One source of truth, one path.
	//
	// OS convention and the platform sniff now live in
	// `$lib/utils/dragModifiers` — the sidebar's drive drop needs the
	// same rule, and the same gesture must not mean different things in
	// two parts of one window. See that module for the reasoning this
	// comment used to carry.

	/**
	 * Begin dragging an item. When the dragged row is part of the current
	 * selection, the whole selection travels (mirrors ui.js' multi-item drag);
	 * otherwise just the single item moves.
	 */
	function onItemDragStart(e: DragEvent, kind: ItemType, id: string, name: string) {
		const items: ActionTarget[] =
			selected.has(id) && selected.size > 1 ? selectionTargets() : [{ id, name, kind }];
		e.dataTransfer?.setData(DRAG_TYPE, JSON.stringify(items));
		if (e.dataTransfer) {
			// `copyMove` advertises both operations; the drop-target's
			// `dropEffect` (set on dragover by our handlers based on
			// modifier key) picks the effective operation and the OS
			// cursor reflects it (arrow-with-plus for copy, plain for
			// move). Was `'move'`, which forced the cursor to always
			// show move even when Ctrl/Cmd was held.
			e.dataTransfer.effectAllowed = 'copyMove';
			// Custom drag ghost for both single and multi-item drags —
			// consistent UX. The `.dragged-items-badge` always shows
			// the count (reads "1" on a single-item drag) so the user
			// gets the same visual feedback shape regardless of how
			// many rows they're moving.
			showDragGhost(e.dataTransfer, items);
			// Drag-out-to-OS download: the OS reads `DownloadURL` (a GET URL) and
			// downloads the dragged item(s) — a single file directly, a folder or a
			// multi-selection as one server-zipped archive.
			const dl = dragDownloadDescriptor(items);
			if (dl) {
				e.dataTransfer.setData(
					'DownloadURL',
					downloadUrlPayload(dl.name, `${location.origin}${dl.url}`)
				);
			}
		}
	}

	/** `{ name, GET url }` for the drag-out download of the current drag set. */
	function dragDownloadDescriptor(items: ActionTarget[]): { name: string; url: string } | null {
		if (items.length === 0) return null;
		if (items.length === 1) {
			const it = items[0];
			return it.kind === 'folder'
				? { name: `${it.name}.zip`, url: folderZipUrl(it.id) }
				: { name: it.name, url: fileDownloadUrl(it.id) };
		}
		// Multi-selection → one archive via the GET twin of POST /api/batch/download
		// (DownloadURL can only point at a GET URL); file_ids/folder_ids are CSV.
		const fileIds = items.filter((i) => i.kind === 'file').map((i) => i.id);
		const folderIds = items.filter((i) => i.kind === 'folder').map((i) => i.id);
		return { name: batchZipName(), url: batchDownloadUrl(fileIds, folderIds) };
	}

	/**
	 * Custom drag image for a multi-item drag: a stack of the first few rows plus
	 * a count badge (ported from ui.js). Reuses the .drag-preview / .dragged-items
	 * / .dragged-items-badge styles already in resourceList.css.
	 */
	function showDragGhost(dt: DataTransfer, items: ActionTarget[]) {
		const MAX = 4;
		const preview = document.createElement('div');
		preview.className = 'drag-preview';

		const stack = document.createElement('div');
		stack.className = 'dragged-items';
		for (const [i, it] of items.slice(0, MAX).entries()) {
			const row = document.createElement('div');
			row.className = 'file-item';
			if (i === MAX - 1 && items.length > MAX) row.classList.add('fading');
			const icon = document.createElement('div');
			icon.className = 'file-icon';
			icon.textContent = it.kind === 'folder' ? '📁' : '📄';
			const label = document.createElement('div');
			label.textContent = it.name;
			row.append(icon, label);
			stack.appendChild(row);
		}

		const badge = document.createElement('div');
		badge.className = 'dragged-items-badge';
		badge.textContent = String(items.length);

		preview.append(stack, badge);
		document.body.appendChild(preview);
		dt.setDragImage(preview, 0, 0);
		// The browser snapshots the drag image synchronously; drop the node next tick.
		setTimeout(() => preview.remove(), 0);
	}

	function dragPayload(e: DragEvent): ActionTarget[] {
		const raw = e.dataTransfer?.getData(DRAG_TYPE);
		if (!raw) return [];
		try {
			const parsed = JSON.parse(raw);
			return Array.isArray(parsed) ? parsed : [parsed];
		} catch {
			return [];
		}
	}

	async function moveInto(targetFolderId: string, e: DragEvent) {
		const items = dragPayload(e).filter((it) => it.id !== targetFolderId);
		if (items.length === 0) return;
		// Bounded fan-out (was a serial await per item). Every item is
		// attempted; on any failure the first error is surfaced and the
		// selection is kept so the drop can be retried, like the old loop.
		const failures = (
			await mapLimit(items, 6, async (it) => {
				try {
					if (it.kind === 'file') await moveFile(it.id, targetFolderId);
					else await moveFolder(it.id, targetFolderId);
					return null;
				} catch (err) {
					return err ?? new Error('move failed');
				}
			})
		).filter((err) => err !== null);
		if (failures.length > 0) {
			errorToast(failures[0]);
			// Nothing moved: keep the selection for a retry. Otherwise the
			// rows that did move must leave the listing (#100).
			if (failures.length === items.length) return;
		}
		clearSelection();
		await reload();
	}

	/**
	 * Copy variant of `moveInto` used when the drop happens with the copy
	 * modifier held (Ctrl on Win/Linux, ⌘ on macOS). Files and folders go
	 * through the batch copy endpoints (`copyFiles` / `copyFolders`) —
	 * there's no per-item copy in the REST API today, only batch.
	 */
	async function copyInto(targetFolderId: string, e: DragEvent) {
		const items = dragPayload(e).filter((it) => it.id !== targetFolderId);
		if (items.length === 0) return;
		const fileIds = items.filter((it) => it.kind === 'file').map((it) => it.id);
		const folderIds = items.filter((it) => it.kind === 'folder').map((it) => it.id);
		// Two batch calls in parallel — the endpoints are independent
		// and the aggregate error surface is a single toast anyway.
		const results = await Promise.allSettled([
			copyFiles(fileIds, targetFolderId),
			copyFolders(folderIds, targetFolderId)
		]);
		const failed = results.find((r) => r.status === 'rejected');
		// Reload even then: part of the batch may have been copied (#100).
		if (failed) errorToast(failed.reason);
		else clearSelection();
		await reloadAndTrackNew();
	}

	function onFolderDrop(e: DragEvent, folder: FolderItem) {
		// OS files aimed at a FOLDER upload into it. Until now they fell
		// through to the page dropzone and landed in the current folder, so
		// aiming at a folder did nothing — the convention every file manager
		// follows. `stopPropagation` keeps `.rl-root`'s view-wide handler out
		// of it; `preventDefault` alone would also be enough, since both that
		// handler and the app-wide guard check `defaultPrevented`.
		if (isOsFileDrag(e)) {
			e.preventDefault();
			e.stopPropagation();
			dropFolderId = null;
			void onDrop(e, folder.id);
			return;
		}
		if (!e.dataTransfer?.types.includes(DRAG_TYPE)) return;
		e.preventDefault();
		e.stopPropagation();
		dropFolderId = null;
		if (isCopyDrop(e)) void copyInto(folder.id, e);
		else void moveInto(folder.id, e);
	}

	function onCrumbDrop(e: DragEvent, folderId: string) {
		// Same rule one level up the tree: a crumb is a folder, so OS files
		// dropped on an ancestor upload there. This is the only way to upload
		// OUTSIDE the current folder without navigating first.
		if (isOsFileDrag(e)) {
			e.preventDefault();
			e.stopPropagation();
			void onDrop(e, folderId);
			return;
		}
		if (!e.dataTransfer?.types.includes(DRAG_TYPE)) return;
		e.preventDefault();
		if (isCopyDrop(e)) void copyInto(folderId, e);
		else void moveInto(folderId, e);
	}

	// ── Right-click context menu ─────────────────────────────────────────────
	let ctxOpen = $state(false);
	let ctxX = $state(0);
	let ctxY = $state(0);
	let ctxTarget = $state<ActionTarget | null>(null);
	let ctxReturnFocus: HTMLElement | null = null;

	/**
	 * Bumped after a folder rename or delete to make `<FolderBreadcrumb>`
	 * refetch its chain — see `reloadToken` there. A counter rather than a
	 * boolean so consecutive mutations each trigger a fetch.
	 */
	let breadcrumbToken = $state(0);

	function openContext(e: MouseEvent, kind: ItemType, id: string, name: string) {
		e.preventDefault();
		e.stopPropagation();
		ctxTarget = { id, name, kind };
		ctxReturnFocus = e.currentTarget as HTMLElement | null;
		// Raw click coords — `ContextMenu` clamps them against the panel's
		// measured size once it mounts, which the hard-coded `200`/`320`
		// guesses here only approximated.
		ctxX = e.clientX;
		ctxY = e.clientY;
		ctxOpen = true;
	}
	function closeContext() {
		ctxOpen = false;
		ctxTarget = null;
		ctxReturnFocus?.focus?.();
		ctxReturnFocus = null;
	}

	// ── WOPI office editor (context-menu entries) ────────────────────────────
	let wopiOpen = $state(false);
	let wopiAction = $state<'edit' | 'view'>('edit');
	let wopiFile = $state<{ id: string; name: string } | null>(null);

	// Pull in the on-demand modules the moment they're first needed; after that
	// the chunk is cached and the component stays mounted (controlled by `open`).
	$effect(() => {
		if (viewerOpen) void fileViewer.load();
		if (wopiOpen) void wopiEditor.load();
		if (moveOpen) void moveDialog.load();
		if (shareOpen) void shareDialog.load();
	});
	// Editability of the current context-menu target file, resolved async.
	let ctxCanEditWopi = $state(false);

	// Probe WOPI editability whenever the context target changes to a file. Image
	// files use the inline viewer, so they never show the editor entries.
	//
	// When collab is enabled AND the filename is text-shaped
	// (`TEXTY_EXT_RE`), suppress the WOPI edit action entirely — the
	// collab editor (reached via the plain "Open" item, which routes
	// through `FileViewer`) is the right home for `.md` / `.txt` /
	// code / config files. Two competing "Edit" affordances on the
	// same file confuses the menu and, worse, the WOPI round-trip
	// stomps live collab sessions on that file (external_write
	// eviction fires).
	$effect(() => {
		const tg = ctxTarget;
		ctxCanEditWopi = false;
		if (!tg || tg.kind !== 'file') return;
		const f = listing.files.find((x) => x.id === tg.id);
		if (!f || (f.mime_type ?? '').startsWith('image/')) return;
		const collabAvailable = serverConfig.loaded && serverConfig.features.markdown_collab === true;
		if (collabAvailable && TEXTY_EXT_RE.test(tg.name)) return;
		void canEditWithWopi(tg.name).then((ok) => {
			// Guard against a stale resolve after the menu moved to another target.
			if (ctxTarget?.id === tg.id) ctxCanEditWopi = ok;
		});
	});

	function openWopi(id: string, name: string, action: 'edit' | 'view') {
		wopiFile = { id, name };
		wopiAction = action;
		wopiOpen = true;
	}

	async function openWopiTab(id: string, name: string) {
		// New-tab editing posts the token to /wopi/edit; open a blank tab first so
		// the editor URL fetch (async) isn't treated as a popup by the browser.
		const win = window.open('', '_blank');
		try {
			const data = await getEditorUrlWithFallback(id, name, 'edit');
			// Browser navigation target — carries the deployment base path.
			const url = withBase(
				`/wopi/edit/${encodeURIComponent(id)}?access_token=${encodeURIComponent(data.access_token)}`
			);
			if (win) win.location.href = url;
			else window.open(url, '_blank');
		} catch (e) {
			win?.close();
			errorToast(e);
		}
	}

	// ── Add audio file to a playlist ──────────────────────────────────────────
	function isAudio(file: FileItem | undefined): boolean {
		return (file?.mime_type ?? '').startsWith('audio/');
	}

	/**
	 * Prompt for a playlist (by name) and add the file to it; an unknown name
	 * creates a new playlist. Mirrors contextMenus.showPlaylistDialog without the
	 * bespoke modal — kept lightweight via the shared prompt dialog.
	 */
	async function addToPlaylist(file: FileItem) {
		let playlists: Awaited<ReturnType<typeof listPlaylists>>;
		try {
			playlists = await listPlaylists();
		} catch (e) {
			errorToast(e);
			return;
		}
		const existing = playlists.map((p) => p.name).join(', ');
		await promptDialog({
			title: t('music.add_to_playlist', 'Add to playlist'),
			message: existing
				? t(
						'music.pick_or_create',
						{ list: existing },
						'Existing: {{list}}. Type a name to add or create.'
					)
				: t('music.create_playlist_hint', 'Type a playlist name to create one.'),
			placeholder: t('music.playlist_name', 'Playlist name'),
			confirmText: t('common.add', 'Add'),
			// Inline-error UX via `action` — a duplicate-name playlist
			// create or an authz denial renders inline and the user can
			// edit the name without losing the typing. See
			// `frontend/AGENTS.md § Dialog error UX`.
			action: async (name) => {
				if (!name) return;
				const match = playlists.find((p) => p.name.toLowerCase() === name.toLowerCase());
				const playlist = match ?? (await createPlaylist(name));
				await addTracks(playlist.id, [file.id]);
				ui.notify(t('music.added_to_playlist', 'Added to playlist'), 'success');
			}
		});
	}

	// ── Open the parent folder of a file ──────────────────────────────────────
	function openParentFolder(file: FileItem) {
		// The current view already lists files inside their folder; navigate to the
		// file's own folder id (handles deep-link / search contexts where the file's
		// folder differs from the current path).
		goto(resolve(`/files/${file.folder_id}`));
	}

	// ── Download a folder as a zip archive ────────────────────────────────────
	function downloadFolderZip(folder: { id: string; name: string }) {
		const a = document.createElement('a');
		a.href = folderZipUrl(folder.id);
		a.download = `${folder.name}.zip`;
		document.body.appendChild(a);
		a.click();
		a.remove();
	}

	/**
	 * Entries for the row context menu, rebuilt whenever the target (or the
	 * async WOPI-editability probe) changes.
	 *
	 * The kind-specific entries come first, then the ones every target
	 * shares — same order the hand-written markup had, and the `data-testid`
	 * on each entry is the one the e2e specs already select.
	 *
	 * Each `onselect` closes the menu BEFORE acting, because closing clears
	 * `ctxTarget`; the target is captured in the closure so the action still
	 * has it.
	 */
	const ctxEntries = $derived.by<ContextMenuEntry[]>(() => {
		const tg = ctxTarget;
		if (!tg) return [];
		const entries: ContextMenuEntry[] = [];
		if (tg.kind === 'folder') {
			entries.push({
				key: 'folder-open',
				label: t('files.open', 'Open'),
				icon: 'folder-open',
				testid: 'files-ctx-folder-open-item',
				onselect: () => {
					closeContext();
					// Canonical single-id URL — see `openFolder` above.
					goto(resolve(`/files/${tg.id}`));
				}
			});
			entries.push({
				key: 'download-zip',
				label: t('files.download_zip', 'Download as ZIP'),
				icon: 'download',
				testid: 'files-ctx-download-zip-item',
				onselect: () => {
					closeContext();
					downloadFolderZip({ id: tg.id, name: tg.name });
				}
			});
		} else {
			const file = listing.files.find((x) => x.id === tg.id);
			entries.push({
				key: 'file-open',
				label: t('files.open', 'Open'),
				icon: 'eye',
				testid: 'files-ctx-file-open-item',
				onselect: () => {
					closeContext();
					if (file) openFile(file);
				}
			});
			if (ctxCanEditWopi) {
				entries.push({
					key: 'edit',
					label: t('files.edit', 'Edit'),
					icon: 'pen',
					testid: 'files-ctx-edit-item',
					onselect: () => {
						closeContext();
						openWopi(tg.id, tg.name, 'edit');
					}
				});
				entries.push({
					key: 'edit-new-tab',
					label: t('files.edit_new_tab', 'Edit in new tab'),
					icon: 'external-link-alt',
					testid: 'files-ctx-edit-new-tab-item',
					onselect: () => {
						closeContext();
						void openWopiTab(tg.id, tg.name);
					}
				});
			}
			entries.push({
				key: 'download',
				label: t('common.download', 'Download'),
				icon: 'download',
				testid: 'files-ctx-download-item',
				// Native download — the browser performs it from the href;
				// `onselect` only dismisses the menu.
				href: fileDownloadUrl(tg.id),
				onselect: closeContext
			});
			entries.push({
				key: 'open-parent',
				label: t('files.open_parent', 'Open parent folder'),
				icon: 'folder-open',
				testid: 'files-ctx-open-parent-item',
				onselect: () => {
					closeContext();
					if (file) openParentFolder(file);
				}
			});
			if (isAudio(file)) {
				entries.push({
					key: 'add-playlist',
					label: t('music.add_to_playlist', 'Add to playlist'),
					icon: 'music',
					testid: 'files-ctx-add-playlist-item',
					onselect: () => {
						closeContext();
						if (file) void addToPlaylist(file);
					}
				});
			}
		}
		if (serverConfig.features.sharing) {
			entries.push({
				key: 'share',
				label: t('files.share', 'Share'),
				icon: 'share-alt',
				testid: 'files-ctx-share-item',
				onselect: () => {
					closeContext();
					openShare(tg.kind, tg.id, tg.name);
				}
			});
		}
		entries.push({
			key: 'move',
			label: t('files.move', 'Move'),
			icon: 'arrows-alt',
			testid: 'files-ctx-move-item',
			onselect: () => {
				closeContext();
				openMove(tg.kind, tg.id, tg.name);
			}
		});
		entries.push({
			key: 'copy',
			label: t('files.copy', 'Copy'),
			icon: 'copy',
			testid: 'files-ctx-copy-item',
			onselect: () => {
				closeContext();
				openCopy(tg.kind, tg.id, tg.name);
			}
		});
		entries.push({
			key: 'rename',
			label: t('common.rename', 'Rename'),
			icon: 'pen',
			testid: 'files-ctx-rename-item',
			onselect: () => {
				closeContext();
				void renameItem(tg.kind, tg.id, tg.name);
			}
		});
		entries.push({
			key: 'delete',
			label: t('common.delete', 'Delete'),
			icon: 'trash',
			testid: 'files-ctx-delete-item',
			danger: true,
			confirmLabel: deleteConfirmLabel(),
			onselect: () => {
				closeContext();
				void deleteItem(tg.kind, tg.id);
			}
		});
		return entries;
	});

	// ── Recursive folder upload ──────────────────────────────────────────────
	let folderInput = $state<HTMLInputElement | null>(null);

	async function onUploadFolder(e: Event) {
		const input = e.target as HTMLInputElement;
		const files = input.files ? Array.from(input.files) : [];
		// webkitRelativePath: "chosenDir/sub/.../file.ext" — unified with preflight + conflict resolution.
		await uploadEntries(
			files.map((file) => ({
				file,
				relativePath:
					(file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name
			}))
		);
		input.value = '';
	}

	// Client-side sort (flat, Drive-style). The listing endpoint returns the
	// folder contents unsorted; sorting here avoids a refetch per column click.
	//
	// `reversed` is the single source of truth for direction — bound to
	// ResourceList's `bind:reversed` below and read by the comparators.
	// The legacy `sortDir: 1 | -1` value used by the comparators is a
	// read-only `$derived` off `reversed` so we don't need two-way sync
	// (the previous `$state` + two `$effect` mirror was fragile — a
	// programmatic write to either side triggered an update on the
	// other, and eslint's `prefer-writable-derived` rightly flagged it).
	// §7 part 3g: was a hand-written union identical to the generated
	// `FolderOrderBy`. Deleted rather than kept in sync — a local copy of
	// an SDK type is a silent drift waiting to happen the next time the
	// server's accepted set changes.
	let sortField = $state<FolderOrderBy>('name');
	let reversed = $state(false);

	// Server does the sort (order_by=sortField, reverse=reversed on every
	// page request), so ResourceList reads `orderedItems` in server order
	// straight through the dotfile filter. No client-side comparator
	// necessary. Under order_by=name/type/size the server puts folders
	// first then files; under modified_at/created_at they interleave —
	// preserving the accumulator order is what surfaces that correctly.
	//
	// Hoist step: items in `newlyAdded` (populated by `reloadAndTrackNew`
	// after an upload / create / dropped tree) are pulled OUT of their
	// natural-order position and PREPENDED to the list, so the
	// "__new__" bucket rendered by the composed groupBy below appears
	// at the top of the swimlanes regardless of what sort/group the
	// user has active. First-appearance bucketing in
	// `buildResourceSections` keys off the item order in the input list.
	const rlItems = $derived.by<Array<FileItem | FolderItem>>(() => {
		const filtered = filterDotfiles(orderedItems, preferences.hideDotfiles);
		if (newlyAdded.size === 0) return filtered;
		const hoisted: Array<FileItem | FolderItem> = [];
		const rest: Array<FileItem | FolderItem> = [];
		for (const it of filtered) {
			if (newlyAdded.has(it.id)) hoisted.push(it);
			else rest.push(it);
		}
		return [...hoisted, ...rest];
	});

	/** What the viewer steps through: the files as listed, dotfile filter included. */
	const viewerFiles = $derived(rlItems.filter(isFile));

	// Group-by state (bound to <ResourceList>). Kept as a `string` prop
	// value; the current `sortField` mirrors from the picked group's
	// `orderBy` so a group-by change also drives the sort.
	let groupBy = $state<string>('');

	// Same swimlane keys as the bespoke groups above (Type / Size /
	// modifiedAt / createdAt). The `orderBy` values are what the
	// GROUP_BYS toolbar emits, so <ResourceList>'s onreload gets the
	// legacy `sortField` name and can drive the same sort path.
	//
	// Every dimension composes a `__new__` branch on top of its natural
	// `bucketOf` so that whenever the transient "new elements" swimlane
	// is active, hoisted items get their own bucket-first-in-order
	// regardless of the user's chosen group. On the default `''` (flat)
	// dimension the wrapped `bucketOf` returns the empty string for
	// non-new items — that renders as one unlabeled section (header
	// suppressed by ResourceList when `label === ''`), preserving the
	// current flat-list look with just the "New elements" header on
	// top. `labelForNew` renders the localised header.
	const NEW_KEY = '__new__';
	const labelForNew = $derived(t('files.new_elements', 'New elements'));
	const wrapNew =
		<T extends FileItem | FolderItem>(inner?: (item: T) => string | null) =>
		(item: T): string | null => {
			if (newlyAdded.has(item.id)) return NEW_KEY;
			return inner ? inner(item) : '';
		};
	const wrapLabel =
		(inner?: (key: string) => string) =>
		(key: string): string => {
			if (key === NEW_KEY) return labelForNew;
			return inner ? inner(key) : key;
		};
	const rlGroupBys = $derived<RLGroupByDef<FolderOrderBy>[]>([
		{
			key: '',
			label: t('files.name', 'Name'),
			orderBy: 'name',
			icon: 'arrow-up-a-z',
			// Only synthesize a bucketOf when the swimlane is active; when
			// no new items exist we want the plain flat-list rendering
			// (no bucketing pass at all).
			bucketOf: newlyAdded.size > 0 ? wrapNew() : undefined,
			labelOf: newlyAdded.size > 0 ? wrapLabel() : undefined
		},
		{
			key: 'type',
			label: t('groupby.type', 'Type'),
			orderBy: 'type',
			icon: 'layer-group',
			bucketOf: wrapNew((item) =>
				isFile(item) ? typeLabel(item.category) : t('files.file_types.folder', 'Folders')
			),
			labelOf: wrapLabel((k) => k)
		},
		{
			key: 'size',
			label: t('groupby.size', 'Size'),
			orderBy: 'size',
			icon: 'layer-group',
			bucketOf: wrapNew((item) => (isFile(item) ? sizeBucket(item.size ?? 0) : sizeBucket(-1))),
			labelOf: wrapLabel((k) => k)
		},
		{
			key: 'modifiedAt',
			label: t('groupby.modifiedAt', 'Modified date'),
			orderBy: 'modified_at',
			icon: 'layer-group',
			bucketOf: wrapNew((item) => dateBucket(item.modified_at)),
			labelOf: wrapLabel((k) => k)
		},
		{
			key: 'createdAt',
			label: t('groupby.createdAt', 'Added date'),
			orderBy: 'created_at',
			icon: 'layer-group',
			bucketOf: wrapNew((item) => dateBucket(item.created_at)),
			labelOf: wrapLabel((k) => k)
		}
	]);

	// Bridge for <ResourceList>'s callbacks — the row's open/favorite/drag
	// props take one item; the legacy handlers take `(kind, id, name)`.
	function rlOnOpen(item: FileItem | FolderItem) {
		if (isFile(item)) openFile(item);
		else openFolder(item);
	}
	function rlOnFavorite(item: FileItem | FolderItem) {
		void toggleFavorite(item);
	}
	function rlOnContextMenu(e: MouseEvent, item: FileItem | FolderItem) {
		openContext(e, isFile(item) ? 'file' : 'folder', item.id, item.name);
	}
	// Row-drag: everything is draggable; only folders accept drops.
	function rlIsDraggable(_item: FileItem | FolderItem): boolean {
		return true;
	}
	function rlIsDropTarget(item: FileItem | FolderItem): boolean {
		return !isFile(item);
	}
	function rlOnItemDragStart(e: DragEvent, item: FileItem | FolderItem) {
		onItemDragStart(e, isFile(item) ? 'file' : 'folder', item.id, item.name);
	}
	function rlOnItemDragOver(e: DragEvent, item: FileItem | FolderItem) {
		if (isFile(item)) return;
		// OS files: accept at the pointer level and claim the highlight, so the
		// row reads as the destination and `drop` actually fires here instead
		// of bubbling to the view-wide zone. `preventDefault` is also what
		// tells `.rl-root` and the app-wide guard to stand down.
		if (isOsFileDrag(e)) {
			e.preventDefault();
			if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
			dropFolderId = item.id;
			return;
		}
		if (e.dataTransfer?.types.includes(DRAG_TYPE)) {
			// preventDefault is what accepts the drop. Leaving
			// `dropEffect` untouched lets the browser negotiate it
			// from OS-native modifier keys.
			e.preventDefault();
			dropFolderId = item.id;
		}
	}
	function rlOnItemDragLeave(_e: DragEvent, item: FileItem | FolderItem) {
		if (dropFolderId === item.id) dropFolderId = null;
	}
	function rlOnItemDrop(e: DragEvent, item: FileItem | FolderItem) {
		if (isFile(item)) return;
		onFolderDrop(e, item);
	}

	// ── Add split-button (new folder / upload / new document) popup state ────
	let addMenuOpen = $state(false);

	$effect(() => {
		if (!addMenuOpen) return;
		const onDown = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.add-dropdown')) addMenuOpen = false;
		};
		window.addEventListener('pointerdown', onDown);
		return () => window.removeEventListener('pointerdown', onDown);
	});

	// Document kinds available in the "+ New" menu.
	//
	// Two sources of availability:
	//   * ODF office types (odt/ods/odp) — gated on whether WOPI
	//     discovery advertises the extension. Creating a `.odt` when
	//     nothing can open it helps nobody, so the entry disappears.
	//   * Markdown — gated on `serverConfig.features.markdown_collab`.
	//     Independent from WOPI (uses the collab editor, not WOPI).
	let newDocKinds = $state<(keyof typeof NEW_DOC_KINDS)[]>([]);
	$effect(() => {
		const collabAvailable = serverConfig.loaded && serverConfig.features.markdown_collab === true;
		void advertisedExtensions().then((exts) => {
			const wopiKinds = exts
				? (Object.keys(NEW_DOC_KINDS) as (keyof typeof NEW_DOC_KINDS)[]).filter(
						(k) => NEW_DOC_KINDS[k].handler === 'wopi' && exts.includes(k)
					)
				: [];
			// One collab entry: "New text file". User names it — the
			// extension in the filename decides the CodeMirror language
			// binding via `TEXTY_EXT_RE`. Split entries per extension
			// (md, txt, rs, …) would balloon the menu; a single entry
			// with a filename prompt matches how desktop file managers
			// do it and lets the user pick any text-shaped extension.
			const collabKinds: (keyof typeof NEW_DOC_KINDS)[] = collabAvailable ? ['text'] : [];
			newDocKinds = [...wopiKinds, ...collabKinds];
		});
	});

	// `handler` picks which opener to invoke after upload:
	//   * `wopi` — Office-style edit round-trip via the WOPI iframe.
	//   * `collab` — mount the collab editor via the file-preview
	//     path (`openFile` sets `?file=<id>`; FileViewer detects `.md`
	//     + the feature flag and mounts CollabEditor in place of the
	//     plain text preview).
	const NEW_DOC_KINDS = {
		odt: {
			mime: 'application/vnd.oasis.opendocument.text',
			icon: 'file-word',
			label: 'actions.new_document_text',
			fallback: 'New text document',
			handler: 'wopi'
		},
		ods: {
			mime: 'application/vnd.oasis.opendocument.spreadsheet',
			icon: 'file-excel',
			label: 'actions.new_document_spreadsheet',
			fallback: 'New spreadsheet',
			handler: 'wopi'
		},
		odp: {
			mime: 'application/vnd.oasis.opendocument.presentation',
			icon: 'file-powerpoint',
			label: 'actions.new_document_presentation',
			fallback: 'New presentation',
			handler: 'wopi'
		},
		// `text` is a virtual kind — not tied to one extension. The
		// user picks the extension in the filename prompt (`.md`,
		// `.txt`, `.rs`, …); anything on the shared TEXTY_EXT_RE
		// allowlist opens cleanly in the collab editor with the
		// matching language grammar. Extensions off the allowlist
		// prompt a "this doesn't look like a text file" confirm
		// before creating, so `test.jpg` doesn't silently produce a
		// broken opened-in-CodeMirror binary.
		text: {
			mime: 'text/plain',
			icon: 'file-circle-plus',
			label: 'actions.new_text_file',
			fallback: 'New text file',
			handler: 'collab'
		}
	} as const;

	/**
	 * Create a new empty document in the current folder and open it in
	 * the appropriate editor.
	 *
	 *   * ODF types — fetch a bundled blank template, upload, open in
	 *     the WOPI editor.
	 *   * Markdown — upload a zero-byte file, open in the collab
	 *     editor via the file-preview path. No template fetch; the
	 *     CRDT seeds from the (empty) blob on first attach.
	 */
	async function onNewDocument(kind: keyof typeof NEW_DOC_KINDS) {
		addMenuOpen = false;
		const handler = NEW_DOC_KINDS[kind].handler;
		const isVirtualText = kind === 'text';

		// Prompt copy varies: WOPI kinds prefill a document-shaped
		// name (no extension — we append the kind's ext). The virtual
		// "text" kind asks for a full filename including the
		// extension, so the user can pick `.md` / `.rs` / `.py` /
		// etc.
		// Extracted so both the inline-UX common path (inside action)
		// and the non-text-ext fallback (after the dialog closes) share
		// the same upload+open logic.
		async function createDoc(fname: string): Promise<void> {
			let file: File;
			if (handler === 'wopi') {
				const res = await fetchAsset(`${base}/templates/blank.${kind}`);
				if (!res.ok) throw new Error(`template fetch failed: ${res.status}`);
				const blob = await res.blob();
				file = new File([blob], fname, { type: NEW_DOC_KINDS[kind].mime });
			} else {
				// Empty-content file — collab editor seeds fresh.
				file = new File([], fname, { type: NEW_DOC_KINDS[kind].mime });
			}
			await uploadFileWithProgress(currentId, file, () => {});
			await reloadAndTrackNew();
			const created = listing.files.find((f) => f.name === fname);
			if (created) {
				if (handler === 'wopi') openWopi(created.id, created.name, 'edit');
				else openFile(created);
			}
		}

		// `fname` + `needsNonTextConfirm` are shared between the action
		// (which runs while the dialog is still open) and the fallback
		// path below. The non-text-ext confirm must happen AFTER the
		// prompt closes — dialogs queue single-at-a-time, so an
		// awaited nested confirm inside `action` would deadlock
		// (`frontend/AGENTS.md § Dialog error UX`). The action flags
		// the case and returns normally; this outer flow runs the
		// confirm then re-attempts the upload.
		let fname: string | null = null;
		let needsNonTextConfirm = false;

		await promptDialog({
			title: isVirtualText
				? t('files.new_text_file', 'New text file')
				: t('files.new_document', 'New document'),
			// The virtual "text" kind lets the user pick any text
			// extension (`.md`, `.txt`, `.c`, `.py`, `.rs`, …), so
			// the prompt spells out that the extension is part of
			// the filename. WOPI kinds append their fixed ext, so no
			// hint is needed there.
			message: isVirtualText
				? t(
						'files.new_text_file_hint',
						'Include the extension in the filename (e.g. .md, .txt, .c, .py, .rs).'
					)
				: undefined,
			placeholder: isVirtualText
				? t('files.new_text_file_prompt', 'Filename (e.g. notes.md)')
				: t('files.new_document_prompt', 'Document name'),
			confirmText: t('common.create', 'Create'),
			action: async (name) => {
				if (!name) return;
				// Build the final filename. WOPI kinds append the
				// kind's ext unless the user already typed it. Text
				// kind uses the user's input verbatim.
				fname = isVirtualText
					? name
					: name.toLowerCase().endsWith(`.${kind}`)
						? name
						: `${name}.${kind}`;

				// Non-text-ext check: warn the user if the virtual-
				// text filename doesn't look text-shaped — e.g.
				// `test.jpg` would open an editable-looking editor
				// over binary bytes. TEXTY_EXT_RE mirrors the
				// FileViewer's own gate. Names without ANY extension
				// pass through (`README` is legitimate text). This
				// path CANNOT nest a confirm inside the action; flag
				// it and let the dialog close so the outer flow can
				// fire the confirm.
				if (isVirtualText && /\.[^./\\]+$/.test(fname) && !TEXTY_EXT_RE.test(fname)) {
					needsNonTextConfirm = true;
					return;
				}

				// Common path (markdown, .docx, .pptx, .xlsx, …):
				// upload inside the action so a duplicate-name /
				// quota / permission failure renders inline and the
				// user keeps their typed name on retry.
				await createDoc(fname);
			}
		});

		// Nothing more to do unless the non-text-ext confirm needs to
		// fire. If the user cancelled the prompt OR the common path
		// completed, we return cleanly (upload either didn't happen
		// or already succeeded inside the action).
		if (!needsNonTextConfirm || !fname) return;

		const proceed = await confirmDialog({
			title: t('files.new_text_file_binary_ext_title', 'Non-text extension'),
			message: t(
				'files.new_text_file_binary_ext_message',
				{ name: fname },
				'"{{name}}" doesn\'t look like a text file. The editor will open it as text — that usually breaks binary formats. Continue anyway?'
			),
			confirmText: t('common.create', 'Create'),
			danger: true
		});
		if (!proceed) return;

		// Non-text-ext fallback: the user ack'd the warning. Upload
		// outside the dialog — error is a toast rather than inline
		// since the prompt has already closed. Acceptable trade-off
		// for the rare "I know what I'm doing" path; the common path
		// above gets the full inline-error UX.
		try {
			await createDoc(fname);
		} catch (e) {
			errorToast(e);
		}
	}

	// Reload whenever the route path OR the server sort dimension/direction
	// changes.
	//
	// `load()` reads several reactive signals in its sync phase
	// (session.isExternalUser, session.homeFolderId, plus whatever
	// its awaited callees touch). Naively calling `void load()` here
	// tracks all of those as dependencies of this effect — and
	// `session.loadHomeFolder()`'s own writes to `homeFolderId`
	// during its resolution then re-trigger the effect, firing a
	// second and third `load()` before the first has settled. Wrap
	// in `untrack` so the ONLY dependencies are the three we WANT
	// to reload on: pathSegments, sortField, reversed.
	$effect(() => {
		void pathSegments;
		void sortField;
		void reversed;
		untrack(() => {
			// Route/sort change → drop the transient "new elements"
			// swimlane. It's a per-folder confirmation of "here's what
			// you just added"; carrying it across folders would surface
			// stale ids that don't belong to the new listing.
			newlyAdded.clear();
			void load(true);
		});
	});

	// This page handles OS file drops ANYWHERE on itself, via the window
	// handlers above — so it has to tell the app-wide guard to keep out.
	// `defaultPrevented` cannot carry that: both listeners are on `window`,
	// the layout's is registered first, and a drop on the page's margins
	// touches no element with a handler of its own. Without the claim the
	// guard swallows the drop and toasts "uploads only work in Files" while
	// standing in Files.
	$effect(() => osFileDrop.claim());

	// The command palette's "Upload files" action navigates here then dispatches
	// this event so the hidden file picker opens (the input lives on this page).
	$effect(() => {
		const open = () => fileInput?.click();
		window.addEventListener('oxicloud:upload-files', open);
		return () => window.removeEventListener('oxicloud:upload-files', open);
	});

	// Perform a drop the SIDEBAR took: dropping OS files on a drive row stages
	// them (`pendingUpload`) and navigates here, because the uploader — progress
	// notification, abort handle, reload-guard, post-upload reload — is all on
	// this page and there is no second copy of it.
	//
	// Gated on `currentId` matching the staged target, which is what makes this
	// safe: it fires only once `load()` has resolved THAT folder, so the files
	// cannot land somewhere else, and `claim()` clears the stage so a re-run of
	// this effect can't upload them twice.
	$effect(() => {
		const target = pendingUpload.targetFolderId;
		const here = currentId;
		if (target === null || here === null || target !== here) return;
		untrack(() => {
			const claimed = pendingUpload.claim(here);
			if (!claimed) return;
			const entries =
				claimed.tree ?? claimed.files.map((file) => ({ file, relativePath: file.name }));
			if (entries.length) void uploadEntries(entries, here);
		});
	});
</script>

<svelte:head><title>{t('nav.files', 'Files')} · OxiCloud</title></svelte:head>

<svelte:window
	onkeydown={onKeydown}
	ondragenter={onWindowDragEnter}
	ondragover={onWindowDragOver}
	ondragleave={onWindowDragLeave}
	ondragend={onWindowDragEnd}
	ondrop={onWindowDrop}
/>

<!-- Two classes, two jobs: `.files-page` is the layout (it fills the content
     area), `.files-dropzone` is the ROLE — this element is the one that
     accepts OS files, matching `data-testid`. `--drop-here` is the state
     flag the drop cue keys off — a viewport-pinned 2px frame drawn as this
     element's `::after` (see the `<style>` block for why it cannot be an
     outline on a box). -->
<div
	class="files-page files-dropzone"
	class:files-dropzone--drop-here={osDropHere}
	data-testid="files-dropzone"
>
	<!-- The drop cue for screen readers. The overlay this replaced was
	     `aria-hidden`, so a non-sighted user got no cue at all; a tint and a
	     highlighted crumb are no better. `aria-live` on a region that is
	     empty until the drag starts announces it once, when it starts. -->
	<div class="sr-only" aria-live="polite">
		{osDropHere ? t('files.drop_to_upload', 'Drop files here to upload') : ''}
	</div>
	<!-- Read-only freeze banner, placed inside the listing container so it
	     lives in the same visual/scroll flow as the file list (previously
	     rendered above the page container, which visually detached it from
	     the listing). Scrolls with the content — sticky header below stays
	     pinned. Shows when either any item in the current listing surfaces
	     a `drive_id` for a frozen drive, or (empty folder fallback) the
	     URL's leading segment resolves to one. -->
	<!-- `currentDrive.policies` is typed `{ [key: string]: unknown }` on
	     the SDK — forward-compat for unknown knobs. Narrow to the typed
	     view here to read a known policy. -->
	{#if currentDrive && (currentDrive.policies as DrivePolicies).read_only}
		<Banner
			severity="info"
			icon="lock"
			title={currentDrive.name
				? t(
						'drive.read_only_banner.title_named',
						{ name: currentDrive.name },
						'Drive "{{name}}" is read-only'
					)
				: t('drive.read_only_banner.title', 'This drive is read-only')}
			body={t(
				'drive.read_only_banner.body',
				'Uploads, edits, deletes, renames, sharing and membership changes are refused. Reads and downloads keep working. Contact an administrator to un-freeze the drive.'
			)}
			role="status"
			testid="read-only-banner"
			ariaLabel={t('drive.read_only_banner.aria', 'This drive is read-only')}
		/>
	{/if}

	<!-- Hidden upload inputs stay mounted even while the batch bar is shown.
	     Kept OUTSIDE ResourceList so the split-button dropdown in the
	     `actions` snippet can click() them without ResourceList's internal
	     scoping getting in the way. -->
	<input
		bind:this={fileInput}
		type="file"
		multiple
		hidden
		data-testid="files-upload-file-input"
		onchange={onUpload}
	/>
	<input
		bind:this={folderInput}
		type="file"
		multiple
		hidden
		webkitdirectory
		data-testid="files-upload-folder-input"
		onchange={onUploadFolder}
	/>

	<ResourceList
		title={t('nav.files', 'Files')}
		titleInToolbar
		items={rlItems}
		emptyText={hiddenCount > 0
			? t('files.empty_hidden_title', { n: hiddenCount }, '{{n}} hidden item(s) in this folder')
			: t('files.empty_title', 'This folder is empty')}
		emptyHint={hiddenCount > 0
			? t(
					'files.empty_hidden_hint',
					"Files whose name starts with '.' are hidden. Toggle the setting to see them."
				)
			: t('files.empty_hint', 'Drop files here or use the Upload button to add files.')}
		emptyIcon={hiddenCount > 0 ? 'eye-slash' : 'folder'}
		{loading}
		error={error ?? undefined}
		selectable
		shiftRangeSelect
		showOwner
		showType
		showDate
		dateLabel={t('files.col_modified', 'Modified')}
		showPath={false}
		showDotfileToggle
		enableSystemDrop
		onsystemdrop={onDrop}
		groupBys={rlGroupBys}
		bind:groupBy
		bind:reversed
		hasMore={pageCursor !== undefined}
		onloadmore={loadMore}
		onreload={(orderBy) => {
			// Typed by `ResourceList<FolderOrderBy>` — no assertion needed.
			sortField = orderBy;
		}}
		onopen={rlOnOpen}
		onfavorite={rlOnFavorite}
		onshared={(item) => openShare(isFile(item) ? 'file' : 'folder', item.id, item.name)}
		oncontextmenu={rlOnContextMenu}
		onselectionchange={(ids) => replaceSet(selected, ids)}
		isDraggable={rlIsDraggable}
		isDropTarget={rlIsDropTarget}
		dropTargetId={dropFolderId}
		onitemdragstart={rlOnItemDragStart}
		onitemdragover={rlOnItemDragOver}
		onitemdragleave={rlOnItemDragLeave}
		onitemdrop={rlOnItemDrop}
	>
		{#snippet emptyAction()}
			<!-- Surfaces only when the folder isn't really empty — it's just
			     filtered because the user chose to hide dotfiles. Clicking
			     flips the app-wide `preferences.hideDotfiles` back off,
			     re-populating the list without a hunt through settings. -->
			{#if hiddenCount > 0}
				<button
					class="btn btn-secondary"
					onclick={() => preferences.setHideDotfiles(false)}
					data-testid="files-show-hidden-btn"
				>
					<Icon name="eye" />
					{t('files.show_hidden', 'Show hidden files')}
				</button>
			{/if}
		{/snippet}

		{#snippet breadcrumb()}
			<!--
				Shared component (2026-07-26 migration). Fetches the ancestor
				chain in ONE round-trip via `GET /api/folders/{id}/ancestors`
				(replaces the per-segment `buildCrumbs` walker + N `getFolder`
				requests). Root icon is derived from `access_source.kind` on
				the endpoint response — no more `drivesStore.findByRootFolderId`
				lookup here.

				`onDrop` prop preserves the row-drop-to-crumb behaviour: the
				component handles the `dragover`/`dragenter`/`dragleave` UI +
				`.drop-target` highlight; we get the target folder id + the
				raw event and dispatch to `onCrumbDrop`.
			-->
			<!--
				`oncontextmenu` opens the SAME menu a folder row opens —
				`openContext` with `kind: 'folder'`, so the entries, their
				order and their e2e hooks are the row's. Nothing here is
				breadcrumb-specific, which is the point: one menu, one
				definition of what right-clicking a folder offers.
			-->
			<FolderBreadcrumb
				folderId={currentId}
				onDrop={(target, e) => onCrumbDrop(e, target)}
				dragMime={DRAG_TYPE}
				systemDropTargetId={osDropHere ? currentId : null}
				onShare={(id, name) => openShare('folder', id, name)}
				oncontextmenu={(e, c) => openContext(e, 'folder', c.id, c.name)}
				reloadToken={breadcrumbToken}
			/>
		{/snippet}

		{#snippet actions()}
			<div class="upload-dropdown add-dropdown" data-testid="files-add-dropdown">
				<button
					class="btn btn-primary"
					data-testid="files-add-btn"
					onclick={() => (addMenuOpen = !addMenuOpen)}
					aria-haspopup="true"
					aria-expanded={addMenuOpen}
					aria-label={uploading ? t('files.uploading', 'Uploading…') : t('actions.add', 'Add')}
					title={uploading ? t('files.uploading', 'Uploading…') : t('actions.add', 'Add')}
				>
					<Icon name="plus" class="icon-mr" />
					<Icon name="caret-down" class="upload-caret" />
				</button>
				{#if addMenuOpen}
					<div class="upload-dropdown-menu" data-testid="files-add-menu">
						<button
							class="upload-dropdown-item"
							data-testid="files-new-folder-btn"
							onclick={() => {
								addMenuOpen = false;
								void onNewFolder();
							}}
						>
							<Icon name="folder-plus" />
							<span>{t('actions.new_folder', 'New folder')}</span>
						</button>
						<hr class="upload-dropdown-sep" />
						<button
							class="upload-dropdown-item"
							data-testid="files-upload-files-item"
							disabled={uploading}
							onclick={() => {
								addMenuOpen = false;
								fileInput?.click();
							}}
						>
							<Icon name="cloud-upload-alt" />
							<span>{t('actions.upload_files', 'Upload files')}</span>
						</button>
						<button
							class="upload-dropdown-item"
							data-testid="files-upload-folder-item"
							disabled={uploading}
							onclick={() => {
								addMenuOpen = false;
								folderInput?.click();
							}}
						>
							<Icon name="folder-open" />
							<span>{t('actions.upload_folder', 'Upload folder')}</span>
						</button>
						{#if newDocKinds.length > 0}
							<hr class="upload-dropdown-sep" />
							{#each newDocKinds as kind (kind)}
								<button
									class="upload-dropdown-item"
									data-testid="files-newdoc-{kind}-item"
									onclick={() => void onNewDocument(kind)}
								>
									<Icon name={NEW_DOC_KINDS[kind].icon} />
									<span>{t(NEW_DOC_KINDS[kind].label, NEW_DOC_KINDS[kind].fallback)}</span>
								</button>
							{/each}
						{/if}
					</div>
				{/if}
			</div>
		{/snippet}

		{#snippet batchActions(_sel)}
			<button
				class="batch-btn"
				title={t('files.add_favorites', 'Add to favorites')}
				data-testid="files-batch-favorite-btn"
				onclick={() => void batchFavorites()}
			>
				<Icon name="star" />
			</button>
			<button
				class="batch-btn"
				title={t('files.move', 'Move')}
				data-testid="files-batch-move-btn"
				onclick={batchMove}
			>
				<Icon name="arrows-alt" />
			</button>
			<button
				class="batch-btn"
				title={t('files.copy', 'Copy')}
				data-testid="files-batch-copy-btn"
				onclick={batchCopy}
			>
				<Icon name="copy" />
			</button>
			<button
				class="batch-btn"
				title={t('common.download', 'Download')}
				data-testid="files-batch-download-btn"
				onclick={() => void batchDownload()}
			>
				<Icon name="download" />
			</button>
			<ConfirmButton
				class="batch-btn batch-btn-danger"
				title={t('common.delete', 'Delete')}
				confirmLabel={deleteConfirmLabel()}
				data-testid="files-batch-delete-btn"
				onconfirm={batchDelete}
				icon="trash"
			/>
		{/snippet}
	</ResourceList>
</div>

{#if moveDialog.component}
	{@const MoveDialog = moveDialog.component}
	<MoveDialog
		bind:open={moveOpen}
		item={actionTarget}
		items={moveItems}
		mode={moveMode}
		onmoved={() => {
			clearSelection();
			void reload();
		}}
	/>
{/if}
{#if shareDialog.component}
	{@const ShareDialog = shareDialog.component}
	<ShareDialog
		bind:open={shareOpen}
		item={actionTarget}
		onretarget={(target) => {
			// Clicking an inherited grant's source chip. Its href already
			// navigates this page to that folder, but /files → /files is
			// the same route, so nothing remounts and the dialog would
			// keep showing the folder we just left — with the grant still
			// greyed and uneditable. Re-pointing it makes the grant
			// direct, which is the whole reason the user clicked.
			//
			// The chip only ever emits a folder — a drive has no
			// browsable URL and renders as flat text, not a link — but
			// `Target.kind` carries the wider grant vocabulary. Narrow
			// instead of casting, so a future drive-linking chip fails
			// here loudly rather than assigning an unbrowsable id.
			//
			// Rebuilt field-by-field rather than assigned whole: `Target`
			// is a plain interface, not a discriminated union, so checking
			// `target.kind` narrows the FIELD but leaves `target` itself
			// typed as-is. Naming the fields is what carries the narrowed
			// `kind` through.
			if (target.kind !== 'file' && target.kind !== 'folder') return;
			actionTarget = { id: target.id, name: target.name, kind: target.kind };
		}}
	/>
{/if}
{#if fileViewer.component}
	{@const FileViewer = fileViewer.component}
	<FileViewer
		bind:open={viewerOpen}
		file={viewerFile}
		files={viewerFiles}
		onnavigate={(f) => openFile(f, true)}
	/>
{/if}
{#if wopiEditor.component}
	{@const WopiEditor = wopiEditor.component}
	<WopiEditor
		bind:open={wopiOpen}
		fileId={wopiFile?.id ?? null}
		fileName={wopiFile?.name ?? ''}
		action={wopiAction}
	/>
{/if}

{#if ctxOpen && ctxTarget}
	<ContextMenu
		x={ctxX}
		y={ctxY}
		entries={ctxEntries}
		testid="files-context-menu"
		scrimTestid="files-context-menu-scrim"
		onclose={closeContext}
	/>
{/if}

{#if conflictAnalysis}
	<UploadConflictDialog
		bind:open={conflictDialogOpen}
		conflicts={conflictAnalysis.conflicts}
		newCount={conflictAnalysis.newEntries.length}
		identicalCount={conflictAnalysis.identicalEntries.length}
		onresolve={(resolutions) => conflictResolver?.(resolutions)}
		oncancel={() => conflictResolver?.(null)}
	/>
{/if}

<style>
	.files-page {
		min-height: 100%;
	}

	/* "Dropping anywhere here uploads into the folder you're looking at."
	   A frame round the view, the counterpart of the highlight a folder row
	   or a crumb takes when IT is the destination — one rule for every
	   case: the highlighted thing is where the files go.

	   Hence `--color-warning-border` and a plain solid line: a drop
	   destination is ONE state in this app, so it gets one colour and one
	   border style whatever the size of the thing wearing it (Ed,
	   2026-11-13). The four siblings that share it —
	   `.file-item.drop-target` (list + grid),
	   `.breadcrumb-link.drop-target`, `.nav-item--drop-target` and
	   `.drive-picker__row--drop-target` — were all dashed and all went
	   solid in the same change; a dash reads as an edge round one small
	   item and as a busy seam at window length, so nothing is gained by
	   splitting the style by size.

	   Pinned to the VIEWPORT as a pseudo-element — the third attempt, and
	   the only one where all four sides survive. The two before it died on
	   the same rule: a box's border and outline paint UNDER its children,
	   and the children here have opaque backgrounds.

	     1. `outline` on `.files-dropzone`, offset inwards — covered
	        outright by the rows and cards.
	     2. `outline` on `.content-area`, sitting in its `--space-5
	        --gutter` padding, the one band no child paints in — three
	        sides visible, but `.page-sticky-header` cancels that top
	        padding to stick flush, so its opaque `--color-bg-page` ate the
	        top run as soon as the list was scrolled. Having the header
	        paint that run itself was tried too: at rest the header sits
	        BELOW the frame's top edge, so it read as a stray second line
	        across `.rl-toolbar`.

	   So the frame has to be painted ABOVE the content, which is what
	   `--z-overlay` (2000, over `--z-sticky`'s 100) is for. "Above" costs
	   nothing here, and that is the whole point: this is a 2px line and
	   NOTHING else — no background wash, no card, no label — which is how
	   it differs from the full-page overlay this started as and which Ed
	   had removed. `pointer-events: none` so every drag event still reaches
	   the page underneath.

	   Framing the whole window rather than just the listing is honest
	   rather than lazy: `onWindowDrop` accepts a drop anywhere on this
	   page, sidebar and chrome included, and routes it to the current
	   folder.

	   `inset: 2px` keeps the line clear of the viewport edge, where the
	   outer pixel would be clipped. */
	.files-dropzone--drop-here::after {
		position: fixed;
		inset: 2px;
		border: 2px solid var(--color-warning-border);
		border-radius: var(--radius-xl);
		pointer-events: none;
		content: '';
		z-index: var(--z-overlay);
	}

	/* The context menu's scrim and panel styles live in
	   `ContextMenu.svelte` now, including the z-index pair that has to
	   clear `.page-sticky-header` (`--z-sticky` = 100) so an outside
	   click on the breadcrumb or action bar reaches the scrim. */
</style>
