<script lang="ts">
	import EmptyState from '$lib/components/EmptyState.svelte';
	import VirtualRows from '$lib/components/VirtualRows.svelte';
	import { lazyComponent } from '$lib/composables/lazyComponent.svelte';
	import { useSelection } from '$lib/composables/useSelection.svelte';
	import { errorToast } from '$lib/utils/errors';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import { onMount } from 'svelte';
	import {
		batchTrash,
		fetchPhotos,
		type PhotoItem,
		type PhotosKind
	} from '$lib/api/endpoints/photos';
	// §7 part 3g: the axis comes from the SDK now. `endpoints/photos.ts`
	// used to re-declare it as `PhotosOrderBy`, identical to this union.
	import type { PhotoOrderBy } from '$lib/api/generated/openapi/types.gen';
	import { fetchHashSiblings, type HashSibling } from '$lib/api/endpoints/dedup';
	import DedupSiblingsDialog from '$lib/components/DedupSiblingsDialog.svelte';
	import ConfirmButton from '$lib/components/ConfirmButton.svelte';
	import { peopleEnabled } from '$lib/api/endpoints/people';
	import { fileDownloadUrl, fileThumbnailUrl } from '$lib/api/endpoints/files';
	import { listDrives } from '$lib/api/endpoints/drives';
	import { driveIcon } from '$lib/stores/drives.svelte';
	import type { Drive, FileItem } from '$lib/api/types';
	import Icon from '$lib/icons/Icon.svelte';
	import { preferences } from '$lib/stores/preferences.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { ui } from '$lib/stores/ui.svelte';
	import { deleteConfirmLabel } from '$lib/utils/deleteConfirm';
	import { filterDotfiles } from '$lib/utils/dotfileFilter';
	import { dateTimeFormatFor } from '$lib/utils/display';
	import { isVideo, photoTimestamp } from '$lib/utils/media';
	import { PhotoTimeline, type GroupMode, type PhotoRow } from '$lib/utils/photoTimeline';

	type Tab = 'moments' | 'places' | 'people';
	let tab = $state<Tab>('moments');

	// The lightbox, the (maplibre-backed) places map and the people view are all
	// heavy and off the initial path, so each loads on first use: the lightbox
	// when a photo is opened, the map/people views when their tab is selected.
	const photoLightbox = lazyComponent(() => import('$lib/components/PhotoLightbox.svelte'));
	const placesMap = lazyComponent(() => import('$lib/components/PlacesMap.svelte'));
	const peopleView = lazyComponent(() => import('$lib/components/PeopleView.svelte'));
	let peopleAvailable = $state(false);

	let items = $state<PhotoItem[]>([]);
	// Client-side dotfile filter over `items`. Applied here (not
	// server-side) because the filter is a UI-only preference and
	// applies uniformly across every listing surface. Lightbox +
	// grouping consume `visibleItems`; mutations still target `items`
	// (the raw fetched set) so a deletion still removes the photo even
	// if it's currently hidden by the filter.
	const visibleItems = $derived(filterDotfiles(items, preferences.hideDotfiles));
	// Count of items suppressed by the dotfile filter — surfaced in
	// the empty-state hint below so a `.thumbnails/`-only photos view
	// doesn't read as "no photos yet".
	const hiddenCount = $derived(preferences.hideDotfiles ? items.length - visibleItems.length : 0);
	let cursor = $state<string | null>(null);
	let exhausted = $state(false);
	let loading = $state(false);
	let error = $state<string | null>(null);
	let sentinel = $state<HTMLElement | null>(null);
	/** Usable content width of the grid, for the justified layout. */
	let gridWidth = $state(0);

	const GROUP_KEY = 'oxi-photos-group';
	const KIND_KEY = 'oxi-photos-kind';
	const DRIVE_KEY = 'oxi-photos-drive';
	const FAVORITE_KEY = 'oxi-photos-favorite-only';
	const ORDER_BY_KEY = 'oxi-photos-order-by';
	const REVERSE_KEY = 'oxi-photos-reverse';
	let groupMode = $state<GroupMode>('month');
	/** Open/close for the group-by dropdown trigger. Mirrors the
	 *  drive and order-by filters — same `.group-by-selector`
	 *  outside-click behaviour. */
	let groupByOpen = $state(false);
	/** Human label for the active group mode — shown on the trigger
	 *  button. Falls through the generic `view_{period}ly` i18n keys
	 *  already present in en.json. */
	const groupModeLabel = $derived(
		groupMode === 'day'
			? t('photos.view_daily', 'Day')
			: groupMode === 'month'
				? t('photos.view_monthly', 'Month')
				: t('photos.view_yearly', 'Year')
	);
	$effect(() => {
		if (!groupByOpen) return;
		const onDown = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.group-mode-filter')) groupByOpen = false;
		};
		window.addEventListener('pointerdown', onDown);
		return () => window.removeEventListener('pointerdown', onDown);
	});
	/**
	 * §6 — media-kind filter. Backed by `?kind=` on the server;
	 * `'all'` sends no query param so the default URL stays short.
	 */
	let kindFilter = $state<PhotosKind>('all');
	/**
	 * §6b — drive-scope filter. `null` is the cross-drive feed; a
	 * uuid restricts to that drive. The drive-select dropdown lists
	 * only drives with `policies.include_in_photo_index === true`
	 * — otherwise the uploaded content never shows up in the
	 * timeline anyway, so picking one would land on an empty view.
	 */
	let driveFilter = $state<string | null>(null);
	/**
	 * Toggle for the "favourites only" filter — passes
	 * `?favorite_only=true` to the server when on. Default off keeps
	 * the full feed. Reset-and-reload fires on flip since the server
	 * returns 400 if a cursor is reused across filter axes.
	 */
	let favoriteFilter = $state(false);
	/**
	 * §3 — sort axis + direction. Three accepted values on the server;
	 * `captured_at` is the historic Photos default (EXIF capture date,
	 * falling back to upload time). `reverse` flips newest-first (the
	 * default) to oldest-first on whichever axis is chosen. Both ride
	 * through to `/api/photos/resources` as `?order_by=` + `?reverse=`
	 * and the server returns 400 if a cursor is reused across a flip,
	 * so a change here MUST reset-and-reload (same as kind / drive /
	 * favourites).
	 */
	let orderBy = $state<PhotoOrderBy>('captured_at');
	let reverse = $state(false);
	/** Open/close for the order-by dropdown trigger. */
	let orderByOpen = $state(false);
	/** Icon + label for the active axis — mirrors the active-drive
	 *  readout on the drive filter. */
	const orderByLabel = $derived(
		orderBy === 'captured_at'
			? t('photos.sort.captured_at', 'Captured date')
			: orderBy === 'created_at'
				? t('photos.sort.created_at', 'Upload date')
				: t('photos.sort.updated_at', 'Last modified')
	);
	// Close the order-by dropdown on an outside click. Same mechanism
	// the drive filter uses.
	$effect(() => {
		if (!orderByOpen) return;
		const onDown = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.order-by-filter')) orderByOpen = false;
		};
		window.addEventListener('pointerdown', onDown);
		return () => window.removeEventListener('pointerdown', onDown);
	});
	/**
	 * Drives the dropdown lists. Loaded once on mount; filtered to
	 * entries whose typed policy bag has `include_in_photo_index`
	 * set true (the server-side eligibility rule for the photo
	 * axis).
	 */
	let availableDrives = $state<Drive[]>([]);
	/** Dropdown open/close for the drive-filter trigger. Matches the
	 *  pattern used by `DisplayModeControls` and the /shared kind
	 *  filter — same `.group-by-selector` CSS classes in
	 *  `styles/ported/buttons.css`. */
	let driveFilterOpen = $state(false);
	/** Current label shown on the dropdown trigger — the chosen drive's
	 *  name, or "All drives" when the filter is off. */
	const driveFilterLabel = $derived(
		driveFilter
			? (availableDrives.find((d) => d.id === driveFilter)?.name ??
					t('photos.all_drives', 'All drives'))
			: t('photos.all_drives', 'All drives')
	);
	/** Icon on the trigger button — mirrors the active drive's icon
	 *  when scoped, falls back to the generic `hdd` glyph in the
	 *  cross-drive view. */
	const driveFilterIcon = $derived.by(() => {
		if (!driveFilter) return 'hdd';
		const d = availableDrives.find((x) => x.id === driveFilter);
		return d ? driveIcon(d) : 'hdd';
	});
	// Close the drive-filter dropdown on an outside click. Same
	// mechanism DisplayModeControls uses for the group-by menu.
	$effect(() => {
		if (!driveFilterOpen) return;
		const onDown = (e: MouseEvent) => {
			if (!(e.target as HTMLElement).closest('.drive-filter')) driveFilterOpen = false;
		};
		window.addEventListener('pointerdown', onDown);
		return () => window.removeEventListener('pointerdown', onDown);
	});
	const selected = useSelection();
	let lightbox = $state(-1); // index into `items`, -1 = closed

	$effect(() => {
		if (lightbox >= 0) void photoLightbox.load();
		if (tab === 'places') void placesMap.load();
		else if (tab === 'people') void peopleView.load();
	});

	/** Locale-aware label for a bucket's representative date. */
	function bucketLabel(d: Date, mode: GroupMode): string {
		if (mode === 'year') return `${d.getFullYear()}`;
		if (mode === 'month')
			return dateTimeFormatFor(undefined, { year: 'numeric', month: 'long' }).format(d);
		return dateTimeFormatFor(undefined, {
			weekday: 'long',
			year: 'numeric',
			month: 'long',
			day: 'numeric'
		}).format(d);
	}

	// ── Virtualized row model ────────────────────────────────────────────────
	// Flatten the date groups into a single list of fixed-height rows (a header
	// or a strip of sized tiles) that VirtualRows windows. Because pages arrive
	// newest-first, each append only extends the last group or adds new ones, so
	// PhotoTimeline re-buckets only the fresh page and re-lays-out only the
	// groups that changed — a full scroll stays O(N), not O(N²) (the old
	// `groups`→`photoRows` derive chain re-grouped + re-packed the whole library
	// on every 60-item page). See photoGrouping.bench.test.ts.
	// `sync` mutates the timeline's (non-reactive) internal group/row caches and
	// returns the flat rows. Driven from `$derived.by` for idempotence: if the
	// deps re-fire without an actual append, `sync` sees a non-growing list and
	// safely full-rebuilds — same output as the pure `buildPhotoRows`.
	const timeline = new PhotoTimeline();
	// `mobile` as state fed by one MediaQueryList listener: the derive below
	// re-runs on every page append, and `window.matchMedia(...)` inside it was
	// a per-recompute style/layout read that only changes on viewport-class
	// crossings — now those crossings push the boolean instead.
	let isMobile = $state(false);
	$effect(() => {
		if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
		const mql = window.matchMedia('(max-width: 768px)');
		isMobile = mql.matches;
		const onchange = (e: MediaQueryListEvent) => {
			isMobile = e.matches;
		};
		mql.addEventListener('change', onchange);
		return () => mql.removeEventListener('change', onchange);
	});
	const photoRows = $derived.by<PhotoRow[]>(() =>
		timeline.sync(visibleItems, {
			groupMode,
			// Pinned to `'square'` since the per-user layout toggle was
			// retired alongside the §6 filter wiring; keeping the util
			// signature intact means the justified-packing code stays
			// available if a future preference brings it back. The
			// Flickr-style justified layout + its toolbar button
			// originally shipped in commit 75ee9b7c
			// (`feat(photos): justified (aspect-preserving) layout
			// option`, Jun 2026) — git-show it to recover the toggle
			// markup, localStorage persistence, and the i18n copy.
			layoutMode: 'square',
			width: gridWidth,
			mobile: isMobile,
			timestampOf: photoTimestamp,
			labelOf: bucketLabel
		})
	);

	async function loadMore() {
		if (loading || exhausted) return;
		loading = true;
		error = null;
		try {
			const page = await fetchPhotos(60, {
				cursor,
				kind: kindFilter,
				driveId: driveFilter,
				favoriteOnly: favoriteFilter,
				orderBy,
				reverse
			});
			items = [...items, ...page.items];
			cursor = page.nextCursor;
			if (!page.nextCursor) exhausted = true;
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
			exhausted = true;
		} finally {
			loading = false;
		}
	}

	function setGroupMode(m: GroupMode) {
		if (groupMode === m) return;
		groupMode = m;
		if (typeof localStorage !== 'undefined') localStorage.setItem(GROUP_KEY, m);
	}

	/**
	 * Called on every filter change (`kindFilter`, `driveFilter`,
	 * `favoriteFilter`). Pagination state keys off the server-issued
	 * cursor, and the server returns 400 if a cursor is reused across
	 * a filter flip — so flipping any filter MUST reset `cursor` /
	 * `exhausted` and refetch from page 1. Selection also clears:
	 * a photo selected under one filter may not exist in the next
	 * view, and the batch bar would otherwise refer to invisible ids.
	 *
	 * The grid stays painted with the previous items until the new
	 * page 1 arrives, then swaps atomically. Clearing `items` up
	 * front (as the pre-fix code did) caused a full-grid flash +
	 * loading-indicator cycle on every filter click that read as
	 * a page reload. Scroll position is preserved on purpose — the
	 * user can review the delta where they are and the virtualised
	 * grid stays mounted.
	 */
	async function resetAndReload() {
		cursor = null;
		exhausted = false;
		selected.clear();
		loading = true;
		error = null;
		try {
			const page = await fetchPhotos(60, {
				cursor: null,
				kind: kindFilter,
				driveId: driveFilter,
				favoriteOnly: favoriteFilter,
				orderBy,
				reverse
			});
			items = page.items;
			cursor = page.nextCursor;
			if (!page.nextCursor) exhausted = true;
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
			items = [];
			exhausted = true;
		} finally {
			loading = false;
		}
	}

	function setKindFilter(k: PhotosKind) {
		if (kindFilter === k) return;
		kindFilter = k;
		if (typeof localStorage !== 'undefined') localStorage.setItem(KIND_KEY, k);
		void resetAndReload();
	}

	function setDriveFilter(id: string | null) {
		if (driveFilter === id) return;
		driveFilter = id;
		if (typeof localStorage !== 'undefined') {
			if (id) localStorage.setItem(DRIVE_KEY, id);
			else localStorage.removeItem(DRIVE_KEY);
		}
		void resetAndReload();
	}

	function toggleFavoriteFilter() {
		favoriteFilter = !favoriteFilter;
		if (typeof localStorage !== 'undefined') {
			if (favoriteFilter) localStorage.setItem(FAVORITE_KEY, 'true');
			else localStorage.removeItem(FAVORITE_KEY);
		}
		void resetAndReload();
	}

	function setOrderBy(axis: PhotoOrderBy) {
		if (orderBy === axis) return;
		orderBy = axis;
		if (typeof localStorage !== 'undefined') {
			// Default (captured_at) stays implicit — removing the key
			// keeps a clean localStorage for the common case.
			if (axis === 'captured_at') localStorage.removeItem(ORDER_BY_KEY);
			else localStorage.setItem(ORDER_BY_KEY, axis);
		}
		void resetAndReload();
	}

	function toggleReverse() {
		reverse = !reverse;
		if (typeof localStorage !== 'undefined') {
			if (reverse) localStorage.setItem(REVERSE_KEY, 'true');
			else localStorage.removeItem(REVERSE_KEY);
		}
		void resetAndReload();
	}

	/** A plain tile click toggles selection once anything is selected, else opens the lightbox. */
	function onTileClick(p: PhotoItem) {
		if (selected.size > 0) selected.toggle(p.id);
		// Lightbox index refers to what's actually rendered — grouping
		// loops `visibleItems`, so the index space must too. If we
		// used `items` here a hidden photo could ride the paging
		// buttons even though it doesn't appear in the grid.
		else lightbox = visibleItems.findIndex((x) => x.id === p.id);
	}

	function onDeletePhoto(id: string) {
		items = items.filter((p) => p.id !== id);
		selected.delete(id);
	}

	function downloadSelected() {
		for (const id of selected.ids) {
			const a = document.createElement('a');
			a.href = fileDownloadUrl(id);
			a.download = '';
			document.body.appendChild(a);
			a.click();
			a.remove();
		}
	}

	// §9b Layer 2 dedup chooser state. Opened only on the single-select
	// path when the clicked tile carries `has_blob_siblings: true` — the
	// listing-level signal that the §9 within-drive DISTINCT ON hid at
	// least one other visible file referencing the same bytes. For
	// multi-select trashing we fall back to the plain confirm; the
	// per-tile sibling fan-out can diverge arbitrarily across a mixed
	// selection and a chooser-of-choosers is not what the UX needs.
	let dedupDialogOpen = $state(false);
	let dedupSiblings = $state<HashSibling[]>([]);
	let dedupTruncated = $state(false);
	let dedupOriginId = $state<string>('');

	/**
	 * Try to open the dedup chooser for one tile. Returns `true` when the
	 * chooser was opened (caller should skip its default confirm flow);
	 * `false` when there's nothing to disambiguate (no sibling flag, no
	 * live siblings beyond the origin, or the probe failed — in which
	 * case the caller falls back to its plain confirm).
	 *
	 * Shared between the gallery delete gesture (`trashSelected` on a
	 * single-select) and the lightbox's `onDeleteRequested` hook so both
	 * entry points reach the same chooser.
	 */
	async function tryOpenDedupChooser(target: PhotoItem): Promise<boolean> {
		if (!target.has_blob_siblings || !target.content_hash) return false;
		try {
			const resp = await fetchHashSiblings(target.content_hash);
			// The dialog filters trashed siblings out — gating here on
			// "any LIVE sibling other than the origin tile" avoids
			// opening an empty-list chooser when every other copy is
			// already in trash (the §9 live-only `has_blob_siblings`
			// flag can diverge from the Layer 2 live set between the
			// listing fetch and this probe, e.g. after a sibling was
			// trashed in another tab).
			const liveOthers = resp
				? resp.siblings.filter((s) => !s.is_trashed && s.file_id !== target.id)
				: [];
			if (resp && liveOthers.length > 0) {
				dedupSiblings = resp.siblings;
				dedupTruncated = resp.truncated;
				dedupOriginId = target.id;
				dedupDialogOpen = true;
				return true;
			}
		} catch {
			// Fall through — a failed probe should not block the delete
			// the user explicitly asked for.
		}
		return false;
	}

	async function trashSelected() {
		const ids = selected.values();

		// Single-tile trash where the server flagged `has_blob_siblings:
		// true` — hand off to the dedup chooser so the user can decide
		// which copies to actually trash. Multi-select stays on the
		// plain delete; the per-tile sibling fan-out can diverge
		// arbitrarily across a mixed selection and a chooser-of-choosers
		// is not what the UX needs.
		if (ids.length === 1) {
			const target = items.find((p) => p.id === ids[0]);
			if (target && (await tryOpenDedupChooser(target))) return;
		}

		await runBatchTrash(ids);
	}

	/**
	 * Lightbox hook: route the lightbox's delete gesture through the dedup
	 * chooser when the tile has siblings. Returning `true` tells the
	 * lightbox "I took over, do not run your default confirm+delete flow"
	 * — the chooser's confirm path updates `items`, and the lightbox's
	 * own clamp-index effect slides to the next tile.
	 */
	async function onLightboxDeleteRequested(target: PhotoItem | FileItem): Promise<boolean> {
		// The lightbox types `items` as `FileItem[]` for its share-page
		// reuse case; a PhotoItem is a superset so the runtime check
		// works regardless of what the compiler sees.
		const asPhoto = target as PhotoItem;
		if (await tryOpenDedupChooser(asPhoto)) return true;
		// The lightbox's default path calls the single-file `deleteFile`
		// endpoint, not the batchTrash / item-removal pipeline the Photos
		// page uses. Route to the same pipeline so item-list consistency
		// is maintained.
		await runBatchTrash([target.id]);
		return true;
	}

	async function runBatchTrash(ids: string[]) {
		try {
			const trashed = await batchTrash(ids);
			if (trashed.size > 0) {
				items = items.filter((p) => !trashed.has(p.id));
				for (const id of trashed) selected.delete(id);
			}
			if (trashed.size < ids.length) {
				ui.notify(
					t(
						'photos.trash_partial',
						{ ok: trashed.size, total: ids.length },
						'{{ok}} of {{total}} moved to trash.'
					),
					'warning'
				);
			} else {
				ui.notify(t('photos.trashed', { n: trashed.size }, '{{n}} moved to trash.'), 'success');
			}
		} catch (e) {
			errorToast(e);
		}
	}

	function onDedupConfirm(ids: string[]) {
		if (ids.length === 0) return;
		void runBatchTrash(ids);
	}

	/**
	 * A tile thumbnail failed to load — no server thumbnail yet (SVGs the backend
	 * can't rasterise; a video whose server-side frame extraction is still running
	 * or unavailable) or a transient error. Hide the broken <img> so the
	 * always-present placeholder (and, for videos, the play badge) shows through.
	 *
	 * Video thumbnails are now produced server-side (ffmpeg) on upload through the
	 * same WebP pipeline as photos — the browser no longer re-downloads the video
	 * to extract a frame.
	 */
	function onThumbError(e: Event) {
		(e.currentTarget as HTMLImageElement).style.display = 'none';
	}

	onMount(() => {
		const savedGroup = typeof localStorage !== 'undefined' ? localStorage.getItem(GROUP_KEY) : null;
		if (savedGroup === 'day' || savedGroup === 'month' || savedGroup === 'year')
			groupMode = savedGroup;
		const savedKind = typeof localStorage !== 'undefined' ? localStorage.getItem(KIND_KEY) : null;
		if (savedKind === 'all' || savedKind === 'photo' || savedKind === 'video')
			kindFilter = savedKind;
		if (typeof localStorage !== 'undefined' && localStorage.getItem(FAVORITE_KEY) === 'true')
			favoriteFilter = true;
		const savedOrderBy =
			typeof localStorage !== 'undefined' ? localStorage.getItem(ORDER_BY_KEY) : null;
		// §6 renamed the `updated_at` axis to `modified_at`. This preference
		// is PERSISTED, so stored values outlive the deploy: anyone who had
		// picked "Last modified" has `updated_at` in localStorage, which now
		// matches no axis and would silently fall back to the default —
		// changing their view for no visible reason. Map it on read.
		if (savedOrderBy === 'updated_at') orderBy = 'modified_at';
		else if (
			savedOrderBy === 'captured_at' ||
			savedOrderBy === 'created_at' ||
			savedOrderBy === 'modified_at'
		)
			orderBy = savedOrderBy;
		if (typeof localStorage !== 'undefined' && localStorage.getItem(REVERSE_KEY) === 'true')
			reverse = true;
		const savedDrive = typeof localStorage !== 'undefined' ? localStorage.getItem(DRIVE_KEY) : null;
		// Restored unconditionally — if the drive is since gone (deleted,
		// policy flipped off), the server returns an empty page via the
		// anti-enum path and the dropdown will drop the stale entry once
		// the drives load lands below.
		if (savedDrive) driveFilter = savedDrive;
		// Hydrate the drive-selector list. Filter to drives that opt into
		// the photo axis — picking a non-opted-in drive would always land
		// on an empty view, so there is no point surfacing them. Failure
		// is non-fatal: the dropdown stays empty, the cross-drive feed
		// still works.
		void listDrives()
			.then((drives) => {
				availableDrives = drives.filter(
					(d) =>
						(d.policies as { include_in_photo_index?: boolean })?.include_in_photo_index === true
				);
				// If a restored `driveFilter` isn't in the eligible set,
				// drop back to the cross-drive view silently.
				if (driveFilter && !availableDrives.some((d) => d.id === driveFilter)) {
					driveFilter = null;
					if (typeof localStorage !== 'undefined') localStorage.removeItem(DRIVE_KEY);
				}
			})
			.catch(() => {
				/* intentional: dropdown stays empty, cross-drive feed still works */
			});
		void loadMore();
		peopleAvailable = peopleEnabled();
	});

	$effect(() => {
		// Re-observe on every page: the observer only fires on an edge, so a page
		// of only hidden dotfiles would leave the timeline blank (#529).
		void items;
		if (!sentinel) return;
		const obs = new IntersectionObserver(
			(entries) => {
				if (entries.some((e) => e.isIntersecting)) void loadMore();
			},
			{ rootMargin: '600px' }
		);
		obs.observe(sentinel);
		return () => obs.disconnect();
	});

	const MODES: GroupMode[] = ['day', 'month', 'year'];
</script>

<svelte:head><title>{t('nav.photos', 'Photos')} · OxiCloud</title></svelte:head>

<div class="page-sticky-header">
	<div class="actions-bar">
		<div class="photos-head">
			<h1 class="page-title">{t('nav.photos', 'Photos')}</h1>
			<div class="photos-subnav" role="tablist" aria-label={t('nav.photos', 'Photos')}>
				<button
					class="subnav__tab"
					class:active={tab === 'moments'}
					role="tab"
					aria-selected={tab === 'moments'}
					data-testid="photos-tab-moments"
					onclick={() => (tab = 'moments')}
				>
					{t('photos.tab_moments', 'Moments')}
				</button>
				{#if serverConfig.features.places}
					<button
						class="subnav__tab"
						class:active={tab === 'places'}
						role="tab"
						aria-selected={tab === 'places'}
						data-testid="photos-tab-places"
						onclick={() => (tab = 'places')}
					>
						{t('photos.tab_places', 'Places')}
					</button>
				{/if}
				{#if peopleAvailable && serverConfig.features.faces}
					<button
						class="subnav__tab"
						class:active={tab === 'people'}
						role="tab"
						aria-selected={tab === 'people'}
						data-testid="photos-tab-people"
						onclick={() => (tab = 'people')}
					>
						{t('photos.tab_people', 'People')}
					</button>
				{/if}
			</div>
		</div>
		{#if tab === 'moments'}
			<!-- Toolbar uses the shared `.actions-bar` class from
		     `styles/ported/content.css` (same contract as /files,
		     /favorites, /recent, /trash via ResourceList's ActionBar).
		     Fixed 60px height eliminates layout shift when
		     `BatchSelectionBar` mounts; `justify-content: space-between`
		     distributes the always-present start slot (`.action-buttons`
		     — holds the batch pill) and the end slot (filter clusters).
		     The start slot carries `flex: auto` globally so the batch
		     pill fills the leading space, pushing filter clusters to
		     the trailing edge. -->
			<!-- Start slot. `.action-buttons` always renders (reserves
			     the leading space + carries `flex: auto` so the slot
			     fills); when selection is non-empty it ALSO gets the
			     `.batch-selection-bar` modifier so the shared
			     `styles/ported/batchToolbar.css` paints the pill
			     styling (background, padding, rounded corners) on the
			     same element. Matches ResourceList's inline pattern on
			     /files — SAME element carries BOTH classes
			     simultaneously. -->
			<div
				class="action-buttons"
				class:batch-selection-bar={selected.size > 0}
				data-testid={selected.size > 0 ? 'photos-batch-bar' : undefined}
			>
				{#if selected.size > 0}
					<button
						class="batch-bar-close"
						title={t('common.clear', 'Clear selection')}
						aria-label={t('common.clear', 'Clear selection')}
						data-testid="photos-batch-bar-clear-btn"
						onclick={() => selected.clear()}
					>
						<Icon name="times" />
					</button>
					<span class="batch-bar-count">
						{t('files.selected_count', { count: selected.size }, '{{count}} selected')}
					</span>
					<div class="batch-bar-actions">
						<button
							class="batch-btn"
							title={t('common.download', 'Download')}
							data-testid="photos-batch-download-btn"
							onclick={downloadSelected}
						>
							<Icon name="download" />
						</button>
						<ConfirmButton
							class="batch-btn batch-btn-danger"
							title={t('common.delete', 'Delete')}
							confirmLabel={deleteConfirmLabel()}
							data-testid="photos-batch-delete-btn"
							onconfirm={trashSelected}
							icon="trash"
						/>
					</div>
				{/if}
			</div>
			<div class="actions-bar__end">
				<!-- Toolbar order (left → right):
				     1. Media kind (all / photo / video)   — WHAT content
				     2. Favourites-only toggle             — SUBSET of what
				     3. Drive selector                     — SCOPE
				     4. Group-by (day / month / year)      — AGGREGATION
				     5. Order-by (axis + direction)        — SORT
				     Reads left-to-right as "narrow down → how to view". -->
				<div class="seg" role="group" aria-label={t('photos.filter_kind', 'Media type')}>
					<button
						class="seg__btn"
						class:active={kindFilter === 'all'}
						title={t('photos.kind.all', 'All')}
						aria-label={t('photos.kind.all', 'All')}
						data-testid="photos-kind-all-btn"
						onclick={() => setKindFilter('all')}
					>
						<Icon name="images" />
					</button>
					<button
						class="seg__btn"
						class:active={kindFilter === 'photo'}
						title={t('photos.kind.photo', 'Photos')}
						aria-label={t('photos.kind.photo', 'Photos')}
						data-testid="photos-kind-photo-btn"
						onclick={() => setKindFilter('photo')}
					>
						<Icon name="image" />
					</button>
					<button
						class="seg__btn"
						class:active={kindFilter === 'video'}
						title={t('photos.kind.video', 'Videos')}
						aria-label={t('photos.kind.video', 'Videos')}
						data-testid="photos-kind-video-btn"
						onclick={() => setKindFilter('video')}
					>
						<Icon name="video" />
					</button>
				</div>
				<!-- Favourites-only toggle. Same `.toggle-btn` pattern as the
		     dotfile eye on DisplayModeControls, with a `.favorite-btn`
		     modifier that opts OUT of the shared active-state
		     background change — the only visible toggle signal is
		     the star's fill colour (grey → gold), matching the
		     favorite-star treatment on the file list. -->
				<button
					type="button"
					class="toggle-btn favorite-btn"
					class:active={favoriteFilter}
					title={favoriteFilter
						? t('photos.filter_favorite_on', 'Showing favourites only — click to show all')
						: t('photos.filter_favorite_off', 'Show favourites only')}
					aria-label={t('photos.filter_favorite', 'Favourites only')}
					aria-pressed={favoriteFilter}
					data-testid="photos-favorite-filter-btn"
					onclick={toggleFavoriteFilter}
				>
					<Icon name="star" />
				</button>
				<div class="actions-bar__view">
					<span class="view-toggle-separator"></span>
					<!-- §3 — Sort axis dropdown + direction toggle. Mirrors the
		     `.group-by-selector` + `.sort-dir-btn` pattern from
		     ListToolbar so the trigger button + popup + arrow look
		     identical to the files-list toolbar. Three axes:
		     Captured (default, EXIF with upload-time fallback),
		     Upload (pure created_at), Modified (updated_at). The
		     up-arrow glyph flips class:active when `reverse=true`. -->
					<div class="group-by-selector order-by-filter" data-testid="photos-order-by-filter">
						<button
							type="button"
							class="toggle-btn sort-dir-btn"
							class:active={reverse}
							title={t('photos.sort.direction', 'Sort direction')}
							aria-label={t('photos.sort.direction', 'Sort direction')}
							aria-pressed={reverse}
							data-testid="photos-sort-direction-btn"
							onclick={toggleReverse}
						>
							<Icon name="arrow-up" />
						</button>
						<button
							type="button"
							class="toggle-btn group-by-btn active"
							title={t('photos.sort.title', 'Sort by')}
							aria-haspopup="true"
							aria-expanded={orderByOpen}
							data-testid="photos-order-by-filter-btn"
							onclick={(e) => {
								e.stopPropagation();
								orderByOpen = !orderByOpen;
							}}
						>
							<Icon name="arrow-up-a-z" />
							<span class="group-by-label">{orderByLabel}</span>
						</button>
						{#if orderByOpen}
							<div
								class="group-by-menu"
								role="menu"
								tabindex="-1"
								onclick={(e) => e.stopPropagation()}
								onkeydown={(e) => e.key === 'Escape' && (orderByOpen = false)}
							>
								<button
									type="button"
									class="group-by-option"
									class:active={orderBy === 'captured_at'}
									data-testid="photos-order-by-captured-at"
									onclick={() => {
										setOrderBy('captured_at');
										orderByOpen = false;
									}}
								>
									<Icon name="arrow-up-a-z" />
									{t('photos.sort.captured_at', 'Captured date')}
								</button>
								<button
									type="button"
									class="group-by-option"
									class:active={orderBy === 'created_at'}
									data-testid="photos-order-by-created-at"
									onclick={() => {
										setOrderBy('created_at');
										orderByOpen = false;
									}}
								>
									<Icon name="arrow-up-a-z" />
									{t('photos.sort.created_at', 'Upload date')}
								</button>
								<button
									type="button"
									class="group-by-option"
									class:active={orderBy === 'modified_at'}
									data-testid="photos-order-by-updated-at"
									onclick={() => {
										setOrderBy('modified_at');
										orderByOpen = false;
									}}
								>
									<Icon name="arrow-up-a-z" />
									{t('photos.sort.updated_at', 'Last modified')}
								</button>
							</div>
						{/if}
					</div>
					<span class="view-toggle-separator"></span>
					{#if availableDrives.length > 0}
						<!-- Drive filter — uses the shared `.group-by-selector`
			     dropdown classes (styles/ported/buttons.css) so photos,
			     /shared, and every `DisplayModeControls` consumer share
			     the same trigger-button + popup pattern. -->
						<div class="group-by-selector drive-filter" data-testid="photos-drive-filter">
							<button
								type="button"
								class="toggle-btn group-by-btn active"
								title={t('photos.filter_drive', 'Drive')}
								aria-haspopup="true"
								aria-expanded={driveFilterOpen}
								data-testid="photos-drive-filter-btn"
								onclick={(e) => {
									e.stopPropagation();
									driveFilterOpen = !driveFilterOpen;
								}}
							>
								<Icon name={driveFilterIcon} />
								<span class="group-by-label">{driveFilterLabel}</span>
							</button>
							{#if driveFilterOpen}
								<div
									class="group-by-menu"
									role="menu"
									tabindex="-1"
									onclick={(e) => e.stopPropagation()}
									onkeydown={(e) => e.key === 'Escape' && (driveFilterOpen = false)}
								>
									<button
										type="button"
										class="group-by-option"
										class:active={driveFilter === null}
										data-testid="photos-drive-filter-all"
										onclick={() => {
											setDriveFilter(null);
											driveFilterOpen = false;
										}}
									>
										<Icon name="hdd" />
										{t('photos.all_drives', 'All drives')}
									</button>
									{#each availableDrives as drive (drive.id)}
										<button
											type="button"
											class="group-by-option"
											class:active={driveFilter === drive.id}
											data-testid={`photos-drive-filter-${drive.id}`}
											onclick={() => {
												setDriveFilter(drive.id);
												driveFilterOpen = false;
											}}
										>
											<Icon name={driveIcon(drive)} />
											{drive.name}
										</button>
									{/each}
								</div>
							{/if}
						</div>
					{/if}
					<!-- Group-by (day / month / year) — aggregation axis for
		     the timeline. Dropdown mirrors the `.group-by-selector`
		     pattern used by the drive and order-by filters so the
		     trigger button + popup + layer-group icon per option
		     look identical to the files-list toolbar. -->
					<div class="group-by-selector group-mode-filter" data-testid="photos-group-by-filter">
						<button
							type="button"
							class="toggle-btn group-by-btn active"
							title={t('photos.group_by', 'Group by')}
							aria-haspopup="true"
							aria-expanded={groupByOpen}
							data-testid="photos-group-by-filter-btn"
							onclick={(e) => {
								e.stopPropagation();
								groupByOpen = !groupByOpen;
							}}
						>
							<Icon name="layer-group" />
							<span class="group-by-label">{groupModeLabel}</span>
						</button>
						{#if groupByOpen}
							<div
								class="group-by-menu"
								role="menu"
								tabindex="-1"
								onclick={(e) => e.stopPropagation()}
								onkeydown={(e) => e.key === 'Escape' && (groupByOpen = false)}
							>
								{#each MODES as m (m)}
									<button
										type="button"
										class="group-by-option"
										class:active={groupMode === m}
										data-testid={`photos-group-by-${m}`}
										onclick={() => {
											setGroupMode(m);
											groupByOpen = false;
										}}
									>
										<Icon name="layer-group" />
										{m === 'day'
											? t('photos.view_daily', 'Day')
											: m === 'month'
												? t('photos.view_monthly', 'Month')
												: t('photos.view_yearly', 'Year')}
									</button>
								{/each}
							</div>
						{/if}
					</div>
				</div>
			</div>
		{/if}
	</div>
</div>

{#if tab === 'moments'}
	{#if error}
		<p class="status status--error" role="alert">{error}</p>
	{:else if visibleItems.length === 0 && exhausted}
		{#if hiddenCount > 0}
			<EmptyState
				icon="eye-slash"
				title={t(
					'photos.empty_hidden',
					{ n: hiddenCount },
					'{{n}} photo(s) hidden by your dotfile preference'
				)}
				hint={t(
					'photos.empty_hidden_hint',
					'Turn off "Hide dotfiles" in your profile to see them.'
				)}
			/>
		{:else}
			<EmptyState
				icon="images"
				title={t('photos.empty', 'No photos yet.')}
				hint={t(
					'photos.empty_hint',
					'Photos and videos you upload will appear here, grouped by date.'
				)}
			/>
		{/if}
	{:else}
		<div class="photos-area">
			<div class="photos-measure" bind:clientWidth={gridWidth}>
				{#if photoRows.length}
					<VirtualRows rows={photoRows} overscan={1000}>
						{#snippet row(r)}
							{#if r.kind === 'header'}
								<div class="photos-group" style:height="{r.height}px">
									{r.label} <span class="photos-group__count">{r.count}</span>
								</div>
							{:else}
								<div class="photos-strip" style:height="{r.height}px" style:gap="{r.gap}px">
									{#each r.tiles as cell (cell.file.id)}
										{@render tile(cell.file, `width:${cell.w}px;height:${cell.h}px`)}
									{/each}
								</div>
							{/if}
						{/snippet}
					</VirtualRows>
				{/if}
			</div>
		</div>
	{/if}

	<div bind:this={sentinel} class="sentinel" aria-hidden="true"></div>
	<!-- Loading indicator hidden for the first ~1s via a CSS animation
	     delay (feedback_ui_css_first: no JS setTimeout for visual
	     timing). The element always mounts while `loading` is true;
	     a sub-second fetch unmounts before the delay elapses, so the
	     indicator never fades in and the filter flip renders cleanly
	     with no flash. Longer requests surface the status normally. -->
	{#if loading}
		<p class="status status--delayed" role="status" aria-live="polite">
			{t('common.loading', 'Loading…')}
		</p>
	{/if}

	{#if photoLightbox.component}
		{@const PhotoLightbox = photoLightbox.component}
		<!-- Lightbox operates on `visibleItems` — indices align with
		     what the grid rendered, so next/prev never surfaces a
		     hidden photo the user can't see in the grid behind. -->
		<PhotoLightbox
			items={visibleItems}
			bind:index={lightbox}
			onDelete={onDeletePhoto}
			onDeleteRequested={onLightboxDeleteRequested}
		/>
	{/if}
{:else if tab === 'places'}
	{#if placesMap.component}
		{@const PlacesMap = placesMap.component}
		<PlacesMap />
	{/if}
{:else if tab === 'people'}
	{#if peopleView.component}
		{@const PeopleView = peopleView.component}
		<PeopleView />
	{/if}
{/if}

{#snippet tile(photo: PhotoItem, sizeStyle?: string)}
	<div class="photo-tile" class:selected={selected.has(photo.id)} style={sizeStyle}>
		<button
			class="photo-tile__open"
			data-testid={`photo-tile-${photo.id}`}
			onclick={() => onTileClick(photo)}
		>
			<!-- Always-present placeholder: the thumbnail <img> overlays it and, when
			     it can't load (no server thumbnail, e.g. SVG), hides itself to reveal
			     this default rather than the browser's broken-image glyph. -->
			<span class="photo-tile__placeholder" aria-hidden="true"><Icon name="file-image" /></span>
			<img
				src={fileThumbnailUrl(photo.id, 'preview')}
				srcset={`${fileThumbnailUrl(photo.id, 'icon')} 150w, ${fileThumbnailUrl(photo.id, 'preview')} 400w, ${fileThumbnailUrl(photo.id, 'large')} 800w`}
				sizes="(max-width: 768px) 33vw, 200px"
				alt={photo.name}
				loading="lazy"
				decoding="async"
				onerror={onThumbError}
			/>
			{#if isVideo(photo)}
				<span class="photo-tile__video-badge" aria-hidden="true"><Icon name="play" /></span>
			{/if}
		</button>
		<button
			class="photo-tile__check"
			class:on={selected.has(photo.id)}
			aria-label={t('common.select', 'Select')}
			data-testid={`photo-tile-check-${photo.id}`}
			onclick={() => selected.toggle(photo.id)}
		>
			<Icon name="check" />
		</button>
	</div>
{/snippet}

<DedupSiblingsDialog
	bind:open={dedupDialogOpen}
	siblings={dedupSiblings}
	truncated={dedupTruncated}
	originId={dedupOriginId}
	onconfirm={onDedupConfirm}
/>

<style>
	.photos-head {
		display: flex;
		align-items: center;
		gap: var(--space-4);
		flex-wrap: wrap;
	}

	.page-title {
		/* Inside the sticky toolbar row now, so the shared
		   `.page-title` bottom margin would push the row off-centre. */
		margin: 0;
		font-size: 1.5rem;
		color: var(--color-text-heading);
	}

	.photos-subnav {
		display: flex;
		gap: var(--space-1);
	}

	.subnav__tab {
		padding: var(--space-2) var(--space-3);
		border: none;
		border-bottom: 2px solid transparent;
		background: none;
		color: var(--color-text-muted);
		cursor: pointer;
		font-size: var(--text-base);
	}

	.subnav__tab.active {
		color: var(--color-accent);
		border-bottom-color: var(--color-accent);
	}

	/* Toolbar visual contract (fixed height, flex row) comes from the shared
	   `.actions-bar` rule in `styles/ported/content.css` — Photos only adds
	   `align-items: center` so the segmented controls / dropdown / star
	   vertically centre on the row. Padding and side margins are zeroed so
	   the title and the gallery line up with the other sections. */
	.actions-bar {
		align-items: center;
		padding: 0;
	}

	/* End slot — groups the kind filter, favourites toggle, drive
	   dropdown, group-by, and order-by so the `.actions-bar`'s
	   `justify-content: space-between` sees exactly two children:
	   `.action-buttons` (start, auto-grow) and this trailing cluster.
	   Carries the same container look as the shared `.view-toggle`
	   pill used by every other section. */
	.actions-bar__end {
		display: flex;
		align-items: center;
		gap: var(--space-1);
		padding: 3px;
		background-color: var(--color-bg-muted);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-xl);
	}

	/* Sort + drive + group as one cluster, so the phone break moves all three
	   to the second row as a unit instead of splitting at whatever control
	   happens not to fit. */
	.actions-bar__view {
		display: flex;
		align-items: center;
		gap: var(--space-1);
	}

	/* Phones: the trailing cluster drops below the page actions — kind +
	   favourites centred, the view filters left-aligned on their own row — so
	   each filter keeps its own breathing room instead of being squeezed into
	   a narrow column beside the display controls. */
	@media (width <= 768px) {
		/* The bar itself must wrap: without this the end cluster, given a
		   100% flex basis by the shared mobile rule, is shrunk onto the
		   title's line instead of starting a new one. */
		.actions-bar {
			flex-wrap: wrap;
		}

		.actions-bar__end {
			justify-content: center;
			gap: var(--space-2);
			padding: 0;
			border: 0;
			background: none;
		}

		/* Second row: the view controls as plain chips, no container chrome.
		   `flex-basis: 100%` is what forces the break after kind + favourites. */
		.actions-bar__view {
			flex: 1 1 100%;
			flex-wrap: wrap;
			gap: var(--space-2);
		}

		/* Dividers only make sense while everything shares one line. */
		.actions-bar__view :global(.view-toggle-separator) {
			display: none;
		}

		/* Selection keeps the header but gives the batch bar its own row;
		   the filters step aside until the selection is cleared. */
		.actions-bar:has(.batch-selection-bar) .actions-bar__end {
			display: none;
		}

		.actions-bar:has(.batch-selection-bar) .action-buttons {
			flex: 1 1 100%;
			margin-right: 0;
		}
	}

	@media (width <= 640px) {
		.photos-head,
		.photos-area {
			padding: 0;
		}

		.actions-bar {
			margin-left: 0;
			margin-right: 0;
		}
	}

	/* The shared `.batch-selection-bar` rule in
	   `styles/ported/batchToolbar.css` carries
	   `transform: translateY(-8px)` — a layout-specific hack for the
	   /files ActionBar that pulls the pill 8 px up to connect
	   visually to the row above. Inside Photos' sticky header that
	   overflow bleeds into the subnav row and the pill reads as
	   mis-aligned against `.actions-bar__end`. Zero the transform
	   locally so the pill vertical-centres on the 60 px row like
	   every other control in the toolbar. */
	.actions-bar :global(.batch-selection-bar) {
		transform: none;
	}

	.seg {
		display: flex;
		border-radius: var(--radius-lg);
		overflow: hidden;
	}

	.seg__btn {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		/* `gap` spaces an optional icon from its label without
		   requiring every button to carry both — group-by buttons
		   are text-only, kind-filter buttons are icon-only, and
		   both lay out correctly with the same base rules. */
		gap: var(--space-2);
		/* Pin the row height to `.toggle-btn` (32 px in
		   `styles/ported/buttons.css`) so the segmented controls
		   sit flush with the dropdown trigger + favourites toggle.
		   Padding stays for the icon's horizontal breathing room. */
		height: 32px;
		padding: 0 var(--space-3);
		border: none;
		background: transparent;
		color: var(--color-text-muted);
		cursor: pointer;
		text-transform: capitalize;
	}

	.seg__btn.active {
		background: var(--color-accent);
		color: var(--color-on-accent);
	}

	/* §6b drive-scope dropdown. All visual weight comes from the
	   shared `.group-by-selector` / `.group-by-btn` / `.group-by-menu`
	   / `.group-by-option` classes in `styles/ported/buttons.css`;
	   the `.drive-filter` modifier exists only as a selector hook
	   for the outside-click dismiss listener in the parent script. */
	.drive-filter {
		position: relative;
	}

	/* Favourites-only toggle: inherit the base `.toggle-btn` sizing
	   / border radius from `styles/ported/buttons.css` but pin a
	   visible background at rest in BOTH states so the only toggle
	   signal is the star's fill colour (grey → gold) — matches the
	   favorite-star treatment on the file list. The shared
	   `.toggle-btn.active` would otherwise shift the background and
	   add a shadow, which reads as a different kind of state tell. */
	.favorite-btn,
	.favorite-btn.active {
		background-color: var(--color-border);
		box-shadow: none;
	}

	.favorite-btn.active {
		color: var(--color-star-text-hover);
	}

	.favorite-btn.active:hover {
		color: var(--color-star-text-hover);
	}

	.photos-area {
		padding: 0;
	}

	/* Date header — fixed height (set inline) so the virtualizer's offset table
	   matches the rendered layout exactly. */
	.photos-group {
		display: flex;
		align-items: center;
		gap: var(--space-2);
		margin: 0;
		font-size: 1rem;
		color: var(--color-text-heading);
	}

	.photos-group__count {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		min-width: 1.5em;
		border-radius: 50%;
		background: var(--color-accent-bg);
		color: var(--color-accent);
		font-size: 0.85em;
		font-variant-numeric: tabular-nums;
		margin-bottom: 4px;
	}

	/* A horizontal strip of explicitly-sized tiles — one virtualized row, used by
	   both the square and justified layouts (the bottom gap is baked into the
	   row's declared height). */
	.photos-strip {
		display: flex;
	}

	.photo-tile {
		position: relative;
		overflow: hidden;
		border-radius: var(--radius-sm);
		background: var(--color-bg-muted);
	}

	.photo-tile.selected {
		outline: 3px solid var(--color-accent);
		outline-offset: -3px;
	}

	.photo-tile__open {
		position: relative;
		display: block;
		width: 100%;
		height: 100%;
		border: none;
		padding: 0;
		cursor: pointer;
		background: none;
	}

	/* Default placeholder shown until the thumbnail paints over it (or when the
	   thumbnail can't load). Both this and the <img> are absolutely positioned so
	   DOM order — placeholder first, image second — keeps the image on top. */
	.photo-tile__placeholder {
		position: absolute;
		inset: 0;
		display: grid;
		place-items: center;
		font-size: 2rem;
		color: var(--color-text-faint);
		pointer-events: none;
	}

	.photo-tile__open img {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}

	.photo-tile__video-badge {
		position: absolute;
		right: 6px;
		bottom: 6px;
		width: 26px;
		height: 26px;
		border-radius: 50%;
		background: var(--color-scrim-control);
		color: var(--color-on-accent);
		display: grid;
		place-items: center;
		font-size: 0.7rem;
		pointer-events: none;
	}

	.photo-tile__check {
		position: absolute;
		top: 6px;
		left: 6px;
		width: 24px;
		height: 24px;
		border-radius: 50%;
		border: 2px solid var(--color-on-accent);
		background: var(--color-scrim-control);
		color: transparent;
		display: grid;
		place-items: center;
		cursor: pointer;
		opacity: 0;
		transition: opacity 0.15s;
	}

	.photo-tile:hover .photo-tile__check,
	.photo-tile__check.on {
		opacity: 1;
	}

	.photo-tile__check.on {
		background: var(--color-accent);
		color: var(--color-on-accent);
		border-color: var(--color-accent);
	}

	.status {
		text-align: center;
		color: var(--color-text-muted);
		padding: 2rem 0;
	}

	/* CSS-first timing: the loading paragraph mounts with opacity:0
	   and only fades in after a 1s delay, so a sub-second fetch
	   (the common filter-flip case) unmounts before the keyframe
	   starts and the indicator is never visible. Longer requests —
	   the ones a user actually waits on — reveal normally. See
	   `feedback_ui_css_first` for why this is pure CSS rather than
	   a JS setTimeout. */
	.status--delayed {
		opacity: 0;
		animation: delayed-fade-in 150ms ease-out 1s forwards;
	}

	@keyframes delayed-fade-in {
		to {
			opacity: 1;
		}
	}

	.status--error {
		color: var(--color-danger-text);
	}

	.sentinel {
		height: 1px;
	}
</style>
