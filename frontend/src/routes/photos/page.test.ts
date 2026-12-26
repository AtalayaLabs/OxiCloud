import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, waitFor } from '@testing-library/svelte';

const { ui, confirmDialog } = vi.hoisted(() => ({
	ui: { notify: vi.fn() },
	confirmDialog: vi.fn()
}));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$lib/stores/dialogs.svelte', () => ({ confirmDialog }));
vi.mock('$lib/api/endpoints/photos', () => ({
	batchTrash: vi.fn(),
	fetchPhotos: vi.fn(),
	uploadThumbnail: vi.fn()
}));
vi.mock('$lib/api/endpoints/people', () => ({ peopleEnabled: vi.fn() }));
vi.mock('$lib/api/endpoints/files', () => ({
	fileDownloadUrl: () => '/dl',
	fileThumbnailUrl: () => '/thumb',
	thumbSizeForView: () => 'preview' as const
}));

import { fetchPhotos } from '$lib/api/endpoints/photos';
import { peopleEnabled } from '$lib/api/endpoints/people';
import { preferences } from '$lib/stores/preferences.svelte';
import { serverConfig } from '$lib/stores/serverConfig.svelte';
import PhotosPage from './+page.svelte';

/** Sentinel permanently in view: one callback per `observe()`, like a browser. */
class VisibleObserver {
	#timer: ReturnType<typeof setTimeout> | undefined;
	#cb: (entries: { isIntersecting: boolean }[]) => void;
	constructor(cb: (entries: { isIntersecting: boolean }[]) => void) {
		this.#cb = cb;
	}
	observe() {
		this.#timer = setTimeout(() => this.#cb([{ isIntersecting: true }]));
	}
	disconnect() {
		clearTimeout(this.#timer);
	}
}

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

// The photos page gates its Places / People tabs on
// `serverConfig.features.{places,faces}` in addition to the pre-existing
// runtime capability probe (`peopleEnabled()`). The store's default has
// `places: true` + `faces: false`, so tests that exercise People tab
// visibility have to flip `faces` explicitly — otherwise the AND-gate
// hides the tab regardless of what the capability probe reports.
function setFeatures(patch: Partial<{ places: boolean; faces: boolean }>) {
	serverConfig.features = {
		...serverConfig.features,
		places: patch.places ?? true,
		faces: patch.faces ?? false
	};
}

function photo(id: string) {
	return {
		category: 'Image',
		created_at: 0,
		id,
		mime_type: 'image/jpeg',
		modified_at: 0,
		name: id + '.jpg',
		created_by: 'me',
		updated_by: 'me',
		folder_id: 'home',
		path: '/' + id + '.jpg',
		size: 100,
		sort_date: 1_700_000_000,
		etag: 'e',
		content_hash: 'h',
		width: 100,
		height: 100
	};
}

beforeEach(() => {
	vi.clearAllMocks();
	// `peopleEnabled` is now synchronous — it reads the hydrated
	// `serverConfig.features.faces` directly (post-`/api/auth/status`
	// retirement). `mockReturnValue`, not `mockResolvedValue`.
	m(peopleEnabled).mockReturnValue(false);
	setFeatures({});
});

it('loads the first page of photos on mount', async () => {
	m(fetchPhotos).mockResolvedValue({ items: [photo('a')], nextCursor: null });
	render(PhotosPage);
	await waitFor(() => expect(fetchPhotos).toHaveBeenCalled());
	expect(m(fetchPhotos).mock.calls[0][0]).toBe(60);
});

it('shows an empty state when there are no photos', async () => {
	m(fetchPhotos).mockResolvedValue({ items: [], nextCursor: null });
	render(PhotosPage);
	await waitFor(() => expect(fetchPhotos).toHaveBeenCalled());
	await waitFor(() => expect(screen.getByTestId('photos-tab-moments')).toBeTruthy());
});

it('surfaces a load error', async () => {
	m(fetchPhotos).mockRejectedValue(new Error('photos boom'));
	render(PhotosPage);
	await waitFor(() => expect(screen.getByText('photos boom')).toBeTruthy());
});

it('hides the People tab when face detection is disabled', async () => {
	m(fetchPhotos).mockResolvedValue({ items: [], nextCursor: null });
	m(peopleEnabled).mockReturnValue(false);
	render(PhotosPage);
	await waitFor(() => expect(peopleEnabled).toHaveBeenCalled());
	expect(screen.queryByTestId('photos-tab-people')).toBeNull();
});

it('shows the People tab when face detection is enabled', async () => {
	m(fetchPhotos).mockResolvedValue({ items: [], nextCursor: null });
	m(peopleEnabled).mockReturnValue(true);
	setFeatures({ faces: true });
	render(PhotosPage);
	await waitFor(() => expect(screen.getByTestId('photos-tab-people')).toBeTruthy());
});

// #529: the observer fires on an edge only, so a first page of nothing but
// hidden dotfiles never moved the sentinel and the timeline stayed blank.
it('keeps paging past a page of only hidden dotfiles', async () => {
	vi.stubGlobal('IntersectionObserver', VisibleObserver);
	vi.spyOn(preferences, 'hideDotfiles', 'get').mockReturnValue(true);
	m(fetchPhotos)
		.mockResolvedValueOnce({ items: [photo('.a')], nextCursor: 'c1' })
		.mockResolvedValueOnce({ items: [photo('.b')], nextCursor: 'c2' })
		.mockResolvedValueOnce({ items: [photo('.c')], nextCursor: null });
	try {
		render(PhotosPage);
		await waitFor(() => expect(fetchPhotos).toHaveBeenCalledTimes(3));
		expect(m(fetchPhotos).mock.calls.map((c) => c[1].cursor)).toEqual([null, 'c1', 'c2']);
	} finally {
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	}
});
