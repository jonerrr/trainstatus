import type { ApiAlert } from '#lib/client/index.js';

import { expect, test } from 'vitest';

import { decodeAlerts } from './alerts.js';

test('alerts render inline icons for html only, appear once per route, and do not mutate input', () => {
	const alert: ApiAlert = {
		id: 'alert-1',
		original_id: 'provider-1',
		data: { source: 'njt_bus' },
		created_at: 100,
		updated_at: 100,
		start_time: 50,
		translations: [
			{ section: 'header', language: 'en', format: 'html', text: '[A] delay' },
			{ section: 'description', language: 'en', format: 'plain', text: '[A] unchanged' }
		],
		entities: [
			{ route_id: '87', sort_order: 1 },
			{ route_id: '87', stop_id: '100', sort_order: 2 }
		]
	};
	const decoded = decodeAlerts([alert]);
	expect(decoded.byRoute.get('87')).toHaveLength(1);
	expect(decoded.alerts[0].translations[0].text).toContain('<svg');
	expect(decoded.alerts[0].translations[1].text).toBe('[A] unchanged');
	expect(alert.translations[0].text).toBe('[A] delay');
});
