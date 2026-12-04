/**
 * Shared credential-scope definitions.
 *
 * Consumed by (and the reason this is a module rather than inline markup):
 *   - the credential list on `routes/profile` — read+write, the scope picker;
 *   - the device-code consent screen `routes/device` — read-only;
 *   - the NextCloud login-flow grant step — read+write (planned);
 *   - per-user session management — read-only (planned, different entity).
 *
 * Kept in a plain `.ts` module, like `drivePolicies.ts`, so every consumer
 * imports the same definition of "one area" and the labels live in exactly
 * one place. Four surfaces rendering eight areas is four chances for the
 * wording to drift.
 *
 * **The area list is NOT hardcoded here.** `ScopeAreaDto` comes from the
 * generated SDK, so adding a `Scope` variant in Rust regenerates the union
 * and `AREA_LABELS` fails to type-check until the new area is given a
 * label. Which areas a credential may actually hold comes from
 * `/api/config` (`auth.credential_scopes`), not from this file: the ceiling
 * is a server policy, and a copy here would go stale the moment it changed
 * — the same mistake as the `AUTO_LABELS` label-sniffing this work removed.
 *
 * **There is no `all` area, and one must never be added.** `all` was the
 * unparseable legacy value that resolved to an empty scope set and refused
 * everything. The SDK union has no such member, so writing one is a type
 * error — which is also what finally removes the `|| 'all'` fallback the
 * consent screen used to render.
 */
import { t } from '$lib/i18n/index.svelte';
import type {
	ScopeAccessDto,
	ScopeAreaDto,
	GrantableScopeDto
} from '$lib/api/generated/openapi/types.gen';

/**
 * One area, as a user should understand it.
 *
 * Labels are thunks, not strings: a locale switch has to re-render them,
 * and a module-level string would be frozen at import time.
 */
export interface ScopeAreaDef {
	area: ScopeAreaDto;
	label: () => string;
	/** What granting it actually lets a client do. */
	help: () => string;
}

/**
 * Every area the API can name, in the order a user should read them.
 *
 * Deliberately NOT the order `Scope::ALL` declares (which is bitmask
 * order): files first because it is what almost every client wants, the
 * two escalation areas last because they are the ones to think hardest
 * about.
 *
 * `Record<ScopeAreaDto, …>` is the type-level guard — a new area in Rust
 * makes this fail to compile rather than silently render as a raw string.
 */
const AREA_DEFS: Record<ScopeAreaDto, ScopeAreaDef> = {
	files: {
		area: 'files',
		label: () => t('scopes.files', 'Files'),
		help: () =>
			t(
				'scopes.files_help',
				'Files and folders, including photos and music — they are views over the same files.'
			)
	},
	calendar: {
		area: 'calendar',
		label: () => t('scopes.calendar', 'Calendars'),
		help: () => t('scopes.calendar_help', 'Calendars, events and tasks over CalDAV.')
	},
	contacts: {
		area: 'contacts',
		label: () => t('scopes.contacts', 'Contacts'),
		help: () => t('scopes.contacts_help', 'Address books and contacts over CardDAV.')
	},
	faces: {
		area: 'faces',
		label: () => t('scopes.faces', 'People in photos'),
		help: () => t('scopes.faces_help', 'Recognised people and their names in your photos.')
	},
	sharing: {
		area: 'sharing',
		label: () => t('scopes.sharing', 'Sharing'),
		help: () =>
			t(
				'scopes.sharing_help',
				'Shares and who has access. Read-only access is enough to see who a file is shared with.'
			)
	},
	account: {
		area: 'account',
		label: () => t('scopes.account', 'Your profile'),
		help: () => t('scopes.account_help', 'Your name, email address and preferences.')
	},
	admin: {
		area: 'admin',
		label: () => t('scopes.admin', 'Administration'),
		help: () =>
			t('scopes.admin_help', 'Server administration. Never granted to an app password or a device.')
	},
	security: {
		area: 'security',
		label: () => t('scopes.security', 'Credentials'),
		help: () =>
			t(
				'scopes.security_help',
				'Creating and revoking credentials. Never granted to an app password, so one cannot create another.'
			)
	}
};

/** Reading order for the picker and for any read-only display. */
const AREA_ORDER: ScopeAreaDto[] = [
	'files',
	'calendar',
	'contacts',
	'faces',
	'sharing',
	'account',
	'admin',
	'security'
];

/** Every definition, in reading order. */
export const SCOPE_AREAS: ScopeAreaDef[] = AREA_ORDER.map((area) => AREA_DEFS[area]);

/** One area's definition. */
export function scopeAreaDef(area: ScopeAreaDto): ScopeAreaDef {
	return AREA_DEFS[area];
}

/** `ro` / `rw` as a word. */
export function accessLabel(access: ScopeAccessDto): string {
	return access === 'rw'
		? t('scopes.access_rw', 'Read and write')
		: t('scopes.access_ro', 'Read only');
}

/** One granted area, parsed out of a stored scope string. */
export interface ParsedScope {
	area: ScopeAreaDto;
	access: ScopeAccessDto;
}

/**
 * Parse a stored scope string into areas.
 *
 * Mirrors the server's parser loosely and on purpose: this is for DISPLAY,
 * so an unrecognised token is skipped rather than failing the whole string.
 * The server fails closed instead — `from_credential` resolves a malformed
 * value to an empty set — and that asymmetry is deliberate. A credential
 * whose scopes we cannot fully render should still show the areas we do
 * understand, because showing nothing looks identical to holding nothing.
 *
 * Accepts the legacy protocol aliases the server still accepts, so a
 * credential minted before the area vocabulary does not render as blank.
 */
export function parseScopes(raw: string | null | undefined): ParsedScope[] {
	if (!raw) return [];

	const known = new Set<string>(AREA_ORDER);
	const legacy: Record<string, ScopeAreaDto> = {
		webdav: 'files',
		caldav: 'calendar',
		carddav: 'contacts'
	};

	const out = new Map<ScopeAreaDto, ScopeAccessDto>();
	for (const token of raw.split(/[\s,\t]+/).filter(Boolean)) {
		const parts = token.split(':');
		let area: string | undefined;
		let access: ScopeAccessDto = 'rw';

		if (parts.length === 3 && parts[0] === 'oxicloud') {
			area = parts[1];
			access = parts[2] === 'ro' ? 'ro' : 'rw';
		} else if (parts.length === 1 && legacy[parts[0]]) {
			// Legacy alias, always read-write — see the server's
			// `Scope::from_legacy_protocol`.
			area = legacy[parts[0]];
		} else {
			continue;
		}

		if (!known.has(area)) continue;
		const typed = area as ScopeAreaDto;

		// `rw` wins if an area appears twice, matching the server's mask
		// invariant that `rw` implies `ro`.
		if (out.get(typed) !== 'rw') out.set(typed, access);
	}

	return AREA_ORDER.filter((a) => out.has(a)).map((area) => ({
		area,
		access: out.get(area) as ScopeAccessDto
	}));
}

/** Build a scope string the server will accept. */
export function toScopeString(scopes: ParsedScope[]): string {
	return scopes.map(({ area, access }) => `oxicloud:${area}:${access}`).join(',');
}

/** Areas sharing one access level, for a compact summary. */
export interface ScopeGroup {
	access: ScopeAccessDto;
	/** `pencil-alt` / `eye` — the SAME icons the picker uses. */
	icon: string;
	/** Area names, in reading order. */
	areas: string[];
}

/**
 * Group a scope string by access level, for a table cell.
 *
 * Listing areas without their level — "Files, Calendars, Contacts,
 * Sharing" — reads as full access to all four, which is wrong whenever any
 * of them is read-only. Annotating each name individually is heavy and
 * repeats the level three or four times; grouping states it once per level.
 *
 * Read-write first, so the cell leads with what the credential can CHANGE.
 * At most two groups, and one in the common cases (everything writable, or
 * everything read-only).
 *
 * Icons rather than words keep it to one line, and they are the picker's
 * icons on purpose: the user has just seen them on the switch, so the
 * column is readable without a legend.
 *
 * Returns an empty array for an empty set rather than a group labelled
 * "none", so the caller decides how to say "this credential reaches
 * nothing" — a real state, and the symptom of the `all` bug.
 */
export function groupScopesByAccess(raw: string | null | undefined): ScopeGroup[] {
	const parsed = parseScopes(raw);
	const groups: ScopeGroup[] = [];

	for (const access of ['rw', 'ro'] as ScopeAccessDto[]) {
		const areas = parsed
			.filter((s) => s.access === access)
			.map(({ area }) => scopeAreaDef(area).label());
		if (areas.length > 0) {
			groups.push({ access, icon: access === 'rw' ? 'pencil-alt' : 'eye', areas });
		}
	}

	return groups;
}

/** Index the `/api/config` ceiling by area, for the picker. */
export function ceilingByArea(
	grantable: GrantableScopeDto[] | undefined
): Map<ScopeAreaDto, ScopeAccessDto> {
	const out = new Map<ScopeAreaDto, ScopeAccessDto>();
	for (const g of grantable ?? []) out.set(g.area, g.max_access);
	return out;
}
