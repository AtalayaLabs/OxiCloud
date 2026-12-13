import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, waitFor } from '@testing-library/svelte';
import { ApiError } from '$lib/api/client';

const { listMembers, resolveUser } = vi.hoisted(() => ({
	listMembers: vi.fn(),
	resolveUser: vi.fn()
}));

vi.mock('$lib/api/endpoints/groups', () => ({ listMembers }));
vi.mock('$lib/api/endpoints/users', () => ({ resolveUser }));

import { session } from '$lib/stores/session.svelte';
import GroupVignette from './GroupVignette.svelte';

function setSessionRole(role: 'user' | 'admin') {
	session.me = {
		full: {
			user: {
				id: 'u-self',
				username: role,
				email: `${role}@example.test`,
				role,
				is_external: false
			}
		}
	} as never;
}

describe('GroupVignette', () => {
	beforeEach(() => {
		vi.clearAllMocks();
		session.me = null;
	});

	// Regression (#968): non-admin drive owners viewing Shared Drive settings
	// mounted <GroupVignette>, which called the admin-only
	// `GET /api/groups/{id}/members` endpoint, got a 403 (writing
	// `authz.admin_denied` audit noise), and swallowed the error into `[]`,
	// showing "0 members". Non-admins must skip the call and omit the count.
	it('does not call listMembers or show "0 members" for a non-admin', async () => {
		setSessionRole('user');
		const { container } = render(GroupVignette, { groupId: 'group-non-admin' });

		// Flush microtasks so any unintended mount effect would have fired.
		await Promise.resolve();

		expect(listMembers).not.toHaveBeenCalled();
		expect(screen.queryByText(/0 members/i)).toBeNull();
		expect(container.querySelector('.gv__sub')).toBeNull();
		expect(container.querySelector('.gv')?.getAttribute('title')).toBe('group-non-admin');
	});

	it('shows the member count for an admin when listMembers succeeds', async () => {
		setSessionRole('admin');
		listMembers.mockResolvedValue([
			{ kind: 'user', id: 'u-1' },
			{ kind: 'user', id: 'u-2' }
		]);
		resolveUser.mockImplementation(async (id: string) => ({
			id,
			name: id === 'u-1' ? 'Alice' : 'Bob',
			email: `${id}@example.test`,
			image: null,
			isExternal: false,
			isOnline: false
		}));

		const { container } = render(GroupVignette, { groupId: 'group-admin-ok' });

		await waitFor(() => expect(screen.getByText('2 members')).toBeTruthy());
		expect(listMembers).toHaveBeenCalledWith('group-admin-ok');
		expect(container.querySelector('.gv')?.getAttribute('title')).toBe(
			'group-admin-ok\nAlice\nBob'
		);
	});

	// Regression (#968): even for an admin (e.g. stale role or transient
	// failure), a rejected `listMembers` call must show "Members unavailable"
	// rather than collapsing the rejection into "0 members".
	it('shows "Members unavailable" instead of "0 members" when listMembers fails', async () => {
		setSessionRole('admin');
		listMembers.mockRejectedValue(
			new ApiError(403, 'Forbidden', '/api/groups/group-admin-err/members')
		);

		const { container } = render(GroupVignette, { groupId: 'group-admin-err' });

		await waitFor(() => expect(screen.getByText('Members unavailable')).toBeTruthy());
		expect(screen.queryByText(/0 members/i)).toBeNull();
		expect(container.querySelector('.gv')?.getAttribute('title')).toBe(
			'group-admin-err — Members unavailable'
		);
	});

	// A settled failure used to survive remounts and hide recovered membership data.
	it('retries a failed request when the same group remounts', async () => {
		setSessionRole('admin');
		listMembers.mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce([]);
		const props = { groupId: 'group-retry' };
		const first = render(GroupVignette, props);
		await screen.findByText('Members unavailable');
		await first.unmount();

		render(GroupVignette, props);
		await screen.findByText('0 members');
		expect(listMembers).toHaveBeenCalledTimes(2);
	});

	it('keeps genuinely empty groups distinct from unavailable ones', async () => {
		setSessionRole('admin');
		listMembers.mockResolvedValue([]);

		const { container } = render(GroupVignette, { groupId: 'group-admin-empty' });

		await waitFor(() => expect(screen.getByText('0 members')).toBeTruthy());
		expect(container.querySelector('.gv')?.getAttribute('title')).toBe(
			'group-admin-empty — No members'
		);
	});
});
