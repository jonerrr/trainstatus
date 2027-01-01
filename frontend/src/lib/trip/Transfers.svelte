<script lang="ts">
	import { page } from '$app/state';

	import type { DecodedStop, DecodedTrip } from '#lib/data/decode.js';
	import { compareTransfers, type DepartureOption, type IncomingTrip } from '#lib/data/nearby.js';
	import { createTransfers } from '#lib/data/transfers.svelte.js';
	import Option from '#lib/transfers/Option.svelte';
	import { getCurrentTime } from '#lib/url-params.svelte.js';

	import { arrivalExits, arrivalTransferExits } from './platform-exits.js';
	import PlatformExits from './PlatformExits.svelte';
	import TransferThread from './TransferThread.svelte';

	let {
		stop,
		incoming,
		timeFormat,
		trip,
		platformEdges = [],
		open = $bindable(true)
	}: {
		stop: DecodedStop;
		incoming: IncomingTrip;
		timeFormat: 'time' | 'countdown';
		trip?: DecodedTrip;
		platformEdges?: readonly string[];
		open?: boolean;
	} = $props();
	const currentTime = getCurrentTime();
	let selectedKey = $state<string | null>(null);
	const transfersResource = createTransfers(() => ({
		stop,
		incoming,
		sources: page.data.selectedSources,
		at: currentTime.value,
		now: currentTime.ms,
		open
	}));
	const transfers = $derived(transfersResource.current);
	const options = $derived(transfers.options);
	const ordered = $derived(transfers.state === 'ready' ? transfers.value : []);
	const later = $derived(ordered.flatMap((o) => (o.next ? [o.next] : [])).sort(compareTransfers));
	const selection = $derived.by(() => {
		if (!trip) return undefined;
		const departure = ordered
			.flatMap((o) => (o.next ? [o, o.next] : [o]))
			.find((o) => key(o) === selectedKey);
		const exits = departure && arrivalTransferExits(stop, trip, platformEdges, departure);
		return departure && exits ? { departure, exits } : undefined;
	});
	const selected = $derived(selection?.departure);
	const guidance = $derived(
		trip ? (selection?.exits ?? arrivalExits(stop, trip, platformEdges)) : null
	);
	function key(departure: DepartureOption) {
		return JSON.stringify([departure.key, departure.call.tripId, departure.call.sequence]);
	}
</script>

{#if trip && (trip.consist || trip.consist_cars?.length)}
	<PlatformExits {guidance} {trip} transfer={selected} />
{/if}
{#if transfers.state !== 'failed' && (options.length || transfers.state === 'loading')}
	<section class="transfers" aria-label="Transfers after arrival">
		<TransferThread label="Transfers" bind:open>
			{#each ordered as departure (key(departure))}{@render row(departure)}
			{:else}{#if transfers.state === 'loading'}<p class="status" role="status">
						Loading predictions…
					</p>{:else if transfers.state === 'ready'}<p class="status" role="status">
						No transfer predictions to show
					</p>{/if}{/each}
			{#if later.length}
				<div role="group" aria-label="Later departures">
					<h3 class="later-heading">Later departures</h3>
					{#each later as departure (key(departure))}{@render row(departure)}{/each}
				</div>
			{/if}
		</TransferThread>
	</section>
{/if}

{#snippet row(departure: DepartureOption)}
	{const transferExits = $derived(
		trip ? arrivalTransferExits(stop, trip, platformEdges, departure) : null
	)}
	{const canPreview = $derived(!!transferExits)}
	{const exitCars = $derived(
		transferExits ? [...new Set(transferExits.exits.map((exit) => exit.car))] : []
	)}
	{const active = $derived(selected !== undefined && key(departure) === key(selected))}
	<div class={['transfer-row relative pl-11', { 'active bg-accent-bg': active }]}>
		{#if canPreview}<button
				type="button"
				class={[
					'preview absolute inset-y-0 left-0 z-2 grid w-11 cursor-pointer place-items-center',
					{ active }
				]}
				aria-label={`Preview ${departure.route.short_name} to ${departure.destination}`}
				aria-pressed={active}
				title="Preview platform guidance"
				onclick={() => (selectedKey = active ? null : key(departure))}
			>
				<span
					class="car-box relative z-1 inline-flex h-4.25 max-w-9.5 min-w-5 items-center justify-center rounded-none border-[1.5px] border-muted bg-surface-1 px-0.75 text-[10px] leading-none font-bold tracking-[-0.03em] whitespace-nowrap text-secondary tabular-nums"
				>
					{exitCars.slice(0, 3).join('·')}
				</span>
			</button>{/if}
		<Option
			{departure}
			{timeFormat}
			arrival={incoming.arrival}
			showStop={!departure.boarding.sameStop}
			showSource={options.some(
				(o) =>
					o.route.short_name === departure.route.short_name &&
					o.route.source !== departure.route.source
			)}
		/>
	</div>
{/snippet}

<style>
	.transfers {
		flex: 0 1 auto;
		min-height: 45px;
		max-height: min(220px, 28dvh);
		overflow: auto;
		overscroll-behavior-y: contain;
		scrollbar-width: thin;
		border-top: 1px solid var(--border-strong);
		padding: 4px 8px 4px 0;
	}
	.later-heading {
		display: flex;
		align-items: center;
		gap: 8px;
		margin: 6px 8px 2px 44px;
		padding-block: 4px;
		font-size: 12px;
		font-weight: 400;
		color: var(--text-muted);
	}
	.later-heading::after {
		content: '';
		flex: 1;
		border-top: 1px solid var(--border-subtle);
	}
	.preview::before {
		content: '';
		position: absolute;
		left: 21px;
		inset-block: 0;
		width: 2px;
		background: transparent;
	}
	.preview.active::before {
		left: 20px;
		width: 4px;
		background: var(--accent);
	}
	.preview:hover::before {
		background: var(--accent-hover);
	}
	.preview:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: -2px;
	}
	.preview:hover .car-box {
		border-color: var(--accent-hover);
		color: #ffffff;
	}
	.preview.active .car-box {
		border-color: var(--accent);
		background: var(--accent);
		color: var(--accent-fg);
	}
	.status {
		padding: 6px 8px 6px 44px;
		font-size: 11px;
		color: var(--text-muted);
	}
</style>
