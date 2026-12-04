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

<div class="section-table section-table--cards section-table--sessions">
	<table data-testid="{testIdPrefix}-table">
		<thead>
			<tr>
				{#if showUser}
					<th>{t('admin.sessions.col_user', 'User')}</th>
				{/if}
				<th>{t('admin.sessions.col_origin', 'Origin')}</th>
				<th>{t('admin.sessions.col_created', 'Created')}</th>
				<th>{t('admin.sessions.col_expires', 'Expires')}</th>
				<th>{t('admin.sessions.col_ip', 'IP')}</th>
				<th>{t('admin.sessions.col_user_agent', 'User agent')}</th>
				<th>{t('admin.sessions.col_bound', 'Bound')}</th>
				<th class="col-center">{t('admin.sessions.col_status', 'Status')}</th>
				<th></th>
			</tr>
		</thead>
		<tbody>
			{#each rows as s (s.id)}
				<tr
					data-testid={`${testIdPrefix}-row-${s.id}`}
					class:muted={!s.is_active}
					class:current-session={s.is_current}
				>
					{#if showUser}
						<td>
							<div class="user-vignette-cell">
								<UserVignette userId={s.user_id} fallbackLabel={s.user_id} />
							</div>
						</td>
					{/if}
					<td
						data-label={t('admin.sessions.col_origin', 'Origin')}
						data-testid={`${testIdPrefix}-origin-${s.id}`}
					>
						<span class="section-chip section-chip--origin section-chip--origin-{s.origin}">
							{t(`admin.sessions.origin.${s.origin}`, s.origin)}
						</span>
					</td>
					<td data-label={t('admin.sessions.col_created', 'Created')}
						>{shortDateTime.format(new Date(s.created_at))}</td
					>
					<td data-label={t('admin.sessions.col_expires', 'Expires')}
						>{shortDateTime.format(new Date(s.expires_at))}</td
					>
					<td class="section-mono" data-label={t('admin.sessions.col_ip', 'IP')}>
						{s.created_ip ?? '—'}
						<!-- Both addresses, and only when they differ: the MISMATCH is
						     the signal. A session authorised from one address and now
						     used from another is the shape of a stolen credential,
						     which neither column shows alone. Equal addresses stay
						     quiet so the common case does not look like an alert. -->
						{#if s.last_seen_ip && s.last_seen_ip !== s.created_ip}
							<span
								class="session-ip-roamed"
								title={t(
									'admin.sessions.ip_roamed_hint',
									'Last used from a different address than it was created from. Normal for a roaming device; worth a look otherwise.'
								)}
								data-testid={`${testIdPrefix}-ip-roamed-${s.id}`}>→ {s.last_seen_ip}</span
							>
						{/if}
					</td>
					<td
						class="section-truncate"
						data-label={t('admin.sessions.col_user_agent', 'User agent')}
						title={s.user_agent ?? ''}
					>
						{shortUserAgent(s.user_agent)}
					</td>
					<td data-label={t('admin.sessions.col_bound', 'Bound')}>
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
					</td>
					<td class="col-center">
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
							  Presence dot — filled when the server saw a request in the
							  last 5 min (backend `is_online`), outlined otherwise. Only on
							  active rows: a revoked-but-recently-seen row would otherwise
							  flash online post-revocation. The tooltip carries the human
							  "last seen X ago" so nobody has to hover-hunt for the exact
							  timestamp.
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
							<span
								class="section-chip section-chip--self"
								title={t(
									'admin.sessions.current_tooltip',
									"This is the session you're using right now — revoking it will log you out."
								)}
							>
								{t('admin.you_badge', 'you')}
							</span>
						{/if}
					</td>
					<td>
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
					</td>
				</tr>
			{/each}
		</tbody>
	</table>
</div>

{#if rows.length === 0 && !loading}
	<EmptyState
		icon="desktop"
		title={t('admin.sessions.empty', 'No sessions match the current filter.')}
	/>
{/if}

<style>
	/* Accent the caller's own session row so revoking it can't happen by
	   muscle memory. */
	.current-session td:first-child {
		border-left: 3px solid var(--color-accent);
	}

	/* The used-from address, shown only when it differs from the created-from
	   one. Warning-coloured rather than danger: a roaming phone trips this
	   constantly and legitimately, so it is a "look at this", not a
	   "something is wrong". */
	.session-ip-roamed {
		display: inline-block;
		margin-left: 0.35rem;
		color: var(--color-warning-text);
		white-space: nowrap;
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
