<script lang="ts">
	/**
	 * The header controls for a sessions listing — the companion to
	 * `SessionsTable`, rendered in the page's `ContentSection` actions
	 * snippet because that is where a section's controls live.
	 *
	 * Shared for the same reason the table is: the admin panel and My Profile
	 * both list sessions, and a control that exists twice drifts. The admin
	 * one was a checkbox and the profile one a toggle until this component
	 * made them the same thing.
	 *
	 * Props default to the NARROW view and admin opts in, so a new caller
	 * that forgets one under-shows rather than exposing a cross-user filter.
	 */
	import Icon from '$lib/icons/Icon.svelte';
	import { t } from '$lib/i18n/index.svelte';

	interface Props {
		/** Show revoked and expired rows. Bindable: the caller refetches on it. */
		includeRevoked: boolean;
		/** Narrow to one user's sessions. Only meaningful across users. */
		userId?: string;
		/** Offer the cross-user filter. Nothing to narrow on one user's own page. */
		showUserFilter?: boolean;
		/** True while a fetch is in flight — disables refresh and relabels it. */
		loading?: boolean;
		/** Refetch with the current filter values. */
		onChange: () => void;
		/** Prefix for `data-testid`, so each caller keeps stable selectors. */
		testIdPrefix?: string;
	}

	let {
		includeRevoked = $bindable(),
		userId = $bindable(''),
		showUserFilter = false,
		loading = false,
		onChange,
		testIdPrefix = 'sessions'
	}: Props = $props();
</script>

{#if showUserFilter}
	<label class="section-filter">
		{t('admin.sessions.filter_user', 'User (UUID)')}
		<input
			class="section-mono"
			type="text"
			placeholder="00000000-…"
			data-testid="{testIdPrefix}-user-filter-input"
			bind:value={userId}
		/>
	</label>
{/if}

<!--
  A toggle, not a checkbox. This is a STATE, so the icon shows what is
  currently shown and the label stays fixed — which inverts the convention
  the credential list documents, where the icon names the ACTION and the
  label disambiguates. That is right for two opposed actions and wrong for
  one state: `toggle-on` beside "Disable" would leave the user deciding
  whether to trust the icon or the label.

  `eye` / `eye-slash` rather than `toggle-on` / `toggle-off` because the
  latter are not in the icon registry, and "showing / not showing" is what
  this actually means. `aria-pressed` carries the state, which the fixed
  label cannot.
-->
<button
	class="btn btn-secondary"
	type="button"
	aria-pressed={includeRevoked}
	data-testid="{testIdPrefix}-include-revoked-toggle"
	title={t(
		'profile.sessions.include_revoked_hint',
		'Also list sessions that have been revoked or have expired.'
	)}
	onclick={() => {
		includeRevoked = !includeRevoked;
		onChange();
	}}
>
	<Icon name={includeRevoked ? 'eye' : 'eye-slash'} />
	<span>{t('profile.sessions.include_revoked', 'Show revoked')}</span>
</button>

<button
	class="btn btn-secondary"
	type="button"
	data-testid="{testIdPrefix}-refresh-btn"
	onclick={onChange}
	disabled={loading}
>
	<Icon name="sync-alt" />
	{loading ? t('common.loading', 'Loading…') : t('admin.sessions.refresh', 'Refresh')}
</button>
