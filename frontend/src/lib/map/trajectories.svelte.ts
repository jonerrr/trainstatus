/* eslint-disable svelte/prefer-svelte-reactivity -- pollers publish immutable map
   snapshots through native state; their private working maps are not reactive. */
import { onDestroy, untrack } from 'svelte';

import type { ShapesResponse, Source, Trajectories } from '#lib/client/index.js';
import { toError } from '#lib/data/resource.svelte.js';
import { getTransitData, type TrackedUpdate } from '#lib/data/store.svelte.js';
import { sourceConfig } from '#lib/sources.js';

import {
	decodeShape,
	decodeTrajectories,
	type RenderUnitTable,
	type TrajectoryShape
} from './trajectory';

const FIRST_RETRY_MS = 5_000;
const SHAPE_BATCH_SIZE = 80;
const MAX_CACHED_SHAPES = 2_000;

export interface TrajectoryQuery {
	sources: readonly Source[];
	at: number | undefined;
}
export interface TrajectorySnapshot {
	tables: ReadonlyMap<Source, RenderUnitTable>;
}

/** Independent source requests retain loaded data until their own query changes. */
export function watchTrajectories(
	query: TrajectoryQuery,
	onchange: (snapshot: TrajectorySnapshot) => void,
	fetcher: typeof fetch = (...args) => fetch(...args),
	track?: (update: TrackedUpdate) => () => void
) {
	const tables = new Map<Source, RenderUnitTable>();
	const pollers = new Map<Source, ReturnType<typeof watchSource>>();
	const shapeCaches = new Map<Source, Map<string, TrajectoryShape>>();
	let destroyed = false;
	const publish = () => onchange({ tables: new Map(tables) });

	function shapeCacheFor(source: Source) {
		let cache = shapeCaches.get(source);
		if (!cache) shapeCaches.set(source, (cache = new Map()));
		return cache;
	}

	function update(next: TrajectoryQuery) {
		if (destroyed) return;
		for (const [source, poller] of pollers) {
			if (!next.sources.includes(source) || poller.at !== next.at) {
				poller.destroy();
				pollers.delete(source);
				tables.delete(source);
			}
		}
		for (const source of next.sources) {
			if (pollers.has(source)) continue;
			pollers.set(
				source,
				watchSource(
					source,
					next.at,
					sourceConfig[source].refreshMs,
					shapeCacheFor(source),
					(table) => {
						tables.set(source, table);
						publish();
					},
					fetcher,
					track
				)
			);
		}
		publish();
	}
	update(query);
	return {
		update,
		destroy() {
			destroyed = true;
			for (const poller of pollers.values()) poller.destroy();
			pollers.clear();
		}
	};
}

function watchSource(
	source: Source,
	at: number | undefined,
	refreshMs: number,
	shapeCache: Map<string, TrajectoryShape>,
	onchange: (table: RenderUnitTable) => void,
	fetcher: typeof fetch,
	track?: (update: TrackedUpdate) => () => void
) {
	const controller = new AbortController();
	const url = `/api/v1/trajectories/${source}${at === undefined ? '' : `?at=${at}`}`;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let failures = 0;
	let etag: string | null = null;
	let inFlight: Promise<void> | undefined;
	// The shared status reads this on its next tick.
	const update = {
		active: true as boolean,
		at,
		error: null as Error | null,
		fatal: false,
		fetchedAt: null as number | null,
		sourceUpdatedAt: null as number | null,
		retry() {
			if (update.fatal) {
				update.error = null;
				update.fatal = false;
			}
			void load();
		}
	};

	async function ensureShapes(keys: readonly string[], timeoutMs: number) {
		const missing = keys.filter((key) => !shapeCache.has(key));
		for (let i = 0; i < missing.length; i += SHAPE_BATCH_SIZE) {
			const chunk = missing.slice(i, i + SHAPE_BATCH_SIZE);
			const params = new URLSearchParams({ keys: chunk.join(',') });
			const batchSignal = AbortSignal.any([controller.signal, AbortSignal.timeout(timeoutMs)]);
			const res = await fetcher(`/api/v1/shapes/${source}?${params}`, { signal: batchSignal });
			if (!res.ok) throw new Error(`Shape service returned ${res.status}`);
			const body = (await res.json()) as ShapesResponse;
			for (const [key, shape] of Object.entries(body.shapes)) {
				shapeCache.set(key, decodeShape(key, shape));
			}
			const unresolved = chunk.filter((key) => !shapeCache.has(key));
			if (unresolved.length) {
				throw new Error(`Shape service omitted ${unresolved.length} requested shapes`);
			}
		}
		if (shapeCache.size > MAX_CACHED_SHAPES) {
			const active = new Set(keys);
			for (const key of shapeCache.keys()) {
				if (shapeCache.size <= MAX_CACHED_SHAPES) break;
				if (!active.has(key)) shapeCache.delete(key);
			}
		}
	}

	async function request() {
		let decoding = false;
		const timeoutMs = at === undefined ? 15_000 : 60_000;
		try {
			const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(timeoutMs)]);
			const headers = at === undefined && etag ? { 'if-none-match': etag } : undefined;
			const response = await fetcher(url, {
				signal,
				cache: at === undefined || failures > 0 ? 'no-cache' : undefined,
				headers
			});
			if (response.status === 304) {
				if (controller.signal.aborted) return;
				failures = 0;
				update.error = null;
				update.fatal = false;
				update.fetchedAt = Date.now();
				if (at === undefined) schedule(refreshMs);
				return;
			}
			if (!response.ok) throw new Error(`Trajectory service returned ${response.status}`);
			const nextEtag = response.headers.get('etag');
			// Reading the body can still time out or drop, so only later failures are fatal.
			const body = (await response.json()) as Trajectories;
			decoding = true;
			if (controller.signal.aborted) return;
			const missingBefore = body.shapes.some((key) => !shapeCache.has(key));
			if (missingBefore) {
				decoding = false;
				await ensureShapes(body.shapes, timeoutMs);
				if (controller.signal.aborted) return;
				decoding = true;
			}
			const table = decodeTrajectories(body, shapeCache);
			etag = nextEtag;
			failures = 0;
			update.error = null;
			update.fatal = false;
			update.fetchedAt = Date.now();
			update.sourceUpdatedAt =
				at === undefined && body.updated_at != null ? body.updated_at * 1000 : null;
			if (at === undefined) schedule(refreshMs);
			onchange(table);
		} catch (error) {
			if (controller.signal.aborted) return;
			failures++;
			update.error = toError(error);
			update.fatal = decoding;
			// A failed historical read waits for the shared Retry control.
			if (at === undefined) schedule(Math.min(refreshMs, FIRST_RETRY_MS * 2 ** (failures - 1)));
		}
	}
	function load() {
		if (controller.signal.aborted) return Promise.resolve();
		clearTimeout(timer);
		inFlight ??= request().finally(() => (inFlight = undefined));
		return inFlight;
	}
	function schedule(delay: number) {
		clearTimeout(timer);
		timer = setTimeout(() => {
			if (typeof document !== 'undefined' && document.visibilityState === 'hidden')
				schedule(refreshMs);
			else void load();
		}, delay);
	}
	const unregister = track?.(update);
	void load();
	return {
		at,
		destroy() {
			controller.abort();
			clearTimeout(timer);
			update.active = false;
			unregister?.();
		}
	};
}

/** Component-owned binding; reads do not acquire requests. */
export function createTrajectories(query: () => TrajectoryQuery) {
	const transit = getTransitData();
	let snapshot = $state.raw<TrajectorySnapshot>({ tables: new Map() });
	let watcher: ReturnType<typeof watchTrajectories> | undefined;
	$effect(() => {
		const selected = query();
		const next = { ...selected, sources: [...selected.sources] };
		untrack(() => {
			if (watcher) watcher.update(next);
			else
				watcher = watchTrajectories(
					next,
					(value) => {
						snapshot = value;
					},
					undefined,
					(update) => transit.track(update)
				);
		});
	});
	onDestroy(() => watcher?.destroy());
	return {
		get current() {
			return snapshot;
		}
	};
}
