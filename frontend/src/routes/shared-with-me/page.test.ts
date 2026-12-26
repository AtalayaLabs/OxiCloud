import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';

vi.mock('$lib/api/endpoints/grants', () => ({ fetchSharedWithMe: vi.fn() }));
vi.mock('$lib/utils/ownerName', () => ({ resolveOwnerName: vi.fn(async () => 'bob') }));

import { fetchSharedWithMe } from '$lib/api/endpoints/grants';
import SharedWithMePage from './+page.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

beforeEach(() => vi.resetAllMocks());

// #111: page 1 was sorted by share date while the toolbar said "Name", so page 2
// asked for order_by=name. The server drops a cursor of another axis and answered
// with page 1 of the name order, which was appended as duplicates.
it('loads page 2 on the axis page 1 was sorted by', async () => {
	m(fetchSharedWithMe)
		.mockResolvedValueOnce({
			items: [
				{
					resource_type: 'folder',
					granted_at: '2024-01-01T00:00:00Z',
					granted_by: 'bob',
					resource: {
						category: 'Folder',
						id: 'd1',
						name: 'Plans',
						path: '',
						created_at: 0,
						modified_at: 0,
						is_favorite: false,
						is_shared: true
					}
				}
			],
			next_cursor: 'c1'
		})
		.mockResolvedValueOnce({ items: [] });
	render(SharedWithMePage);
	await fireEvent.click(await screen.findByTestId('resource-list-load-more-btn'));

	await waitFor(() => expect(fetchSharedWithMe).toHaveBeenCalledTimes(2));
	const [page1, page2] = m(fetchSharedWithMe).mock.calls.map(([o]) => o);
	expect(page1).toMatchObject({ cursor: undefined, orderBy: 'granted_at' });
	expect(page2).toMatchObject({ cursor: 'c1', orderBy: 'granted_at' });
	expect(screen.getByTestId('display-mode-groupby-btn').textContent).toContain('Shared date');
});
