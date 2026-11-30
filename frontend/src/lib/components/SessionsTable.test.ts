import { it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import SessionsTable from './SessionsTable.svelte';
import type { SessionSummary } from '$lib/api/types';

// `UserVignette` resolves the owner over the network. The user column's
// CONTENT is its business; this file only cares whether the column is there.
vi.mock('$lib/api/endpoints/users', () => ({
	resolveUser: vi.fn(async (id: string) => ({ id, username: `user-${id}` }))
}));

function row(over: Partial<SessionSummary> = {}): SessionSummary {
	return {
		id: 'sess-1',
		user_id: 'user-1',
		created_at: '2026-11-01T10:00:00Z',
		expires_at: '2026-12-01T10:00:00Z',
		created_ip: '10.0.0.1',
		last_seen_ip: '10.0.0.1',
		last_seen_at: '2026-11-30T09:59:00Z',
		user_agent: 'Mozilla/5.0 (Macintosh) Chrome/140',
		origin: 'password',
		is_bound: true,
		dpop_jkt_prefix: 'ab12cd34',
		is_active: true,
		is_revoked: false,
		is_current: false,
		is_online: true,
		...over
	} as SessionSummary;
}

// The profile shape. Asserting the ABSENCE of the user column is the half
// that matters: every prop defaults to the narrow view precisely so a caller
// that forgets one under-shows, and a default later flipped to `true` would
// otherwise put other people's sessions on a user's own page with nothing to
// catch it.
it('omits the user column unless asked', () => {
	render(SessionsTable, { props: { rows: [row()], onRevoke: vi.fn() } });

	const headers = screen.getAllByRole('columnheader').map((h) => h.textContent?.trim());
	expect(headers).not.toContain('User');
	// …while the columns both surfaces share are present.
	expect(headers).toContain('Origin');
	expect(headers).toContain('Status');
});

// The admin shape: one explicit prop, not a `mode` flag.
it('shows the user column for a cross-user listing', () => {
	render(SessionsTable, { props: { rows: [row()], showUser: true, onRevoke: vi.fn() } });

	const headers = screen.getAllByRole('columnheader').map((h) => h.textContent?.trim());
	expect(headers).toContain('User');
});

// The binding column ships on BOTH surfaces — Ed's call, and it is what DPoP
// actually does: the browser holds a key nobody else has and signs every
// request with it, so a token replayed from elsewhere carries no valid
// signature. A user can act on that, unlike the raw thumbprint.
it('renders the binding column for every caller', () => {
	render(SessionsTable, { props: { rows: [row({ is_bound: true })], onRevoke: vi.fn() } });

	const headers = screen.getAllByRole('columnheader').map((h) => h.textContent?.trim());
	expect(headers).toContain('Bound');
});

// `is_current` carries the escalated wording. On a page listing only the
// caller's sessions every row is theirs, so "this one is the browser you are
// reading in" is the only thing separating a revoke from an accidental
// self-logout.
it('marks the row the caller is browsing from', () => {
	render(SessionsTable, { props: { rows: [row({ is_current: true })], onRevoke: vi.fn() } });

	expect(screen.getByTitle(/revoking it will log you out/i)).toBeTruthy();
});

it('passes the current-session flag to the revoke handler, so the caller can warn', async () => {
	const onRevoke = vi.fn();
	render(SessionsTable, {
		props: { rows: [row({ is_current: true })], onRevoke, testIdPrefix: 'profile-sessions' }
	});

	// The prefix is a prop so each caller keeps stable selectors; the admin
	// panel passes `admin-sessions`, which its existing tests already name.
	const btn = screen.getByTestId('profile-sessions-revoke-btn-sess-1');
	btn.click();

	expect(onRevoke).toHaveBeenCalledWith('sess-1', true);
});

// A revoked row offers no revoke button — the action is not idempotent-safe
// to re-offer, and the status chip already says what happened.
it('offers no revoke on an already-revoked session', () => {
	render(SessionsTable, {
		props: { rows: [row({ is_revoked: true })], onRevoke: vi.fn() }
	});

	expect(screen.queryByTestId('sessions-revoke-btn-sess-1')).toBeNull();
});

// Only when the two addresses DIFFER: the mismatch is the signal, and a
// roaming phone that always matched would train everyone to ignore it.
it('shows the used-from address only when it differs from the created-from one', () => {
	const { unmount } = render(SessionsTable, {
		props: { rows: [row({ last_seen_ip: '10.0.0.1' })], onRevoke: vi.fn() }
	});
	expect(screen.queryByTestId('sessions-ip-roamed-sess-1')).toBeNull();
	unmount();

	render(SessionsTable, {
		props: { rows: [row({ last_seen_ip: '203.0.113.9' })], onRevoke: vi.fn() }
	});
	expect(screen.getByTestId('sessions-ip-roamed-sess-1').textContent).toContain('203.0.113.9');
});
