import { it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/svelte';
import SessionsFilters from './SessionsFilters.svelte';

// The cross-user filter is admin-only, and the default is the narrow view.
// Asserting its ABSENCE is the half that matters: a default flipped to true
// would offer "filter by any user's id" on a page listing only the caller's
// own sessions.
it('offers no cross-user filter unless asked', () => {
	render(SessionsFilters, { props: { includeRevoked: false, onChange: vi.fn() } });

	expect(screen.queryByTestId('sessions-user-filter-input')).toBeNull();
	// …while the controls both surfaces share are present.
	expect(screen.getByTestId('sessions-include-revoked-toggle')).toBeTruthy();
	expect(screen.getByTestId('sessions-refresh-btn')).toBeTruthy();
});

it('offers it to a cross-user listing', () => {
	render(SessionsFilters, {
		props: { includeRevoked: false, showUserFilter: true, onChange: vi.fn() }
	});

	expect(screen.getByTestId('sessions-user-filter-input')).toBeTruthy();
});

// A toggle, not a checkbox — so the STATE has to be exposed to a screen
// reader some other way, because the label is fixed ("Show revoked") and
// says nothing about whether revoked rows are currently shown.
it('carries its state in aria-pressed, which the fixed label cannot', async () => {
	const onChange = vi.fn();
	render(SessionsFilters, { props: { includeRevoked: false, onChange } });

	const toggle = screen.getByTestId('sessions-include-revoked-toggle');
	expect(toggle.getAttribute('aria-pressed')).toBe('false');

	toggle.click();

	// Flipped, and the caller was told to refetch — the component owns the
	// control, the caller owns the query.
	expect(onChange).toHaveBeenCalledTimes(1);
	await vi.waitFor(() => expect(toggle.getAttribute('aria-pressed')).toBe('true'));
});

// Refresh is disabled while a fetch is in flight, so a double-click cannot
// queue a second request against the same state.
it('disables refresh while loading', () => {
	render(SessionsFilters, {
		props: { includeRevoked: false, loading: true, onChange: vi.fn() }
	});

	expect((screen.getByTestId('sessions-refresh-btn') as HTMLButtonElement).disabled).toBe(true);
});
