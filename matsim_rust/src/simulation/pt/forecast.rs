//! The forecast of the stop times of one departure, from its schedule and the arrivals and
//! departures observed so far. It uses the same rules as the drivers
//! ([`time_rules`](super::time_rules)), so that it follows the execution as closely as these rules
//! describe it; like other forecasts, it is not guaranteed to be exact.
//!
//! The forecast knows only observed events, never the delays that a driver may have drawn
//! beforehand. The next event that is not observed yet lies at the bound of the snapshot at the
//! earliest, since a snapshot contains the events before its bound. The forecast raises it to the
//! bound and carries the following stops on with the time rules.
//!
//! The forecast also follows the rules of the transit engine about the order of the vehicles of a
//! route. A departure's predecessor is the departure of the same route with the previous
//! sequence ([`TransitSimSchedule::sequence`]).
//! - Arrival: a vehicle arrives at a stop only after its predecessor, in the same tick right
//!   after it.
//! - Departure: a vehicle waits while its predecessor halts at the same stop. If the engine
//!   handles it before its predecessor in a tick, because its driver's id is smaller, it leaves
//!   in the next tick.

use crate::simulation::config::DelayRecovery;
use crate::simulation::id::Id;
use crate::simulation::pt::schedule::{DepartureSequenceInRoute, TransitSimSchedule};
use crate::simulation::pt::time_rules::{
    StopTimes, apply_stop_time_constraints, next_arrival, scheduled_times,
};
use crate::simulation::scenario::transit::{
    DepartureIndex, RouteIndex, StopIndexInRoute, TransitStopFacility,
};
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
    route: RouteIndex,
    /// The order of the departure among simultaneous events of the transit engine: the internal
    /// id of its driver.
    order: u64,
    /// When the driver starts the departure: its departure time.
    start_time: SimTime,
    stops: Vec<Id<TransitStopFacility>>,
    scheduled_times: Vec<StopTimes>,
    /// See [`TransitSimSchedule::delay_recovery`].
    delay_recovery: DelayRecovery,
    clock: SimClock,
    /// The observed events in the order of the trip: arrival at stop 0, departure from stop 0,
    /// arrival at stop 1, and so on.
    observed_times: Vec<SimTime>,
    /// The current forecast, one entry per stop; observed events have their observed time.
    forecast_times: Vec<StopTimes>,
    /// Whether there are observations that the forecast does not include yet.
    stale: bool,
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
        let route_index = transit.departure_route(departure);
        let route = transit.route(route_index);
        let mut forecast = Self {
            departure,
            route: route_index,
            order: schedule.driver(departure).internal(),
            start_time: scheduled_departure.departure_time,
            stops: route.stop_facilities.clone(),
            scheduled_times: route
                .stops
                .iter()
                .map(|stop| scheduled_times(scheduled_departure, stop))
                .collect(),
            delay_recovery: schedule.delay_recovery(),
            clock: SimClock::new(ticks_per_second),
            observed_times: Vec::new(),
            forecast_times: Vec::new(),
            stale: true,
        };
        forecast.forecast_times = forecast.compute(SimTime::default(), None);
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
        self.stale = true;
    }

    /// Recomputes the forecast for the snapshot with `bound`, which contains the events before
    /// it. Returns the change against the previous forecast, if there is one.
    ///
    /// `predecessor` is the previous departure of the same route by its sequence, with its
    /// forecast of this update already computed; `None` for the first departure of a route.
    pub fn update(
        &mut self,
        bound: SimTime,
        predecessor: Option<&TripForecast>,
    ) -> Option<TripChange> {
        if let Some(predecessor) = predecessor {
            assert_eq!(
                self.route, predecessor.route,
                "Departure {:?} cannot follow departure {:?}, which belongs to another route.",
                self.departure, predecessor.departure
            );
        }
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
        let new = self.compute(bound, predecessor);
        let first_index = new
            .iter()
            .zip(&self.forecast_times)
            .position(|(new, old)| new != old);
        self.forecast_times = new;
        self.stale = false;
        first_index.map(|from| TripChange {
            from_stop: StopIndexInRoute::new(
                u32::try_from(from).expect("A route has at most u32::MAX stops."),
            ),
            times: self.forecast_times[from..].to_vec(),
        })
    }

    /// The times of all stops: observed events as observed, the others by the rules of the
    /// drivers and the predecessor. The first event that is not observed is at `bound` at the
    /// earliest.
    fn compute(&self, bound: SimTime, predecessor: Option<&TripForecast>) -> Vec<StopTimes> {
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
                apply_stop_time_constraints(*scheduled, self.start_time, self.delay_recovery)
                    .arrival
            } else {
                let previous = &times[stop - 1];
                let earliest = self.next_tick(previous.departure);
                next_arrival(
                    self.scheduled_times[stop - 1].departure,
                    previous.departure,
                    scheduled.arrival,
                    earliest,
                )
            };

            // Like `TransitEngine::arrive`, a vehicle whose predecessor has not arrived yet waits
            // in front of the stop and arrives right after it, in the same tick.
            let arrival_rule = match predecessor {
                Some(pred) => arrival_rule.max(pred.forecast_times[stop].arrival),
                None => arrival_rule,
            };
            let arrival = event_time(2 * stop, arrival_rule);
            // Like `PlannedDriver::notify_stop_arrived`.
            let mut departure_rule =
                apply_stop_time_constraints(*scheduled, arrival, self.delay_recovery).departure;
            // Like `TransitEngine::depart`: a vehicle waits while its predecessor halts at the
            // same stop. In a tick, the engine handles due departures in the order of their
            // drivers' ids, so a vehicle handled before its halting predecessor leaves in the
            // next tick.
            if let Some(pred) = predecessor {
                let predecessor_departure = pred.forecast_times[stop].departure;
                let after = if self.order > pred.order {
                    predecessor_departure
                } else {
                    self.next_tick(predecessor_departure)
                };
                departure_rule = departure_rule.max(after);
            }
            let departure = event_time(2 * stop + 1, departure_rule);
            times.push(StopTimes { arrival, departure });
        }
        times
    }

    /// The forecast time of the first event that is not observed: the arrival at stop `e / 2`
    /// for an even number `e` of observed events, else the departure. `None` if all events are
    /// observed.
    fn next_event_time(&self) -> Option<SimTime> {
        let event = self.observed_times.len();
        let times = self.forecast_times.get(event / 2)?;
        Some(if event % 2 == 0 {
            times.arrival
        } else {
            times.departure
        })
    }

    /// Whether [`Self::update`] with `bound` can change the forecast without a change of the
    /// predecessor: there are new observations, or the next event is forecast before `bound`.
    fn may_change(&self, bound: SimTime) -> bool {
        self.stale || self.next_event_time().is_some_and(|time| time < bound)
    }

    /// The start of the tick after the one of `time`.
    fn next_tick(&self, time: SimTime) -> SimTime {
        self.clock
            .tick_to_time(self.clock.time_to_tick(time).next())
    }
}

/// The forecasts of all departures of one route, which follow each other: each departure uses
/// the forecast of its predecessor, the departure with the previous sequence.
pub struct RouteForecast {
    /// The trips in the order of their sequences.
    trips: Vec<TripForecast>,
}

impl RouteForecast {
    /// The forecast of all departures of `route` before anything is observed: the schedule with
    /// the time rules of the drivers and the order of the departures (snapshot 0).
    pub fn new(schedule: &TransitSimSchedule, route: RouteIndex, ticks_per_second: u32) -> Self {
        let mut indices: Vec<DepartureIndex> = schedule
            .schedule()
            .indexed_departures_of(route)
            .map(|(index, _)| index)
            .collect();
        indices.sort_by_key(|&index| schedule.sequence(index));
        for (position, &index) in indices.iter().enumerate() {
            assert_eq!(
                position,
                schedule.sequence(index).index(),
                "The sequences of the departures of route {:?} are not 0..{}.",
                route,
                indices.len()
            );
        }
        let trips = indices
            .into_iter()
            .map(|index| TripForecast::new(schedule, index, ticks_per_second))
            .collect();
        let mut forecast = Self { trips };
        // Snapshot 0 with the predecessors; the changes against the forecast without them are
        // not needed.
        forecast.update(SimTime::default());
        forecast
    }

    /// The trips in the order of their sequences.
    pub fn trips(&self) -> &[TripForecast] {
        &self.trips
    }

    /// Records the next observed event of the departure with `sequence`, see
    /// [`TripForecast::observe`].
    pub fn observe(&mut self, sequence: DepartureSequenceInRoute, observation: &StopObservation) {
        self.trips[sequence.index()].observe(observation);
    }

    /// Recomputes the forecast of the trips for the snapshot with `bound`, each with the fresh
    /// forecast of its predecessor, and returns the changes in the order of the sequences.
    ///
    /// A trip is recomputed only if it has observations that its forecast does not include
    /// yet, if its next event is forecast before `bound` (it is overdue and gets raised), or if
    /// the forecast of its predecessor changed in this update. Every other trip would keep its
    /// forecast: its observations and its predecessor are unchanged, and the bound only
    /// affects the next event, which is already forecast at `bound` or later.
    pub fn update(&mut self, bound: SimTime) -> Vec<(DepartureIndex, TripChange)> {
        let mut changes = Vec::new();
        let mut predecessor_changed = false;
        for position in 0..self.trips.len() {
            let (done, rest) = self.trips.split_at_mut(position);
            let trip = &mut rest[0];
            if !predecessor_changed && !trip.may_change(bound) {
                // Unchanged, so it does not change its successor either.
                continue;
            }
            let change = trip.update(bound, done.last());
            predecessor_changed = change.is_some();
            if let Some(change) = change {
                changes.push((trip.departure(), change));
            }
        }
        changes
    }
}

/// The forecast of all departures of the schedule, one [`RouteForecast`] per route.
pub struct ScheduleForecast {
    /// The forecasts of the routes by their [`RouteIndex`].
    routes: Vec<RouteForecast>,
    /// The route and the sequence in it of each departure, by its [`DepartureIndex`].
    positions: Vec<(RouteIndex, DepartureSequenceInRoute)>,
}

impl ScheduleForecast {
    /// The forecast of all departures before anything is observed: the schedule with the time
    /// rules of the drivers (snapshot 0).
    pub fn new(schedule: &TransitSimSchedule, ticks_per_second: u32) -> Self {
        let transit = schedule.schedule();
        let routes = transit
            .indexed_routes()
            .map(|(route, _)| RouteForecast::new(schedule, route, ticks_per_second))
            .collect();
        let positions = transit
            .indexed_departures()
            .map(|(departure, _)| {
                (
                    transit.departure_route(departure),
                    schedule.sequence(departure),
                )
            })
            .collect();
        Self { routes, positions }
    }

    /// The current forecast of `departure`, one entry per stop of its route.
    pub fn times(&self, departure: DepartureIndex) -> &[StopTimes] {
        let (route, sequence) = self.positions[departure.index()];
        self.routes[route.index()].trips()[sequence.index()].times()
    }

    /// Records the next observed event of `departure`, see [`TripForecast::observe`].
    pub fn observe(&mut self, departure: DepartureIndex, observation: &StopObservation) {
        let (route, sequence) = self.positions[departure.index()];
        self.routes[route.index()].observe(sequence, observation);
    }

    /// Recomputes the forecast of all routes for the snapshot with `bound` and returns the
    /// changes, route by route in the order of the [`RouteIndex`], see [`RouteForecast::update`].
    pub fn update(&mut self, bound: SimTime) -> Vec<(DepartureIndex, TripChange)> {
        self.routes
            .iter_mut()
            .flat_map(|route| route.update(bound))
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{RouteForecast, StopEventKind, StopObservation, TripChange, TripForecast};
    use crate::simulation::agents::agent::TransitDriverAgent;
    use crate::simulation::config::{DelayRecovery, TransitSimulation};
    use crate::simulation::id::Id;
    use crate::simulation::pt::driver::PlannedDriver;
    use crate::simulation::pt::driver::tests::{SIX, arrived, departed, tutorial_departure_with};
    use crate::simulation::pt::schedule::{
        TransitSimSchedule, give_each_departure_its_own_vehicle,
    };
    use crate::simulation::pt::time_rules::StopTimes;
    use crate::simulation::scenario::network::Network;
    use crate::simulation::scenario::population::Population;
    use crate::simulation::scenario::transit::{DepartureIndex, StopIndexInRoute, TransitSchedule};
    use crate::simulation::scenario::vehicles::Garage;
    use crate::simulation::time::SimTime;
    use macros::deterministic_id_test;
    use std::path::PathBuf;
    use std::sync::Arc;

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
            forecast.update(t(61), None)
        );
    }

    #[deterministic_id_test]
    fn a_halt_absorbs_the_delay() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(30));
        assert_eq!(
            change(0, &[(0, 30), (230, 240), (540, 540)]),
            forecast.update(t(31), None)
        );
    }

    #[deterministic_id_test]
    fn a_punctual_trip_does_not_change() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(None, forecast.update(t(100), None));
    }

    #[deterministic_id_test]
    fn an_overdue_arrival_is_raised_to_the_bound() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(
            change(1, &[(400, 400), (700, 700)]),
            forecast.update(t(400), None)
        );
    }

    #[deterministic_id_test]
    fn an_overdue_departure_is_raised_to_the_bound() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        observe_stop(&mut forecast, "2a", Some(200), None);
        assert_eq!(
            change(1, &[(200, 250), (550, 550)]),
            forecast.update(t(250), None)
        );
    }

    #[deterministic_id_test]
    fn a_raised_time_is_replaced_by_the_observation() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        assert_eq!(
            change(1, &[(300, 300), (600, 600)]),
            forecast.update(t(300), None)
        );
        observe_stop(&mut forecast, "2a", Some(320), Some(320));
        assert_eq!(
            change(1, &[(320, 320), (620, 620)]),
            forecast.update(t(321), None)
        );
    }

    #[deterministic_id_test]
    fn a_finished_trip_does_not_change() {
        let mut forecast = forecast();
        observe_stop(&mut forecast, "1", Some(0), Some(0));
        observe_stop(&mut forecast, "2a", Some(200), Some(240));
        observe_stop(&mut forecast, "3", Some(540), Some(540));
        assert_eq!(None, forecast.update(t(600), None));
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
        forecast.update(t(0), None);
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

    /// The route `R` of line `L` with the departures `b` (06:00), `a` (06:05) and `c` (06:10),
    /// and the route `R2` with the departure `x`, on the tutorial network.
    pub(crate) fn two_routes() -> TransitSimSchedule {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE transitSchedule SYSTEM "http://www.matsim.org/files/dtd/transitSchedule_v1.dtd">
<transitSchedule>
    <transitStops>
        <stopFacility id="1" x="1050" y="1050" linkRefId="11"/>
        <stopFacility id="2a" x="2050" y="2940" linkRefId="12"/>
        <stopFacility id="3" x="3950" y="1050" linkRefId="33"/>
    </transitStops>
    <transitLine id="L">
        <transitRoute id="R">
            <transportMode>train</transportMode>
            <routeProfile>
                <stop refId="1" departureOffset="00:00:00"/>
                <stop refId="2a" arrivalOffset="00:05:00" departureOffset="00:06:00"/>
                <stop refId="3" arrivalOffset="00:10:00"/>
            </routeProfile>
            <route><link refId="11"/><link refId="12"/><link refId="23"/><link refId="33"/></route>
            <departures>
                <departure id="b" departureTime="06:00:00" vehicleRefId="tr_1"/>
                <departure id="a" departureTime="06:05:00" vehicleRefId="tr_1"/>
                <departure id="c" departureTime="06:10:00" vehicleRefId="tr_1"/>
            </departures>
        </transitRoute>
        <transitRoute id="R2">
            <transportMode>train</transportMode>
            <routeProfile>
                <stop refId="1" departureOffset="00:00:00"/>
                <stop refId="2a" arrivalOffset="00:05:00" departureOffset="00:06:00"/>
                <stop refId="3" arrivalOffset="00:10:00"/>
            </routeProfile>
            <route><link refId="11"/><link refId="12"/><link refId="23"/><link refId="33"/></route>
            <departures>
                <departure id="x" departureTime="07:00:00" vehicleRefId="tr_1"/>
            </departures>
        </transitRoute>
    </transitLine>
</transitSchedule>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedule.xml");
        std::fs::write(&path, xml).unwrap();

        let network = Network::from_file("./assets/pt_tutorial/multimodalnetwork.xml");
        let mut schedule = TransitSchedule::from_file(&path);
        let mut garage =
            Garage::from_file(&PathBuf::from("./assets/pt_tutorial/transitVehicles.xml"));
        give_each_departure_its_own_vehicle(&mut schedule, &mut garage);
        // These tests describe the forecast with recovery at the stops.
        TransitSimSchedule::build(
            Arc::new(schedule),
            &network,
            &garage,
            &Population::default(),
            TransitSimulation::ScheduleBasedTeleportation,
        )
        .with_delay_recovery(DelayRecovery::AtStops)
    }

    pub(crate) fn departure_of(schedule: &TransitSimSchedule, id: &str) -> DepartureIndex {
        let transit = schedule.schedule();
        transit
            .indexed_departures()
            .find(|(_, departure)| departure.id.external() == id)
            .unwrap()
            .0
    }

    fn route_forecast(schedule: &TransitSimSchedule) -> RouteForecast {
        let route = schedule
            .schedule()
            .departure_route(departure_of(schedule, "a"));
        RouteForecast::new(schedule, route, 1)
    }

    /// Observes the stop event of the departure `id` in `forecast`.
    fn observe_in(
        schedule: &TransitSimSchedule,
        forecast: &mut RouteForecast,
        id: &str,
        observation: StopObservation,
    ) {
        forecast.observe(schedule.sequence(departure_of(schedule, id)), &observation);
    }

    fn changes(
        schedule: &TransitSimSchedule,
        expected: &[(&str, u32, &[(u64, u64)])],
    ) -> Vec<(DepartureIndex, TripChange)> {
        expected
            .iter()
            .map(|&(id, from, times)| (departure_of(schedule, id), change(from, times).unwrap()))
            .collect()
    }

    #[deterministic_id_test]
    fn snapshot_zero_of_a_route_is_the_schedule() {
        let schedule = two_routes();
        let forecast = route_forecast(&schedule);
        let expected = [
            ("b", [(0, 0), (300, 360), (600, 600)]),
            ("a", [(300, 300), (600, 660), (900, 900)]),
            ("c", [(600, 600), (900, 960), (1200, 1200)]),
        ];
        assert_eq!(expected.len(), forecast.trips().len());
        for (trip, (id, expected)) in forecast.trips().iter().zip(expected) {
            assert_eq!(departure_of(&schedule, id), trip.departure());
            assert_eq!(times(&expected), trip.times(), "departure {id}");
        }
    }

    /// `b` has not left stop 1 by 700, so its departure is raised to 700. `a` and `c` wait behind
    /// it. `a` is handled before `b` in that tick (its driver id is smaller) and leaves at 701;
    /// `c` is handled after `a` and leaves in the same tick. From there on, all three keep their
    /// travel times.
    #[deterministic_id_test]
    fn bunched_behind_a_late_predecessor() {
        let schedule = two_routes();
        let mut forecast = route_forecast(&schedule);
        for (id, seconds) in [("b", 0), ("a", 300), ("c", 600)] {
            observe_in(&schedule, &mut forecast, id, obs(Arrival, "1", seconds));
        }
        let expected = changes(
            &schedule,
            &[
                ("b", 0, &[(0, 700), (1000, 1000), (1240, 1240)]),
                ("a", 0, &[(300, 701), (1001, 1001), (1241, 1241)]),
                ("c", 0, &[(600, 701), (1001, 1001), (1241, 1241)]),
            ],
        );
        assert_eq!(expected, forecast.update(t(700)));
    }

    #[deterministic_id_test]
    fn a_route_without_disturbance_does_not_change() {
        let schedule = two_routes();
        let mut forecast = route_forecast(&schedule);
        for (id, kind, facility, seconds) in [
            ("b", Arrival, "1", 0),
            ("b", Departure, "1", 0),
            ("b", Arrival, "2a", 300),
            ("b", Departure, "2a", 360),
            ("a", Arrival, "1", 300),
            ("a", Departure, "1", 300),
        ] {
            observe_in(&schedule, &mut forecast, id, obs(kind, facility, seconds));
        }
        assert!(forecast.update(t(400)).is_empty());
    }

    /// `c`, which is later than `a`, serves as an artificial predecessor of `a`, so that both rules
    /// bind; real predecessors of a route share its offsets and rarely do. `a` arrives with `c` and
    /// departs a tick after it, since its driver id is smaller.
    #[deterministic_id_test]
    fn an_arrival_is_not_before_the_predecessor() {
        let schedule = two_routes();
        let transit = schedule.schedule();
        let (a, c) = (departure_of(&schedule, "a"), departure_of(&schedule, "c"));
        assert_eq!(transit.departure_route(a), transit.departure_route(c));
        let mut a = TripForecast::new(&schedule, a, 1);
        let c = TripForecast::new(&schedule, c, 1);
        assert_eq!(
            change(0, &[(600, 601), (901, 961), (1201, 1201)]),
            a.update(t(0), Some(&c))
        );
    }

    #[deterministic_id_test]
    #[should_panic(expected = "belongs to another route")]
    fn a_predecessor_of_another_route_panics() {
        let schedule = two_routes();
        let mut a = TripForecast::new(&schedule, departure_of(&schedule, "a"), 1);
        let x = TripForecast::new(&schedule, departure_of(&schedule, "x"), 1);
        a.update(t(0), Some(&x));
    }
}
