use std::sync::Arc;

use gtfs_structures::Exception;
use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};

use crate::network::schedule::{ScheduledStopTime, ScheduledTrip, TripTemplate};

pub fn expand_gtfs(
    gtfs: &gtfs_structures::Gtfs,
    at: Timestamp,
    tz: &TimeZone,
    mut prepare: impl FnMut(&mut TripTemplate),
) -> Vec<ScheduledTrip> {
    let today = at.to_zoned_datetime(tz.clone()).date();
    let dates = [today.yesterday().ok(), Some(today), today.tomorrow().ok()];

    let mut scheduled_trips = Vec::new();

    for trip in gtfs.trips.values() {
        let Some(start_seconds) = trip
            .stop_times
            .first()
            .and_then(|stop| stop.arrival_time.or(stop.departure_time))
        else {
            continue;
        };
        let eligible = dates.map(|date| {
            date.filter(|date| {
                runs_on_date(&trip.service_id, *date, gtfs)
                    && gtfs_datetime(*date, start_seconds, tz).is_some()
            })
        });
        if eligible.iter().all(Option::is_none) {
            continue;
        }
        let stop_times = trip
            .stop_times
            .iter()
            .filter_map(|st| {
                Some(ScheduledStopTime {
                    stop_id: st.stop.id.clone(),
                    arrival: st.arrival_time?,
                    departure: st.departure_time?,
                    stop_sequence: u16::try_from(st.stop_sequence).ok()?,
                })
            })
            .collect();
        let mut template = TripTemplate {
            trip_id: trip.id.clone(),
            route_id: trip.route_id.clone(),
            headsign: trip.trip_headsign.clone().unwrap_or_default(),
            direction_id: trip.direction_id.map(|d| d as i16).unwrap_or(0),
            start_seconds,
            stop_times,
        };
        prepare(&mut template);
        let template = Arc::new(template);
        for date in eligible.into_iter().flatten() {
            scheduled_trips.push(ScheduledTrip {
                template: Arc::clone(&template),
                start_date: date,
            });
        }
    }

    scheduled_trips
}

fn runs_on_date(service_id: &str, date: Date, gtfs: &gtfs_structures::Gtfs) -> bool {
    let calendar = gtfs.calendar.get(service_id);
    let calendar_dates = gtfs.calendar_dates.get(service_id);

    let mut runs = false;

    if let Some(cal) = calendar
        && date >= cal.start_date
        && date <= cal.end_date
    {
        runs = cal.valid_weekday(date);
    }

    if let Some(dates) = calendar_dates {
        for cd in dates {
            if cd.date == date {
                match cd.exception_type {
                    Exception::Added => runs = true,
                    Exception::Deleted => runs = false,
                }
            }
        }
    }

    runs
}

/// GTFS elapsed seconds are measured from service-day noon minus twelve hours.
pub fn gtfs_datetime(date: Date, elapsed_seconds: u32, tz: &TimeZone) -> Option<Timestamp> {
    let noon = tz
        .to_ambiguous_timestamp(date.at(12, 0, 0, 0))
        .unambiguous()
        .ok()?;
    noon.checked_add(SignedDuration::from_secs(
        i64::from(elapsed_seconds) - 43_200,
    ))
    .ok()
}

#[cfg(test)]
#[path = "tests/expansion.rs"]
mod tests;
