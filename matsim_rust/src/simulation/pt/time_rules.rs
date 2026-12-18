//! The time rules of transit drivers: when a vehicle arrives at a stop and departs from it, given
//! its schedule and when it left the previous stop. The
//! [`PlannedDriver`](super::driver::PlannedDriver) follows them. A forecast of the stop times can
//! use the same functions, so that it follows the execution as closely as these rules describe
//! it; like other forecasts, it is not guaranteed to be exact.
//!
//! Whether a halt absorbs a delay depends on [`DelayRecovery`] (`transit.delay_recovery`), which
//! the drivers, the forecasts and the engine take from the
//! [`TransitSimSchedule`](super::schedule::TransitSimSchedule).
//!
//! The transit engine adds rules of its own, e.g. that the vehicles of a route do not overtake
//! each other. They are not part of this module.

use crate::simulation::config::DelayRecovery;
use crate::simulation::scenario::transit::{TransitDeparture, TransitRouteStop};
use crate::simulation::time::{SimClock, SimTime};

/// Arrival and departure at a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopTimes {
    pub arrival: SimTime,
    pub departure: SimTime,
}

/// The scheduled times of `departure` at `stop`.
pub(crate) fn scheduled_times(departure: &TransitDeparture, stop: &TransitRouteStop) -> StopTimes {
    let offset = |offset: Option<std::time::Duration>| {
        let offset =
            offset.expect("TransitSimSchedule::build checks that every stop has an offset.");
        departure.departure_time + SimTime::from_duration(offset)
    };
    StopTimes {
        arrival: offset(stop.arrival()),
        departure: offset(stop.departure()),
    }
}

/// Applies the arrival constraint and the scheduled departure to a vehicle at a stop.
/// Like SBB, a vehicle never arrives before `earliest_arrival` and never departs before its arrival
/// or its scheduled departure. With [`DelayRecovery::AtStops`], a shorter halt can therefore absorb
/// arrival delays. With [`DelayRecovery::None`], the vehicle halts at least as long as scheduled,
/// so it departs with the delay of its arrival. In both cases it departs at its arrival at the
/// earliest, also if the schedule wrongly has the departure before the arrival.
pub(crate) fn apply_stop_time_constraints(
    scheduled: StopTimes,
    earliest_arrival: SimTime,
    recovery: DelayRecovery,
) -> StopTimes {
    let arrival = scheduled.arrival.max(earliest_arrival);
    let departure = match recovery {
        DelayRecovery::AtStops => scheduled.departure.max(arrival),
        // The arrival is never before the scheduled arrival, so this is never before the
        // scheduled departure. It is before the arrival if the schedule has the departure before
        // the arrival, so the arrival bounds it as with recovery.
        DelayRecovery::None => (scheduled.departure
            + SimTime::from_duration(arrival.duration_since(scheduled.arrival)))
        .max(arrival),
    };
    StopTimes { arrival, departure }
}

/// The arrival at the next stop of a vehicle that departed at `departure` from a stop where it was
/// scheduled to depart at `scheduled_departure`. It arrives with the delay of this departure, at
/// `scheduled_next_arrival` plus the delay, but not before `earliest_arrival`.
pub(crate) fn next_arrival(
    scheduled_departure: SimTime,
    departure: SimTime,
    scheduled_next_arrival: SimTime,
    earliest_arrival: SimTime,
) -> SimTime {
    let delay = departure.duration_since(scheduled_departure);
    // Unlike SBB, preserve the travel time after a late departure. Recompute the delay at
    // every departure, so that time recovered during a halt is not carried forward again.
    (scheduled_next_arrival + SimTime::from_duration(delay)).max(earliest_arrival)
}

/// The times at which a vehicle can be expected at the stops after `stop`, once it departed from
/// `stop` at `departure`: from its schedule and the rules of this module alone, without the order
/// within the route and without delays that are not observed yet. These are the times that a
/// passenger in the vehicle can know. The arrival at a stop is at the next tick after the departure
/// from the stop before at the earliest, as in the engine.
pub(crate) fn expected_times_after_departure(
    scheduled: &[StopTimes],
    stop: usize,
    departure: SimTime,
    clock: &SimClock,
    recovery: DelayRecovery,
) -> Vec<StopTimes> {
    let mut expected = Vec::with_capacity(scheduled.len().saturating_sub(stop + 1));
    let mut previous_departure = departure;
    for j in stop + 1..scheduled.len() {
        let earliest = clock.tick_to_time(clock.time_to_tick(previous_departure).next());
        let arrival = next_arrival(
            scheduled[j - 1].departure,
            previous_departure,
            scheduled[j].arrival,
            earliest,
        );
        let times = apply_stop_time_constraints(scheduled[j], arrival, recovery);
        previous_departure = times.departure;
        expected.push(times);
    }
    expected
}

#[cfg(test)]
mod tests {
    use super::{
        StopTimes, apply_stop_time_constraints, expected_times_after_departure, next_arrival,
        scheduled_times,
    };
    use crate::simulation::config::DelayRecovery;
    use crate::simulation::time::SimTime;
    use macros::deterministic_id_test;

    fn secs(seconds: u64) -> SimTime {
        SimTime::from_secs(seconds)
    }

    /// Scheduled to arrive at 100 s and to depart at 120 s.
    fn scheduled() -> StopTimes {
        StopTimes {
            arrival: secs(100),
            departure: secs(120),
        }
    }

    #[test]
    fn a_vehicle_does_not_arrive_before_its_earliest_arrival() {
        let times = apply_stop_time_constraints(scheduled(), secs(110), DelayRecovery::AtStops);
        assert_eq!(secs(110), times.arrival);
    }

    #[test]
    fn an_early_vehicle_arrives_and_departs_as_scheduled() {
        assert_eq!(
            scheduled(),
            apply_stop_time_constraints(scheduled(), secs(90), DelayRecovery::AtStops)
        );
    }

    #[test]
    fn a_halt_absorbs_an_arrival_delay() {
        let times = apply_stop_time_constraints(scheduled(), secs(110), DelayRecovery::AtStops);
        assert_eq!(secs(120), times.departure);
    }

    #[test]
    fn without_recovery_a_halt_keeps_an_arrival_delay() {
        let times = apply_stop_time_constraints(scheduled(), secs(110), DelayRecovery::None);
        assert_eq!(secs(130), times.departure);
    }

    #[test]
    fn a_vehicle_does_not_depart_before_its_arrival() {
        let times = apply_stop_time_constraints(scheduled(), secs(150), DelayRecovery::AtStops);
        assert_eq!(
            StopTimes {
                arrival: secs(150),
                departure: secs(150),
            },
            times
        );
    }

    /// A schedule that wrongly departs before it arrives: the vehicle departs at its arrival.
    #[test]
    fn a_vehicle_departs_at_its_arrival_if_the_schedule_departs_before() {
        let backwards = StopTimes {
            arrival: secs(130),
            departure: secs(100),
        };
        for recovery in [DelayRecovery::None, DelayRecovery::AtStops] {
            assert_eq!(
                StopTimes {
                    arrival: secs(133),
                    departure: secs(133),
                },
                apply_stop_time_constraints(backwards, secs(133), recovery),
                "{recovery:?}"
            );
        }
    }

    #[test]
    fn a_punctual_departure_arrives_as_scheduled() {
        assert_eq!(
            secs(180),
            next_arrival(secs(120), secs(120), secs(180), secs(121))
        );
    }

    #[test]
    fn a_late_departure_keeps_the_travel_time() {
        assert_eq!(
            secs(210),
            next_arrival(secs(120), secs(150), secs(180), secs(151))
        );
    }

    #[test]
    fn the_earliest_arrival_wins_with_zero_travel_time() {
        assert_eq!(
            secs(121),
            next_arrival(secs(120), secs(120), secs(120), secs(121))
        );
    }

    /// Expected times of `b` of `two_routes` after the departure from stop `stop` (at `departure`
    /// seconds after 06:00), given the events observed so far, and the forecast for comparison.
    #[deterministic_id_test]
    fn expected_times_follow_the_schedule_and_the_observed_delay() {
        use crate::simulation::pt::forecast::tests::{departure_of, two_routes};
        use crate::simulation::pt::forecast::{ScheduleForecast, StopEventKind, StopObservation};
        use crate::simulation::time::SimClock;
        use StopEventKind::{Arrival, Departure};

        let schedule = two_routes();
        let b = departure_of(&schedule, "b");
        let transit = schedule.schedule();
        let route = transit.route(transit.departure_route(b));
        let scheduled_b: Vec<StopTimes> = route
            .stops
            .iter()
            .map(|s| scheduled_times(transit.departure(b), s))
            .collect();
        let clock = SimClock::new(1);
        let six = |seconds: u64| SimTime::from_secs(6 * 3600 + seconds);
        let pairs = |p: &[(u64, u64)]| -> Vec<StopTimes> {
            p.iter()
                .map(|&(arrival, departure)| StopTimes {
                    arrival: six(arrival),
                    departure: six(departure),
                })
                .collect()
        };
        let facilities = ["1", "2a", "3"];
        // (events observed so far as (kind, stop, seconds), last stop, its departure)
        let cases = [
            (
                vec![(Arrival, 0, 0), (Departure, 0, 120)],
                0,
                120,
                vec![(420, 420), (660, 660)],
            ),
            (
                vec![
                    (Arrival, 0, 0),
                    (Departure, 0, 0),
                    (Arrival, 1, 300),
                    (Departure, 1, 480),
                ],
                1,
                480,
                vec![(720, 720)],
            ),
        ];
        for (events, stop, departure, expected) in cases {
            let result = expected_times_after_departure(
                &scheduled_b,
                stop,
                six(departure),
                &clock,
                schedule.delay_recovery(),
            );
            assert_eq!(pairs(&expected), result);

            let mut forecast = ScheduleForecast::new(&schedule, 1);
            for (kind, stop, seconds) in events {
                forecast.observe(
                    b,
                    &StopObservation {
                        kind,
                        facility: crate::simulation::id::Id::get_from_ext(facilities[stop]),
                        time: six(seconds),
                    },
                );
            }
            forecast.update(six(departure + 1));
            assert_eq!(result, forecast.times(b)[stop + 1..]);
        }
    }
}
