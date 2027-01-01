import { describe, expect, it, vi } from 'vitest';

import { MapFilters } from './filters.svelte';

vi.mock('$app/state', () => ({
	page: { data: { selectedSources: ['mta_subway', 'mta_bus'] } }
}));

describe('MapFilters', () => {
	it('counts source, layer, and property changes', () => {
		const filters = new MapFilters();
		filters.toggleSource('mta_bus');
		filters.layers.stop = false;
		filters.stopFilters.mta_subway.north_headsign = 'Uptown';

		expect(filters.activeFilterCount).toBe(3);
	});

	it('ignores empty property values and selecting all enum options', () => {
		const filters = new MapFilters();
		filters.stopFilters.mta_subway.north_headsign = '';
		filters.stopFilters.mta_bus.direction = ['sw', 's', 'se', 'e', 'w', 'ne', 'nw', 'n', 'unknown'];

		expect(filters.activeFilterCount).toBe(0);
	});

	it('resets sources, layers, and property filters together', () => {
		const filters = new MapFilters();
		filters.toggleSource('mta_subway');
		filters.layers.stop = false;
		filters.stopFilters.mta_bus.direction = ['n'];

		filters.reset();

		expect(filters.sources).toEqual(['mta_subway', 'mta_bus']);
		expect(filters.layers).toEqual({ route: true, stop: true, trip: true });
		expect(filters.stopFilters).toEqual({ mta_subway: {}, mta_bus: {}, njt_bus: {} });
		expect(filters.activeFilterCount).toBe(0);
	});

	it('applies a property filter only to the source that defines it', () => {
		const filters = new MapFilters();
		filters.stopFilters.mta_subway.north_headsign = 'Uptown';

		expect(filters.stop).toEqual([
			'any',
			['all', ['==', ['get', 'source'], 'mta_subway'], ['==', ['get', 'north_headsign'], 'Uptown']],
			['==', ['get', 'source'], 'mta_bus']
		]);
	});

	it('keeps an unfiltered source when another source has a property filter', () => {
		const filters = new MapFilters();
		filters.stopFilters.mta_bus.direction = ['n'];

		expect(filters.stop).toEqual([
			'any',
			['==', ['get', 'source'], 'mta_subway'],
			[
				'all',
				['==', ['get', 'source'], 'mta_bus'],
				['in', ['get', 'direction'], ['literal', ['n']]]
			]
		]);
	});

	it('toggles sources on and off', () => {
		const filters = new MapFilters();
		expect(filters.isSourceEnabled('mta_subway')).toBe(true);

		filters.toggleSource('mta_subway');
		expect(filters.isSourceEnabled('mta_subway')).toBe(false);
		expect(filters.sources).toEqual(['mta_bus']);

		filters.toggleSource('mta_subway');
		expect(filters.isSourceEnabled('mta_subway')).toBe(true);
		expect(filters.sources).toEqual(['mta_subway', 'mta_bus']);
	});
});
