import { readdir, readFile } from 'node:fs/promises';
import { parse } from 'node:path';
import { describe, expect, it, vi } from 'vitest';

import { buildMapStyle, registerPmtilesProtocol } from './map-style';

const maplibreMocks = vi.hoisted(() => ({
	addProtocol: vi.fn(),
	removeProtocol: vi.fn()
}));

vi.mock('maplibre-gl', () => maplibreMocks);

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

	it('registers a fresh PMTiles protocol per mount and ignores stale cleanups', () => {
		maplibreMocks.addProtocol.mockClear();
		maplibreMocks.removeProtocol.mockClear();

		const unregisterFirst = registerPmtilesProtocol();
		const firstHandler = maplibreMocks.addProtocol.mock.calls[0]?.[1];
		const unregisterSecond = registerPmtilesProtocol();
		const secondHandler = maplibreMocks.addProtocol.mock.calls[1]?.[1];

		expect(maplibreMocks.addProtocol).toHaveBeenCalledTimes(2);
		expect(firstHandler).not.toBe(secondHandler);

		unregisterFirst();
		expect(maplibreMocks.removeProtocol).not.toHaveBeenCalled();

		unregisterSecond();
		expect(maplibreMocks.removeProtocol).toHaveBeenCalledOnce();
		expect(maplibreMocks.removeProtocol).toHaveBeenCalledWith('pmtiles');
	});
});
