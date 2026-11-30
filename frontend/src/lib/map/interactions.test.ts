import { describe, expect, it, vi } from 'vitest';

import { MapInteractionController, type MapTarget } from './interactions';
import type { ActiveVehicle } from './trajectory';

const trip: MapTarget = {
	kind: 'trip',
	id: 'trip-1',
	source: 'mta_subway',
	routeId: 'A'
};

const stop: MapTarget = {
	kind: 'stop',
	id: 'A12',
	source: 'mta_subway'
};

const route: MapTarget = {
	kind: 'route',
	id: 'A',
	source: 'mta_subway'
};

function mockVehicle(overrides: Partial<ActiveVehicle> = {}): ActiveVehicle {
	return {
		renderUnitId: 'unit-1',
		source: 'mta_subway',
		tripId: 'trip-1',
		routeId: 'A',
		iconKey: 'subway',
		isHead: true,
		lengthM: 20,
		color: [0, 0, 0],
		position: [0, 0],
		bearing: 0,
		...overrides
	};
}

describe('MapInteractionController', () => {
	it('returns no targets when nothing was picked', () => {
		expect(new MapInteractionController().resolve({ x: 0, y: 0 }, [])).toEqual([]);
	});

	it('combines MapLibre targets with deduplicated deck vehicle picks in priority order', () => {
		const controller = new MapInteractionController();
		controller.registerVehiclePicker({
			pickClosest: vi.fn(() => mockVehicle()),
			pick: vi.fn(() => [mockVehicle(), mockVehicle()])
		});

		expect(controller.resolve({ x: 20, y: 30 }, [route, stop])).toEqual([
			{
				kind: 'trip',
				id: 'trip-1',
				source: 'mta_subway',
				routeId: 'A'
			},
			stop,
			route
		]);
	});

	it('uses one closest-object query for hover and the overlap query for clicks', () => {
		const controller = new MapInteractionController();
		const pickClosest = vi.fn(() => mockVehicle());
		const pick = vi.fn(() => [mockVehicle(), mockVehicle({ tripId: 'trip-2' })]);
		controller.registerVehiclePicker({ pickClosest, pick });
		expect(controller.resolve({ x: 20, y: 30 }, [route], true)).toEqual([trip, route]);
		expect(pickClosest).toHaveBeenCalledTimes(1);
		expect(pick).not.toHaveBeenCalled();
		expect(controller.resolve({ x: 20, y: 30 }, [route]).map((target) => target.id)).toEqual([
			'trip-1',
			'trip-2',
			'A'
		]);
		expect(pick).toHaveBeenCalledTimes(1);
	});
});
