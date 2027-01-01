import type { ShapesResponse, Source, Trajectories } from '#lib/client/index.js';

import {
	decodeShape,
	decodeTrajectories,
	type MotionInterval,
	type RenderUnitTable,
	type TrajectoryShape
} from './trajectory';

export interface TrajectoryFixtureOptions {
	source?: Source;
	tripIds?: string[];
	routeId?: string;
	shapeKey?: string;
	positions?: [number, number][];
	distances?: number[];
	motion?: MotionInterval[];
	color?: [number, number, number];
	lengthM?: number;
	unitCount?: number;
	updatedAt?: number | null;
	at?: number | null;
}

/** Synthetic JSON responses matching `/api/v1/trajectories/{source}` and `/api/v1/shapes/{source}`. */
export function trajectoryResponseFixture(
	end = 200,
	{
		source = 'mta_subway',
		tripIds = ['trip-1'],
		routeId = 'A',
		shapeKey = 'right-angle',
		positions = [
			[-74, 40],
			[-73, 40],
			[-73, 41]
		],
		distances = [0, 50, 100],
		motion = [{ t0: 100, t1: end, a: 0, b: 0, c: 300, d: -200 }],
		color = [0, 100, 200],
		lengthM = 20,
		unitCount = 0,
		updatedAt = null,
		at = null
	}: TrajectoryFixtureOptions = {}
): { trajectories: Trajectories; shapes: ShapesResponse } {
	const baseTime = motion.length ? Math.floor(Math.min(...motion.map((m) => m.t0))) : 0;
	const motionOffsets = [0];
	const t0: number[] = [];
	const t1: number[] = [];
	const a: number[] = [];
	const b: number[] = [];
	const c: number[] = [];
	const d: number[] = [];

	for (let i = 0; i < tripIds.length; i++) {
		for (const interval of motion) {
			t0.push(interval.t0 - baseTime);
			t1.push(interval.t1 - baseTime);
			a.push(interval.a);
			b.push(interval.b);
			c.push(interval.c);
			d.push(interval.d);
		}
		motionOffsets.push(t0.length);
	}

	const trajectories: Trajectories = {
		source,
		...(updatedAt !== null ? { updated_at: updatedAt } : {}),
		...(at !== null ? { at } : {}),
		routes: tripIds.length ? [routeId] : [],
		route_colors: tripIds.length ? [color] : [],
		shapes: tripIds.length ? [shapeKey] : [],
		trips: {
			id: tripIds,
			route: tripIds.map(() => 0),
			shape: tripIds.map(() => 0),
			unit_count: tripIds.map(() => unitCount),
			length_m: tripIds.map(() => lengthM),
			motion_offsets: motionOffsets
		},
		motion: {
			base_time: baseTime,
			t0,
			t1,
			a,
			b,
			c,
			d
		}
	};

	const coordsE7: number[] = [];
	let prevLon = 0;
	let prevLat = 0;
	for (const [lon, lat] of positions) {
		const lonE7 = Math.round(lon * 1e7);
		const latE7 = Math.round(lat * 1e7);
		coordsE7.push(lonE7 - prevLon, latE7 - prevLat);
		prevLon = lonE7;
		prevLat = latE7;
	}
	const distancesMm: number[] = [];
	let prevMm = 0;
	for (const d of distances) {
		const mm = Math.max(0, Math.round(d * 1e3));
		const delta = Math.max(0, mm - prevMm);
		distancesMm.push(delta);
		prevMm += delta;
	}
	const shapes: ShapesResponse = {
		source,
		shapes: tripIds.length
			? {
					[shapeKey]: {
						coords_e7: coordsE7,
						distances_mm: distancesMm
					}
				}
			: {}
	};

	return { trajectories, shapes };
}

export function trajectoryTableFixture(
	end = 200,
	options: TrajectoryFixtureOptions = {}
): RenderUnitTable {
	const { trajectories, shapes } = trajectoryResponseFixture(end, options);
	const shapeMap = new Map<string, TrajectoryShape>(
		Object.entries(shapes.shapes).map(([key, shape]) => [key, decodeShape(key, shape)])
	);
	return decodeTrajectories(trajectories, shapeMap);
}

/** In-memory fetch handler routing `/trajectories` and `/shapes` requests to a fixture callback. */
export function trajectoryFetcher(
	handler: (
		url: string,
		init?: RequestInit
	) =>
		| Promise<Response | { trajectories: Trajectories; shapes: ShapesResponse }>
		| Response
		| { trajectories: Trajectories; shapes: ShapesResponse }
): typeof fetch {
	const knownShapes = new Map<string, ShapesResponse['shapes'][string]>();
	return (async (input, init) => {
		const url = String(input);
		const parsed = new URL(url, 'http://localhost');
		if (parsed.pathname.startsWith('/api/v1/shapes/')) {
			const source = parsed.pathname.split('/').at(-1) as Source;
			const keys = (parsed.searchParams.get('keys') ?? '').split(',').filter(Boolean);
			const shapes: ShapesResponse['shapes'] = {};
			for (const key of keys) {
				const shape = knownShapes.get(key);
				if (shape) shapes[key] = shape;
			}
			return Response.json({ source, shapes } satisfies ShapesResponse);
		}
		const result = await handler(url, init);
		if (result instanceof Response) return result;
		for (const [key, shape] of Object.entries(result.shapes.shapes)) {
			knownShapes.set(key, shape);
		}
		const headers =
			result.trajectories.updated_at != null
				? { etag: `"etag-${result.trajectories.updated_at}"` }
				: undefined;
		return Response.json(result.trajectories, { headers });
	}) as typeof fetch;
}
