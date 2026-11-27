//! The forecast of the stop times of one departure, from its schedule and the arrivals and
//! departures observed so far. It uses the same rules as the drivers
//! ([`time_rules`](super::time_rules)), so that it matches the execution when nothing unforeseen
//! happens.
//!
//! The forecast knows only observed events, never the delays that a driver may have drawn
//! beforehand. The next event that is not observed yet lies at the bound of the snapshot at the
//! earliest, since a snapshot contains the events before its bound. The forecast raises it to the
//! bound and carries the following stops on with the time rules.
//!
//! The rules of the transit engine about the order of vehicles within a route (predecessors) are
//! not considered yet.

use crate::simulation::id::Id;
use crate::simulation::pt::schedule::TransitSimSchedule;
use crate::simulation::pt::time_rules::{
    StopTimes, apply_stop_time_constraints, next_arrival, scheduled_times,
};
use crate::simulation::scenario::transit::{DepartureIndex, StopIndexInRoute, TransitStopFacility};
use crate::simulation::time::{SimClock, SimTime};

/// Whether a vehicle arrives at a stop or departs from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopEventKind {
    Arrival,
    Departure,
}

/// An observed arrival or departure of the vehicle of a departure, from
/// `VehicleArrivesAtFacilityEvent` or `VehicleDepartsAtFacilityEvent`.
#[derive(Debug, Clone, PartialEq)]
pub struct StopObservation {
    pub kind: StopEventKind,
    pub facility: Id<TransitStopFacility>,
    pub time: SimTime,
}

/// The times of a departure from the stop at position `from_stop` of its route to its end, after
/// they changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TripChange {
    pub from_stop: StopIndexInRoute,
    pub times: Vec<StopTimes>,
}

/// The forecast of the arrivals and departures of one departure, from its schedule and the
/// observed events, with the time rules of the drivers ([`time_rules`](super::time_rules)).
pub struct TripForecast {
    departure: DepartureIndex,
    /// When the driver starts the departure: its departure time.
    start_time: SimTime,
    stops: Vec<Id<TransitStopFacility>>,
    scheduled_times: Vec<StopTimes>,
    clock: SimClock,
    /// The observed events in the order of the trip: arrival at stop 0, departure from stop 0,
    /// arrival at stop 1, and so on.
    observed_times: Vec<SimTime>,
    /// The current forecast, one entry per stop; observed events have their observed time.
    forecast_times: Vec<StopTimes>,
}

impl TripForecast {
    /// The forecast of `departure` before anything is observed: its schedule with the time rules
    /// of the drivers (snapshot 0).
    pub fn new(
        schedule: &TransitSimSchedule,
        departure: DepartureIndex,
        ticks_per_second: u32,
    ) -> Self {
        let transit = schedule.schedule();
        let scheduled_departure = transit.departure(departure);
        let route = transit.route(transit.departure_route(departure));
        let mut forecast = Self {
            departure,
            start_time: scheduled_departure.departure_time,
            stops: route.stop_facilities.clone(),
            scheduled_times: route
                .stops
                .iter()
                .map(|stop| scheduled_times(scheduled_departure, stop))
                .collect(),
            clock: SimClock::new(ticks_per_second),
            observed_times: Vec::new(),
            forecast_times: Vec::new(),
        };
        forecast.forecast_times = forecast.compute(SimTime::default());
        forecast
    }

    /// The departure that is forecast.
    pub fn departure(&self) -> DepartureIndex {
        self.departure
    }

    /// The current forecast, one entry per stop of the route.
    pub fn times(&self) -> &[StopTimes] {
        &self.forecast_times
    }

    /// Records the next observed event of the trip. It does not change the forecast until
    /// [`Self::update`].
    pub fn observe(&mut self, observation: &StopObservation) {
        let event = self.observed_times.len();
        assert!(
            event < 2 * self.stops.len(),
            "Departure {:?} has already observed all {} events of its trip.",
            self.departure,
            2 * self.stops.len()
        );
        let stop = event / 2;
        let expected = if event % 2 == 0 {
            StopEventKind::Arrival
        } else {
            StopEventKind::Departure
        };
        assert_eq!(
            expected, observation.kind,
            "Departure {:?} expects {:?} at stop {}, but observed {:?}.",
            self.departure, expected, stop, observation.kind
        );
        assert_eq!(
            self.stops[stop],
            observation.facility,
            "Departure {:?} expects an event at facility {} (stop {}), but observed one at {}.",
            self.departure,
            self.stops[stop].external(),
            stop,
            observation.facility.external()
        );
        if let Some(&last) = self.observed_times.last() {
            assert!(
                observation.time >= last,
                "Departure {:?} observed an event at stop {} at {}, before the previous event at {}.",
                self.departure,
                stop,
                observation.time,
                last
            );
        }
        self.observed_times.push(observation.time);
    }

    /// Recomputes the forecast for the snapshot with `bound`, which contains the events before
    /// it. Returns the change against the previous forecast, if there is one.
    pub fn update(&mut self, bound: SimTime) -> Option<TripChange> {
        if let Some(&last) = self.observed_times.last() {
            assert!(
                last < bound,
                "Departure {:?} observed an event at {}, which is not before the bound {} \
                 and belongs to a later snapshot.",
                self.departure,
                last,
                bound
            );
        }
        let new = self.compute(bound);
        let first_index = new
            .iter()
            .zip(&self.forecast_times)
            .position(|(new, old)| new != old);
        self.forecast_times = new;
        first_index.map(|from| TripChange {
            from_stop: StopIndexInRoute::new(
                u32::try_from(from).expect("A route has at most u32::MAX stops."),
            ),
            times: self.forecast_times[from..].to_vec(),
        })
    }

    /// The times of all stops: observed events as observed, the others by the rules of the
    /// drivers. The first event that is not observed is at `bound` at the earliest.
    fn compute(&self, bound: SimTime) -> Vec<StopTimes> {
        let observed_count = self.observed_times.len();
        // The time of the event `event`, given the time that the rules give for it.
        let event_time = |event: usize, rule: SimTime| {
            if event < observed_count {
                self.observed_times[event]
            } else if event == observed_count {
                rule.max(bound)
            } else {
                rule
            }
        };
        let mut times: Vec<StopTimes> = Vec::with_capacity(self.stops.len());
        for (stop, scheduled) in self.scheduled_times.iter().enumerate() {
            let arrival_rule = if stop == 0 {
                // the arrival rule is applied if there is no observed arrival yet.
                // So take the one the driver would apply.
                apply_stop_time_constraints(*scheduled, self.start_time).arrival
            } else {
                let previous = &times[stop - 1];
                let earliest = self
                    .clock
                    .tick_to_time(self.clock.time_to_tick(previous.departure).next());
                next_arrival(
                    self.scheduled_times[stop - 1].departure,
                    previous.departure,
                    scheduled.arrival,
                    earliest,
                )
            };

            let arrival = event_time(2 * stop, arrival_rule);
            // Like `PlannedDriver::notify_stop_arrived`.
            let departure_rule = apply_stop_time_constraints(*scheduled, arrival).departure;
            let departure = event_time(2 * stop + 1, departure_rule);
            times.push(StopTimes { arrival, departure });
        }
        times
    }
}

#[cfg(test)]
mod tests {
    use super::{StopEventKind, StopObservation, TripChange, TripForecast};
    use crate::simulation::agents::agent::TransitDriverAgent;
    use crate::simulation::id::Id;
    use crate::simulation::pt::driver::PlannedDriver;
    use crate::simulation::pt::driver::tests::{SIX, arrived, departed, tutorial_departure_with};
    use crate::simulation::pt::time_rules::StopTimes;
    use crate::simulation::scenario::transit::StopIndexInRoute;
    use crate::simulation::time::SimTime;
    use macros::deterministic_id_test;

    use StopEventKind::{Arrival, Departure};

    fn t(seconds: u64) -> SimTime {
        SimTime::from_secs(SIX + seconds)
    }

    fn obs(kind: StopEventKind, facility: &str, seconds: u64) -> StopObservation {
        StopObservation {
            kind,
            facility: Id::get_from_ext(facility),
            time: t(seconds),
        }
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

    fn forecast() -> TripForecast {
        let (schedule, index) = tutorial_departure_with(|_| {});
        TripForecast::new(&schedule, index, 1)
    }

    /// Observes the arrival and the departure at the stop facility `facility` ("1", "2a" or "3"),
    /// those that are given.
    fn observe_stop(
        forecast: &mut TripForecast,
        facility: &str,
        arrival: Option<u64>,
        departure: Option<u64>,
    ) {
        if let Some(arrival) = arrival {
            forecast.observe(&obs(Arrival, facility, arrival));
        }
        if let Some(departure) = departure {
            forecast.observe(&obs(Departure, facility, departure));
        }
    }

    fn change(from_stop: u32, expected: &[(u64, u64)]) -> Option<TripChange> {
        Some(TripChange {
            from_stop: StopIndexInRoute::new(from_stop),
            times: times(expected),
        })
    }

    #[deterministic_id_test]
    fn snapshot_zero_equals_the_driver() {
        let (schedule, index) = tutorial_departure_with(|_| {});
        let forecast = TripForecast::new(&schedule, index, 1);
        assert_eq!(index, forecast.departure());

        let driver =
            &mut (Box::new(PlannedDriver::new(&schedule, index, t(0))) as TransitDriverAgent);
        let mut driven = Vec::new();
        for stop in 0..3 {
            let arrival = driver.next_time();
            arrived(driver, arrival.as_secs());
            let departure = driver.next_time();
            driven.push(StopTimes { arrival, departure });
            if stop < 2 {
                departed(driver, departure.as_secs());
            }
        }
        assert_eq!(driven, forecast.times());
        assert_eq!(times(&[(0, 0), (200, 240), (540, 540)]), forecast.times());
    }

    #[deterministic_id_test]
    fn a_late_departure_is_carried_on() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(60));
        assert_eq!(
            change(0, &[(0, 60), (260, 260), (560, 560)]),
            forecast.update(t(61))
        );
    }

    #[deterministic_id_test]
    fn a_halt_absorbs_the_delay() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(30));
        assert_eq!(
            change(0, &[(0, 30), (230, 240), (540, 540)]),
            forecast.update(t(31))
        );
    }

    #[deterministic_id_test]
    fn a_punctual_trip_does_not_change() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(None, forecast.update(t(100)));
    }

    #[deterministic_id_test]
    fn an_overdue_arrival_is_raised_to_the_bound() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(
            change(1, &[(400, 400), (700, 700)]),
            forecast.update(t(400))
        );
    }

    #[deterministic_id_test]
    fn an_overdue_departure_is_raised_to_the_bound() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        observe_stop(&mut forecast, "2a", Some(200), None);
        assert_eq!(
            change(1, &[(200, 250), (550, 550)]),
            forecast.update(t(250))
        );
    }

    #[deterministic_id_test]
    fn a_raised_time_is_replaced_by_the_observation() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(
            change(1, &[(300, 300), (600, 600)]),
            forecast.update(t(300))
        );
        observe_stop(&mut forecast, "2a", Some(320), Some(320));
        assert_eq!(
            change(1, &[(320, 320), (620, 620)]),
            forecast.update(t(321))
        );
    }

    #[deterministic_id_test]
    fn a_finished_trip_does_not_change() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        observe_stop(&mut forecast, "2a", Some(200), Some(240));
        observe_stop(&mut forecast, "3", Some(540), Some(540));
        assert_eq!(None, forecast.update(t(600)));
    }

    #[deterministic_id_test]
    #[should_panic(expected = "expects an event at facility 1")]
    fn an_observation_at_the_wrong_facility_panics() {
        forecast().observe(&obs(Arrival, "3", 0));
    }

    #[deterministic_id_test]
    #[should_panic(expected = "expects Arrival at stop 0")]
    fn an_observation_of_the_wrong_kind_panics() {
        forecast().observe(&obs(Departure, "1", 0));
    }

    #[deterministic_id_test]
    #[should_panic(expected = "belongs to a later snapshot")]
    fn an_event_at_the_bound_panics() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), None);
        forecast.update(t(0));
    }

    #[deterministic_id_test]
    #[should_panic(expected = "has already observed all 6 events")]
    fn too_many_observations_panic() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        observe_stop(&mut forecast, "2a", Some(200), Some(240));
        observe_stop(&mut forecast, "3", Some(540), Some(540));
        forecast.observe(&obs(Arrival, "3", 541));
    }
}
