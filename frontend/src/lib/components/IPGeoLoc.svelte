<script lang="ts">
	import type { IpGeoLocDto } from '$lib/api/generated/openapi';
	import { countryName } from '$lib/utils/geoloc';
	import { i18n } from '$lib/i18n/index.svelte';

	interface Props {
		/** The address and its country, as the API sends them. */
		value: IpGeoLocDto | null | undefined;
		/**
		 * Tint as a mismatch. Used by the sessions table for an address that
		 * differs from the one the session was created from — the roam signal.
		 */
		roamed?: boolean;
		/** Tooltip, when the caller has something to explain (the roam hint). */
		title?: string;
		testId?: string;
	}

	const { value, roamed = false, title, testId }: Props = $props();

	// Re-derives on a locale change, because `i18n.locale` is read inside.
	const country = $derived(countryName(value?.country, i18n.locale));
	// The tooltip the component owns: the full name plus the code, since the
	// line shows only one of the two. A caller-supplied title wins — it has
	// more to say than we do.
	const ownTitle = $derived(
		country && value?.country ? `${country} (${value.country.toUpperCase()})` : undefined
	);
</script>

<!--
  One address, rendered the same way everywhere: profile sessions, admin
  sessions, and the app-password list. A component rather than three copies
  because the country is new and a fourth surface is already planned (the
  admin users list, once `last_login_ip` exists) — and because the fallback
  matters: with no database configured, or no entry for this address, this
  must render exactly what it rendered before the feature existed.

  The country shows as its LOCALISED NAME, not a flag. A flag renders
  differently on every platform, is absent on several, and encodes a
  political claim the data does not make — an address geolocates to a
  territory, which is not the same thing.
-->
{#if value}
	<small
		class="section-cell__sub section-mono ipgeoloc"
		class:session-ip-roamed={roamed}
		title={title ?? ownTitle}
		data-testid={testId}
	>
		{value.ip}{#if country}<span class="ipgeoloc__country">{country}</span>{/if}
	</small>
{/if}

<style>
	/* Not mono, and not the address's colour: the country is a derived hint
	   beside an observed fact, so it must not read as part of the address. */
	.ipgeoloc__country {
		font-family: var(--font-sans);
		color: var(--color-text-subtle);
		margin-inline-start: 0.4em;

		/* EXCLUDED FROM SELECTION, which is the point of this rule.
		   Double-clicking the address is how someone gets it into a whois
		   lookup or a firewall rule, and without this the selection swallows
		   the country too — "88.184.244.199France", reported from a live
		   instance. The two are adjacent inline nodes, so a margin separates
		   them visually and not textually.
		   `user-select: none` rather than inserting a space: a space would be
		   copied as part of the address, `{' '}` trips
		   `svelte/no-useless-mustaches`, and `&nbsp;` pastes an invisible
		   U+00A0 into whatever receives it. The country is a derived hint, so
		   leaving it out of a copy loses nothing — and a screen reader still
		   announces it. */
		user-select: none;
	}

	/* Warning-coloured rather than danger: a roaming phone trips this
	   constantly and legitimately, so it is a "look at this", not a
	   "something is wrong".

	   The rule lives HERE, not in the sessions table, because this component
	   renders the element. A scoped rule in the caller cannot reach a child
	   component's markup — svelte-check reports it as an unused selector, and
	   this table has been through that twice already. */
	.session-ip-roamed {
		color: var(--color-warning-text);
	}

	/* The address line wraps rather than widening the cell: the sessions
	   table is already the densest table in the app, and an IPv6 address plus
	   a long country name does not fit on one line at the narrow size. */
	.ipgeoloc {
		display: block;
		overflow-wrap: anywhere;
	}
</style>
