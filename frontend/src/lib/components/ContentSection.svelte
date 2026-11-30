<script lang="ts">
	/**
	 * The chrome shared by every sectioned page: a flex-column wrapper and a
	 * sticky header carrying the section's title on the left and its primary
	 * controls on the right.
	 *
	 * Used by the admin panel and by My Profile, which is the point — the two
	 * are meant to look alike, and a copied class name would give that for one
	 * release and then drift. An improvement to the header reaches both from
	 * here.
	 *
	 * The stylesheet is imported HERE rather than by each page. It is global
	 * once loaded, so the page cannot forget it and the component cannot be
	 * rendered unstyled.
	 *
	 * The header itself is the same sticky toolbar as /files, /photos and
	 * /contacts (`page-sticky-header` + `actions-bar` in
	 * `lib/styles/ported/content.css`) — it was never an admin invention, so
	 * this component composes it rather than restating it.
	 */
	import type { Snippet } from 'svelte';
	import '$lib/styles/ported/section.css';

	interface Props {
		/** The section's name, rendered as the header's `<h1>`. */
		title: string;
		/**
		 * This section's primary controls, right-aligned in the header. A
		 * section with nothing to offer omits it and no empty row is rendered.
		 */
		actions?: Snippet;
		/** The section's content, below the header. */
		children: Snippet;
		/**
		 * Lay the actions out as a row of filters rather than a button group:
		 * for a header carrying inputs (a search box, a toggle) instead of
		 * actions, which need to wrap and align differently.
		 */
		filters?: boolean;
	}

	let { title, actions, children, filters = false }: Props = $props();
</script>

<div class="section-page">
	<div class="page-sticky-header">
		<div class="actions-bar">
			<h1 class="page-title section-title">{title}</h1>
			{#if actions}
				<div class="action-buttons section-actions" class:section-actions--filters={filters}>
					{@render actions()}
				</div>
			{/if}
		</div>
	</div>

	{@render children()}
</div>
