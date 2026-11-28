import type { Source } from '#lib/client/index.js';
import type { CatalogData } from '#lib/data/decode.js';

import type { Feature, FeatureCollection, LineString } from 'geojson';

import type { RenderUnitTable } from './trajectory.js';

export interface RouteShapeProperties {
	id: string;
	route_id: string;
	source: Source;
	short_name: string;
	long_name: string;
	color: string;
	text_color: string;
	shuttle: boolean;
}

function coordsToPairs(coords: readonly number[]): [number, number][] {
	const pairs: [number, number][] = [];
	for (let i = 0; i < coords.length; i += 2) {
		pairs.push([coords[i], coords[i + 1]]);
	}
	return pairs;
}

/**
 * Route polylines for each distinct source/route/shape in the trajectory payload.
 * Feature properties retain catalog route identity for highlight and hit targets.
 */
export function buildActiveRouteShapesGeoJSON(
	tables: ReadonlyMap<Source, RenderUnitTable>,
	catalogFor: (source: Source) => CatalogData | undefined
): FeatureCollection<LineString, RouteShapeProperties> {
	const features: Feature<LineString, RouteShapeProperties>[] = [];
	for (const [source, table] of tables) {
		const catalog = catalogFor(source);
		if (!catalog) continue;
		const seenShapes = new Set<string>();
		for (const trip of table.trips.values()) {
			if (trip.shape.coords.length < 4) continue;
			const shapeKey = `${source}:${trip.routeId}:${trip.shape.key}`;
			if (seenShapes.has(shapeKey)) continue;
			seenShapes.add(shapeKey);
			const route = catalog.routesById.get(trip.routeId);
			const shuttle =
				route?.data.source === 'mta_bus' && route.data.service_types.includes('SHUTTLE');
			features.push({
				type: 'Feature',
				id: trip.routeId,
				properties: {
					id: trip.routeId,
					route_id: trip.routeId,
					source,
					short_name: route?.short_name ?? '',
					long_name: route?.long_name ?? '',
					color: route?.color ?? '',
					text_color: route?.text_color ?? '',
					shuttle: shuttle ?? false
				},
				geometry: {
					type: 'LineString',
					coordinates: coordsToPairs(trip.shape.coords)
				}
			});
		}
	}
	return { type: 'FeatureCollection', features };
}

export type RoutesGeoJSON = FeatureCollection<LineString, RouteShapeProperties>;

/** Reuse the previous GeoJSON object when active `(source, route, shape)` keys and catalogs match. */
export function createRouteShapesMemo() {
	let lastKeys: string[] = [];
	let lastCatalogs = new Map<Source, CatalogData | undefined>();
	let lastValue: RoutesGeoJSON = { type: 'FeatureCollection', features: [] };

	return (
		tables: ReadonlyMap<Source, RenderUnitTable>,
		catalogFor: (source: Source) => CatalogData | undefined
	): RoutesGeoJSON => {
		const keys: string[] = [];
		const catalogs = new Map<Source, CatalogData | undefined>();
		for (const [source, table] of tables) {
			const catalog = catalogFor(source);
			catalogs.set(source, catalog);
			if (!catalog) continue;
			for (const trip of table.trips.values()) {
				if (trip.shape.coords.length < 4) continue;
				keys.push(`${source}:${trip.routeId}:${trip.shape.key}`);
			}
		}
		const uniqueKeys = [...new Set(keys)].sort();
		const catalogsMatch =
			catalogs.size === lastCatalogs.size &&
			[...catalogs].every(([source, catalog]) => lastCatalogs.get(source) === catalog);
		if (
			catalogsMatch &&
			uniqueKeys.length === lastKeys.length &&
			uniqueKeys.every((key, i) => key === lastKeys[i])
		) {
			return lastValue;
		}
		lastKeys = uniqueKeys;
		lastCatalogs = catalogs;
		lastValue = buildActiveRouteShapesGeoJSON(tables, catalogFor);
		return lastValue;
	};
}
