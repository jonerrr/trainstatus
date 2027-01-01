import type { ComponentProps } from 'svelte';

import { chartFixture } from '#lib/charts/fixtures.js';
import { TransitData } from '#lib/data/store.svelte.js';
import { fixtureFetcher } from '#lib/test/transit-fixture.js';
import TransitProvider from '#lib/test/TransitProvider.svelte';

import { expect, test, vi } from 'vitest';
import { render } from 'vitest-browser-svelte';

import Button from './Button.svelte';

test('route row content leaves activation to the enclosing list button', async () => {
	const { route } = chartFixture('njt_bus');
	const fetcher = vi.fn(fixtureFetcher({ catalogs: {}, services: {} }));
	const data = new TransitData({ sources: [], fetcher });
	try {
		const view = await render(TransitProvider<ComponentProps<typeof Button>>, {
			props: { data, component: Button, childProps: { data: route } }
		});
		expect(view.container.querySelector('button,[role="button"]')).toBeNull();
		expect(view.container.textContent).toContain(route.short_name);
		await expect
			.poll(() => fetcher.mock.calls.map(([url]) => String(url)))
			.toContainEqual(expect.stringContaining('/alerts/njt_bus'));
	} finally {
		data.destroy();
	}
});
