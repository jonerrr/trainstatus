import type { Catalog, Source } from '#lib/client/index.js';
import { decodeCatalog, type CatalogData } from '#lib/data/decode.js';

import { describe, expect, it } from 'vitest';

import { createRouteShapesMemo } from './routes-geojson.js';
import { trajectoryTableFixture } from './trajectory-fixture.js';
import type { RenderUnitTable } from './trajectory.js';

function catalog(body: Partial<Catalog> & Pick<Catalog, 'source'>): CatalogData {
	return decodeCatalog({
		stops: [],
		...body
	} as Catalog);
}

describe('buildActiveRouteShapesGeoJSON', () => {
	const subway = catalog({
		source: 'mta_subway',
		routes: [
			{
				id: 'A',
				short_name: 'A',
				long_name: 'A Train',
				color: '#0039A6',
				text_color: '#FFFFFF'
			}
		]
	});
	const bus = catalog({
		source: 'mta_bus',
		routes: [
			{
				id: 'M42',
				short_name: 'M42',
				long_name: 'Crosstown',
				color: '#00AEEF',
				text_color: '#000000',
				is_shuttle: true
			}
		]
	});

	it('builds one line per active unit shape with route metadata', () => {
		const tables = new Map<Source, RenderUnitTable>([
			['mta_subway', trajectoryTableFixture(200, { routeId: 'A' })],
			[
				'mta_bus',
				trajectoryTableFixture(200, {
					source: 'mta_bus',
					routeId: 'M42',
					positions: [
						[-74, 40.75],
						[-73.99, 40.76]
					],
					distances: [0, 120]
				})
			]
		]);

		const collection = createRouteShapesMemo()(tables, (source) =>
			source === 'mta_subway' ? subway : source === 'mta_bus' ? bus : undefined
		);
		expect(collection.features).toHaveLength(2);
		const routeA = collection.features.find((f) => f.properties?.id === 'A')!;
		expect(routeA.properties).toMatchObject({
			source: 'mta_subway',
			color: '#0039A6',
			shuttle: false
		});
		expect(routeA.geometry.coordinates).toHaveLength(3);

		const routeM42 = collection.features.find((f) => f.properties?.id === 'M42')!;
		expect(routeM42.properties?.shuttle).toBe(true);
	});

	it('does not overdraw a shared route shape for multiple trips', () => {
		const table = trajectoryTableFixture(200, { tripIds: ['trip-1', 'trip-2'] });
		const result = createRouteShapesMemo()(new Map([['mta_subway', table]]), () => subway);
		expect(result.features.map((feature) => feature.geometry.coordinates)).toEqual([
			[
				[-74, 40],
				[-73, 40],
				[-73, 41]
			]
		]);
	});

	it('returns an empty collection when trajectory tables are absent', () => {
		expect(createRouteShapesMemo()(new Map(), () => subway).features).toEqual([]);
	});

	it('memoizes output when active route shapes and catalogs are unchanged', () => {
		const memoize = createRouteShapesMemo();
		const firstTable = trajectoryTableFixture(200, { routeId: 'A', shapeKey: 's1' });
		const secondTable = trajectoryTableFixture(210, { routeId: 'A', shapeKey: 's1' });
		const changedTable = trajectoryTableFixture(210, { routeId: 'A', shapeKey: 's2' });

		const first = memoize(new Map([['mta_subway', firstTable]]), () => subway);
		const second = memoize(new Map([['mta_subway', secondTable]]), () => subway);
		expect(second).toBe(first);

		const third = memoize(new Map([['mta_subway', changedTable]]), () => subway);
		expect(third).not.toBe(first);
	});

	it('omits empty route colors so MapLibre coalesce falls back cleanly', () => {
		const noColor = catalog({
			source: 'mta_subway',
			routes: [
				{
					id: 'Z',
					short_name: 'Z',
					long_name: 'No Color Line',
					color: '',
					text_color: '#FFFFFF'
				}
			]
		});
		const table = trajectoryTableFixture(200, { routeId: 'Z', shapeKey: 's1' });
		const result = createRouteShapesMemo()(new Map([['mta_subway', table]]), () => noColor);
		expect('color' in result.features[0].properties).toBe(false);
	});
});
