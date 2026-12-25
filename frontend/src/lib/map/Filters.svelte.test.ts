import { page } from '#lib/test/page.svelte.js';

import { expect, test } from 'vitest';
import { render } from 'vitest-browser-svelte';
import { userEvent } from 'vitest/browser';

import Filters from './Filters.svelte';
import { MapFilters } from './filters.svelte';

test('filters leave the map non-modal and dismiss on Escape with focus restoration', async () => {
	const { getByRole } = await render(Filters, { filters: new MapFilters() });
	const trigger = getByRole('button', { name: 'Filters', exact: true });
	await trigger.click();
	const panel = document.querySelector('#map-filter-panel')!;
	expect(panel.getAttribute('aria-modal')).not.toBe('true');
	await userEvent.keyboard('{Escape}');
	expect(document.querySelector('#map-filter-panel')).toBeNull();
	expect(document.activeElement).toBe(trigger.element());
});

test('source filters follow layout availability while preserving hidden choices', async () => {
	page.data.selectedSources = ['mta_subway', 'mta_bus'];
	const filters = new MapFilters();
	const view = await render(Filters, { filters });
	await view.getByRole('button', { name: 'Filters', exact: true }).click();
	await view.getByRole('button', { name: 'Hide MTA Bus' }).click();
	await expect
		.element(view.getByRole('button', { name: 'Show MTA Bus' }))
		.toHaveAttribute('aria-pressed', 'false');
	await expect.element(view.getByLabelText('1 active filters')).toBeVisible();

	page.data.selectedSources = ['mta_bus', 'njt_bus'];
	await expect
		.element(view.getByRole('button', { name: 'Hide NJT Bus' }))
		.toHaveAttribute('aria-pressed', 'true');
	await expect
		.element(view.getByRole('button', { name: 'Show MTA Bus' }))
		.toHaveAttribute('aria-pressed', 'false');
	await expect.element(view.getByLabelText('1 active filters')).toBeVisible();
	await view.getByRole('button', { name: 'Reset filters' }).click();
	await expect
		.element(view.getByRole('button', { name: 'Hide MTA Bus' }))
		.toHaveAttribute('aria-pressed', 'true');
	await expect.element(view.getByRole('button', { name: 'Reset filters' })).toBeDisabled();
	await view.unmount();
});
