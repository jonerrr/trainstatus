import '../../app.css';

import { chartFixture, chartNow } from '#lib/charts/fixtures.js';
import type { CatalogStop } from '#lib/client/index.js';
import { TransitData } from '#lib/data/store.svelte.js';
import { fixtureFetcher, fixtureTransitData } from '#lib/test/transit-fixture.js';
import TransitProvider from '#lib/test/TransitProvider.svelte';

import { expect, test, vi } from 'vitest';
import { render } from 'vitest-browser-svelte';

import Button from './Button.svelte';

test('shared NJT directions reserve their label height when predictions load', async () => {
	vi.spyOn(Date, 'now').mockReturnValue(chartNow);
	const fixture = chartFixture('njt_bus');
	fixture.stops[0].routes[0].data = {
		source: 'njt_bus',
		directions: [
			{ direction_id: null, headsign: 'Direction unknown' },
			{ direction_id: 0, headsign: 'JFK Airport' },
			{ direction_id: 1, headsign: 'PATH Station' }
		]
	};
	const respond = fixtureFetcher({
		catalogs: { njt_bus: fixture.catalog },
		services: { njt_bus: fixture.service }
	});
	let release!: () => void;
	const ready = new Promise<void>((resolve) => {
		release = resolve;
	});
	const data = new TransitData({
		sources: ['njt_bus'],
		batchMs: 0,
		fetcher: async (input, init) => {
			await ready;
			return respond(input, init);
		}
	});
	data.replaceCatalog(fixture.catalog);
	const view = await render(TransitProvider<{ data: CatalogStop }>, {
		data,
		component: Button,
		childProps: { data: fixture.stops[0] }
	});
	try {
		await expect.element(view.getByText('PATH Station')).toBeVisible();
		const height = view.container.getBoundingClientRect().height;
		release();
		await expect.element(view.getByText('1m', { exact: true }).first()).toBeVisible();
		expect(view.container.getBoundingClientRect().height).toBe(height);
	} finally {
		release();
		await view.unmount();
		data.destroy();
		vi.restoreAllMocks();
	}
});

test('njt_bus keeps stop row height when predictions replace skeletons', async () => {
	vi.spyOn(Date, 'now').mockReturnValue(chartNow);
	const fixture = chartFixture('njt_bus');
	const respond = fixtureFetcher({
		catalogs: { njt_bus: fixture.catalog },
		services: { njt_bus: fixture.service }
	});
	let requested = false;
	let release!: () => void;
	const ready = new Promise<void>((resolve) => {
		release = resolve;
	});
	const data = new TransitData({
		sources: ['njt_bus'],
		batchMs: 0,
		fetcher: async (input, init) => {
			requested = true;
			await ready;
			return respond(input, init);
		}
	});
	data.replaceCatalog(fixture.catalog);
	const view = await render(TransitProvider<{ data: CatalogStop }>, {
		data,
		component: Button,
		childProps: { data: fixture.stops[0] }
	});
	try {
		await expect.poll(() => requested).toBe(true);
		expect(view.container.textContent).not.toContain('1m');
		const height = view.container.getBoundingClientRect().height;
		release();
		await expect.element(view.getByText('1m', { exact: true }).first()).toBeVisible();
		expect(view.container.getBoundingClientRect().height).toBe(height);
	} finally {
		release();
		await view.unmount();
		data.destroy();
		vi.restoreAllMocks();
	}
});

for (const source of ['mta_subway', 'mta_bus', 'njt_bus'] as const) {
	test(`${source} shows a dash placeholder when its route has no trips`, async () => {
		const fixture = chartFixture(source, 0);
		const data = fixtureTransitData({
			catalogs: { [source]: fixture.catalog },
			services: {
				[source]: {
					...fixture.service,
					routes: {
						'4': {
							trips: [],
							stops: [],
							calls: { call_offsets: [0], base_time: 0, stop: [], sequence: [], arrival: [] }
						}
					}
				}
			}
		});
		try {
			const view = await render(TransitProvider<{ data: CatalogStop }>, {
				data,
				component: Button,
				childProps: { data: fixture.stops[0] }
			});
			await expect.element(view.getByText('—', { exact: true }).first()).toBeVisible();
			if (source === 'njt_bus') {
				await expect
					.element(view.getByText(fixture.route.long_name, { exact: true }))
					.toBeVisible();
			} else if (source === 'mta_bus') {
				expect(view.container.textContent).not.toContain(fixture.route.long_name);
			}
			await view.unmount();
		} finally {
			data.destroy();
		}
	});
}

test.each(
	[[], [1], [0, 1]].flatMap((directionIds) =>
		[false, true].map((hasTrips) => ({ directionIds, hasTrips }))
	)
)(
	'MTA memberships $directionIds retain static labels or use the next trip (has trips: $hasTrips)',
	async ({ directionIds, hasTrips }) => {
		vi.spyOn(Date, 'now').mockReturnValue(chartNow);
		const fixture = chartFixture('mta_bus');
		if (fixture.route.data.source !== 'mta_bus') throw new Error('Expected MTA route');
		fixture.route.data.directions = [
			{ direction_id: 0, headsign: 'CO-OP CITY' },
			{ direction_id: 1, headsign: 'SEDGWICK AV via FORDHAM RD' }
		];
		fixture.stops[0].routes[0].data = { source: 'mta_bus', direction_ids: directionIds };
		if (!hasTrips) {
			fixture.service.routes['4'] = {
				trips: [],
				stops: [],
				calls: { call_offsets: [0], base_time: 0, stop: [], sequence: [], arrival: [] }
			};
		}
		const respond = fixtureFetcher({
			catalogs: { mta_bus: fixture.catalog },
			services: { mta_bus: fixture.service }
		});
		let requested = false;
		let release!: () => void;
		const ready = new Promise<void>((resolve) => {
			release = resolve;
		});
		const data = new TransitData({
			sources: ['mta_bus'],
			batchMs: 0,
			fetcher: async (input, init) => {
				requested = true;
				await ready;
				return respond(input, init);
			}
		});
		data.replaceCatalog(fixture.catalog);
		const view = await render(TransitProvider<{ data: CatalogStop }>, {
			data,
			component: Button,
			childProps: { data: fixture.stops[0] }
		});
		try {
			await expect.poll(() => requested).toBe(true);
			expect(view.container.textContent).not.toContain('1m');
			expect(view.container.textContent?.includes('CO-OP CITY')).toBe(directionIds.includes(0));
			expect(view.container.textContent?.includes('SEDGWICK AV via FORDHAM RD')).toBe(
				directionIds.includes(1)
			);
			expect(view.container.textContent).not.toContain(fixture.route.long_name);
			const height = view.container.getBoundingClientRect().height;
			release();
			if (hasTrips) {
				await expect.element(view.getByText('1m', { exact: true }).first()).toBeVisible();
				await expect.element(view.getByText('CO-OP CITY', { exact: true })).toBeVisible();
				expect(view.container.textContent).not.toContain('SEDGWICK AV via FORDHAM RD');
			} else {
				await expect.element(view.getByText('—', { exact: true })).toBeVisible();
				expect(view.container.textContent?.includes('CO-OP CITY')).toBe(directionIds.includes(0));
				expect(view.container.textContent?.includes('SEDGWICK AV via FORDHAM RD')).toBe(
					directionIds.includes(1)
				);
			}
			expect(view.container.getBoundingClientRect().height).toBe(height);
		} finally {
			release();
			await view.unmount();
			data.destroy();
			vi.restoreAllMocks();
		}
	}
);

test('shows both arrivals when one trip visits the same stop twice', async () => {
	vi.spyOn(Date, 'now').mockReturnValue(chartNow);
	const fixture = chartFixture('njt_bus', 0, [['a', 'b', 'a']]);
	const data = fixtureTransitData({
		catalogs: { njt_bus: fixture.catalog },
		services: { njt_bus: fixture.service }
	});
	try {
		const view = await render(TransitProvider<{ data: CatalogStop }>, {
			data,
			component: Button,
			childProps: { data: fixture.stops[0] }
		});
		await expect.element(view.getByText('1m', { exact: true })).toBeVisible();
		await expect.element(view.getByText('3m', { exact: true })).toBeVisible();
		await view.unmount();
	} finally {
		data.destroy();
		vi.restoreAllMocks();
	}
});
