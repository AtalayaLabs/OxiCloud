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
	import Icon from '$lib/icons/Icon.svelte';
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

	/**
	 * The segments this area offers, weakest first.
	 *
	 * `rw` appears only where the ceiling permits it — `sharing` is the
	 * live example: an app password may read who a file is shared with but
	 * never change it, so its switch has two segments rather than a third
	 * the mint would silently drop.
	 *
	 * Icons name the LEVEL, not the area: `ban` for no access (it already
	 * means "blocked" elsewhere in the app), `eye` for read-only, `pencil-alt`
	 * for read-write.
	 */
	function levelsFor(area: ScopeAreaDto) {
		const levels = [
			{
				key: 'none',
				access: null as ScopeAccessDto | null,
				icon: 'ban',
				label: () => t('scopes.access_none', 'No access')
			},
			{
				key: 'ro',
				access: 'ro' as ScopeAccessDto | null,
				icon: 'eye',
				label: () => accessLabel('ro')
			}
		];
		if (canWrite(area)) {
			levels.push({
				key: 'rw',
				access: 'rw' as ScopeAccessDto | null,
				icon: 'pencil-alt',
				label: () => accessLabel('rw')
			});
		}
		return levels;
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
				<!--
					One segmented switch per area rather than three loose radios.
					Same pill-on-a-muted-track shape as the appearance switcher in
					the user menu and the role picker in ShareDialog
					(`.role-choice`), which is where the CSS below comes from:
					equal-width segments so the control does not jump when the
					chosen label is longer than its neighbours.

					Still a `radiogroup` of `role="radio"` buttons, not a custom
					widget — the three states are mutually exclusive and that is
					what a screen reader needs to hear. Arrow keys work because
					the buttons are in the tab order and `aria-checked` tracks the
					selection.

					`rw` is rendered only where the ceiling allows it, so
					`sharing` shows two segments rather than a third that would be
					silently dropped by the mint.
				-->
				<div
					class="scope-choice"
					role="radiogroup"
					aria-label={def.label()}
					data-testid={`scope-${def.area}-choice`}
				>
					{#each levelsFor(def.area) as level (level.key)}
						<button
							type="button"
							class="scope-choice__opt"
							class:scope-choice__opt--active={access === level.access}
							role="radio"
							aria-checked={access === level.access}
							data-testid={`scope-${def.area}-${level.key}`}
							onclick={() => setAccess(def.area, level.access)}
						>
							<Icon name={level.icon} />
							<span>{level.label()}</span>
						</button>
					{/each}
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

	/* Pill-on-a-muted-track, lifted from `.role-choice` in ShareDialog and
	   `.theme-segmented` in the user menu so this reads as the same control
	   family. Equal-width segments keep the switch from resizing when the
	   selected label is longer than its neighbours. */
	.scope-choice {
		display: flex;
		gap: var(--space-0-5);
		padding: var(--space-0-5);
		border: 1px solid var(--color-border);
		border-radius: var(--radius-full);
		background: var(--color-bg-muted);
	}

	.scope-choice__opt {
		display: inline-flex;
		flex: 1;
		gap: var(--space-2);
		align-items: center;
		justify-content: center;
		padding: var(--space-1-5) var(--space-3);
		border: none;
		border-radius: var(--radius-full);
		background: transparent;
		color: var(--color-text-subtle);
		font-size: var(--text-sm);
		white-space: nowrap;
		cursor: pointer;
		transition:
			background 0.15s ease,
			color 0.15s ease;
	}

	.scope-choice__opt:hover {
		color: var(--color-text);
	}

	.scope-choice__opt--active {
		background: var(--color-accent);
		color: var(--color-on-accent);
	}

	.scope-choice__opt--active:hover {
		color: var(--color-on-accent);
	}

	.scope-picker__empty {
		color: var(--text-secondary);
		font-size: 0.875rem;
	}
</style>
