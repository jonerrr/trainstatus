import type { Catalog, RouteService, Service, Source } from '#lib/client/index.js';
import type { DecodedRoute, DecodedStop, DecodedTrip } from '#lib/data/decode.js';

export const chartNow = new Date('2026-10-05T12:00:00Z').getTime();

// Deliberately inconsistent static sequences: short turns and branches use
// different offsets in the imported data. The timed itinerary is authoritative.
export function chartFixture(
	source: Source,
	directionIndex = 0,
	patterns = [
		['a', 'b', 'c', 'd'],
		['a', 'c', 'd'],
		['b', 'e', 'c', 'd']
	]
) {
	patterns = directionIndex === 1 ? patterns.map((pattern) => [...pattern].reverse()) : patterns;
	const route: DecodedRoute = {
		source,
		id: '4',
		short_name: '4',
		long_name: `${source} route`,
		color: source === 'mta_subway' ? '#00933c' : source === 'mta_bus' ? '#123456' : '#abcdef',
		text_color: '#ffffff'
	};
	const stops: DecodedStop[] = ['a', 'b', 'c', 'd', 'e'].map((id, i) => ({
		source,
		id,
		name: id === 'e' ? 'b' : id,
		lat: i,
		lon: i,
		nearby_stops: [],
		...(source === 'mta_subway'
			? {
					station_group_id: id,
					platform_edges: [],
					ext: { source: 'mta_subway', north_headsign: '', south_headsign: '' }
				}
			: source === 'mta_bus'
				? { direction: 'n' as const }
				: {}),
		routes: [
			{
				route_id: route.id,
				stop_sequence: [20, 1, 30, 2, 0][i],
				...(source === 'mta_subway'
					? { ext: { source: 'mta_subway', stop_type: 'full_time' as const } }
					: source === 'mta_bus'
						? { directions: [{ direction_id: directionIndex }] }
						: { directions: [{ direction_id: directionIndex, headsign: '' }] })
			}
		]
	}));
	const trips: (DecodedTrip & { partition_date: number })[] = patterns.map((_, i) => ({
		source,
		id: `trip-${i}`,
		partition_date: 0,
		partitionDate: '2026-10-05',
		vehicle_id: `vehicle-${i}`,
		direction: source === 'mta_subway' ? (directionIndex === 0 ? 1 : 3) : directionIndex,
		status: null
	}));
	const stopIds = stops.map((stop) => stop.id);
	// API column order does not define the polyline, so each trip's calls are reversed.
	const callOffsets = [0];
	for (const pattern of patterns) {
		callOffsets.push(callOffsets[callOffsets.length - 1] + pattern.length);
	}
	const visits = patterns.flatMap((pattern) =>
		pattern.map((stopId, sequence) => ({ stop_id: stopId, sequence })).reverse()
	);
	const at = (sequence: number) => chartNow / 1000 + (sequence + 1) * 60;
	const routeService: RouteService = {
		trips,
		partition_dates: ['2026-10-05'],
		stops: stopIds,
		calls: {
			call_offsets: callOffsets,
			base_time: 0,
			stop: visits.map((v) => stopIds.indexOf(v.stop_id)),
			sequence: visits.map((v) => v.sequence),
			arrival: visits.map((v) => at(v.sequence))
		}
	};
	const service: Service = {
		source,
		routes: {
			[route.id]: routeService
		}
	};
	const catalog: Catalog = {
		source,
		routes: [route],
		stops
	};
	return { route, stops, trips, patterns, catalog, service };
}
