import { describe, it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';

const { apiFetch } = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock('$lib/api/client', async (original) => ({
	...(await original<typeof import('$lib/api/client')>()),
	apiFetch
}));
vi.mock('$lib/api/endpoints/groups', () => ({ listMembers: vi.fn(async () => []) }));

import GroupVignette from '$lib/components/GroupVignette.svelte';
import OwnerAvatarStack from '$lib/components/OwnerAvatarStack.svelte';
import type { DriveMember } from '$lib/api/types';
import { ensureResolvers } from './recipients';

describe('names that arrive after the first render', () => {
	// #968: the name caches were plain Maps, so a chip mounted while
	// `/api/groups/search` was in flight kept showing the group UUID.
	it('replaces the group id without a remount', { retry: 0 }, async () => {
		let answer!: (v: unknown) => void;
		const groups = new Promise((r) => (answer = r));
		apiFetch.mockImplementation((url: string) =>
			url.includes('/groups/search')
				? groups
				: Promise.resolve({ ok: true, status: 200, json: async () => [] })
		);
		const owner = { subject: { type: 'group', id: 'g-1' }, role: 'owner' } as DriveMember;

		const loading = ensureResolvers();
		const chip = render(GroupVignette, { groupId: 'g-1' });
		const stack = render(OwnerAvatarStack, { members: [owner] });
		expect(screen.getByText('g-1')).toBeTruthy();

		answer({ ok: true, status: 200, json: async () => [{ id: 'g-1', name: 'Engineering' }] });
		await loading;
		await tick();

		expect(chip.container.querySelector('.gv__name')?.textContent).toBe('Engineering');
		expect(stack.container.innerHTML).toContain('Engineering');
		expect(stack.container.innerHTML).not.toContain('g-1');
	});
});
