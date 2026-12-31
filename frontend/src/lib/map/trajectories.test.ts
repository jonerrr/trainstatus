import type { TrackedUpdate } from '#lib/data/store.svelte.js';

import { afterEach, expect, test, vi } from 'vitest';

import { watchTrajectories } from './trajectories.svelte.js';
import { trajectoryFetcher, trajectoryResponseFixture } from './trajectory-fixture';

afterEach(() => {
	vi.restoreAllMocks();
	vi.useRealTimers();
});

test('a stalled trajectory request times out and refresh recovers', async () => {
	vi.useFakeTimers();
	const deadline = new AbortController();
	vi.spyOn(AbortSignal, 'timeout').mockReturnValueOnce(deadline.signal);
	let requests = 0;
	let latest: import('./trajectories.svelte.js').TrajectorySnapshot | undefined;
	let tracked: TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: undefined },
		(snapshot) => (latest = snapshot),
		trajectoryFetcher(async (_url, init) => {
			if (++requests > 1) return trajectoryResponseFixture(200, { source: 'mta_bus' });
			const signal = init!.signal!;
			return new Promise<Response>((_resolve, reject) => {
				signal.addEventListener('abort', () => reject(signal.reason));
			});
		}),
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	try {
		deadline.abort(new DOMException('Request timed out', 'TimeoutError'));
		await vi.advanceTimersByTimeAsync(0);
		expect(tracked?.error?.name).toBe('TimeoutError');
		tracked!.retry();
		await vi.advanceTimersByTimeAsync(0);
		expect(requests).toBe(2);
		expect(latest?.tables.get('mta_bus')?.units.length).toBe(1);
		expect(tracked?.error).toBeNull();
	} finally {
		stop.destroy();
	}
});

test('a timeout while reading the trajectory body is not fatal', async () => {
	vi.useFakeTimers();
	let tracked: TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: undefined },
		() => {},
		async () =>
			new Response(
				new ReadableStream({
					start(controller) {
						controller.error(new DOMException('Request timed out', 'TimeoutError'));
					}
				})
			),
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	try {
		await vi.advanceTimersByTimeAsync(0);
		expect(tracked?.error?.name).toBe('TimeoutError');
		expect(tracked?.fatal).toBe(false);
	} finally {
		stop.destroy();
	}
});

test('a failed historical update waits for manual Retry', async () => {
	vi.useFakeTimers();
	const urls: string[] = [];
	let latest: import('./trajectories.svelte.js').TrajectorySnapshot | undefined;
	let tracked: TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: 123 },
		(snapshot) => {
			latest = snapshot;
		},
		trajectoryFetcher(async (url) => {
			urls.push(url);
			if (urls.length === 1) return new Response('', { status: 503 });
			return trajectoryResponseFixture(200, { source: 'mta_bus', at: 123 });
		}),
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	await vi.advanceTimersByTimeAsync(0);
	expect(latest?.tables.size).toBe(0);
	expect(tracked?.error).toBeInstanceOf(Error);
	await vi.advanceTimersByTimeAsync(10_000);
	expect(urls).toEqual(['/api/v1/trajectories/mta_bus?at=123']);
	tracked!.retry();
	await vi.advanceTimersByTimeAsync(0);
	expect(urls).toHaveLength(2);
	expect(latest?.tables.get('mta_bus')?.units.length).toBe(1);
	expect(tracked?.error).toBeNull();
	stop.destroy();
});

test('Retry clears fatal decode errors synchronously and subsequent failures restore them', async () => {
	vi.useFakeTimers();
	let malformed = true;
	let tracked: TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: 0 },
		() => {},
		trajectoryFetcher(async () =>
			malformed
				? Response.json({ invalid: true })
				: trajectoryResponseFixture(200, { source: 'mta_bus', at: 0 })
		),
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	try {
		await vi.advanceTimersByTimeAsync(0);
		expect(tracked?.error).toBeInstanceOf(Error);
		expect(tracked?.fatal).toBe(true);
		tracked!.retry();
		expect(tracked?.error).toBeNull();
		expect(tracked?.fatal).toBe(false);
		await vi.advanceTimersByTimeAsync(0);
		expect(tracked?.error).toBeInstanceOf(Error);
		expect(tracked?.fatal).toBe(true);
		malformed = false;
		tracked!.retry();
		expect(tracked?.error).toBeNull();
		expect(tracked?.fatal).toBe(false);
		await vi.advanceTimersByTimeAsync(0);
		expect(tracked?.error).toBeNull();
		expect(tracked?.fatal).toBe(false);
	} finally {
		stop.destroy();
	}
});

test('successful historical trajectories ignore live commit age and do not poll again', async () => {
	vi.useFakeTimers();
	let requests = 0;
	let tracked: import('#lib/data/store.svelte.js').TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: 0 },
		() => {},
		trajectoryFetcher(async () => {
			requests++;
			return trajectoryResponseFixture(200, { source: 'mta_bus', at: 0, updatedAt: 1 });
		}),
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	try {
		await vi.advanceTimersByTimeAsync(0);
		await vi.advanceTimersByTimeAsync(91_000);
		expect(tracked?.sourceUpdatedAt).toBeNull();
		expect(tracked?.error).toBeNull();
		expect(requests).toBe(1);
	} finally {
		stop.destroy();
	}
});

test('disposing a query aborts its requests and rejects late completions', async () => {
	let signal: AbortSignal | null | undefined;
	let finish!: (response: Response) => void;
	const updates: unknown[] = [];
	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: undefined },
		(update) => updates.push(update),
		async (_url, init) => {
			signal = init?.signal;
			return new Promise<Response>((resolve) => {
				finish = resolve;
			});
		}
	);
	stop.destroy();
	expect(signal?.aborted).toBe(true);
	const before = updates.length;
	finish(new Response('late error', { status: 503 }));
	await new Promise((resolve) => setTimeout(resolve, 0));
	expect(updates).toHaveLength(before);
});

test('live polling reports a source failure and stops after disposal', async () => {
	vi.useFakeTimers();
	let requests = 0;
	let tracked: TrackedUpdate | undefined;
	const stop = watchTrajectories(
		{ sources: ['njt_bus'], at: undefined },
		() => {},
		async () => {
			requests++;
			return new Response('', { status: 503 });
		},
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	await vi.advanceTimersByTimeAsync(15_000);
	expect(requests).toBe(3);
	expect(tracked?.error?.message).toContain('503');
	stop.destroy();
	await vi.advanceTimersByTimeAsync(30_000);
	expect(requests).toBe(3);
});

test('a successful empty snapshot clears vehicles but a failed refresh preserves them', async () => {
	vi.useFakeTimers();
	let requests = 0;
	const counts: number[] = [];
	const stop = watchTrajectories(
		{ sources: ['mta_subway'], at: undefined },
		(snapshot) => {
			counts.push(snapshot.tables.get('mta_subway')?.units.length ?? -1);
		},
		trajectoryFetcher(async () => {
			requests++;
			if (requests === 2) return new Response('', { status: 503 });
			return trajectoryResponseFixture(200, {
				source: 'mta_subway',
				tripIds: requests === 1 ? ['trip-1'] : []
			});
		})
	);
	await vi.advanceTimersByTimeAsync(0);
	await vi.waitFor(() => expect(counts.at(-1)).toBe(1));
	await vi.advanceTimersByTimeAsync(30_000);
	expect(counts.at(-1)).toBe(1);
	await vi.advanceTimersByTimeAsync(5_000);
	expect(counts.at(-1)).toBe(0);
	stop.destroy();
});

test('304 Not Modified reuses existing snapshot and clears prior error without re-fetching shapes', async () => {
	vi.useFakeTimers();
	let poll = 0;
	const shapeRequests: string[] = [];
	const sentIfNoneMatch: (string | null)[] = [];
	const snapshotTables: unknown[] = [];
	let tracked: TrackedUpdate | undefined;
	const base = trajectoryFetcher(async (url, init) => {
		poll++;
		const headers = new Headers(init?.headers);
		sentIfNoneMatch.push(headers.get('if-none-match'));
		if (poll === 1) {
			return trajectoryResponseFixture(200, { source: 'mta_bus', updatedAt: 100 });
		}
		if (poll === 2) {
			return new Response('', { status: 503 });
		}
		return new Response(null, { status: 304 });
	});
	const spyFetcher: typeof fetch = async (input, init) => {
		const url = String(input);
		if (url.includes('/api/v1/shapes/')) shapeRequests.push(url);
		return base(input, init);
	};

	const stop = watchTrajectories(
		{ sources: ['mta_bus'], at: undefined },
		(snapshot) => {
			snapshotTables.push(snapshot.tables.get('mta_bus'));
		},
		spyFetcher,
		(update) => {
			tracked = update;
			return () => {};
		}
	);
	try {
		await vi.advanceTimersByTimeAsync(0);
		expect(shapeRequests).toHaveLength(1);
		expect(tracked?.error).toBeNull();
		const firstTable = snapshotTables.at(-1);
		const updateCountAfterFirst = snapshotTables.length;

		await vi.advanceTimersByTimeAsync(30_000);
		expect(tracked?.error).toBeInstanceOf(Error);

		await vi.advanceTimersByTimeAsync(5_000);
		expect(sentIfNoneMatch[2]).toBe('"etag-100"');
		expect(tracked?.error).toBeNull();
		expect(shapeRequests).toHaveLength(1);
		expect(snapshotTables.length).toBe(updateCountAfterFirst);
		expect(snapshotTables.at(-1)).toBe(firstTable);
	} finally {
		stop.destroy();
	}
});

test('shape cache avoids re-fetching known shapes across subsequent polls', async () => {
	vi.useFakeTimers();
	let poll = 0;
	const shapeRequests: string[] = [];
	const base = trajectoryFetcher(async () => {
		poll++;
		return trajectoryResponseFixture(200 + poll, {
			source: 'mta_bus',
			updatedAt: 100 + poll
		});
	});
	const spyFetcher: typeof fetch = async (input, init) => {
		const url = String(input);
		if (url.includes('/api/v1/shapes/')) shapeRequests.push(url);
		return base(input, init);
	};
	const stop = watchTrajectories({ sources: ['mta_bus'], at: undefined }, () => {}, spyFetcher);
	try {
		await vi.advanceTimersByTimeAsync(0);
		expect(shapeRequests).toHaveLength(1);
		await vi.advanceTimersByTimeAsync(30_000);
		expect(poll).toBe(2);
		expect(shapeRequests).toHaveLength(1);
	} finally {
		stop.destroy();
	}
});

for (const at of [undefined, 123]) {
	test(`an incomplete ${at === undefined ? 'live' : 'historical'} shape response retains the table until retry`, async () => {
		vi.useFakeTimers();
		let next = false;
		let shapeAvailable = true;
		let tracked: TrackedUpdate | undefined;
		let latest: import('./trajectories.svelte.js').TrajectorySnapshot | undefined;
		const sentEtags: (string | null)[] = [];
		const base = trajectoryFetcher((_url, init) => {
			sentEtags.push(new Headers(init?.headers).get('if-none-match'));
			return trajectoryResponseFixture(200, {
				source: 'mta_bus',
				shapeKey: next ? 'new-shape' : 'old-shape',
				tripIds: next ? ['new-trip'] : ['old-trip'],
				updatedAt: next ? 200 : 100
			});
		});
		const watcher = watchTrajectories(
			{ sources: ['mta_bus'], at },
			(snapshot) => (latest = snapshot),
			(input, init) =>
				!shapeAvailable && String(input).includes('/shapes/')
					? Promise.resolve(Response.json({ source: 'mta_bus', shapes: {} }))
					: base(input, init),
			(update) => {
				tracked = update;
				return () => {};
			}
		);
		try {
			await vi.advanceTimersByTimeAsync(0);
			const first = latest?.tables.get('mta_bus');
			const fetchedAt = tracked?.fetchedAt;
			expect(first?.units[0].tripId).toBe('old-trip');
			next = true;
			shapeAvailable = false;
			if (at === undefined) {
				await vi.advanceTimersByTimeAsync(30_000);
			} else {
				tracked!.retry();
				await vi.advanceTimersByTimeAsync(0);
			}
			expect(tracked?.error).toBeInstanceOf(Error);
			expect(tracked?.fatal).toBe(false);
			expect(tracked?.fetchedAt).toBe(fetchedAt);
			expect(latest?.tables.get('mta_bus')).toBe(first);

			shapeAvailable = true;
			if (at === undefined) {
				await vi.advanceTimersByTimeAsync(5_000);
				expect(sentEtags).toEqual([null, '"etag-100"', '"etag-100"']);
			} else {
				await vi.advanceTimersByTimeAsync(30_000);
				expect(sentEtags).toHaveLength(2);
				tracked!.retry();
				await vi.advanceTimersByTimeAsync(0);
			}
			expect(tracked?.error).toBeNull();
			expect(latest?.tables.get('mta_bus')?.units[0].tripId).toBe('new-trip');
		} finally {
			watcher.destroy();
		}
	});
}

test('source changes retain unchanged tables and requests, while time changes discard old data', async () => {
	type FixtureResult = Response | ReturnType<typeof trajectoryResponseFixture>;
	const requests: {
		url: string;
		signal: AbortSignal;
		finish: (response: FixtureResult) => void;
	}[] = [];
	let latest: import('./trajectories.svelte.js').TrajectorySnapshot | undefined;
	const watcher = watchTrajectories(
		{ sources: ['mta_subway', 'mta_bus'], at: 150 },
		(snapshot) => {
			latest = snapshot;
		},
		trajectoryFetcher(async (url, init) => {
			return new Promise<FixtureResult>((finish) => {
				requests.push({ url, signal: init!.signal!, finish });
			});
		})
	);
	try {
		requests[0].finish(trajectoryResponseFixture(200, { source: 'mta_subway' }));
		await vi.waitFor(() => expect(latest?.tables.get('mta_subway')?.units.length).toBe(1));
		const subway = latest!.tables.get('mta_subway');
		watcher.update({ sources: ['mta_subway'], at: 150 });
		expect(requests[0].signal.aborted).toBe(false);
		expect(requests[1].signal.aborted).toBe(true);
		expect(latest!.tables.get('mta_subway')).toBe(subway);
		expect(requests).toHaveLength(2);
		// A completion from the removed bus query cannot restore its table.
		requests[1].finish(
			trajectoryResponseFixture(200, { source: 'mta_bus', tripIds: ['late-bus'] })
		);
		await Promise.resolve();
		await Promise.resolve();
		expect(latest!.tables.has('mta_bus')).toBe(false);
		watcher.update({ sources: ['mta_subway', 'njt_bus'], at: 150 });
		expect(latest!.tables.get('mta_subway')).toBe(subway);
		expect(requests).toHaveLength(3);
		watcher.update({ sources: ['mta_subway'], at: 175 });
		expect(requests[0].signal.aborted).toBe(true);
		expect(requests[2].signal.aborted).toBe(true);
		expect(latest!.tables.size).toBe(0);
		expect(requests[3].url).toBe('/api/v1/trajectories/mta_subway?at=175');
		requests[3].finish(
			trajectoryResponseFixture(200, {
				source: 'mta_subway',
				tripIds: ['historical']
			})
		);
		await vi.waitFor(() =>
			expect(latest!.tables.get('mta_subway')?.units[0].tripId).toBe('historical')
		);
	} finally {
		watcher.destroy();
	}
});

test('shape requests batch at 80 keys per request with independent signals', async () => {
	const shapeUrls: string[] = [];
	const shapeSignals: AbortSignal[] = [];
	const keys = Array.from({ length: 170 }, (_, i) => `k${i}`);
	let latest: import('./trajectories.svelte.js').TrajectorySnapshot | undefined;
	const watcher = watchTrajectories(
		{ sources: ['mta_bus'], at: 150 },
		(snapshot) => {
			latest = snapshot;
		},
		(input, init) => {
			const url = new URL(String(input), 'http://localhost');
			if (url.pathname.startsWith('/api/v1/trajectories/')) {
				const fixture = trajectoryResponseFixture(200, {
					source: 'mta_bus',
					shapeKey: keys[0]
				});
				return Promise.resolve(
					Response.json({
						...fixture.trajectories,
						shapes: keys
					})
				);
			}
			shapeUrls.push(url.searchParams.get('keys') ?? '');
			shapeSignals.push(init!.signal!);
			const requested = (url.searchParams.get('keys') ?? '').split(',').filter(Boolean);
			return Promise.resolve(
				Response.json({
					source: 'mta_bus',
					shapes: Object.fromEntries(
						requested.map((key) => [
							key,
							{ coords_e7: [-740000000, 407000000, 1000, 1000], distances_mm: [0, 10000] }
						])
					)
				})
			);
		}
	);
	try {
		await vi.waitFor(() => expect(latest?.tables.get('mta_bus')?.units.length).toBe(1));
		expect(shapeUrls.map((value) => value.split(',').length)).toEqual([80, 80, 10]);
		expect(shapeSignals[0]).not.toBe(shapeSignals[1]);
		expect(shapeSignals[1]).not.toBe(shapeSignals[2]);
	} finally {
		watcher.destroy();
	}
});
