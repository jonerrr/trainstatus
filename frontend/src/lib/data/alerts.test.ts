import type { AlertsResponse, ApiAlert } from '#lib/client/index.js';

import { expect, test } from 'vitest';

import { decodeAlerts } from './alerts.js';

test('alerts render inline icons for html only, appear once per route, and do not mutate input', () => {
	const alert: ApiAlert = {
		id: 'alert-1',
		updated_at: 100,
		header: { html: true, text: '[A] delay' },
		description: { text: '[A] unchanged' },
		entities: [
			{ route_id: '87', sort_order: 1 },
			{ route_id: '87', stop_id: '100', sort_order: 2 }
		]
	};
	const body: AlertsResponse = { source: 'njt_bus', alerts: [alert] };
	const decoded = decodeAlerts(body);
	expect(decoded.byRoute.get('87')).toHaveLength(1);
	expect(decoded.alerts[0].header?.text).toContain('<svg');
	expect(decoded.alerts[0].description?.text).toBe('[A] unchanged');
	expect(alert.header?.text).toBe('[A] delay');
});
