import { it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

/**
 * The sidebar's per-section icon colours are matched by `data-section`, which
 * couples a CSS selector to a string literal in `AppShell.svelte`. Nothing
 * checks that the two agree, and when they stop agreeing the failure is
 * invisible: a selector that matches nothing looks exactly like a selector
 * for a section that is feature-disabled.
 *
 * That is not hypothetical. The rule read `data-section="calendar"` while the
 * nav link had always been `calendars`, so the Calendars glyph was the one
 * uncoloured icon in a coloured column — found only by someone noticing it on
 * screen. Its own comment claimed reordering could no longer desync the
 * colours from their labels, which was true and beside the point: renaming
 * still could.
 *
 * These two assertions are cheap because both files are plain text. They read
 * the sources rather than a rendered DOM on purpose — the question is whether
 * the two lists match, not whether a component renders.
 */
const read = (rel: string) =>
	readFileSync(fileURLToPath(new URL(rel, import.meta.url)), 'utf8');

const shell = read('../../components/AppShell.svelte');
const css = read('./sidebar.css');

const navSections = new Set([...shell.matchAll(/section: '([a-z0-9-]+)'/g)].map((m) => m[1]));
const colouredSections = new Set(
	[...css.matchAll(/\.nav-item\[data-section="([a-z0-9-]+)"\]/g)].map((m) => m[1])
);

it('has no icon-colour rule for a section that does not exist', () => {
	const dead = [...colouredSections].filter((s) => !navSections.has(s));
	expect(dead).toEqual([]);
});

it('gives every primary-nav section a colour', () => {
	// The admin and profile menus are deliberately monochrome: they are
	// section views, where a coloured column would compete with the content
	// rather than help someone find a row. So only the primary nav is checked.
	const primary = [...navSections].filter((s) => !/^(admin|profile)-/.test(s));
	const uncoloured = primary.filter((s) => !colouredSections.has(s));
	expect(uncoloured).toEqual([]);
});
