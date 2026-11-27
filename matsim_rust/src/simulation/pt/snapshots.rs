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
pub struct StopEvent {
    pub vehicle: Id<InternalVehicle>,
    pub observation: StopObservation,
}

/// The changes of the forecast that snapshot `id` brings, see the [module](self) documentation.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub id: u32,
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
    next_id: u32,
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
    pub fn observe(&mut self, event: &StopEvent) {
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
    events: impl IntoIterator<Item = StopEvent>,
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
    use super::{Snapshot, SnapshotService, StopEvent, replay};
    use crate::simulation::config::{CommandLineArgs, Config};
    use crate::simulation::events::utils::read_events;
    use crate::simulation::events::{
        EventsManager, VehicleArrivesAtFacilityEvent, VehicleDepartsAtFacilityEvent,
    };
    use crate::simulation::id::Id;
    use crate::simulation::pt::driver::tests::SIX;
    use crate::simulation::pt::forecast::tests::{departure_of, two_routes};
    use crate::simulation::pt::forecast::{
        ScheduleForecast, StopEventKind, StopObservation, TripChange,
    };
    use crate::simulation::pt::schedule::TransitSimSchedule;
    use crate::simulation::pt::time_rules::StopTimes;
    use crate::simulation::scenario::prepare::prepare_for_sim::prepare_for_sim;
    use crate::simulation::scenario::transit::{DepartureIndex, StopIndexInRoute};
    use crate::simulation::scenario::{ControllerScenario, Scenario};
    use crate::simulation::time::SimTime;
    use macros::deterministic_id_test;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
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
    ) -> StopEvent {
        StopEvent {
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

    /// Replays the stop events of a run of the engine (`events`, of the scenario in `config`)
    /// like a router that applies the snapshots to the times of snapshot 0, and checks at snapshot
    /// 0 and after each snapshot, for every event not observed before its bound, that the
    /// forecast is never later than the execution, and that it is exact as long as nothing
    /// unforeseen happened: always without `disturbed`, otherwise once the bound is after the
    /// disturbed event (departure id, stop index, kind), which carries an exogenous delay that the
    /// forecast cannot know.
    fn check(config: &str, events: &str, disturbed: Option<(&str, usize, StopEventKind)>) {
        let config = Config::from_args(CommandLineArgs::new_with_path(config));
        let ticks_per_second = config.qsim().ticks_per_second;
        let mut scenario = Scenario::load(config);
        prepare_for_sim(&mut scenario).unwrap();
        let scenario: ControllerScenario = scenario.into();
        let schedule = &scenario.transit_sim_schedule;

        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut manager = EventsManager::new();
        let sink = observed.clone();
        manager.on::<VehicleArrivesAtFacilityEvent, _>(move |e| {
            sink.borrow_mut().push(StopEvent {
                vehicle: e.vehicle.clone(),
                observation: StopObservation {
                    kind: Arrival,
                    facility: e.facility.clone(),
                    time: e.time,
                },
            });
        });
        let sink = observed.clone();
        manager.on::<VehicleDepartsAtFacilityEvent, _>(move |e| {
            sink.borrow_mut().push(StopEvent {
                vehicle: e.vehicle.clone(),
                observation: StopObservation {
                    kind: Departure,
                    facility: e.facility.clone(),
                    time: e.time,
                },
            });
        });
        read_events(&mut manager, events).unwrap();
        let stop_events = observed.take();

        let departure_of_vehicle: HashMap<_, _> = schedule
            .schedule()
            .indexed_departures()
            .map(|(departure, _)| (schedule.vehicle(departure).clone(), departure))
            .collect();
        // The executed times per departure; event `2 * stop` is the arrival, `2 * stop + 1` the
        // departure.
        let mut executed: HashMap<DepartureIndex, Vec<SimTime>> = HashMap::new();
        for event in &stop_events {
            executed
                .entry(departure_of_vehicle[&event.vehicle])
                .or_default()
                .push(event.observation.time);
        }
        let name = |departure: DepartureIndex| {
            schedule
                .schedule()
                .departure(departure)
                .id
                .external()
                .to_string()
        };
        let disturbed_time = disturbed.map(|(id, stop, kind)| {
            let offset = 2 * stop + usize::from(kind == Departure);
            executed[&departure_of(schedule, id)][offset]
        });

        let mut service = SnapshotService::new(schedule, ticks_per_second, Duration::from_secs(60));
        let mut current: HashMap<DepartureIndex, Vec<StopTimes>> = schedule
            .schedule()
            .indexed_departures()
            .map(|(departure, _)| (departure, service.forecast().times(departure).to_vec()))
            .collect();

        let verify = |id: u32,
                      bound: SimTime,
                      current: &HashMap<DepartureIndex, Vec<StopTimes>>| {
            let exact = disturbed_time.is_none_or(|time| time < bound);
            for (&departure, times) in &executed {
                for (event, &actual) in times.iter().enumerate() {
                    if actual < bound {
                        continue;
                    }
                    let stop = event / 2;
                    let (kind, forecast) = if event % 2 == 0 {
                        (Arrival, current[&departure][stop].arrival)
                    } else {
                        (Departure, current[&departure][stop].departure)
                    };
                    let context = format!(
                        "snapshot {id}, departure {}, stop {stop}, {kind:?}: forecast {forecast}, \
                         execution {actual}",
                        name(departure)
                    );
                    assert!(forecast <= actual, "The forecast is later: {context}");
                    if exact {
                        assert_eq!(actual, forecast, "The forecast is not exact: {context}");
                    }
                }
            }
        };

        verify(0, SimTime::from_secs(0), &current);
        for snapshot in replay(&mut service, stop_events) {
            for (departure, change) in &snapshot.changes {
                let times = current.get_mut(departure).unwrap();
                times.truncate(change.from_stop.index());
                times.extend(change.times.iter().copied());
            }
            verify(snapshot.id, snapshot.bound, &current);
        }
    }

    const TUTORIAL_CONFIG: &str =
        "./tests/resources/pt_tutorial/pt_tutorial_schedule_based_config.yml";
    const DELAYS_CONFIG: &str = "./assets/pt_delays/pt_delays_config.yml";

    fn check_delays(case: &str, disturbed: Option<(&str, usize, StopEventKind)>) {
        check(
            DELAYS_CONFIG,
            &format!("./assets/pt_delays/expected_events_{case}/events.0.xml"),
            disturbed,
        );
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_tutorial() {
        check(
            TUTORIAL_CONFIG,
            "./tests/resources/pt_tutorial/expected_events_schedule_based/events.0.xml",
            None,
        );
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_base_case() {
        check_delays("base_case", None);
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_express_0805_late() {
        check_delays("express_0805_late", Some(("express_0805", 1, Arrival)));
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_feeder_0800_late() {
        check_delays("feeder_0800_late", Some(("feeder_0800", 1, Arrival)));
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_trunk_0815_late_2min() {
        check_delays("trunk_0815_late_2min", Some(("trunk_0815", 0, Departure)));
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_trunk_0815_late_5min() {
        check_delays("trunk_0815_late_5min", Some(("trunk_0815", 0, Departure)));
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_local_0800_late() {
        check_delays("local_0800_late", Some(("local_0800", 0, Departure)));
    }

    #[deterministic_id_test]
    fn snapshots_match_the_events_of_pt_delays_local_0800_late_before_center() {
        check_delays(
            "local_0800_late_before_center",
            Some(("local_0800", 3, Arrival)),
        );
    }
}
