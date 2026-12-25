/**
 * Server-configuration store — hydrated once at SPA boot from
 * `GET /api/config`.
 *
 * Exposes feature-flag and server-status snapshots that the rest of
 * the app reads reactively to enable/disable optional UI. The most
 * consequential consumer today is the message bus: `useTopic`,
 * `useFolderTopic`, and `useReconnect` all return early when
 * `serverConfig.features.message_bus === false`, so a deployment
 * with the bus disabled produces zero WS traffic from the client.
 *
 * Boot order (see `hooks.client.ts`): this store's `load()` runs
 * alongside `initI18n()` before any route mounts, guaranteeing every
 * composable reads a real value (never the pre-load defaults).
 *
 * Failure to load `/api/config` (network error, 5xx) leaves the
 * defaults in place — every feature `true`, `readonly: false`. That's
 * the pre-flag behavior; downstream WS setup then hits its own
 * failure paths (503 for the endpoint if truly disabled, circuit
 * breaker after 20 retries) instead of crashing boot. A warn line is
 * logged either way so operators can spot the failure.
 */

import log from 'loglevel';

import { getConfig } from '$lib/api/generated/openapi/sdk.gen';
import type { ServerAuth, ServerConfig, ServerFeatures } from '$lib/api/types';

/** Sensible defaults for every field. Used before `load()` resolves
 *  and as the fallback if the fetch fails — every feature enabled,
 *  server status nominal. Matches the pre-`OXICLOUD_MESSAGEBUS_ENABLE`
 *  behavior so an SPA that can't reach the endpoint still tries the
 *  same code paths it always did. */
const DEFAULT_FEATURES: ServerFeatures = {
	message_bus: true,
	trash: true,
	search: true,
	sharing: true,
	music: true,
	photos: true,
	places: true,
	faces: false,
	video_thumbnails: true,
	external_mounts: false,
	webdav: true,
	caldav: true,
	carddav: true,
	contacts: true,
	// Calendar browse UI + `/api/calendars`; gated separately from
	// `caldav` (the sync protocol) for the same reason `contacts` is
	// separate from `carddav`.
	calendars: true,
	nextcloud: false,
	markdown_collab: false,
	// Shared-worker bus — on by default (opt-out). The flag gates FE
	// behaviour only; a client that can't reach the server to read it
	// should default to the same mode the server would advertise.
	// Browsers that can't actually run shared mode still fall back to
	// per-tab via `trySharedWorker` detection — the flag never bypasses
	// capability checks.
	shared_worker_bus: true,
	// `/changes` and `/api/files/recent-changes`. Defaults true to match
	// the server default, so the nav entry shows without waiting for the
	// boot snapshot. Note the flag gates the READ surface only — content
	// touches are recorded whether or not it is on
	// (`docs/plan/recently-modified.md` §5).
	recent_changes: true,
	wopi_view_first: false
};

/** Pre-load default for the auth tunables. `8` matches the server's
 *  historical hardcoded floor and the current `AuthConfig` default —
 *  so a client that never loads the config still enforces the same
 *  rule the server did before the feature landed. `opaque_mode`
 *  defaults to `'off'` — matching the server's default when the
 *  variable is unset — so pre-load code paths behave as though
 *  OPAQUE isn't configured. */
const DEFAULT_AUTH: ServerAuth = {
	min_password_length: 8,
	opaque_mode: 'off',
	// Cross-cutting policy — defaults to false (verification not
	// required). Matches the server's `AuthApplicationService::require_verified_email()`
	// fallback when `OXICLOUD_REQUIRE_VERIFIED_EMAIL` is unset. The
	// login page uses this hint to render the EmailNotVerified
	// branch guidance after a failed login.
	require_verified_email: false,
	// Registration default-on mirrors the server's `AdminSettingsService`
	// fallback — a client that can't reach `/api/config` falls back
	// to the same behaviour the deployment had before this field
	// shipped (the login page shows the "Create one" button).
	// Server-side enforcement still runs on `POST /api/auth/register`,
	// so a stale-default client clicking through on a disabled
	// instance sees a 403 toast, never a smuggled-in account.
	registration: { enabled: true },
	// Password + magic-link default-on, OIDC default-off. Matches
	// the shape the login page needs for the pre-/api/config window
	// (both self-service forms visible, SSO button hidden). Server
	// enforcement composes `OXICLOUD_AUTH_METHODS` + SMTP wiring +
	// the OIDC-master cross-rule; defaults here are the "no config
	// loaded yet" fallback and should match the pre-consolidation
	// fallback of `oidc.password_login_enabled` + friends.
	password: { enabled: true },
	magic_link: { enabled: true },
	oidc: {
		enabled: false,
		auto_redirect: false,
		// Empty list = no SSO providers configured. The login page
		// renders one SSO button per entry — a future multi-provider
		// deployment would ship >1 element here with no FE change.
		providers: []
	},
	// Empty rather than a guess at the ceiling. The fallback must not
	// claim a credential may hold areas the server has not confirmed:
	// a picker reading this before `/api/config` lands offers nothing,
	// which is correct and visibly incomplete, whereas a hardcoded copy
	// of the ceiling would look right and go stale the moment the
	// server's changed. The real list is derived from
	// `CredentialKind::ceiling()` server-side.
	credential_scopes: { app_password: [] }
};

const cfgLog = log.getLogger('oxi:config');

class ServerConfigStore {
	/** Server version — populated after `load()`. `null` before. */
	version = $state<string | null>(null);
	/** `true` once first-run setup has completed (admin exists OR
	 *  the admin-settings DB flag is set). The login page gates the
	 *  admin-setup wizard on this — `false` → render setup, `true`
	 *  → render login. Default `true` is the fail-safe: a
	 *  misconfigured instance that can't reach `/api/config` shows
	 *  the login form (not the setup wizard, which would mislead).
	 *  Replaces the retired `GET /api/auth/status.initialized`. */
	initialized = $state(true);
	/** Feature flags. Defaults are all-enabled so pre-load code paths
	 *  don't accidentally hide UI while the fetch is in flight. */
	features = $state<ServerFeatures>({ ...DEFAULT_FEATURES });
	/** Auth-related tunables the setup / register / change-password
	 *  forms read to gate submit locally. Default matches the server's
	 *  historical floor (8) so pre-load form validation isn't accidentally
	 *  more permissive than the server. */
	auth = $state<ServerAuth>({ ...DEFAULT_AUTH });
	/** `true` once `load()` has resolved (success OR failure). Guards
	 *  callers that want to skip work until the boot snapshot is in. */
	loaded = $state(false);

	async load(): Promise<void> {
		try {
			// `{ throwOnError: true }` narrows the generated return type
			// from `ServerConfigDto | undefined` to `ServerConfigDto` and
			// turns a non-2xx into a thrown exception — matching the
			// semantics of the previous `apiJson<ServerConfig>` wrapper
			// exactly. See `docs/plan/move-to-openapi.md` for the pattern.
			const cfg: ServerConfig = await getConfig({ throwOnError: true });
			this.version = cfg.version;
			this.initialized = cfg.initialized;
			// A server older than a given flag omits the key entirely; replacing
			// the object would turn its default into `undefined` and silently
			// hide a feature that works. Absence means "not disabled".
			this.features = { ...DEFAULT_FEATURES, ...cfg.features };
			this.auth = cfg.auth ?? { ...DEFAULT_AUTH };
			// No server_status on /api/config (feat/registration):
			// the authenticated hydration path (`hydrateFromAuthenticatedBoot`
			// in the root layout) + the per-response `X-Server-Status`
			// header on authenticated routes handle every runtime axis
			// (readonly, migration, rotation, holder, banners). Pre-auth
			// visitors see only capability discovery (features/auth/
			// version/initialized) here — no runtime state leaks.
			cfgLog.debug('server config loaded', {
				version: cfg.version,
				message_bus: cfg.features.message_bus,
				min_password_length: this.auth.min_password_length
			});
		} catch (err) {
			// Fall through to defaults — SPA still boots. Any feature
			// actually disabled server-side will surface as a 404 at
			// call time (which is fine — that's how the guards are
			// designed to be observable).
			cfgLog.warn('server config fetch failed — using defaults', { error: err });
		} finally {
			this.loaded = true;
		}
	}
}

export const serverConfig = new ServerConfigStore();
