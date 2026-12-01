//! The time rules of transit drivers: when a vehicle arrives at a stop and departs from it, given
//! its schedule and when it left the previous stop. The
//! [`PlannedDriver`](super::driver::PlannedDriver) follows them. A forecast of the stop times can
//! use the same functions, so that it follows the execution as closely as these rules describe
//! it; like other forecasts, it is not guaranteed to be exact.
//!
//! The transit engine adds rules of its own, e.g. that the vehicles of a route do not overtake
//! each other. They are not part of this module.

use crate::simulation::scenario::transit::{TransitDeparture, TransitRouteStop};
use crate::simulation::time::SimTime;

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
/// or its scheduled departure. A shorter halt can therefore absorb arrival delays.
pub(crate) fn apply_stop_time_constraints(
    scheduled: StopTimes,
    earliest_arrival: SimTime,
) -> StopTimes {
    let arrival = scheduled.arrival.max(earliest_arrival);
    StopTimes {
        arrival,
        departure: scheduled.departure.max(arrival),
    }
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

#[cfg(test)]
mod tests {
    use super::{StopTimes, apply_stop_time_constraints, next_arrival};
    use crate::simulation::time::SimTime;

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
        let times = apply_stop_time_constraints(scheduled(), secs(110));
        assert_eq!(secs(110), times.arrival);
    }

    #[test]
    fn an_early_vehicle_arrives_and_departs_as_scheduled() {
        assert_eq!(
            scheduled(),
            apply_stop_time_constraints(scheduled(), secs(90))
        );
    }

    #[test]
    fn a_halt_absorbs_an_arrival_delay() {
        let times = apply_stop_time_constraints(scheduled(), secs(110));
        assert_eq!(secs(120), times.departure);
    }

    #[test]
    fn a_vehicle_does_not_depart_before_its_arrival() {
        let times = apply_stop_time_constraints(scheduled(), secs(150));
        assert_eq!(
            StopTimes {
                arrival: secs(150),
                departure: secs(150),
            },
            times
        );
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
}
