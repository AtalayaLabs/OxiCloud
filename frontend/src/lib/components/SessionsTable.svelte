<script lang="ts">
	/**
	 * The signed-in sessions table, shared by the admin panel and My Profile.
	 *
	 * Both callers list the SAME rows: `/api/admin/sessions` and
	 * `/api/auth/sessions` return `SessionsPageDto`, so the difference between
	 * the two surfaces is which columns are worth showing and who may revoke,
	 * never the shape of a row.
	 *
	 * What is NOT here: fetching and filtering. Each caller hits its own
	 * endpoint with its own query, and hands the rows in. That is the seam —
	 * presentation is shared, authority is not.
	 *
	 * Props are explicit rather than a `mode: 'admin' | 'user'` flag. A mode
	 * flag hides what actually differs and invites a second meaning later; a
	 * prop says it at the call site. They default to the NARROW view, so a new
	 * caller that forgets one under-shows rather than leaking a cross-user
	 * column into a user-facing page.
	 */
	import Icon from '$lib/icons/Icon.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import UserVignette from '$lib/components/UserVignette.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { dateTimeFormatFor } from '$lib/utils/display';
	import { coarseTimeAgo } from '$lib/utils/time';
	import { shortUserAgent } from '$lib/utils/userAgent';
	import type { SessionSummary } from '$lib/api/types';
	import DataTable from './DataTable.svelte';

	interface Props {
		/** The rows to render, in the order the server returned them. */
		rows: SessionSummary[];
		/**
		 * Show the owning user. Meaningless where every row belongs to the
		 * caller, so a profile view leaves it off.
		 */
		showUser?: boolean;
		/** True while a fetch is in flight — suppresses the empty state. */
		loading?: boolean;
		/** The row whose revoke is in flight, so its button can disable. */
		revokingId?: string | null;
		/**
		 * Revoke one session. `isCurrent` is passed through because the caller
		 * owns the confirmation, and the wording differs: revoking your own
		 * session signs you out of the page you are clicking in.
		 */
		onRevoke: (id: string, isCurrent: boolean) => void;
		/**
		 * Prefix for `data-testid` attributes, so each caller keeps its own
		 * stable selectors. The admin panel passes `admin-sessions`, which is
		 * what its existing tests and the Hurl scenarios already name.
		 */
		testIdPrefix?: string;
	}

	let {
		rows,
		showUser = false,
		loading = false,
		revokingId = null,
		onRevoke,
		testIdPrefix = 'sessions'
	}: Props = $props();

	const shortDateTime = $derived(
		dateTimeFormatFor(undefined, { dateStyle: 'short', timeStyle: 'short' })
	);
</script>

{#snippet whoCell(s: SessionSummary)}
	<div class="user-vignette-cell">
		<UserVignette userId={s.user_id} fallbackLabel={s.user_id} />
	</div>
{/snippet}

{#snippet originCell(s: SessionSummary)}
	<span class="section-chip section-chip--origin section-chip--origin-{s.origin}">
		{t(`admin.sessions.origin.${s.origin}`, s.origin)}
	</span>
{/snippet}

<!-- Created: when, from where, with what. Every fact in this cell was
     observed at the same moment, which is the whole reason the agent lives
     HERE and not under Last Used.
     `user_agent` is stamped once, at session creation: `last_seen_tracker`
     updates exactly `last_seen_at` and `last_seen_ip`, and no
     `UPDATE auth.sessions` anywhere touches the agent. Showing it as a
     last-used fact would assert a freshness the column does not have — true
     of the app-password list's `last_used_ua`, which IS re-sampled per use,
     and not of this. -->
{#snippet createdCell(s: SessionSummary)}
	<span>{shortDateTime.format(new Date(s.created_at))}</span>
	{#if s.created_ip}
		<small class="section-cell__sub section-mono">{s.created_ip.ip}</small>
	{/if}
	{#if shortUserAgent(s.user_agent)}
		<!-- `title` carries the full agent; the line shows the recognisable
		     short form. Client-controlled text, escaped by Svelte on
		     interpolation. -->
		<small class="section-cell__sub" title={s.user_agent ?? ''}>
			{shortUserAgent(s.user_agent)}
		</small>
	{/if}
{/snippet}

<!-- Last used: when, and from where — the two facts the tracker actually
     re-observes per request. Stacked like the app-password list's last-used
     cell, which is the shape this replaced a separate IP and User-agent
     column with.
     The agent is deliberately NOT here: see the Created cell. -->
{#snippet lastUsedCell(s: SessionSummary)}
	{#if s.last_seen_at}
		<span>{coarseTimeAgo(s.last_seen_at)}</span>
	{:else}
		<span class="muted">{t('time.never', 'Never')}</span>
	{/if}
	{#if s.last_seen_ip}
		<!-- Tinted only when it differs from the created-from address: the
		     MISMATCH is the signal. A session authorised from one address and
		     now used from another is the shape of a stolen credential, which
		     neither address shows alone — and the two sit in adjacent cells,
		     top-aligned, so the comparison is there to be made rather than
		     encoded in an arrow. Equal addresses stay quiet so the common case
		     does not look like an alert. -->
		<!-- Compare the ADDRESSES, not the values: both are now objects, and
		     `!==` on two of those is always true, which would tint every row. -->
		{#if s.last_seen_ip.ip !== s.created_ip?.ip}
			<small
				class="section-cell__sub section-mono session-ip-roamed"
				title={t(
					'admin.sessions.ip_roamed_hint',
					'Last used from a different address than it was created from. Normal for a roaming device; worth a look otherwise.'
				)}
				data-testid={`${testIdPrefix}-ip-roamed-${s.id}`}>{s.last_seen_ip.ip}</small
			>
		{:else}
			<small class="section-cell__sub section-mono">{s.last_seen_ip.ip}</small>
		{/if}
	{/if}
{/snippet}

{#snippet expiresCell(s: SessionSummary)}
	{shortDateTime.format(new Date(s.expires_at))}
{/snippet}

{#snippet boundCell(s: SessionSummary)}
	{#if s.is_bound}
		<span
			class="bound-cell"
			title={t(
				'admin.sessions.bound_tooltip',
				{ prefix: s.dpop_jkt_prefix ?? '' },
				'DPoP-bound (jkt {{prefix}}…)'
			)}
		>
			<Icon name="lock" />
			<span class="mono">{s.dpop_jkt_prefix ?? ''}</span>
		</span>
	{:else}
		<span class="muted">{t('admin.sessions.unbound', 'unbound')}</span>
	{/if}
{/snippet}

{#snippet statusCell(s: SessionSummary)}
	{#if s.is_revoked}
		<span class="section-chip section-chip--inactive">
			{t('admin.sessions.revoked', 'revoked')}
		</span>
	{:else if !s.is_active}
		<span class="section-chip section-chip--inactive">
			{t('admin.sessions.expired', 'expired')}
		</span>
	{:else}
		<!--
		  Presence dot — filled when the server saw a request in the last 5 min
		  (backend `is_online`), outlined otherwise. Only on active rows: a
		  revoked-but-recently-seen row would otherwise flash online
		  post-revocation. The tooltip carries the human "last seen X ago" so
		  nobody has to hover-hunt for the exact timestamp.
		-->
		<span
			class="presence-dot"
			class:presence-dot--online={s.is_online}
			class:presence-dot--idle={!s.is_online}
			title={s.is_online
				? t(
						'admin.sessions.presence_online_tooltip',
						{ ago: coarseTimeAgo(s.last_seen_at) },
						'Online — last seen {{ago}}'
					)
				: t(
						'admin.sessions.presence_idle_tooltip',
						{ ago: coarseTimeAgo(s.last_seen_at) },
						'Idle — last seen {{ago}}'
					)}
			aria-label={s.is_online
				? t('admin.sessions.online', 'online')
				: t('admin.sessions.idle', 'idle')}
		></span>
		<span class="section-chip section-chip--active">
			{t('admin.sessions.active', 'active')}
		</span>
	{/if}
	{#if s.is_current}
		<!-- Its own line, below the state. Inline, it pushed the dot and the
		     state chip off-centre on the one row that has it, so "● active" sat
		     at a different place than in every other row — and that first line
		     is what a reader scans down. Stacked, the state registers across
		     rows and "you" hangs underneath, where nothing is opposite it. -->
		<span class="session-self-line">
			<span
				class="section-chip section-chip--self"
				title={t(
					'admin.sessions.current_tooltip',
					"This is the session you're using right now — revoking it will log you out."
				)}
			>
				{t('admin.you_badge', 'you')}
			</span>
		</span>
	{/if}
{/snippet}

{#snippet actionsCell(s: SessionSummary)}
	{#if !s.is_revoked}
		<button
			class="revoke-btn"
			data-testid={`${testIdPrefix}-revoke-btn-${s.id}`}
			title={t('admin.sessions.revoke', 'Revoke')}
			aria-label={t('admin.sessions.revoke', 'Revoke')}
			onclick={() => onRevoke(s.id, s.is_current)}
			disabled={revokingId === s.id}
		>
			<Icon name="trash-alt" />
		</button>
	{/if}
{/snippet}

<!-- The column list is built HERE, not in `<script>`: snippets live in the
     template's scope, so an array referencing them has to be written where
     they are visible. `showUser` splices the first column in or out, and
     because `DataTable` places cells by area rather than by position, that
     no longer shifts anything. -->
<DataTable
	variant="sessions"
	testId="{testIdPrefix}-table"
	{rows}
	rowKey={(s) => s.id}
	rowTestId={(s) => `${testIdPrefix}-row-${s.id}`}
	rowClass={(s) =>
		[!s.is_active ? 'muted' : '', s.is_current ? 'current-session' : ''].filter(Boolean).join(' ')}
	columns={[
		...(showUser
			? [
					{
						area: 'who',
						label: t('admin.sessions.col_user', 'User'),
						cell: whoCell,
						unlabelled: true
					}
				]
			: []),
		{
			area: 'origin',
			label: t('admin.sessions.col_origin', 'Origin'),
			cell: originCell,
			cellTestId: (s: SessionSummary) => `${testIdPrefix}-origin-${s.id}`
		},
		{
			area: 'created',
			label: t('admin.sessions.col_created', 'Created'),
			cell: createdCell,
			cellClass: 'section-cell--top'
		},
		{
			area: 'lastused',
			label: t('profile.col_last_used', 'Last Used'),
			cell: lastUsedCell,
			cellClass: 'section-cell--top'
		},
		{ area: 'expires', label: t('admin.sessions.col_expires', 'Expires'), cell: expiresCell },
		{ area: 'bound', label: t('admin.sessions.col_bound', 'Bound'), cell: boundCell },
		{
			area: 'status',
			label: t('admin.sessions.col_status', 'Status'),
			cell: statusCell,
			cellClass: 'col-center section-cell--top',
			headClass: 'col-center'
		},
		{ area: 'actions', label: '', cell: actionsCell, unlabelled: true }
	]}
/>

{#if rows.length === 0 && !loading}
	<EmptyState
		icon="desktop"
		title={t('admin.sessions.empty', 'No sessions match the current filter.')}
	/>
{/if}

<style>
	/* The used-from address, shown only when it differs from the created-from
	   one. Warning-coloured rather than danger: a roaming phone trips this
	   constantly and legitimately, so it is a "look at this", not a
	   "something is wrong". */
	/* The "you" badge, on the line under the state chip. A wrapper rather
	   than `display: block` on the chip itself: the chip's inline-flex
	   padding is what gives it its pill shape, and blocking it would stretch
	   it to the cell's width. */
	.session-self-line {
		display: block;
		margin-top: var(--space-1);
	}

	/* Warning-coloured rather than danger: a roaming phone trips this
	   constantly and legitimately, so it is a "look at this", not a
	   "something is wrong". */
	.session-ip-roamed {
		color: var(--color-warning-text);
	}

	.bound-cell {
		display: inline-flex;
		align-items: center;
		gap: var(--space-1);
		font-size: var(--text-sm);
	}

	.revoke-btn {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		flex-shrink: 0;
		width: 2rem;
		height: 2rem;
		padding: 0;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-surface);
		color: var(--color-danger-alt);
		cursor: pointer;
	}

	.revoke-btn:disabled {
		opacity: 0.45;
		cursor: not-allowed;
	}
</style>
