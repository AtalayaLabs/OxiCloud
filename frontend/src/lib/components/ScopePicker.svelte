<script lang="ts">
	/**
	 * Pick what a credential may reach.
	 *
	 * The one scope renderer, shared by the credential list, the device-code
	 * consent screen, the NextCloud login-flow grant step (planned) and any
	 * future API-key UI. Four surfaces rendering eight areas would be four
	 * chances for the wording and the rules to drift.
	 *
	 * **It only ever offers what the server will actually grant.** The
	 * grantable set comes from `/api/config` (`auth.credential_scopes`), not
	 * from a constant here: the mint and every edit intersect the request
	 * with the credential kind's ceiling, so offering `admin` would mean the
	 * user ticks it, the server drops it, and they are told they granted
	 * something they did not. An area absent from `grantable` is not
	 * rendered at all.
	 *
	 * `readonly` renders the same rows without controls, for a consent
	 * screen showing what is about to be granted.
	 */
	import { SCOPE_AREAS, accessLabel, type ParsedScope } from '$lib/utils/scopeAreas';
	import { t } from '$lib/i18n/index.svelte';
	import type { ScopeAccessDto, ScopeAreaDto } from '$lib/api/generated/openapi/types.gen';

	let {
		grantable,
		value = $bindable([]),
		readonly = false
	}: {
		/** Area → the most access the ceiling permits. Areas absent are not offered. */
		grantable: Map<ScopeAreaDto, ScopeAccessDto>;
		/** Currently selected scopes. Bindable. */
		value?: ParsedScope[];
		readonly?: boolean;
	} = $props();

	/** Only the areas this credential kind can hold, in reading order. */
	const rows = $derived(SCOPE_AREAS.filter((def) => grantable.has(def.area)));

	function selected(area: ScopeAreaDto): ScopeAccessDto | null {
		return value.find((s) => s.area === area)?.access ?? null;
	}

	function setAccess(area: ScopeAreaDto, access: ScopeAccessDto | null) {
		const rest = value.filter((s) => s.area !== area);
		value = access === null ? rest : [...rest, { area, access }];
	}

	/**
	 * `rw` is only offerable where the ceiling allows it.
	 *
	 * `sharing` is the live example: an app password may read who a file is
	 * shared with but never change it, so its row shows read-only with no
	 * write option rather than a disabled control the user wonders about.
	 */
	function canWrite(area: ScopeAreaDto): boolean {
		return grantable.get(area) === 'rw';
	}
</script>

<ul class="scope-picker">
	{#each rows as def (def.area)}
		{@const access = selected(def.area)}
		<li class="scope-picker__row">
			<div class="scope-picker__text">
				<span class="scope-picker__label">{def.label()}</span>
				<span class="scope-picker__help">{def.help()}</span>
			</div>

			{#if readonly}
				<span class="scope-picker__state">
					{access ? accessLabel(access) : t('scopes.not_granted', 'Not granted')}
				</span>
			{:else}
				<div class="scope-picker__controls">
					<label class="scope-picker__choice">
						<input
							type="radio"
							name={`scope-${def.area}`}
							checked={access === null}
							onchange={() => setAccess(def.area, null)}
							data-testid={`scope-${def.area}-none`}
						/>
						<span>{t('scopes.access_none', 'No access')}</span>
					</label>
					<label class="scope-picker__choice">
						<input
							type="radio"
							name={`scope-${def.area}`}
							checked={access === 'ro'}
							onchange={() => setAccess(def.area, 'ro')}
							data-testid={`scope-${def.area}-ro`}
						/>
						<span>{accessLabel('ro')}</span>
					</label>
					{#if canWrite(def.area)}
						<label class="scope-picker__choice">
							<input
								type="radio"
								name={`scope-${def.area}`}
								checked={access === 'rw'}
								onchange={() => setAccess(def.area, 'rw')}
								data-testid={`scope-${def.area}-rw`}
							/>
							<span>{accessLabel('rw')}</span>
						</label>
					{/if}
				</div>
			{/if}
		</li>
	{/each}

	{#if rows.length === 0}
		<li class="scope-picker__empty">
			{t('scopes.none_available', 'No areas are available for this credential type.')}
		</li>
	{/if}
</ul>

<style>
	.scope-picker {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: var(--spacing-sm, 0.5rem);
	}

	.scope-picker__row {
		display: flex;
		flex-wrap: wrap;
		gap: var(--spacing-sm, 0.5rem);
		align-items: flex-start;
		justify-content: space-between;
		padding: var(--spacing-sm, 0.5rem);
		border: 1px solid var(--border-color);
		border-radius: var(--radius-md, 6px);
		background: var(--bg-secondary);
	}

	.scope-picker__text {
		display: flex;
		flex-direction: column;
		gap: 0.125rem;
		min-width: 12rem;
		flex: 1 1 14rem;
	}

	.scope-picker__label {
		font-weight: 600;
		color: var(--text-primary);
	}

	.scope-picker__help {
		font-size: 0.8125rem;
		color: var(--text-secondary);
	}

	.scope-picker__state {
		color: var(--text-secondary);
		font-size: 0.875rem;
		white-space: nowrap;
	}

	.scope-picker__controls {
		display: flex;
		flex-wrap: wrap;
		gap: var(--spacing-sm, 0.5rem);
	}

	.scope-picker__choice {
		display: inline-flex;
		align-items: center;
		gap: 0.25rem;
		font-size: 0.875rem;
		color: var(--text-primary);
		cursor: pointer;
	}

	.scope-picker__empty {
		color: var(--text-secondary);
		font-size: 0.875rem;
	}
</style>
