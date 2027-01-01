import type { EncodedShape, Source, Trajectories } from '#lib/client/index.js';

export interface MotionInterval {
	t0: number;
	t1: number;
	a: number;
	b: number;
	c: number;
	d: number;
}

export interface TrajectoryShape {
	key: string;
	/** Flat WGS84 coordinates `[lon0, lat0, lon1, lat1, ...]`. */
	coords: readonly number[];
	/** Cumulative EPSG:6538 distances in meters, parallel to coordinate pairs. */
	distancesM: readonly number[];
}

interface TripMotion {
	routeId: string;
	distance: number;
	shape: TrajectoryShape;
	motion: MotionInterval[];
}

interface Unit extends ActiveVehicle {
	offset: number;
	trip: TripMotion;
}

export interface RenderUnitTable {
	units: Unit[];
	trips: Map<string, TripMotion>;
}

export interface ActiveVehicle {
	renderUnitId: string;
	source: Source;
	tripId: string;
	routeId: string;
	iconKey: string;
	isHead: boolean;
	lengthM: number;
	color: [number, number, number];
	position: [number, number];
	bearing: number;
}

function assertIndex(name: string, value: number, length: number) {
	if (!Number.isInteger(value) || value < 0 || value >= length) {
		throw new Error(`Trajectory ${name} index ${value} is out of bounds`);
	}
}

export function decodeShape(key: string, encoded: EncodedShape): TrajectoryShape {
	const { coords_e7: rawCoords, distances_mm: rawDistances } = encoded;
	if (!Array.isArray(rawCoords) || rawCoords.length % 2 !== 0) {
		throw new Error(`Malformed shape coords_e7 for ${key}`);
	}
	if (!Array.isArray(rawDistances) || rawDistances.length * 2 !== rawCoords.length) {
		throw new Error(`Shape distances_mm length mismatch for ${key}`);
	}
	const coords: number[] = new Array(rawCoords.length);
	let lon = 0;
	let lat = 0;
	for (let i = 0; i < rawCoords.length; i += 2) {
		lon += rawCoords[i];
		lat += rawCoords[i + 1];
		coords[i] = lon / 1e7;
		coords[i + 1] = lat / 1e7;
	}
	const distancesM: number[] = new Array(rawDistances.length);
	let mm = 0;
	for (let i = 0; i < rawDistances.length; i++) {
		mm += rawDistances[i];
		distancesM[i] = mm / 1e3;
	}
	return { key, coords, distancesM };
}

export function decodeTrajectories(
	body: Trajectories,
	shapes: ReadonlyMap<string, TrajectoryShape>
): RenderUnitTable {
	const {
		source,
		routes,
		route_colors: routeColors,
		shapes: shapeKeys,
		trips: cols,
		motion
	} = body;
	if (!cols || !motion || !Array.isArray(cols.id) || !Array.isArray(motion.t0)) {
		throw new Error('Malformed trajectory payload');
	}
	const tripCount = cols.id.length;
	for (const column of [cols.route, cols.shape, cols.unit_count, cols.length_m]) {
		if (!Array.isArray(column) || column.length !== tripCount) {
			throw new Error('Trajectory trip columns differ in length');
		}
	}
	if (!Array.isArray(cols.motion_offsets) || cols.motion_offsets.length !== tripCount + 1) {
		throw new Error('Trajectory motion_offsets length mismatch');
	}
	if (routes.length !== routeColors.length) {
		throw new Error('Trajectory route_colors length mismatch');
	}
	const intervalCount = cols.motion_offsets[tripCount];
	if (cols.motion_offsets[0] !== 0 || !Number.isInteger(intervalCount) || intervalCount < 0) {
		throw new Error('Invalid trajectory motion_offsets bounds');
	}
	for (const column of [motion.t0, motion.t1, motion.a, motion.b, motion.c, motion.d]) {
		if (!Array.isArray(column) || column.length !== intervalCount) {
			throw new Error('Trajectory motion columns differ in length');
		}
	}

	const trips = new Map<string, TripMotion>();
	const units: Unit[] = [];

	for (let i = 0; i < tripCount; i++) {
		const routeIdx = cols.route[i];
		const shapeIdx = cols.shape[i];
		assertIndex('route', routeIdx, routes.length);
		assertIndex('shape', shapeIdx, shapeKeys.length);

		const start = cols.motion_offsets[i];
		const end = cols.motion_offsets[i + 1];
		if (!Number.isInteger(start) || !Number.isInteger(end) || start > end || end > intervalCount) {
			throw new Error(`Invalid motion offset range [${start}, ${end}]`);
		}

		const shapeKey = shapeKeys[shapeIdx];
		const shape = shapes.get(shapeKey);
		if (!shape || start === end) continue;

		const tripMotion: MotionInterval[] = [];
		for (let m = start; m < end; m++) {
			tripMotion.push({
				t0: motion.base_time + motion.t0[m],
				t1: motion.base_time + motion.t1[m],
				a: motion.a[m],
				b: motion.b[m],
				c: motion.c[m],
				d: motion.d[m]
			});
		}

		const tripId = cols.id[i];
		const routeId = routes[routeIdx];
		const rawColor = routeColors[routeIdx];
		const color: [number, number, number] = [rawColor[0], rawColor[1], rawColor[2]];
		const trip: TripMotion = { routeId, distance: 0, shape, motion: tripMotion };
		trips.set(`${source}:${tripId}`, trip);

		const rawCount = cols.unit_count[i];
		const lengthM = cols.length_m[i];
		const expanded = rawCount > 0;
		const count = expanded ? rawCount : 1;
		for (let idx = 0; idx < count; idx++) {
			const isHead = idx === 0;
			const iconKey = source === 'mta_subway' ? (isHead ? 'rail_head' : 'rail_car') : 'bus';
			units.push({
				renderUnitId: `${source}:${tripId}:${idx}`,
				source,
				tripId,
				routeId,
				iconKey,
				isHead,
				lengthM,
				color,
				position: [0, 0],
				bearing: 0,
				offset: expanded ? (idx + 0.5) * lengthM : 0,
				trip
			});
		}
	}

	return { units, trips };
}

/** Binary search uses exactly the backend's projected distance metric. */
export function positionAtDistance(shape: TrajectoryShape, distance: number): [number, number] {
	const d = shape.distancesM;
	const c = shape.coords;
	const s = Math.max(0, Math.min(distance, d[d.length - 1]));
	let lo = 0,
		hi = d.length - 1;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (d[mid] <= s) lo = mid + 1;
		else hi = mid;
	}
	const i = Math.max(0, lo - 1),
		j = Math.min(i + 1, d.length - 1);
	const u = d[j] === d[i] ? 0 : (s - d[i]) / (d[j] - d[i]);
	const ix = i * 2;
	const jx = j * 2;
	return [c[ix] + u * (c[jx] - c[ix]), c[ix + 1] + u * (c[jx + 1] - c[ix + 1])];
}

function bearing(shape: TrajectoryShape, s: number): number {
	const from = positionAtDistance(shape, s - 2),
		to = positionAtDistance(shape, s + 2);
	const lat1 = (from[1] * Math.PI) / 180,
		lat2 = (to[1] * Math.PI) / 180,
		dlon = ((to[0] - from[0]) * Math.PI) / 180;
	return (
		((Math.atan2(
			Math.sin(dlon) * Math.cos(lat2),
			Math.cos(lat1) * Math.sin(lat2) - Math.sin(lat1) * Math.cos(lat2) * Math.cos(dlon)
		) *
			180) /
			Math.PI +
			360) %
		360
	);
}

export function buildActiveVehiclesAtTime(
	renderUnits: RenderUnitTable,
	t: number,
	target: ActiveVehicle[] = []
): ActiveVehicle[] {
	for (const trip of renderUnits.trips.values())
		trip.distance = evaluateMotion(trip.motion, t).distance;
	let count = 0;
	for (const unit of renderUnits.units) {
		const distance = unit.trip.distance - unit.offset;
		if (
			unit.source === 'mta_subway' &&
			(distance < 0 || distance > unit.trip.shape.distancesM.at(-1)!)
		)
			continue;
		const position = positionAtDistance(unit.trip.shape, distance);
		unit.position[0] = position[0];
		unit.position[1] = position[1];
		unit.bearing = bearing(unit.trip.shape, distance);
		target[count++] = unit;
	}
	target.length = count;
	return target;
}

export function normalizeBearingForIcon(bearing: number): number {
	return (360 - bearing) % 360;
}

export interface MotionState {
	distance: number;
	speed: number;
}

export function evaluateMotion(motion: readonly MotionInterval[], t: number): MotionState {
	let lo = 0,
		hi = motion.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (motion[mid].t1 <= t) lo = mid + 1;
		else hi = mid;
	}
	const p = motion[Math.min(lo, motion.length - 1)];
	const u = Math.max(0, Math.min(1, (t - p.t0) / (p.t1 - p.t0)));
	return {
		distance: p.a + u * (p.b + u * (p.c + u * p.d)),
		speed:
			t <= motion[0].t0 || t >= motion[motion.length - 1].t1
				? 0
				: (p.b + u * (2 * p.c + 3 * p.d * u)) / (p.t1 - p.t0)
	};
}
