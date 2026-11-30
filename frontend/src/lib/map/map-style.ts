import { addProtocol, type StyleSpecification } from 'maplibre-gl';
import { Protocol } from 'pmtiles';

import darkMatter from './dark-matter.json';

let protocolRegistered = false;

/** Register the `pmtiles://` protocol handler once per browser session. */
export function registerPmtilesProtocol() {
	if (protocolRegistered) return;
	const protocol = new Protocol();
	addProtocol('pmtiles', protocol.tile);
	protocolRegistered = true;
}

/** Build the MapLibre style with origin-qualified PMTiles and static glyph URLs. */
export function buildMapStyle(origin: string): StyleSpecification {
	const base = darkMatter as unknown as StyleSpecification;
	const basemapSource = base.sources.basemap;
	if (!basemapSource || basemapSource.type !== 'vector') {
		throw new Error('dark-matter style is missing vector basemap source');
	}
	return {
		...base,
		glyphs: `${origin}/api/map/glyphs/{fontstack}/{range}.pbf`,
		sources: {
			...base.sources,
			basemap: {
				...basemapSource,
				url: `pmtiles://${origin}/api/map/basemap.pmtiles`,
				attribution:
					'<a href="https://openmaptiles.org/" target="_blank" rel="noopener">&copy; OpenMapTiles</a> ' +
					'<a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">&copy; OpenStreetMap contributors</a>'
			}
		}
	};
}
