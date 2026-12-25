<script lang="ts">
	import type { Text } from 'yjs';
	import { t } from '$lib/i18n/index.svelte';
	import { renderMarkdown } from '$lib/utils/markdownPreview';

	/** Live preview of a collaborative Markdown document (#945). */
	let { source }: { source: Text } = $props();

	/** The whole document is rendered again at most this often. */
	const RENDER_INTERVAL_MS = 300;
	/** Beyond this, rendering blocks the tab for too long. */
	const MAX_LENGTH = 200_000;

	let host: HTMLDivElement | undefined = $state();
	let failed = $state(false);

	$effect(() => {
		const target = host;
		const text = source;
		if (!target) return;
		let stopped = false;
		let timer: ReturnType<typeof setTimeout> | undefined;
		let schedule: (() => void) | undefined;

		void import('@codemirror/lang-markdown').then(({ markdownLanguage }) => {
			if (stopped) return;
			const draw = () => {
				timer = undefined;
				failed = text.length > MAX_LENGTH;
				try {
					target.replaceChildren(
						...(failed ? [] : [renderMarkdown(text.toString(), markdownLanguage.parser)])
					);
				} catch {
					// Hostile text can exhaust the parser's stack.
					failed = true;
					target.replaceChildren();
				}
			};
			schedule = () => {
				timer ??= setTimeout(draw, RENDER_INTERVAL_MS);
			};
			text.observe(schedule);
			draw();
		});

		return () => {
			stopped = true;
			clearTimeout(timer);
			if (schedule) text.unobserve(schedule);
		};
	});
</script>

{#if failed}
	<p class="markdown-preview__failed" role="status">
		{t('files.preview_failed', 'Could not load preview.')}
	</p>
{/if}
<div
	bind:this={host}
	class="markdown-preview"
	role="region"
	aria-label={t('share.preview', 'Preview')}
	data-testid="markdown-preview"
></div>

<style>
	.markdown-preview {
		height: 100%;
		overflow: auto;
		padding: 1rem 1.25rem;
		background: var(--color-bg-surface);
		color: var(--color-text);
		line-height: 1.6;
		overflow-wrap: anywhere;
	}

	.markdown-preview__failed {
		padding: 1rem 1.25rem;
		color: var(--color-text-muted);
	}

	/* The reset removes every margin. */
	.markdown-preview > :global(* + *) {
		margin-block-start: 0.9rem;
	}

	.markdown-preview > :global(:is(h1, h2, h3, h4, h5, h6):not(:first-child)) {
		margin-block-start: 1.5rem;
	}

	.markdown-preview :global(pre),
	.markdown-preview :global(code) {
		font-family: var(--font-mono);
		font-size: 0.9em;
		background: var(--color-bg-muted);
		border-radius: 0.25rem;
	}

	.markdown-preview :global(code) {
		padding: 0.1em 0.3em;
	}

	.markdown-preview :global(pre) {
		padding: 0.75rem;
		overflow-x: auto;
	}

	.markdown-preview :global(pre code) {
		padding: 0;
	}

	.markdown-preview :global(blockquote) {
		padding-inline-start: 1rem;
		border-inline-start: 3px solid var(--color-border);
		color: var(--color-text-muted);
	}

	.markdown-preview :global(ul),
	.markdown-preview :global(ol) {
		padding-inline-start: 1.5rem;
	}

	.markdown-preview :global(table) {
		border-collapse: collapse;
	}

	.markdown-preview :global(th),
	.markdown-preview :global(td) {
		padding: 0.3rem 0.6rem;
		border: 1px solid var(--color-border);
	}

	.markdown-preview :global(a) {
		color: var(--color-accent);
	}
</style>
