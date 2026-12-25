import type { RouteService } from '#lib/client/index.js';

import { expect, test } from 'vitest';

import { callsAtStop, decodeRoute, decodeService, upcomingCalls } from './decode.js';

const route: RouteService = {
	trips: [
		{
			id: 't1',
			partition_date: '2026-10-05',
			vehicle_id: 'v1',
			direction: 0,
			data: { source: 'mta_bus' },
			status: null
		},
		{
			id: 't2',
			partition_date: '2026-10-05',
			vehicle_id: 'v2',
			direction: 1,
			data: { source: 'mta_bus' },
			status: null
		}
	],
	stops: ['loop', 'mid'],
	calls: {
		call_offsets: [0, 3, 4],
		base_time: 50,
		stop: [0, 1, 0, 0],
		sequence: [1, 2, 3, 1],
		arrival: [50, 150, 250, 0],
		dwell: [10, 10, 10, 10]
	}
};

test('keeps repeated visits in sequence and indexes stops by arrival', () => {
	const decoded = decodeRoute('mta_bus', 'A', route);
	expect(decoded.callsByTrip.get('t1')?.map((call) => [call.stopId, call.sequence])).toEqual([
		['loop', 1],
		['mid', 2],
		['loop', 3]
	]);
	expect(decoded.callsByStop.get('loop')?.map((call) => [call.tripId, call.arrival])).toEqual([
		['t2', 50_000],
		['t1', 100_000],
		['t1', 300_000]
	]);
	expect(decoded.callsByTrip.get('t2')?.[0].departure).toBe(60_000);
});

test('merges routes at a stop in arrival order', () => {
	const a = decodeRoute('mta_bus', 'A', route);
	const b = decodeRoute('mta_bus', 'B', {
		...route,
		trips: [{ ...route.trips[0], id: 'b1' }],
		calls: {
			call_offsets: [0, 1],
			base_time: 75,
			stop: [0],
			sequence: [1],
			arrival: [0],
			dwell: [5]
		}
	});
	expect(callsAtStop([a, b], 'loop').map((call) => call.tripId)).toEqual(['t2', 'b1', 't1', 't1']);
});

test('drops passed calls but retains future predictions and departures', () => {
	const calls = decodeRoute('mta_bus', 'A', route).callsByStop.get('loop')!;
	expect(upcomingCalls(calls, 105_000).map((call) => call.arrival)).toEqual([100_000, 300_000]);
	expect(upcomingCalls(calls, 400_000)).toEqual([]);
	expect(upcomingCalls([], 400_000)).toEqual([]);
});

test('rejects unequal columns and invalid call_offsets or stop indexes', () => {
	expect(() =>
		decodeRoute('mta_bus', 'A', { ...route, calls: { ...route.calls, arrival: [1] } })
	).toThrow(/differ in length/);
	expect(() =>
		decodeRoute('mta_bus', 'A', { ...route, calls: { ...route.calls, stop: [0, 1, 0, 2] } })
	).toThrow(/stop index 2/);
	expect(() =>
		decodeRoute('mta_bus', 'A', { ...route, calls: { ...route.calls, call_offsets: [0, 3] } })
	).toThrow(/mismatch trips/);
	expect(() =>
		decodeRoute('mta_bus', 'A', { ...route, calls: { ...route.calls, call_offsets: [0, 4, 3] } })
	).toThrow(/are invalid/);
});

test('decodes optional dwell, last_seen_at, stop_status and schedule_relationship columns', () => {
	const withoutDwell = decodeRoute('mta_bus', 'A', {
		...route,
		calls: {
			call_offsets: [0, 3, 4],
			base_time: 100,
			stop: [0, 1, 0, 0],
			sequence: [1, 2, 3, 1],
			arrival: [0, 100, 200, 10],
			last_seen_at: [-5, 0, 5, 10],
			schedule_relationship: ['Scheduled', 'Skipped', 'Scheduled', 'NoData']
		}
	});
	const first = withoutDwell.callsByTrip.get('t1')![0];
	expect(first.arrival).toBe(100_000);
	expect(first.departure).toBe(100_000);
	expect(first.lastSeenAt).toBe(95_000);
	expect(first.scheduleRelationship).toBe('Scheduled');
	expect(withoutDwell.callsByTrip.get('t1')![1].scheduleRelationship).toBe('Skipped');
	expect(first.stopStatus).toBeUndefined();

	const withStatus = decodeRoute('mta_subway', 'A', {
		...route,
		trips: route.trips.map((trip) => ({
			...trip,
			data: { source: 'mta_subway', consist_cars: [] }
		})),
		calls: {
			...route.calls,
			stop_status: ['AT_STATION', 'EN_ROUTE', 'DEPARTED', 'ARRIVING']
		}
	});
	expect(withStatus.callsByTrip.get('t1')?.map((call) => call.stopStatus)).toEqual([
		'AT_STATION',
		'EN_ROUTE',
		'DEPARTED'
	]);
	expect(withStatus.callsByTrip.get('t2')?.[0].lastSeenAt).toBeUndefined();
});

test('fetching an old committed snapshot does not renew source freshness', () => {
	const service = {
		source: 'mta_bus' as const,
		updated_at: 2,
		routes: Object.fromEntries([['A', route]])
	};
	const decoded = decodeService(service, 92_000).get('A')!;
	expect(decoded.sourceUpdatedAt).toBe(2_000);
	const historical = decodeService({ ...service, at: 50 }, 92_000).get('A')!;
	expect(historical.sourceUpdatedAt).toBeNull();
});

test('platform assignments stay attached to individual visits and validate column length', () => {
	const subway: RouteService = {
		...route,
		trips: route.trips.map((trip) => ({
			...trip,
			data: { source: 'mta_subway', consist_cars: [] }
		})),
		calls: { ...route.calls, platform_edges: [['north'], [], ['south'], ['island', 'express']] }
	};
	const decoded = decodeRoute('mta_subway', 'A', subway);
	expect(decoded.callsByTrip.get('t1')?.map((call) => call.platformEdges)).toEqual([
		['north'],
		[],
		['south']
	]);
	expect(decoded.callsByStop.get('loop')?.[0].platformEdges).toEqual(['island', 'express']);
	expect(() =>
		decodeRoute('mta_subway', 'A', { ...subway, calls: { ...subway.calls, platform_edges: [[]] } })
	).toThrow(/differ in length/);
});
