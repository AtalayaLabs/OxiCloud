/**
 * Turn a user agent into something a person recognises.
 *
 * Consumed by (and the reason this is shared rather than inline):
 *   - the credential list on `routes/profile`;
 *   - per-user session management (planned) — a different entity,
 *     `auth.sessions`, with the identical problem.
 *
 * **The problem it solves is specific.** Every credential a NextCloud
 * pairing mints carried the identical label `Nextcloud`, so a user with
 * five of them could not tell which was their old phone — and "which one
 * is this?" has to be answerable before disabling or deleting one is a
 * safe choice. The IP does not help: every device in a household reports
 * the same NAT address. The user agent does, because NextCloud clients
 * send distinctive ones.
 *
 * **The input is client-controlled and therefore untrusted.** Svelte
 * escapes interpolated text, so rendering it is safe, but nothing here may
 * assume the string is well-formed, bounded or honest — the server already
 * truncates it to 256 characters, and a client can claim anything. A
 * recognised name is a convenience, never evidence.
 */

/** What we could work out about a device. */
export interface DeviceIdentity {
	/** A short recognisable name, or `null` when the agent means nothing to us. */
	name: string | null;
	/** The raw agent, for a tooltip or detail row. Never `null` if we had input. */
	raw: string | null;
}

/**
 * Patterns matched in order, first hit wins.
 *
 * Ordered most specific first: the NextCloud desktop client's agent
 * contains both `mirall` and a platform token, so platform detection has
 * to run inside the mirall branch rather than as a competing rule.
 *
 * This table WILL rot — client names change and new ones appear — which is
 * why an unrecognised agent falls back to `null` rather than to a guess,
 * and why the caller must render the raw string in that case.
 */
const CLIENTS: { test: RegExp; name: (ua: string) => string }[] = [
	{
		// Nextcloud desktop, e.g.
		// `Mozilla/5.0 (Macintosh) mirall/3.13.0 (Nextcloud, macos-23.5.0 …)`
		test: /mirall\//i,
		name: (ua) => {
			const platform = detectPlatform(ua);
			return platform ? `Nextcloud desktop (${platform})` : 'Nextcloud desktop';
		}
	},
	{ test: /Nextcloud-android/i, name: () => 'Nextcloud for Android' },
	{ test: /Nextcloud-iOS/i, name: () => 'Nextcloud for iOS' },
	{ test: /DAVx5|DAVdroid/i, name: () => 'DAVx⁵' },
	{ test: /Thunderbird/i, name: () => 'Thunderbird' },
	{ test: /rclone/i, name: () => 'rclone' },
	{ test: /curl\//i, name: () => 'curl' },
	{ test: /cadaver|litmus/i, name: () => 'WebDAV client' }
];

function detectPlatform(ua: string): string | null {
	if (/macos|macintosh|darwin/i.test(ua)) return 'macOS';
	if (/windows/i.test(ua)) return 'Windows';
	// Android before Linux: an Android agent usually contains both, and the
	// more specific answer is the useful one.
	if (/android/i.test(ua)) return 'Android';
	if (/iphone|ipad|ios/i.test(ua)) return 'iOS';
	if (/linux/i.test(ua)) return 'Linux';
	return null;
}

/**
 * Identify a device from its user agent.
 *
 * Returns `name: null` for anything unrecognised, which is the common case
 * for a script or a new client — the caller shows `raw` instead. Never
 * throws and never returns a partially-guessed name.
 */
export function identifyDevice(ua: string | null | undefined): DeviceIdentity {
	const raw = ua?.trim() || null;
	if (!raw) return { name: null, raw: null };

	for (const client of CLIENTS) {
		if (client.test.test(raw)) return { name: client.name(raw), raw };
	}
	return { name: null, raw };
}

/**
 * The device half of a "last seen" cell: a recognisable name, or the raw
 * agent when we do not recognise it, or `null` when there is nothing.
 *
 * The caller composes the rest of the line (when, and from where), because
 * relative-time formatting is theirs. Keeping only this half here is what
 * lets the credential list and the planned session list render the same
 * device label over two different entities.
 *
 * Remember what this value is: a SAMPLE. The server records it only when
 * the auth cache misses, so at most once per cache TTL per credential —
 * two devices inside one window leave one unrecorded. It answers "what was
 * this last seen as", never "what has used this".
 */
export function deviceLabel(ua: string | null | undefined): string | null {
	const { name, raw } = identifyDevice(ua);
	return name ?? raw;
}
