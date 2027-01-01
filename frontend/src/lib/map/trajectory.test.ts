import { expect, test } from 'vitest';

import vectors from '../../../../backend/tests/fixtures/trajectory/motion-vectors.json';
import {
	buildActiveVehiclesAtTime,
	decodeShape,
	decodeTrajectories,
	evaluateMotion,
	positionAtDistance,
	type TrajectoryShape
} from './trajectory';
import { trajectoryResponseFixture, trajectoryTableFixture } from './trajectory-fixture';

test('decodes shared geometry and renders expected positions through a corner', () => {
	const table = trajectoryTableFixture();
	for (const [time, x, y] of [
		[100, -74, 40],
		[125, -73.6875, 40],
		[150, -73, 40],
		[175, -73, 40.6875],
		[200, -73, 41]
	]) {
		expect(buildActiveVehiclesAtTime(table, time)[0].position).toEqual([x, y]);
	}
	expect(buildActiveVehiclesAtTime(table, 100)[0].bearing).toBeCloseTo(90, 1);
	expect(buildActiveVehiclesAtTime(table, 200)[0].bearing).toBeCloseTo(0, 1);
});

test('reuses pooled vehicles and removes absent rows', () => {
	const table = trajectoryTableFixture(200, { tripIds: ['one', 'two'] });
	const vehicles = buildActiveVehiclesAtTime(table, 100),
		first = vehicles[0];
	buildActiveVehiclesAtTime(table, 200, vehicles);
	expect(vehicles[0]).toBe(first);
	expect(first.position).toEqual([-73, 41]);
	buildActiveVehiclesAtTime(trajectoryTableFixture(200, { tripIds: ['one'] }), 150, vehicles);
	expect(vehicles).toHaveLength(1);
});

test('expands subway consists client-side and traverses corner with shared head motion', () => {
	const table = trajectoryTableFixture(200, {
		source: 'mta_subway',
		unitCount: 2,
		lengthM: 10
	});
	expect(table.units).toHaveLength(2);
	expect(table.units[0]).toMatchObject({
		iconKey: 'rail_head',
		isHead: true,
		offset: 5
	});
	expect(table.units[1]).toMatchObject({
		iconKey: 'rail_car',
		isHead: false,
		offset: 15
	});
	expect(table.units[0].trip).toBe(table.units[1].trip);

	const vehicles = buildActiveVehiclesAtTime(table, 150);
	expect(vehicles[0].position[0]).toBeCloseTo(-73.1);
	expect(vehicles[0].position[1]).toBe(40);
	expect(vehicles[1].position[0]).toBeCloseTo(-73.3);
	expect(vehicles[1].position[1]).toBe(40);
});

test('rejects mismatched columnar payload lengths', () => {
	const { trajectories } = trajectoryResponseFixture();
	trajectories.motion.t0.pop();
	expect(() => decodeTrajectories(trajectories, new Map())).toThrow();
});

test('lookup handles repeated coordinates and zero-length geometry edges in backend meters', () => {
	const shape: TrajectoryShape = {
		key: 'loop',
		coords: [0, 0, 1, 0, 1, 0, 1, 1, 0, 0, 0, 1],
		distancesM: [0, 10, 10, 20, 30, 40]
	};
	expect(positionAtDistance(shape, 5)).toEqual([0.5, 0]);
	expect(positionAtDistance(shape, 10)).toEqual([1, 0]);
	expect(positionAtDistance(shape, 35)).toEqual([0, 0.5]);
	expect(positionAtDistance(shape, -1)).toEqual([0, 0]);
	expect(positionAtDistance(shape, 50)).toEqual([0, 1]);
});

test('decodeShape decodes delta-quantized coords_e7 and distances_mm and validates lengths', () => {
	const shape = decodeShape('s1', {
		coords_e7: [-740_000_000, 400_000_000, 10_000_000, 0, 0, 10_000_000],
		distances_mm: [0, 50_000, 50_000]
	});
	expect(shape.coords).toEqual([-74, 40, -73, 40, -73, 41]);
	expect(shape.distancesM).toEqual([0, 50, 100]);
	expect(() => decodeShape('bad', { coords_e7: [1, 2, 3], distances_mm: [0] })).toThrow();
	expect(() => decodeShape('bad', { coords_e7: [1, 2], distances_mm: [0, 1] })).toThrow();
});

test('backend and browser share numerical vectors including joins and holds', () => {
	for (const [time, distance, speed] of vectors.samples) {
		const state = evaluateMotion(vectors.motion, time);
		expect(Math.abs(state.distance - distance)).toBeLessThan(vectors.tolerance);
		expect(Math.abs(state.speed - speed)).toBeLessThan(vectors.tolerance);
	}
});
