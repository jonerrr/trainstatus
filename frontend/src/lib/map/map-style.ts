import { addProtocol, removeProtocol, type StyleSpecification } from 'maplibre-gl';
import { Protocol } from 'pmtiles';

import darkMatter from './dark-matter.json';

let activeProtocol: Protocol | null = null;

/** Register a fresh `pmtiles://` protocol handler for a map mount and return its cleanup. */
export function registerPmtilesProtocol(): () => void {
	const protocol = new Protocol();
	addProtocol('pmtiles', protocol.tile);
	activeProtocol = protocol;
	return () => {
		if (activeProtocol === protocol) {
			removeProtocol('pmtiles');
			activeProtocol = null;
		}
	};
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
