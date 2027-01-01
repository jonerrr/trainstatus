import { describe, expect, it } from 'vitest';

import { parseSources } from './source-preferences.svelte';

describe('parseSources', () => {
	it('falls back to subway and bus when the value is missing or blank', () => {
		expect(parseSources(null)).toEqual(['mta_subway', 'mta_bus']);
		expect(parseSources(undefined)).toEqual(['mta_subway', 'mta_bus']);
		expect(parseSources('')).toEqual(['mta_subway', 'mta_bus']);
		expect(parseSources('   ')).toEqual(['mta_subway', 'mta_bus']);
	});

	it('keeps valid sources and drops unknown tokens', () => {
		expect(parseSources('njt_bus, mta_subway')).toEqual(['njt_bus', 'mta_subway']);
		expect(parseSources('mta_bus, nope')).toEqual(['mta_bus']);
	});

	it('falls back to subway and bus when every token is invalid', () => {
		expect(parseSources('nope,also-invalid')).toEqual(['mta_subway', 'mta_bus']);
	});
});
