<script lang="ts">
	import type { Text } from 'yjs';
	import { t } from '$lib/i18n/index.svelte';
	import { renderMarkdown } from '$lib/utils/markdownPreview';

	/** Live preview of a collaborative Markdown document (#945). */
	let { source }: { source: Text } = $props();

	/** Typing pause before the whole document is rendered again. */
	const RENDER_DELAY_MS = 150;

	let host: HTMLDivElement | undefined = $state();

	$effect(() => {
		const target = host;
		const text = source;
		if (!target) return;
		let stopped = false;
		let timer: ReturnType<typeof setTimeout> | undefined;
		let schedule: (() => void) | undefined;

		void import('@codemirror/lang-markdown').then(({ markdownLanguage }) => {
			if (stopped) return;
			const draw = () =>
				target.replaceChildren(renderMarkdown(text.toString(), markdownLanguage.parser));
			schedule = () => {
				clearTimeout(timer);
				timer = setTimeout(draw, RENDER_DELAY_MS);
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

	.markdown-preview :global(pre),
	.markdown-preview :global(code) {
		font-family: var(--font-mono);
		font-size: 0.9em;
		background: var(--surface-3);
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
		margin-inline: 0;
		padding-inline-start: 1rem;
		border-inline-start: 3px solid var(--border-subtle);
		color: var(--color-text-muted);
	}

	.markdown-preview :global(ul),
	.markdown-preview :global(ol) {
		padding-inline-start: 1.5rem;
	}

	.markdown-preview :global(li > p) {
		margin: 0;
	}

	.markdown-preview :global(table) {
		border-collapse: collapse;
	}

	.markdown-preview :global(th),
	.markdown-preview :global(td) {
		padding: 0.3rem 0.6rem;
		border: 1px solid var(--border-subtle);
	}

	.markdown-preview :global(a) {
		color: var(--color-accent);
	}
</style>
