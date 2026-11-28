import { readdir, readFile } from 'node:fs/promises';
import { parse } from 'node:path';
import { describe, expect, it } from 'vitest';

import { buildMapStyle } from './map-style';

interface StyleLayer {
	id: string;
	type: string;
	source?: string;
	minzoom?: number;
	'source-layer'?: string;
	layout?: {
		'icon-image'?: unknown;
		'text-font'?: string[];
	};
}

const stylePath = new URL('./dark-matter.json', import.meta.url);
const fontStacksPath = new URL('../../../../geo/font-stacks.json', import.meta.url);
const rawStyle = JSON.parse(await readFile(stylePath, 'utf8')) as {
	sprite?: unknown;
	sources: Record<string, { type: string; url?: string; encoding?: string }>;
	glyphs?: string;
	layers: StyleLayer[];
};
const fontStacks = JSON.parse(await readFile(fontStacksPath, 'utf8')) as Record<string, string[]>;
const layersById = new Map(rawStyle.layers.map((layer) => [layer.id, layer]));

describe('transit-first basemap style', () => {
	it('builds glyph stacks from bundled font filename stems', async () => {
		const fonts = await readdir(new URL('../../../../geo/fonts/', import.meta.url));
		const stems = new Set(fonts.map((font) => parse(font).name));
		for (const [stack, members] of Object.entries(fontStacks)) {
			expect(
				members.filter((font) => !stems.has(font)),
				stack
			).toEqual([]);
		}
	});

	it('has unique layer ids and preserves transit ordering anchors', () => {
		const ids = rawStyle.layers.map((layer) => layer.id);
		expect(new Set(ids).size).toBe(ids.length);

		const anchors = ['waterway_label', 'watername_ocean', 'place_hamlet'];
		const anchorIndexes = anchors.map((id) => ids.indexOf(id));
		expect(anchorIndexes.every((index) => index >= 0)).toBe(true);
		expect(anchorIndexes).toEqual(anchorIndexes.toSorted((a, b) => a - b));
	});

	it('excludes detail that competes with transit information', () => {
		for (const id of [
			'landcover',
			'landuse_residential',
			'landuse',
			'tunnel_rail',
			'tunnel_rail_dash',
			'rail',
			'rail_dash',
			'building',
			'building-top',
			'poi_stadium',
			'poi_park',
			'housenumber'
		]) {
			expect(layersById.has(id), `${id} should be removed`).toBe(false);
		}
	});

	it('keeps building clutter out and restores street labels only at close zoom', () => {
		const competingLayers = rawStyle.layers.filter((layer) => {
			const identity = `${layer.id} ${layer['source-layer'] ?? ''}`.toLowerCase();
			return /building|housenumber/.test(identity);
		});

		expect(competingLayers.map((layer) => layer.id)).toEqual([]);
		const streets = rawStyle.layers.filter(
			(layer) => layer['source-layer'] === 'transportation_name'
		);
		expect(streets.length).toBeGreaterThan(0);
		expect(streets.every((layer) => (layer.minzoom ?? 0) >= 16)).toBe(true);
	});

	it('defers local street geometry until useful zooms', () => {
		for (const id of [
			'tunnel_minor_case',
			'tunnel_minor_fill',
			'road_minor_case',
			'road_minor_fill',
			'bridge_minor_case',
			'bridge_minor_fill'
		]) {
			expect(layersById.get(id)?.minzoom, id).toBe(15);
		}

		for (const id of [
			'tunnel_service_case',
			'tunnel_service_fill',
			'tunnel_path',
			'road_service_case',
			'road_service_fill',
			'road_path',
			'bridge_service_case',
			'bridge_service_fill',
			'bridge_path'
		]) {
			expect(layersById.get(id)?.minzoom, id).toBe(17);
		}
	});

	it('targets PMTiles MLT and pre-combined static glyphs without sprites', () => {
		expect(rawStyle.sprite).toBeUndefined();
		for (const layer of rawStyle.layers) {
			expect(layer.layout?.['icon-image'], layer.id).toBeUndefined();
			const fonts = layer.layout?.['text-font'];
			if (fonts) {
				expect(fonts, layer.id).toHaveLength(1);
				expect(Object.hasOwn(fontStacks, fonts[0]), `${layer.id}: ${fonts[0]}`).toBe(true);
			}
		}

		const built = buildMapStyle('https://trainstat.us');
		expect(built.glyphs).toBe('https://trainstat.us/api/map/glyphs/{fontstack}/{range}.pbf');
		expect(built.sources.basemap).toMatchObject({
			type: 'vector',
			encoding: 'mlt',
			url: 'pmtiles://https://trainstat.us/api/map/basemap.pmtiles',
			attribution: expect.stringMatching(/OpenMapTiles.*OpenStreetMap contributors/)
		});
	});
});
