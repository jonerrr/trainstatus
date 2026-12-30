import type { DecodedRoute, DecodedTrip } from '#lib/data/decode.js';
import { tripDestinationTitle } from '#lib/util.svelte.js';

import { expect, test } from 'vitest';

import { presentFeature } from './presentation';

const route: DecodedRoute = {
	id: 'SBS-M15',
	source: 'mta_bus',
	short_name: 'M15-SBS',
	long_name: 'East Side',
	color: '#006699',
	text_color: '#ffffff',
	directions: [{ direction_id: 0, headsign: 'South Ferry' }]
};
const trip: DecodedTrip = {
	id: 'internal-trip',
	source: 'mta_bus',
	partitionDate: '2026-10-05',
	vehicle_id: '1234',
	direction: 0,
	status: null
};
test('vehicle summaries show route and destination rather than internal IDs', () => {
	const result = presentFeature(
		{ kind: 'trip', source: 'mta_bus', routeId: route.id, id: trip.id },
		{ route, trip }
	);
	expect(result.title).toBe('South Ferry');
	expect(JSON.stringify(result)).not.toContain('internal-trip');
	expect(result.subtitle).not.toContain('1234');
});
test('unknown headsigns use the same route-name fallback as trip details', () => {
	expect(tripDestinationTitle('Unknown', route)).toBe('East Side');
	expect(tripDestinationTitle(undefined, route)).toBe('East Side');
	expect(tripDestinationTitle('South Ferry', route)).toBe('South Ferry');
});
test('missing trips keep a useful route label without inventing a destination', () => {
	const result = presentFeature(
		{ kind: 'trip', source: 'mta_bus', routeId: route.id, id: 'expired' },
		{ route }
	);
	expect(result.title).toBe('East Side');
	expect(result.detail).toBe('Trip details unavailable');
});
