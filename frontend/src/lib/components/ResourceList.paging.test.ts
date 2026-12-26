import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/svelte';
import type { FileItem } from '$lib/api/types';

const { preferences } = vi.hoisted(() => ({ preferences: { hideDotfiles: true } }));
vi.mock('$lib/stores/preferences.svelte', () => ({ preferences }));

import ResourceList from './ResourceList.svelte';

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

function file(name: string) {
	return { id: name, name, mime_type: 'text/plain', size: 1, path: '/' + name } as FileItem;
}

const emptyText = 'nothing in this folder';

beforeEach(() => vi.stubGlobal('IntersectionObserver', VisibleObserver));
afterEach(() => vi.unstubAllGlobals());

// #529: a page of only hidden dotfiles rendered the empty state, which has no
// sentinel and no "Load more", so visible files on later pages were unreachable.
it('does not call a page of only hidden dotfiles empty while more pages exist', () => {
	render(ResourceList, {
		props: { items: [file('.a')], showDotfileToggle: true, hasMore: true, emptyText }
	});
	expect(screen.queryByText(emptyText)).toBeNull();
	expect(screen.getByTestId('resource-list-load-more-btn')).toBeTruthy();
});

// The observer fires on an edge only; a second hidden page moves nothing.
it('keeps paging until a visible row or the last page arrives', async () => {
	const onloadmore = vi.fn();
	const props = { showDotfileToggle: true, hasMore: true, emptyText, onloadmore };
	const view = render(ResourceList, { props: { ...props, items: [file('.a')] } });
	await waitFor(() => expect(onloadmore).toHaveBeenCalledTimes(1));

	await view.rerender({ items: [file('.a'), file('.b')] });
	await waitFor(() => expect(onloadmore).toHaveBeenCalledTimes(2));

	await view.rerender({ items: [file('.a'), file('.b')], hasMore: false });
	expect(screen.getByText(emptyText)).toBeTruthy();
	expect(onloadmore).toHaveBeenCalledTimes(2);
});
