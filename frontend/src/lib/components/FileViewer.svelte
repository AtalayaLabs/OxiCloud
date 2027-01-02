<script lang="ts">
	import { apiFetch } from '$lib/api/client';
	import { resolve } from '$app/paths';
	import { fileDownloadUrl, fileInlineUrl } from '$lib/api/endpoints/files';
	import { canEditWithWopi } from '$lib/api/endpoints/wopi';
	import type { FileItem } from '$lib/api/types';
	import Icon from '$lib/icons/Icon.svelte';
	import WopiEditor from '$lib/components/WopiEditor.svelte';
	import CollabEditor from '$lib/components/CollabEditor.svelte';
	import PdfPreview from '$lib/components/PdfPreview.svelte';
	import { hasNativePdfViewer } from '$lib/utils/pdf';
	import { serverConfig } from '$lib/stores/serverConfig.svelte';
	import { session } from '$lib/stores/session.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { TEXTY_EXT_RE } from '$lib/utils/textyExt';

	interface Props {
		open: boolean;
		file: FileItem | null;
		/** Emitted when the viewer (or its embedded editor) closes, so the
		 *  consumer can refresh the file list to pick up saves. */
		onrefresh?: () => void;
		/**
		 * Hide every affordance that mutates. Set by the public-share page.
		 *
		 * Only the WOPI "Edit" button qualifies, and it needs this because
		 * `canEdit` answers "is this file type editable", not "may this caller
		 * edit it" — a visitor opening a .docx would be offered an editor that
		 * cannot open, since `/wopi/*` is off the anonymous allowlist.
		 *
		 * Viewing, zooming and download stay: those are what the link grants.
		 */
		readOnly?: boolean;
		/** Share row id, when opened from a public link — attaches `?share=` to
		 *  every content request so the cap charges that link. */
		shareId?: string | null;
		/**
		 * The files the viewer was opened from, in the order the host shows
		 * them. Together with `onnavigate`, an image or video gets previous /
		 * next controls (buttons and ←/→) that step through the other images
		 * and videos in this list. Without them, looking through a folder of
		 * photos meant closing the viewer and opening the next file by hand.
		 *
		 * Only media is stepped through, the same split the public-share page
		 * makes between `PhotoLightbox` and this viewer: stepping onto an
		 * office document would auto-open the WOPI editor, and a text file
		 * mounts the collab editor, which needs the arrow keys itself.
		 */
		files?: FileItem[];
		/** Asked to show `file` instead. The host owns `file` — `/files` drives
		 *  it from `?file=` — so the viewer asks rather than swapping it. */
		onnavigate?: (file: FileItem) => void;
	}

	let {
		open = $bindable(false),
		file,
		onrefresh,
		readOnly = false,
		shareId = null,
		files = [],
		onnavigate
	}: Props = $props();

	type Kind = 'image' | 'video' | 'audio' | 'pdf' | 'text' | 'other';

	const IMAGE_EXTS = [
		'jpg',
		'jpeg',
		'png',
		'gif',
		'svg',
		'webp',
		'bmp',
		'ico',
		'heic',
		'heif',
		'avif',
		'tiff'
	];

	let textContent = $state('');
	let textLoading = $state(false);
	let wopiOpen = $state(false);
	let wopiAction = $state<'edit' | 'view'>('edit');
	let canEdit = $state(false);
	/** Image zoom factor (1 = fit). */
	let zoom = $state(1);
	/** Object URL for the fetched PDF blob. The PDF is rendered from a same-origin
	 *  blob: in an <iframe> (allowed by CSP `frame-src blob:`) rather than from its
	 *  API URL directly — that response carries the global `X-Frame-Options: DENY`
	 *  + `frame-ancestors 'none'`, which the browser's framed PDF viewer honours,
	 *  so an embedded API URL renders as a broken-document icon. A blob has no
	 *  response headers, so it sidesteps the framing block.
	 *
	 *  Only set on browsers that HAVE an embedded PDF viewer. Where they don't
	 *  (`pdfData` below), framing is pointless no matter what we serve. */
	let pdfUrl = $state<string | null>(null);
	/** The PDF's bytes, for `PdfPreview` to render with pdf.js. Set instead of
	 *  `pdfUrl` when the browser has no embedded viewer — Chrome on Android,
	 *  measurably (issue #780). Only one of the two is ever populated, so the
	 *  bytes are fetched once either way and the ~1 MB pdf.js worker is never
	 *  pulled on a browser that doesn't need it. */
	let pdfData = $state<ArrayBuffer | null>(null);
	let pdfError = $state(false);
	/** Resolved once, not per render: a browser does not grow a PDF viewer
	 *  mid-session. */
	const nativePdf = hasNativePdfViewer();

	function isImage(f: FileItem): boolean {
		const m = (f.mime_type ?? '').toLowerCase();
		const ext = (f.name || '').split('.').pop()?.toLowerCase() ?? '';
		return m.startsWith('image/') || IMAGE_EXTS.includes(ext);
	}

	function kindOf(f: FileItem): Kind {
		const m = (f.mime_type ?? '').toLowerCase();
		if (isImage(f)) return 'image';
		if (m.startsWith('video/')) return 'video';
		if (m.startsWith('audio/')) return 'audio';
		if (m === 'application/pdf') return 'pdf';
		if (
			m.startsWith('text/') ||
			m === 'application/json' ||
			m === 'application/xml' ||
			m === 'application/javascript'
		)
			return 'text';
		return 'other';
	}

	const kind = $derived(file ? kindOf(file) : 'other');

	function isMedia(f: FileItem): boolean {
		const k = kindOf(f);
		return k === 'image' || k === 'video';
	}

	/** The media the previous / next controls step through — see `files`. */
	const gallery = $derived(onnavigate && file && isMedia(file) ? files.filter(isMedia) : []);
	const galleryIndex = $derived(file ? gallery.findIndex((f) => f.id === file.id) : -1);
	const prevFile = $derived(galleryIndex > 0 ? gallery[galleryIndex - 1] : null);
	const nextFile = $derived(galleryIndex >= 0 ? (gallery[galleryIndex + 1] ?? null) : null);

	/** `true` when this file should open in the collab editor.
	 *  Two-branch acceptance to catch both well-typed and MIME-hostile
	 *  files:
	 *    * MIME says text (`text/*`, `application/json`, etc.) — matches
	 *      what `kindOf` already resolves to `'text'`.
	 *    * File name ends in a known-text-or-code extension — required
	 *      because `mime_guess` mis-classifies several common code
	 *      types. `.ts` returns `video/mp2t` (TypeScript vs MPEG
	 *      Transport Stream — same extension, different worlds); `.rs`
	 *      has no entry at all and falls back to
	 *      `application/octet-stream`. Without the extension branch,
	 *      those files land in the video / other branches and either
	 *      the media player tries to play them or WOPI probes them.
	 *
	 *  The extension allowlist lives in `$lib/utils/textyExt.ts` — shared
	 *  with the "New file" action in the files route so both gates agree
	 *  on what qualifies as text-shaped.
	 */
	/** Fullscreen vs. windowed for the text editor, remembered per device.
	 *  Same call as the grid/list view mode, and for the same reason: it
	 *  follows the screen you are on, not the account you log in with, and
	 *  a 13" laptop and a 27" monitor want different answers. Defaults to
	 *  fullscreen so the editor opens like the office one. */
	const FULLSCREEN_KEY = 'oxi-collab-fullscreen';
	let collabFullscreen = $state(
		typeof localStorage === 'undefined' || localStorage.getItem(FULLSCREEN_KEY) !== 'false'
	);
	function toggleCollabFullscreen() {
		collabFullscreen = !collabFullscreen;
		if (typeof localStorage !== 'undefined') {
			localStorage.setItem(FULLSCREEN_KEY, String(collabFullscreen));
		}
	}

	/**
	 * Whether to hand this file to the collaborative editor rather than
	 * the plain text preview.
	 *
	 * `readOnly` and `isAuthenticated` are both required, and they are
	 * not the same check:
	 *
	 * - `!readOnly` is intent. A viewer the host opened read-only is
	 *   asking for a preview; mounting an editor there is wrong even
	 *   when the caller could technically edit.
	 * - `isAuthenticated` is capability. Collab runs over the message
	 *   bus, which needs a WS ticket from `POST /api/rt/ticket`, and
	 *   that route is deliberately NOT on the anonymous share
	 *   allowlist. A public-share visitor mounting the editor gets a
	 *   403 per attempt (`authz.denied`,
	 *   `reason="anonymous_route_not_allowlisted"`) and an editor that
	 *   never syncs.
	 *
	 * Keeping both means neither a future component that forgets
	 * `readOnly`, nor a future route that authenticates differently,
	 * re-opens the hole on its own.
	 */
	const collabForFile = $derived(
		!!file &&
			!readOnly &&
			session.isAuthenticated &&
			serverConfig.loaded &&
			serverConfig.features.markdown_collab === true &&
			(kindOf(file) === 'text' || TEXTY_EXT_RE.test(file.name))
	);

	function close() {
		open = false;
		textContent = '';
		zoom = 1;
		pdfError = false;
		onrefresh?.();
	}

	/** Arrow keys stay with whatever has focus when it uses them itself: a
	 *  focused <video> seeks, a text field moves the caret. Alt+← is the
	 *  browser's Back. */
	function arrowsTaken(e: KeyboardEvent): boolean {
		if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return true;
		const el = e.target;
		return (
			el instanceof HTMLElement &&
			(el.isContentEditable || el.closest('input, textarea, select, video, audio') !== null)
		);
	}

	function onKeydown(e: KeyboardEvent) {
		if (!open || wopiOpen) return;
		if (e.key === 'Escape') close();
		else if (e.key === 'ArrowLeft' && prevFile && !arrowsTaken(e)) onnavigate?.(prevFile);
		else if (e.key === 'ArrowRight' && nextFile && !arrowsTaken(e)) onnavigate?.(nextFile);
	}

	function zoomBy(factor: number) {
		zoom = Math.max(0.1, Math.min(5, zoom * factor));
	}

	function resetZoom() {
		zoom = 1;
	}

	// Load text content + decide editability/auto-open whenever the file changes.
	$effect(() => {
		if (!open || !file) return;
		const f = file;
		canEdit = false;
		zoom = 1;
		const k = kindOf(f);

		// Collab wins over WOPI when both could claim the file. A
		// `.txt` uploaded as `application/octet-stream` classifies as
		// `kind === 'other'` and would otherwise be auto-hijacked by
		// the WOPI editor below. `collabForFile` catches it via the
		// extension branch, and we short-circuit the entire canEdit
		// probe so no "Edit in WOPI" button offers a second-path
		// contradicting the primary editor.
		if (collabForFile) {
			canEdit = false;
			return;
		}

		// Office docs (WOPI-editable, non-image) open straight in the editor
		// rather than showing "No preview available" with an extra Edit click.
		// Images never route through WOPI even if an editor claims the ext.
		if (k === 'other' && !isImage(f)) {
			void canEditWithWopi(f.name).then((v) => {
				canEdit = v;
				if (v && file === f && open && !readOnly) {
					wopiAction = serverConfig.features.wopi_view_first ? 'view' : 'edit';
					wopiOpen = true;
				}
			});
		} else {
			void canEditWithWopi(f.name).then((v) => (canEdit = v));
		}

		if (k === 'text' && !collabForFile) {
			// Skip the inline-body fetch when collab is going to mount:
			// the CRDT seeds from the blob server-side and the editor
			// gets the content via sync-step-2, so fetching + rendering
			// a static `<pre>` first would flash stale content and
			// waste a request.
			textLoading = true;
			textContent = '';
			apiFetch(fileInlineUrl(f.id, shareId), { credentials: 'same-origin' })
				.then((r) => (r.ok ? r.text() : Promise.reject(new Error(`HTTP ${r.status}`))))
				.then((txt) => (textContent = txt.slice(0, 500_000)))
				.catch(() => (textContent = t('files.preview_failed', 'Could not load preview.')))
				.finally(() => (textLoading = false));
		}

		// One fetch, two destinations. Where the browser has an embedded PDF
		// viewer we hand it a same-origin blob to frame (see `pdfUrl`);
		// where it doesn't we keep the bytes and render them with pdf.js
		// (see `pdfData`). The cleanup revokes the URL when the file changes
		// or the viewer closes; a stale response (newer file opened
		// mid-fetch) is dropped.
		if (k === 'pdf') {
			pdfError = false;
			pdfUrl = null;
			pdfData = null;
			let objectUrl: string | null = null;
			let cancelled = false;
			const controller = new AbortController();
			apiFetch(fileInlineUrl(f.id, shareId), {
				credentials: 'same-origin',
				signal: controller.signal
			})
				// Annotated: without it TS infers `Promise<ArrayBuffer> | Promise<Blob>`
				// for the branch and refuses to chain it as one promise.
				.then((r): Promise<ArrayBuffer | Blob> => {
					if (cancelled) throw new DOMException('PDF preview cancelled', 'AbortError');
					if (!r.ok) return Promise.reject(new Error(`HTTP ${r.status}`));
					return nativePdf ? r.blob() : r.arrayBuffer();
				})
				.then((body) => {
					if (cancelled) return;
					if (body instanceof ArrayBuffer) {
						pdfData = body;
					} else {
						objectUrl = URL.createObjectURL(body);
						pdfUrl = objectUrl;
					}
				})
				.catch(() => {
					if (!cancelled) pdfError = true;
				});
			return () => {
				cancelled = true;
				controller.abort();
				if (objectUrl) URL.revokeObjectURL(objectUrl);
				pdfUrl = null;
				pdfData = null;
			};
		}
	});
</script>

<svelte:window onkeydown={onKeydown} />

{#if open && file}
	<!-- svelte-ignore a11y_click_events_have_key_events -->
	<div
		class="fv"
		class:fv--collab={collabForFile && collabFullscreen}
		role="dialog"
		data-testid="file-viewer-dialog"
		aria-modal="true"
		aria-label={file.name}
		tabindex="-1"
		onclick={(e) => e.target === e.currentTarget && close()}
	>
		<div class="fv__panel" class:fv__panel--collab={collabForFile && collabFullscreen}>
			<header class="fv__bar">
				<span class="fv__title">{file.name}</span>
				<div class="fv__actions">
					<!-- A collab-editable file gets the office-editor chrome:
					     title + close up here, everything else in the editor's
					     own row below, next to the sync state. -->
					{#if !collabForFile}
						{#if kind === 'image'}
							<div class="fv__zoom" role="group" aria-label={t('viewer.zoom', 'Zoom')}>
								<button
									class="fv__zoom-btn"
									data-testid="file-viewer-zoom-out-btn"
									title={t('viewer.zoom_out', 'Zoom out')}
									aria-label={t('viewer.zoom_out', 'Zoom out')}
									onclick={() => zoomBy(0.8)}
								>
									<Icon name="search-minus" />
								</button>
								<button
									class="fv__zoom-btn"
									data-testid="file-viewer-zoom-reset-btn"
									title={t('viewer.zoom_reset', 'Reset zoom')}
									aria-label={t('viewer.zoom_reset', 'Reset zoom')}
									onclick={resetZoom}
								>
									<Icon name="expand" />
								</button>
								<button
									class="fv__zoom-btn"
									data-testid="file-viewer-zoom-in-btn"
									title={t('viewer.zoom_in', 'Zoom in')}
									aria-label={t('viewer.zoom_in', 'Zoom in')}
									onclick={() => zoomBy(1.2)}
								>
									<Icon name="search-plus" />
								</button>
							</div>
						{/if}
						{#if canEdit && !readOnly}
							<button
								class="btn btn-primary btn-sm"
								data-testid="file-viewer-edit-btn"
								onclick={() => {
									wopiAction = 'edit';
									wopiOpen = true;
								}}
							>
								<Icon name="pen" />
								{t('files.edit', 'Edit')}
							</button>
						{/if}
						<a
							class="btn btn-secondary btn-sm"
							data-testid="file-viewer-download-link"
							href={fileDownloadUrl(file.id, shareId)}
							download
							rel="external"
						>
							<Icon name="download" />
							{t('common.download', 'Download')}
						</a>
						<a
							class="btn btn-secondary btn-sm"
							data-testid="file-viewer-open-new-tab-link"
							href={fileInlineUrl(file.id, shareId)}
							target="_blank"
							rel="external noreferrer"
						>
							<Icon name="external-link-alt" />
						</a>
					{/if}
					<button
						class="fv__close"
						data-testid="file-viewer-close-btn"
						aria-label={t('common.close', 'Close')}
						onclick={close}
					>
						<Icon name="times" />
					</button>
				</div>
			</header>

			<div class="fv__body">
				{#if collabForFile}
					<!-- Collab-eligible file (`.md`, `.txt`, anything MIME
					     `text/*` that could be edited as UTF-8). Checked
					     BEFORE `kind` because a `.txt` with a lost MIME
					     lands in `kind === 'other'` and would otherwise
					     miss the text branch. -->
					<div class="fv__collab">
						<CollabEditor fileId={file.id} filename={file.name}>
							{#snippet toolbar()}
								<!-- Icon-only: this row belongs to the document, not to the
								     chrome, so the tools stay out of the way. Names live in
								     the tooltips. -->
								<button
									class="fv__tool"
									data-testid="file-viewer-collab-fullscreen-btn"
									onclick={toggleCollabFullscreen}
									title={collabFullscreen
										? t('viewer.exit_fullscreen', 'Exit full screen')
										: t('viewer.fullscreen', 'Full screen')}
									aria-label={collabFullscreen
										? t('viewer.exit_fullscreen', 'Exit full screen')
										: t('viewer.fullscreen', 'Full screen')}
									aria-pressed={collabFullscreen}
								>
									<Icon name={collabFullscreen ? 'compress' : 'expand'} />
								</button>
								<a
									class="fv__tool"
									data-testid="file-viewer-collab-window-link"
									href={resolve(`/collab/${file.id}`)}
									target="_blank"
									rel="noreferrer"
									title={t('viewer.open_in_window', 'Open in a window')}
									aria-label={t('viewer.open_in_window', 'Open in a window')}
								>
									<Icon name="external-link-alt" />
								</a>
								<a
									class="fv__tool"
									data-testid="file-viewer-collab-download-link"
									href={fileDownloadUrl(file.id, shareId)}
									download
									rel="external"
									title={t('common.download', 'Download')}
									aria-label={t('common.download', 'Download')}
								>
									<Icon name="download" />
								</a>
								{#if canEdit && !readOnly}
									<button
										class="fv__tool"
										data-testid="file-viewer-collab-office-btn"
										onclick={() => {
											wopiAction = 'edit';
											wopiOpen = true;
										}}
										title={t('viewer.edit_in_office', 'Edit in Office')}
										aria-label={t('viewer.edit_in_office', 'Edit in Office')}
									>
										<Icon name="pen" />
									</button>
								{/if}
							{/snippet}
						</CollabEditor>
					</div>
				{:else if kind === 'image'}
					<img
						class="fv__media fv__image"
						src={fileInlineUrl(file.id, shareId)}
						alt={file.name}
						style:transform="scale({zoom})"
					/>
				{:else if kind === 'video'}
					<!-- svelte-ignore a11y_media_has_caption -->
					<video class="fv__media" src={fileInlineUrl(file.id, shareId)} controls preload="metadata"
					></video>
				{:else if kind === 'audio'}
					<audio class="fv__audio" src={fileInlineUrl(file.id, shareId)} controls></audio>
				{:else if kind === 'pdf'}
					{#if pdfError}
						<div class="fv__status fv__status--center">
							<Icon name="file" class="fv__big-icon" />
							<p>{t('files.preview_failed', 'Could not load preview.')}</p>
						</div>
					{:else if pdfUrl}
						<iframe class="fv__pdf" src={pdfUrl} title={file.name}></iframe>
					{:else if pdfData}
						<PdfPreview data={pdfData} name={file.name} />
					{:else}
						<p class="fv__status">{t('common.loading', 'Loading…')}</p>
					{/if}
				{:else if kind === 'text'}
					{#if textLoading}
						<p class="fv__status">{t('common.loading', 'Loading…')}</p>
					{:else}
						<pre class="fv__text">{textContent}</pre>
					{/if}
				{:else}
					<div class="fv__status fv__status--center">
						<Icon name="file" class="fv__big-icon" />
						<p>{t('files.no_preview', 'No preview available for this file type.')}</p>
					</div>
				{/if}
			</div>

			<!-- On the panel, not in `.fv__body`: the body scrolls when an image
			     is zoomed, and the controls must not scroll away with it. -->
			{#if prevFile}
				{@const target = prevFile}
				<button
					class="fv__nav fv__nav--prev"
					data-testid="file-viewer-prev-btn"
					title={t('common.previous', 'Previous')}
					aria-label={t('common.previous', 'Previous')}
					onclick={() => onnavigate?.(target)}
				>
					<Icon name="chevron-left" />
				</button>
			{/if}
			{#if nextFile}
				{@const target = nextFile}
				<button
					class="fv__nav fv__nav--next"
					data-testid="file-viewer-next-btn"
					title={t('common.next', 'Next')}
					aria-label={t('common.next', 'Next')}
					onclick={() => onnavigate?.(target)}
				>
					<Icon name="chevron-right" />
				</button>
			{/if}
		</div>
	</div>

	<WopiEditor
		bind:open={wopiOpen}
		fileId={file.id}
		fileName={file.name}
		action={wopiAction}
		editable={!readOnly}
		onclose={() => {
			onrefresh?.();
			// If the editor was auto-opened for an Office doc, closing it should
			// dismiss the whole viewer (there's nothing to preview behind it).
			if (kind === 'other') close();
		}}
	/>
{/if}

<style>
	/* No gutter for the editor — it takes the viewport, like the office one. */
	.fv.fv--collab {
		padding: 0;
	}

	.fv {
		position: fixed;
		inset: 0;
		z-index: 1000;
		background: var(--color-overlay, var(--color-overlay-heavy));
		display: flex;
		align-items: center;
		justify-content: center;
		padding: 2rem;
	}

	/* Editing wants the room: same footprint as the office editor, which
	   takes the whole viewport rather than a centred card. */
	/* Square icon buttons for the editor row — same footprint as the zoom
	   controls, so the two toolbars look related. */
	.fv__tool {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 2rem;
		height: 2rem;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-sm, 4px);
		background: var(--color-bg-surface);
		color: var(--color-text);
		cursor: pointer;
	}

	.fv__tool:hover {
		background: var(--color-bg-hover, var(--color-bg-surface-alt));
	}

	.fv__panel.fv__panel--collab {
		width: 100%;
		height: 100%;
		border-radius: 0;
	}

	.fv__panel {
		position: relative;
		display: flex;
		flex-direction: column;
		width: min(1100px, 100%);
		height: min(90vh, 100%);
		background: var(--color-bg-surface);
		border-radius: var(--radius-lg, var(--radius-md));
		overflow: hidden;
	}

	/* The scrim + shadow of the controls over ResourceList thumbnails: its
	   background follows the theme, so the arrow takes the theme's text
	   colour and stays legible over a light image as well as a dark one. */
	.fv__nav {
		position: absolute;
		top: 50%;
		transform: translateY(-50%);
		display: grid;
		place-items: center;
		width: 40px;
		height: 40px;
		border: none;
		border-radius: 50%;
		background: var(--color-scrim-control);
		box-shadow: 0 1px 3px var(--color-shadow-sm);
		color: var(--color-text);
		cursor: pointer;
	}

	.fv__nav--prev {
		left: 0.75rem;
	}

	.fv__nav--next {
		right: 0.75rem;
	}

	.fv__bar {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		padding: 0.6rem 0.9rem;
		border-bottom: 1px solid var(--color-border);
	}

	.fv__title {
		font-weight: var(--weight-semibold, 600);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: var(--color-text-heading);
	}

	.fv__actions {
		display: flex;
		align-items: center;
		gap: 0.4rem;
		flex-shrink: 0;
	}

	.fv__close {
		background: none;
		border: none;
		color: var(--color-text);
		cursor: pointer;
		font-size: 1.1rem;
		padding: 0.25rem 0.5rem;
	}

	.fv__zoom {
		display: inline-flex;
		align-items: center;
		gap: 0.15rem;
		margin-right: 0.3rem;
	}

	.fv__zoom-btn {
		display: grid;
		place-items: center;
		width: 30px;
		height: 30px;
		border: 1px solid var(--color-border);
		border-radius: var(--radius-md);
		background: var(--color-bg-surface);
		color: var(--color-text);
		cursor: pointer;
	}

	.fv__zoom-btn:hover {
		background: var(--color-bg-hover);
	}

	.fv__image {
		transition: transform 0.12s ease;
	}

	.fv__body {
		flex: 1;
		display: flex;
		align-items: center;
		justify-content: center;
		overflow: auto;
		background: var(--color-bg-muted);
	}

	.fv__media {
		max-width: 100%;
		max-height: 100%;
		object-fit: contain;
	}

	.fv__audio {
		width: min(600px, 90%);
	}

	.fv__pdf {
		width: 100%;
		height: 100%;
	}

	.fv__text {
		width: 100%;
		height: 100%;
		margin: 0;
		padding: 1rem;
		overflow: auto;
		white-space: pre-wrap;
		overflow-wrap: break-word;
		font-family: var(--font-mono, monospace);
		font-size: var(--text-sm);
		color: var(--color-text);
		background: var(--color-bg-surface);
	}

	.fv__collab {
		width: 100%;
		height: 100%;
		display: flex;
		flex-direction: column;
		background: var(--color-bg-surface);
	}

	/* Phones: a 2rem backdrop inset plus a 90vh card wastes the screen the
	   preview exists to use. Go edge-to-edge and give the toolbar thumb-sized
	   controls. */
	@media (width <= 768px) {
		.fv {
			padding: 0;
		}

		.fv__panel {
			width: 100%;
			height: 100%;
			border-radius: 0;
		}

		.fv__bar {
			padding: 0.5rem 0.75rem;
			gap: 0.5rem;
		}

		.fv__zoom-btn,
		.fv__tool,
		.fv__nav,
		.fv__close {
			min-width: 44px;
			min-height: 44px;
		}
	}

	.fv__status {
		color: var(--color-text-muted);
	}

	.fv__status--center {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 0.75rem;
	}

	:global(.fv__big-icon) {
		font-size: 3rem;
		color: var(--color-text-muted);
	}
</style>
