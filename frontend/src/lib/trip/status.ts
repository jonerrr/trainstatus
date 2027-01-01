import type { Call, DecodedStop, DecodedTrip } from '#lib/data/decode.js';
import { sourceConfig } from '#lib/sources.js';

export interface TripStatusSummary {
	/** Human readable status string (e.g. "At 14 St-Union Sq", "Approaching Times Sq-42 St", "Not yet departed"). */
	description: string;
	/** ETA label formatted for display (e.g., "2m", "Due", "Now"), or null. */
	etaLabel: string | null;
}

export interface TripVehicleSummary {
	/** Subway consist details (e.g., "R142A · 10 cars") or bus ID (e.g., "Bus #5842"). */
	vehicleLabel: string | undefined;
	/** Schedule deviation string (e.g., "3 min late", "2 min early"). */
	deviationText: string | undefined;
	/** Color tone for deviation. */
	deviationTone: 'warning' | 'secondary' | undefined;
}

export function tripStatusSummary(
	trip: DecodedTrip,
	calls: readonly Call[],
	stopsById: ReadonlyMap<string, DecodedStop> | undefined,
	nowMs: number
): TripStatusSummary {
	// Invariant: backend RouteService and decode.ts guarantee trip calls are strictly ordered by stop_sequence.
	const upcoming = calls.filter((call) => Math.max(call.arrival, call.departure) >= nowMs);
	const nextCall = upcoming[0];
	const stopsRemaining = upcoming.length;

	const status = trip.status;

	const rawStatus = status?.status ? status.status.trim().toLowerCase().replace(/[_-]/g, ' ') : '';

	const isUnassigned = status?.assigned === false;

	let description: string;
	const isAtStop = rawStatus === 'at stop' || rawStatus === 'stopped at';
	const isApproaching = rawStatus === 'approaching' || rawStatus === 'incoming at';
	const isEnRoute =
		rawStatus === 'en route' || rawStatus === 'in transit to' || rawStatus === 'in transit';

	const targetCall = isUnassigned
		? calls[0]
		: status?.stop_id
			? (upcoming.find((call) => call.stopId === status.stop_id) ??
				calls.findLast((call) => call.stopId === status.stop_id))
			: nextCall;
	const targetStopId = isUnassigned ? targetCall?.stopId : status?.stop_id || targetCall?.stopId;
	const stopName = targetStopId ? stopsById?.get(targetStopId)?.name : undefined;

	if (isUnassigned) {
		description = stopName ? `Departs from ${stopName}` : 'Not yet departed';
	} else if (isAtStop) {
		description = stopName ? `At ${stopName}` : 'At stop';
	} else if (isApproaching) {
		description = stopName ? `Approaching ${stopName}` : 'Approaching stop';
	} else if (isEnRoute) {
		description = stopName ? `En route to ${stopName}` : 'In transit';
	} else if (rawStatus) {
		const label = rawStatus.charAt(0).toUpperCase() + rawStatus.slice(1);
		description = stopName ? `${label} ${stopName}` : label;
	} else if (stopsRemaining === 0 && calls.length > 0) {
		description = 'Trip completed';
	} else if (stopName) {
		description = `Approaching ${stopName}`;
	} else {
		description = 'In service';
	}

	let etaLabel: string | null = null;

	if (targetCall) {
		if (isAtStop) {
			const depEta = (targetCall.departure - nowMs) / 60_000;
			if (depEta > 0.5) {
				etaLabel = `${Math.round(depEta)}m`;
			} else {
				etaLabel = 'Now';
			}
		} else {
			const targetTime = targetCall.arrival >= nowMs ? targetCall.arrival : targetCall.departure;
			const eta = (targetTime - nowMs) / 60_000;
			if (eta <= 0.5) {
				etaLabel = 'Due';
			} else {
				etaLabel = `${Math.round(eta)}m`;
			}
		}
	}

	return {
		description,
		etaLabel
	};
}

export function tripVehicleSummary(trip: DecodedTrip): TripVehicleSummary {
	const cars = trip.consist_cars ?? [];
	const carCount = trip.consist?.car_count ?? cars.length;
	let vehicleLabel: string | undefined;
	if (trip.consist || cars.length > 0) {
		const model = cars[0]?.type;
		vehicleLabel = [model, carCount ? `${carCount} ${carCount === 1 ? 'car' : 'cars'}` : undefined]
			.filter(Boolean)
			.join(' · ');
	} else if (sourceConfig[trip.source].mode === 'bus' && trip.vehicle_id) {
		vehicleLabel = `Bus #${trip.vehicle_id}`;
	}

	let deviationText: string | undefined;
	let deviationTone: 'warning' | 'secondary' | undefined;
	if (trip.deviation && Math.abs(trip.deviation) > 120) {
		const mins = Math.round(Math.abs(trip.deviation) / 60);
		if (trip.deviation > 120) {
			deviationText = `${mins} min late`;
			deviationTone = 'warning';
		} else if (trip.deviation < -120) {
			deviationText = `${mins} min early`;
			deviationTone = 'secondary';
		}
	}

	return {
		vehicleLabel: vehicleLabel || undefined,
		deviationText,
		deviationTone
	};
}
