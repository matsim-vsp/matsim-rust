//! Snapshots of the forecast of the transit schedule at multiples of an interval Δ.
//!
//! Snapshot 0 is the forecast of the schedule, before anything is observed
//! ([`SnapshotService::forecast`] after [`SnapshotService::new`]). Snapshot `k >= 1` has the bound `k * Δ`
//! and contains the stop events with a time before its bound: an event at exactly `k * Δ` belongs
//! to snapshot `k + 1`. The first event of a trip that is not observed yet is forecast at the
//! bound at the earliest, see [`forecast`](super::forecast).
//!
//! The changes of snapshot `k` are the departures whose forecast times differ from those of
//! snapshot `k - 1`, each from the first stop that changed to the end of its route. Snapshots
//! without changes are empty.

use crate::simulation::id::Id;
use crate::simulation::pt::forecast::{ScheduleForecast, StopObservation, TripChange};
use crate::simulation::pt::schedule::TransitSimSchedule;
use crate::simulation::scenario::transit::DepartureIndex;
use crate::simulation::scenario::vehicles::InternalVehicle;
use crate::simulation::time::SimTime;
use nohash_hasher::IntMap;
use std::time::Duration;

/// An arrival at or a departure from a stop, as `VehicleArrivesAtFacilityEvent` and
/// `VehicleDepartsAtFacilityEvent` report it.
#[derive(Debug, Clone, PartialEq)]
pub struct TransitStopEvent {
    pub vehicle: Id<InternalVehicle>,
    pub observation: StopObservation,
}

/// The id of a snapshot within an iteration: 0 is the forecast of the schedule, snapshot `k >= 1`
/// has the bound `k * Δ`.
pub type SnapshotId = u32;

/// The changes of the forecast that snapshot `id` brings, see the [module](self) documentation.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub bound: SimTime,
    pub changes: Vec<(DepartureIndex, TripChange)>,
}

/// The forecast of the schedule and the snapshots taken from it, one after the other.
pub struct SnapshotService {
    forecast: ScheduleForecast,
    /// The departure that each vehicle serves.
    departures_by_vehicle: IntMap<Id<InternalVehicle>, DepartureIndex>,
    interval: Duration,
    /// The id of the next snapshot to close.
    next_id: SnapshotId,
}

impl SnapshotService {
    /// Snapshot 0 of `schedule`; the next snapshot to close has id 1.
    ///
    /// Panics if `interval` is zero or if a vehicle serves several departures.
    pub fn new(schedule: &TransitSimSchedule, ticks_per_second: u32, interval: Duration) -> Self {
        assert!(
            !interval.is_zero(),
            "The snapshot interval must not be zero."
        );
        let mut departures = IntMap::default();
        for (departure, _) in schedule.schedule().indexed_departures() {
            let vehicle = schedule.vehicle(departure).clone();
            if let Some(other) = departures.insert(vehicle.clone(), departure) {
                panic!(
                    "Vehicle {} serves the departures {:?} and {:?}, but snapshots need one \
                     vehicle per departure to assign the events.",
                    vehicle.external(),
                    other,
                    departure
                );
            }
        }
        Self {
            forecast: ScheduleForecast::new(schedule, ticks_per_second),
            departures_by_vehicle: departures,
            interval,
            next_id: 1,
        }
    }

    /// The current forecast: snapshot 0 before the first [`Self::close`], afterwards that of the
    /// last closed snapshot.
    pub fn forecast(&self) -> &ScheduleForecast {
        &self.forecast
    }

    /// The bound of the next snapshot to close: its id times the interval.
    pub fn next_bound(&self) -> SimTime {
        SimTime::from_duration(self.interval * self.next_id)
    }

    /// Records a stop event of the next snapshot, i.e. before [`Self::next_bound`].
    ///
    /// Panics if the event belongs to a later snapshot or if its vehicle serves no departure.
    pub fn observe(&mut self, event: &TransitStopEvent) {
        let bound = self.next_bound();
        assert!(
            event.observation.time < bound,
            "An event at {} is not before the bound {} of snapshot {} and belongs to a later \
             snapshot.",
            event.observation.time,
            bound,
            self.next_id
        );
        let departure = *self
            .departures_by_vehicle
            .get(&event.vehicle)
            .unwrap_or_else(|| panic!("Vehicle {} serves no departure.", event.vehicle.external()));
        self.forecast.observe(departure, &event.observation);
    }

    /// Closes the next snapshot with the events observed so far and returns its changes.
    pub fn close(&mut self) -> Snapshot {
        let bound = self.next_bound();
        let changes = self.forecast.update(bound);
        let snapshot = Snapshot {
            id: self.next_id,
            bound,
            changes,
        };
        self.next_id += 1;
        snapshot
    }
}

/// Feeds `events` to `snapshots` and returns the snapshots that they span, from the next one to
/// close up to the one that contains the last event. Snapshots without changes are included. The
/// caller reads snapshot 0 from [`SnapshotService::forecast`] before the call. Without events, there is
/// no snapshot.
///
/// Panics if the events are not sorted by time.
pub fn replay(
    snapshots: &mut SnapshotService,
    events: impl IntoIterator<Item = TransitStopEvent>,
) -> Vec<Snapshot> {
    let mut closed = Vec::new();
    let mut last = None;
    for event in events {
        let time = event.observation.time;
        if let Some(last) = last {
            assert!(
                time >= last,
                "The events are not sorted by time: an event at {time} follows one at {last}."
            );
        }
        last = Some(time);
        while snapshots.next_bound() <= time {
            closed.push(snapshots.close());
        }
        snapshots.observe(&event);
    }
    if last.is_some() {
        closed.push(snapshots.close());
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::{Snapshot, SnapshotService, TransitStopEvent, replay};
    use crate::simulation::id::Id;
    use crate::simulation::pt::driver::tests::SIX;
    use crate::simulation::pt::forecast::tests::{departure_of, two_routes};
    use crate::simulation::pt::forecast::{
        ScheduleForecast, StopEventKind, StopObservation, TripChange,
    };
    use crate::simulation::pt::schedule::TransitSimSchedule;
    use crate::simulation::pt::time_rules::StopTimes;
    use crate::simulation::scenario::transit::StopIndexInRoute;
    use crate::simulation::time::SimTime;
    use macros::deterministic_id_test;
    use std::time::Duration;

    use StopEventKind::{Arrival, Departure};

    fn t(seconds: u64) -> SimTime {
        SimTime::from_secs(SIX + seconds)
    }

    fn times(times: &[(u64, u64)]) -> Vec<StopTimes> {
        times
            .iter()
            .map(|&(arrival, departure)| StopTimes {
                arrival: t(arrival),
                departure: t(departure),
            })
            .collect()
    }

    fn event(
        schedule: &TransitSimSchedule,
        id: &str,
        kind: StopEventKind,
        facility: &str,
        seconds: u64,
    ) -> TransitStopEvent {
        TransitStopEvent {
            vehicle: schedule.vehicle(departure_of(schedule, id)).clone(),
            observation: StopObservation {
                kind,
                facility: Id::get_from_ext(facility),
                time: t(seconds),
            },
        }
    }

    fn snapshots(schedule: &TransitSimSchedule) -> SnapshotService {
        SnapshotService::new(schedule, 1, Duration::from_secs(300))
    }

    #[deterministic_id_test]
    fn the_schedule_forecast_covers_all_routes() {
        let schedule = two_routes();
        let forecast = ScheduleForecast::new(&schedule, 1);
        let expected = [
            ("b", [(0, 0), (300, 360), (600, 600)]),
            ("a", [(300, 300), (600, 660), (900, 900)]),
            ("c", [(600, 600), (900, 960), (1200, 1200)]),
            ("x", [(3600, 3600), (3900, 3960), (4200, 4200)]),
        ];
        for (id, expected) in expected {
            assert_eq!(
                times(&expected),
                forecast.times(departure_of(&schedule, id)),
                "departure {id}"
            );
        }
    }

    #[deterministic_id_test]
    fn replay_with_an_interval_of_300_seconds() {
        let schedule = two_routes();
        let mut snapshots = snapshots(&schedule);
        let events = vec![
            event(&schedule, "b", Arrival, "1", 0),
            event(&schedule, "a", Arrival, "1", 300),
            event(&schedule, "c", Arrival, "1", 600),
            event(&schedule, "b", Departure, "1", 700),
            event(&schedule, "a", Departure, "1", 701),
            event(&schedule, "c", Departure, "1", 701),
        ];
        let result = replay(&mut snapshots, events);

        assert_eq!(75, result.len());
        for (position, snapshot) in result.iter().enumerate() {
            let id = position as u32 + 1;
            assert_eq!(id, snapshot.id);
            assert_eq!(SimTime::from_secs(300 * id as u64), snapshot.bound);
            if id <= 72 {
                assert!(snapshot.changes.is_empty(), "snapshot {id}");
            }
        }

        let change = |id: &str, from: u32, expected: &[(u64, u64)]| {
            (
                departure_of(&schedule, id),
                TripChange {
                    from_stop: StopIndexInRoute::new(from),
                    times: times(expected),
                },
            )
        };
        let expected = [
            (
                73,
                vec![
                    change("b", 0, &[(0, 300), (600, 600), (840, 840)]),
                    change("a", 0, &[(300, 301), (601, 660), (900, 900)]),
                ],
            ),
            (
                74,
                vec![
                    change("b", 0, &[(0, 600), (900, 900), (1140, 1140)]),
                    change("a", 0, &[(300, 601), (901, 901), (1141, 1141)]),
                    change("c", 0, &[(600, 601), (901, 960), (1200, 1200)]),
                ],
            ),
            (
                75,
                vec![
                    change("b", 0, &[(0, 700), (1000, 1000), (1240, 1240)]),
                    change("a", 0, &[(300, 701), (1001, 1001), (1241, 1241)]),
                    change("c", 0, &[(600, 701), (1001, 1001), (1241, 1241)]),
                ],
            ),
        ];
        for (id, changes) in expected {
            let snapshot: &Snapshot = &result[id as usize - 1];
            assert_eq!(changes, snapshot.changes, "snapshot {id}");
        }
    }

    #[deterministic_id_test]
    #[should_panic(expected = "belongs to a later snapshot")]
    fn an_event_at_the_bound_panics() {
        let schedule = two_routes();
        let mut snapshots = snapshots(&schedule);
        let mut event = event(&schedule, "b", Arrival, "1", 0);
        event.observation.time = snapshots.next_bound();
        snapshots.observe(&event);
    }

    #[deterministic_id_test]
    #[should_panic(expected = "serves no departure")]
    fn an_unknown_vehicle_panics() {
        let schedule = two_routes();
        let mut snapshots = snapshots(&schedule);
        let mut event = event(&schedule, "b", Arrival, "1", 0);
        event.vehicle = Id::create("unknown");
        // before the bound of the first snapshot
        event.observation.time = SimTime::from_secs(1);
        snapshots.observe(&event);
    }

    #[deterministic_id_test]
    #[should_panic(expected = "not sorted")]
    fn unsorted_events_panic() {
        let schedule = two_routes();
        let mut snapshots = snapshots(&schedule);
        replay(
            &mut snapshots,
            vec![
                event(&schedule, "a", Arrival, "1", 300),
                event(&schedule, "b", Arrival, "1", 0),
            ],
        );
    }
}
