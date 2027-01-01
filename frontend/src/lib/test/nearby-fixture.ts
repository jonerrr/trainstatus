import { chartFixture, chartNow } from '#lib/charts/fixtures.js';
import type { RouteService } from '#lib/client/index.js';
import type { DecodedRoute, DecodedStop } from '#lib/data/decode.js';
import type { IncomingTrip } from '#lib/data/nearby.js';

/** Synthetic shared stops, duplicate services, and a farther stop with a unique route. */
export function nearbyFixture() {
	const base = chartFixture('mta_bus');
	const routes: DecodedRoute[] = ['IN', 'A', 'B', 'C', 'D', 'E'].map((id) => ({
		...base.route,
		source: 'mta_bus',
		id,
		short_name: id,
		long_name: `Route ${id}`,
		directions: [
			{ direction_id: 0, headsign: `${id} North` },
			{ direction_id: 1, headsign: `${id} South` }
		]
	}));
	function stop(id: string, ids: string[], boardable = true): DecodedStop {
		return {
			...base.stops[0],
			source: 'mta_bus',
			id,
			name: `Board at ${id}`,
			nearby_stops: [],
			direction: 'n',
			...(boardable ? {} : { is_boardable: false }),
			routes: ids.map((routeId) => ({
				route_id: routeId,
				directions: [{ direction_id: 0 }]
			}))
		};
	}
	const origin = stop('origin', ['IN']);
	const near = stop('near', ['A']);
	const far = stop('far', ['A', 'B']);
	const third = stop('third', ['C']);
	const fourth = stop('fourth', ['D']);
	const closed = stop('closed', ['E'], false);
	const empty = stop('empty', []);
	origin.nearby_stops = [near, far, third, fourth, closed, empty].map((s, i) => ({
		source: 'mta_bus',
		stop_id: s.id,
		distance_m: (i + 1) * 20
	}));
	const catalog = {
		source: 'mta_bus' as const,
		routes,
		stops: [origin, near, far, third, fourth, closed, empty]
	};
	const incoming: IncomingTrip = {
		source: 'mta_bus',
		routeId: 'IN',
		direction: 0,
		arrival: chartNow + 60_000
	};
	function serviceFor(routeId: string, visits: [string, number, number][]): RouteService {
		return {
			trips: visits.map(([, , direction], i) => ({
				id: `${routeId}-${i}`,
				partition_date: 0,
				vehicle_id: `vehicle-${i}`,
				direction,
				status: null
			})),
			partition_dates: ['2026-10-05'],
			stops: visits.map(([stopId]) => stopId),
			calls: {
				call_offsets: Array.from({ length: visits.length + 1 }, (_, i) => i),
				base_time: 0,
				stop: visits.map((_, i) => i),
				sequence: visits.map(() => 0),
				arrival: visits.map(([, m]) => chartNow / 1000 + m * 60 - 10),
				dwell: visits.map(() => 10)
			}
		};
	}
	const service = {
		source: 'mta_bus' as const,
		routes: Object.fromEntries([
			['IN', serviceFor('IN', [['origin', 4, 0]])],
			[
				'A',
				serviceFor('A', [
					['near', 20, 0],
					['far', 5, 0]
				])
			],
			['B', serviceFor('B', [['far', 10, 0]])],
			['C', serviceFor('C', [['third', 8, 0]])],
			['D', serviceFor('D', [['fourth', 3, 0]])]
		])
	};
	return { catalog, service, origin, near, far, third, fourth, routes, incoming, serviceFor };
}
