use crate::external_services::ExternalServiceType;
use crate::external_services::routing::{
    InternalRoutingRequest, InternalRoutingRequestPayloadBuilder, InternalRoutingResponse,
    RoutingAdapterMessage,
};
use crate::simulation::Identifiable;
use crate::simulation::agents::SimulationAgentLogic;
use crate::simulation::agents::agent::{
    ActivityAgent, ActivityLogic, LegAgent, LegLogic, NetworkDriverAgent, NetworkDriverLogic,
    NextPhase, PassengerAgent, PassengerLogic, ReadOnlyPerson, StuckLogic, TeleportationAgent,
    TeleportationLogic, TransitDriverAgent, TransitTeleportation, VehicleDeparture,
};
use crate::simulation::controller::ThreadLocalComputationalEnvironment;
use crate::simulation::id::Id;
use crate::simulation::replanning::routing::Facility;
use crate::simulation::scenario::network::Link;
use crate::simulation::scenario::population::{
    InternalActivity, InternalLeg, InternalPerson, InternalPlan, InternalPlanElement,
    InternalPtRouteDescription, InternalRoute, PREPLANNING_HORIZON,
};
use crate::simulation::scenario::transit::{TransitLine, TransitStopFacility};
use crate::simulation::scenario::trip_structure_utils::{
    TripSpan, find_trip_span_starting_at_activity_default, identify_main_mode,
};
use crate::simulation::scenario::vehicles::InternalVehicle;
use crate::simulation::scenario::{Coordinate, ScenarioCore};
use crate::simulation::time::SimTime;
use crate::simulation::time::time_interpretation::TimeInterpretation;
use std::fmt::{Debug, Formatter};
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot::Receiver;
use tracing::{trace, warn};

// The plan-based agent owns the shared state directly. Adaptive agents embed it by value.
#[derive(Debug, PartialEq, Clone)]
pub struct PlanBasedSimulationLogic {
    person: ReadOnlyPerson,
    selected_plan: usize,
    // Replanning applies to the current iteration only, so it never reaches the person. This copy
    // of the selected plan's elements is created at the first change, and it is dropped with the
    // agent. Agents that do not replan pay nothing for this.
    replanned_elements: Option<Vec<InternalPlanElement>>,
    curr_plan_element: usize,
    curr_route_element: usize,
    activity_end_time: Option<SimTime>,
    // Set when a leg starts. Within-day replanning replaces only legs that have not started yet,
    // so the route of the current leg cannot change before the next transition.
    has_network_route: bool,
}

// TODO Design thought: the adaptive agent is a decorator. It embeds the plan agent and forwards every
// capability trait to it, overriding only the activity callbacks. Each new role (e.g. a PT
// passenger or driver) therefore needs another set of forwarding methods here, and each consuming
// conversion must return `self`, not the delegate, or the decorator silently drops out of the
// agent. If more within-day behaviors follow, a single plan agent with an optional strategy that
// receives the activity callbacks (e.g. `Option<Box<dyn WithinDayReplanner>>`) may scale better
// than further decorators.
pub struct AdaptivePlanBasedSimulationLogic {
    delegate: PlanBasedSimulationLogic,
    route_receiver: Option<Receiver<InternalRoutingResponse>>,
    in_vehicle_rerouting: Option<InVehicleRerouting>,
    // The answer to a request of a passenger who will likely miss its transfer, see
    // `notify_vehicle_departed`. It is read when the passenger alights at the transfer stop, not in
    // `notify_finished` like `route_receiver`.
    transfer_receiver: Option<Receiver<InternalRoutingResponse>>,
    // With synchronous rerouting in the vehicle: the transfer stop of the request that the passenger
    // decided to send, see `notify_vehicle_departed`. It is sent when the passenger alights at the
    // transfer stop, see `wants_to_alight`.
    pending_transfer_request: Option<Id<TransitStopFacility>>,
    // The plan element index of the pt leg that has asked for a rerouting in its vehicle, so that a
    // leg asks at most once. Later pt legs have other indices.
    asked_pt_leg: Option<usize>,
    early_requests: Option<EarlyRequests>,
    // The receiver of the request for the trip after the next activity that the agent sent when it
    // left the current activity, and the departure that the request names, see `ask_early`. It is
    // adopted or dropped when the agent arrives at the next activity, see `notify_started`.
    early_answer: Option<(Receiver<InternalRoutingResponse>, SimTime)>,
}

impl Debug for AdaptivePlanBasedSimulationLogic {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdaptivePlanBasedSimulationLogic")
            .field("delegate", &self.delegate)
            .field("route_receiver", &self.route_receiver.is_some())
            .field("in_vehicle_rerouting", &self.in_vehicle_rerouting)
            .field("transfer_receiver", &self.transfer_receiver.is_some())
            .field("pending_transfer_request", &self.pending_transfer_request)
            .field("asked_pt_leg", &self.asked_pt_leg)
            .field("early_requests", &self.early_requests)
            .field("early_answer", &self.early_answer.is_some())
            .finish()
    }
}

/// The setting of passengers who reroute in their vehicle: a passenger who will likely miss its
/// planned transfer asks the router for the rest of its trip from the transfer stop, and adopts the
/// answer when it alights there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InVehicleRerouting {
    /// g, the time by which information reaches the router. It must equal the information delay of
    /// the routing adapter, so that the router knows the delays that the passenger knows.
    pub information_delay: Duration,
    /// Δ, the interval of the timetable snapshots. With it, the passenger asks at least g + Δ
    /// before its expected arrival t_w at the transfer stop, i.e. before the snapshot that answers
    /// it, floor((t_w - g) / Δ) * Δ, exists. So the router always has from that snapshot to t_w,
    /// [g, g + Δ) of simulation time, as for the requests at activities. Without it, at least g
    /// before t_w: a fresher prediction of t_w, but a request after the snapshot leaves the router
    /// only t_w - now.
    pub snapshot_interval: Option<Duration>,
    /// Synchronous rerouting, the reference for the asynchronous one: the passenger decides at the
    /// same departure, but sends the request only when it alights at the transfer stop and waits
    /// for the answer there. The request names the actual arrival (now) as its departure, as the
    /// requests at activities with preplanning horizon 0 do, so its snapshot exists already. If the
    /// vehicle arrives as expected, it is the same request as without this setting. It must not
    /// name the expected arrival t_w: a vehicle delayed after the decision may arrive much later,
    /// and the router no longer has the snapshot of t_w then.
    pub synchronous: bool,
}

/// The setting of agents who ask for the trip after their next activity already when they leave the
/// current one, if they will arrive at the next activity after its wake-up (planned end minus the
/// preplanning horizon). The request names the predicted departure D.
///
/// At the next activity, the agent actually departs at D'. If D' is close enough to D, it adopts the
/// early answer: it sends no new request and, if the answer has not arrived yet, waits for it at D'.
/// Otherwise it drops the early answer and asks again at its wake-up, as without this setting.
/// Close enough means
///
/// ```text
/// D - min(tolerance, g) <= D' <= D + tolerance        (g the information delay)
/// ```
///
/// Why not D - tolerance as the lower bound: the router routes the early request on the timetable
/// snapshot of D - g (rounded down to the snapshot interval), and it cannot answer before the
/// simulation has reached that snapshot. An agent that adopts the answer and departs before the
/// snapshot would wait for it at D', and with it the whole simulation, which then never
/// reaches the snapshot: a deadlock. For example, with an interval of 60 s, g = 60 s and a tolerance
/// of 120 s, the request for D = 8:10:30 names the snapshot of 8:09:00; an agent that adopted the
/// answer at D' = 8:08:50 would wait forever. From D' >= D - g on, the snapshot is always done, so the
/// lower bound is D - g if the tolerance is larger than g. Answers of agents that depart even earlier
/// are dropped, and their new request names an earlier snapshot. Without snapshots, the router waits
/// for nothing, and the lower bound is D - tolerance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EarlyRequests {
    /// The largest difference between the actual and the predicted departure, in both directions,
    /// for which the early answer is adopted.
    pub tolerance: Duration,
    /// g, the information delay of the timetable snapshots that the requests name, or `None` if the
    /// routers route without snapshots.
    pub information_delay: Option<Duration>,
}

impl EarlyRequests {
    /// Whether an early answer for the departure `predicted` is adopted at the departure `actual`.
    fn adopts(&self, predicted: SimTime, actual: SimTime) -> bool {
        // not before the snapshot of the request, see the type
        let before = self
            .information_delay
            .map_or(self.tolerance, |g| g.min(self.tolerance));
        predicted.saturating_sub(before) <= actual
            && actual <= predicted.saturating_add(self.tolerance)
    }
}

impl Identifiable<InternalPerson> for PlanBasedSimulationLogic {
    fn id(&self) -> &Id<InternalPerson> {
        self.person.id()
    }
}

impl SimulationAgentLogic for PlanBasedSimulationLogic {
    fn into_person(self: Box<Self>) -> Option<InternalPerson> {
        Some(self.person.into_inner())
    }
}

impl PlanBasedSimulationLogic {
    /// Creates an agent that starts with the first activity of the person's selected plan.
    pub fn new_agent(person: InternalPerson) -> ActivityAgent {
        Box::new(Self::new(person))
    }

    // Private, so that a new plan agent can only enter the simulation as an activity.
    fn new(person: InternalPerson) -> Self {
        let selected_plan = person
            .plans()
            .iter()
            .position(|plan| plan.selected)
            .expect("Simulation agent must have a selected plan");
        let mut agent = Self {
            person: ReadOnlyPerson::new(person),
            selected_plan,
            replanned_elements: None,
            curr_plan_element: 0,
            curr_route_element: 0,
            activity_end_time: None,
            has_network_route: false,
        };
        agent.activity_end_time = Some(agent.curr_act_end_time(SimTime::default()));
        agent
    }

    fn elements(&self) -> &[InternalPlanElement] {
        match &self.replanned_elements {
            Some(elements) => elements,
            None => &self.person.plans()[self.selected_plan].elements,
        }
    }

    fn elements_mut(&mut self) -> &mut Vec<InternalPlanElement> {
        self.replanned_elements
            .get_or_insert_with(|| self.person.plans()[self.selected_plan].elements.clone())
    }

    fn plan_element_at(&self, index: usize) -> Option<&InternalPlanElement> {
        self.elements().get(index)
    }

    fn is_activity(&self) -> bool {
        self.curr_plan_element.is_multiple_of(2)
    }

    // As in MATSim, the last activity of a plan never ends, even if the plan gives it an end time.
    fn curr_act_end_time(&self, begin: SimTime) -> SimTime {
        if self.curr_plan_element + 1 == self.elements().len() {
            SimTime::from_nanos(u64::MAX)
        } else {
            self.curr_act().cmp_end_time(begin)
        }
    }

    // Both agents' phase transitions end here; the adaptive agent calls it on its delegate
    // because it cannot call the consuming trait methods. Keep transition logic in this method.
    // Returns false if the plan has run empty, as MATSim does in `advancePlan`. The cursors then
    // stay on the last element, so that the agent can still tell where it got stuck.
    fn advance(&mut self, now: SimTime) -> bool {
        if self.curr_plan_element + 1 == self.elements().len() {
            warn!("Plan of agent {} has run empty.", self.id());
            return false;
        }
        self.curr_plan_element += 1;
        self.curr_route_element = 0;
        // Every plan element remains in the person. Transitions only change the cursors and
        // cached activity time/capability; materialization needs no restoration step for them.
        if self.is_activity() {
            self.activity_end_time = Some(self.curr_act_end_time(now));
            self.has_network_route = false;
        } else {
            self.activity_end_time = None;
            self.has_network_route = self
                .curr_leg()
                .route
                .as_ref()
                .is_some_and(|route| matches!(route, InternalRoute::Network(_)));
        }
        true
    }

    fn curr_act(&self) -> &InternalActivity {
        self.plan_element_at(self.curr_plan_element)
            .and_then(|p| p.as_activity())
            .expect("Activity phase must point to an activity")
    }

    fn next_leg(&self) -> Option<&InternalLeg> {
        // The next plan element after the current activity should be a leg.
        self.plan_element_at(self.curr_plan_element + 1)
            .and_then(|p| p.as_leg())
    }

    fn curr_leg(&self) -> &InternalLeg {
        self.plan_element_at(self.curr_plan_element)
            .and_then(|p| p.as_leg())
            .expect("Leg phase must point to a leg")
    }

    fn route(&self) -> &InternalRoute {
        self.curr_leg()
            .route
            .as_ref()
            .unwrap_or_else(|| panic!("Missing route for agent {}", self.id()))
    }

    fn current_link(&self) -> Option<&Id<Link>> {
        match self.route() {
            InternalRoute::Network(n) => n.route_element_at(self.curr_route_element),
            route => match self.curr_route_element {
                0 => Some(route.start_link()),
                1 => Some(route.end_link()),
                _ => panic!(
                    "A generic route only has two elements. Current plan element {:?}, Current route element {:?}, Current agent {:?}",
                    self.curr_plan_element,
                    self.curr_route_element,
                    self.id()
                ),
            },
        }
    }

    /// This method advances the pointer to the last element of the route. We need this in case of
    /// teleported legs. Advancing the route pointer to the last element directly ensures that teleporting
    /// the vehicle is independent of whether the leg has a Generic-Teleportation route or a network
    /// route.
    fn set_curr_route_element_to_last(&mut self) {
        self.curr_route_element = match self.route() {
            InternalRoute::Network(n) => n.route().len() - 1,
            _ => 1,
        };
    }

    fn has_pt_route(&self) -> bool {
        self.curr_leg()
            .route
            .as_ref()
            .is_some_and(|route| matches!(route, InternalRoute::Pt(_)))
    }

    fn pt_description(&self) -> &InternalPtRouteDescription {
        &self
            .route()
            .as_pt()
            .expect("Passenger role must have a transit route")
            .description
    }
}

impl ActivityLogic for PlanBasedSimulationLogic {
    fn act_type(&self) -> &Id<String> {
        &self.curr_act().act_type
    }
    fn link_id(&self) -> &Id<Link> {
        self.curr_act().link_id()
    }
    fn coord(&self) -> &Coordinate {
        self.curr_act().coord()
    }
    fn has_next_leg(&self) -> bool {
        self.next_leg().is_some()
    }
    fn has_activity_events(&self) -> bool {
        true
    }
    fn end_time(&self, _activity_start: SimTime) -> SimTime {
        // The end time is fixed when the activity starts, see `advance`.
        self.activity_end_time.unwrap()
    }
    fn next_wakeup(&self, _: SimTime) -> Option<SimTime> {
        None
    }
    fn notify_started(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        _now: SimTime,
    ) {
    }
    fn notify_wakeup(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        _end_time: SimTime,
        _now: SimTime,
    ) {
    }
    fn notify_finished(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        _now: SimTime,
    ) {
    }
    fn finish_activity(mut self: Box<Self>, now: SimTime) -> NextPhase {
        if self.advance(now) {
            NextPhase::Leg(self)
        } else {
            NextPhase::Stuck(self)
        }
    }
}

impl LegLogic for PlanBasedSimulationLogic {
    fn mode(&self) -> &Id<String> {
        &self.curr_leg().mode
    }
    fn routing_mode(&self) -> Option<&Id<String>> {
        self.curr_leg().routing_mode.as_ref()
    }
    fn departure_link(&self) -> &Id<Link> {
        self.route().start_link()
    }
    fn curr_link_id(&self) -> Option<&Id<Link>> {
        self.current_link()
    }
    fn try_into_network(self: Box<Self>) -> Result<NetworkDriverAgent, LegAgent> {
        if self.has_network_route {
            Ok(self)
        } else {
            Err(self)
        }
    }
    fn try_into_teleportation(self: Box<Self>) -> Result<TeleportationAgent, LegAgent> {
        Ok(self)
    }
    fn try_into_passenger(self: Box<Self>) -> Result<PassengerAgent, LegAgent> {
        if self.has_pt_route() {
            Ok(self)
        } else {
            Err(self)
        }
    }
    fn try_into_transit_driver(self: Box<Self>) -> Result<TransitDriverAgent, LegAgent> {
        Err(self)
    }
    fn finish_leg(mut self: Box<Self>, now: SimTime) -> NextPhase {
        if self.advance(now) {
            NextPhase::Activity(self)
        } else {
            NextPhase::Stuck(self)
        }
    }
}

impl NetworkDriverLogic for PlanBasedSimulationLogic {
    fn planned_vehicle_id(&self) -> Option<&Id<InternalVehicle>> {
        self.route().as_generic().vehicle().as_ref()
    }
    fn peek_next_link_id(&self) -> Option<&Id<Link>> {
        self.route()
            .as_network()
            .expect("Network-driver role must have a network route")
            .route_element_at(self.curr_route_element + 1)
    }
    fn is_wanting_to_arrive_on_current_link(&self) -> bool {
        self.peek_next_link_id().is_none()
    }
    fn notify_move_over_node(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        next_link: &Id<Link>,
        _now: SimTime,
    ) {
        debug_assert_eq!(
            self.peek_next_link_id(),
            Some(next_link),
            "Agent {} must move onto the link it chose",
            self.id()
        );
        self.curr_route_element += 1;
    }
}

impl TeleportationLogic for PlanBasedSimulationLogic {
    fn destination_link(&self) -> &Id<Link> {
        // Network routes contain both endpoints. Teleportation advances to the vector's last
        // element, so partition transport must use that same link rather than route metadata.
        match self.route() {
            InternalRoute::Network(route) => route
                .route()
                .last()
                .expect("Network route must not be empty"),
            route => route.end_link(),
        }
    }
    fn arrival_time(&self, departure: SimTime) -> SimTime {
        let leg = self.curr_leg();
        let travel_time = TimeInterpretation::decide_on_leg_travel_time(leg).unwrap_or_else(|| {
            panic!(
                "Neither route nor leg travel time is set for this leg. The mode of this leg is: {}. \
                If this is a teleported mode, the travel time must be present. Leg: {:?}",
                leg.mode, leg
            )
        });
        departure.saturating_add(travel_time)
    }
    fn distance(&self) -> Option<f64> {
        self.route().as_generic().distance()
    }
    fn transit(&self) -> Option<TransitTeleportation<'_>> {
        self.route().as_pt().map(|pt| {
            let description = &pt.description;
            TransitTeleportation {
                line: &description.transit_line_id,
                route: &description.transit_route_id,
                boarding_time: description.boarding_time,
                access_facility: &description.access_facility_id,
                egress_facility: &description.egress_facility_id,
            }
        })
    }
    fn notify_begin_teleportation(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        _now: SimTime,
    ) {
        self.set_curr_route_element_to_last();
    }
}

/// MATSim's rule for passengers (`TransitAgentImpl` with `checkLineAndStop`): board a vehicle of the
/// planned line, whatever its route, if it still serves the planned egress stop, and alight there.
/// The route holds the ids of its line and stops, so the comparisons need no lookup.
impl PassengerLogic for PlanBasedSimulationLogic {
    fn access_stop(&self) -> Id<TransitStopFacility> {
        self.pt_description().access_facility_id.clone()
    }
    fn egress_stop(&self) -> Id<TransitStopFacility> {
        self.pt_description().egress_facility_id.clone()
    }
    fn wants_to_board(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        line: &Id<TransitLine>,
        stops_to_come: &[Id<TransitStopFacility>],
        _now: SimTime,
    ) -> bool {
        let description = self.pt_description();
        *line == description.transit_line_id
            && stops_to_come.contains(&description.egress_facility_id)
    }
    fn wants_to_alight(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        stop: &Id<TransitStopFacility>,
        _now: SimTime,
    ) -> bool {
        *stop == self.pt_description().egress_facility_id
    }
    fn notify_left_vehicle(
        &mut self,
        _comp_env: &mut ThreadLocalComputationalEnvironment,
        _now: SimTime,
    ) {
        // As for teleported legs, the agent is now at the end of its route.
        self.set_curr_route_element_to_last();
    }
}

impl StuckLogic for PlanBasedSimulationLogic {
    fn stuck_link(&self) -> Option<&Id<Link>> {
        if self.is_activity() {
            None
        } else {
            self.current_link()
        }
    }
    fn stuck_mode(&self) -> Option<&Id<String>> {
        (!self.is_activity()).then(|| &self.curr_leg().mode)
    }
}

impl AdaptivePlanBasedSimulationLogic {
    /// Checks whether any activity in the selected plan requests rolling-horizon routing.
    pub(crate) fn applies_to(plan: &InternalPlan) -> bool {
        plan.elements
            .iter()
            .filter_map(InternalPlanElement::as_activity)
            .any(|activity| {
                activity
                    .attributes
                    .attributes
                    .contains_key(PREPLANNING_HORIZON)
            })
    }

    /// Creates an agent that starts with the first activity of the person's selected plan.
    pub fn new_agent(person: InternalPerson) -> ActivityAgent {
        Box::new(Self::new(person))
    }

    /// Creates an agent like [`Self::new_agent`] with the given settings.
    pub fn new_agent_with(
        person: InternalPerson,
        in_vehicle_rerouting: Option<InVehicleRerouting>,
        early_requests: Option<EarlyRequests>,
    ) -> ActivityAgent {
        let mut agent = Self::new(person);
        agent.in_vehicle_rerouting = in_vehicle_rerouting;
        agent.early_requests = early_requests;
        Box::new(agent)
    }

    /// Creates an agent like [`Self::new_agent`] that also reroutes in its vehicle before a
    /// transfer that it will likely miss, see [`InVehicleRerouting`].
    pub fn new_agent_with_in_vehicle_rerouting(
        person: InternalPerson,
        setting: InVehicleRerouting,
    ) -> ActivityAgent {
        let mut agent = Self::new(person);
        agent.in_vehicle_rerouting = Some(setting);
        Box::new(agent)
    }

    // Private for the same reason as `PlanBasedSimulationLogic::new`.
    fn new(person: InternalPerson) -> Self {
        Self {
            delegate: PlanBasedSimulationLogic::new(person),
            route_receiver: None,
            in_vehicle_rerouting: None,
            transfer_receiver: None,
            pending_transfer_request: None,
            asked_pt_leg: None,
            early_requests: None,
            early_answer: None,
        }
    }

    // Decides both whether the agent wants a wake-up and whether it reacts to one. If these two
    // differed, an agent would ask for the same wake-up forever.
    fn preplanning_horizon(&self) -> Option<u32> {
        // no need to wake up if there is no other leg.
        self.delegate.next_leg()?;
        self.delegate.curr_act().attributes.get(PREPLANNING_HORIZON)
    }

    fn react_to_woke_up(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        departure_time: SimTime,
        now: SimTime,
    ) {
        if self.route_receiver.is_some() {
            // If we already have a route request in progress, we do not call the router again.
            return;
        }

        if self.preplanning_horizon().is_none() {
            // No reason to call the router if we are not preplanning.
            return;
        }

        self.call_router(comp_env, departure_time, now);
    }

    #[tracing::instrument(level = "trace", skip(comp_env), fields(uuid = tracing::field::Empty, person_id = self.delegate.id().external(), mode = tracing::field::Empty))]
    fn call_router(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        departure_time: SimTime,
        now: SimTime,
    ) {
        self.route_receiver = Some(self.request_trip_from(
            comp_env,
            self.delegate.curr_plan_element,
            departure_time,
            now,
        ));
    }

    /// Sends the request for the trip that starts at the activity at `origin_index` and returns
    /// the receiver of the answer.
    fn request_trip_from(
        &self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        origin_index: usize,
        departure_time: SimTime,
        now: SimTime,
    ) -> Receiver<InternalRoutingResponse> {
        let trip_span =
            find_trip_span_starting_at_activity_default(self.delegate.elements(), origin_index)
                .unwrap_or_else(|| {
                    panic!(
                        "No trip found for agent {:?} at plan element {:?} at time {:?}",
                        self.delegate.id(),
                        origin_index,
                        now
                    )
                });

        let plan_elements = self.delegate.elements();
        let origin = trip_span.origin(plan_elements);
        let destination = trip_span.destination(plan_elements);

        let mode =
            identify_main_mode(trip_span.trip_elements(plan_elements)).unwrap_or_else(|| {
                panic!(
                    "Could not identify main mode for trip starting at activity {:?} in agent {:?}",
                    origin,
                    self.delegate.id()
                )
            });

        let scenario_core = comp_env.scenario_core();
        let from = routing_location(scenario_core, origin, &mode);
        let to = routing_location(scenario_core, destination, &mode);

        self.send_routing_request(comp_env, from, to, mode, departure_time, now)
    }

    /// Called when the agent leaves an activity: asks for the trip after the next activity right
    /// away if the agent will arrive there after its wake-up, see [`EarlyRequests`].
    ///
    /// Plan: a1 (current act) - t1 (next trip) - a2 (next act) - t2 - ...
    #[tracing::instrument(level = "trace", skip(self, comp_env), fields(person_id = self.delegate.id().external()))]
    fn ask_early(&mut self, comp_env: &mut ThreadLocalComputationalEnvironment, now: SimTime) {
        let elements = self.delegate.elements();
        let Some(span) =
            find_trip_span_starting_at_activity_default(elements, self.delegate.curr_plan_element)
        else {
            // Return if a1 is last act.
            return;
        };

        let next_act = span.destination(elements);
        let Some(horizon) = next_act.attributes.get::<u32>(PREPLANNING_HORIZON) else {
            // Return if a2 doesn't have a preplanning horizon.
            return;
        };

        if !elements
            .get(span.destination_index() + 1)
            .is_some_and(|element| element.as_leg().is_some())
        {
            // Return if a2 is last act.
            return;
        }

        let Some(arrival) =
            TimeInterpretation::decide_on_elements_end_time(span.trip_elements(elements), &now)
        else {
            // Return if a leg of t1 has no planned travel time.
            return;
        };

        // As in the mobsim, a2 ends at its planned end, but not before the agent arrives.
        let Some(departure) = TimeInterpretation::decide_on_activity_end_time(next_act, &arrival)
            .map(|end| end.max(arrival))
        else {
            // Return if a2 has neither an end time nor a duration.
            return;
        };
        if departure.saturating_sub(Duration::from_secs(horizon as u64)) < arrival {
            let receiver =
                self.request_trip_from(comp_env, span.destination_index(), departure, now);
            self.early_answer = Some((receiver, departure));
        }
    }

    /// Sends a request for a route between two `(link, coordinate)` locations to the routing
    /// service of `mode`. The answer arrives on the returned receiver.
    fn send_routing_request(
        &self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        (from_link, from): (String, Coordinate),
        (to_link, to): (String, Coordinate),
        mode: String,
        departure_time: SimTime,
        now: SimTime,
    ) -> Receiver<InternalRoutingResponse> {
        let (send, recv) = tokio::sync::oneshot::channel();

        let payload = InternalRoutingRequestPayloadBuilder::default()
            .person_id(self.delegate.id().external().to_string())
            .from_link(from_link)
            .from(from)
            .to_link(to_link)
            .to(to)
            .mode(mode.clone())
            .departure_time(departure_time)
            .now(now)
            .build()
            .unwrap();

        trace!(uuid = payload.uuid.as_u128(), mode = mode.as_str());

        let request = InternalRoutingRequest {
            payload,
            response_tx: send,
        };

        comp_env
            .get_service::<Sender<RoutingAdapterMessage>>(ExternalServiceType::Routing(mode.clone()))
            .unwrap_or_else(|| panic!("There is not service registered for routing of mode {} and agent id {}. Please make sure that you have started a corresponding thread. Next leg {:?}", mode, self.delegate.id(), self.delegate.next_leg()))
            .blocking_send(RoutingAdapterMessage::Request(request))
            .expect("Routing adapter channel closed unexpectedly");

        recv
    }

    #[tracing::instrument(level = "trace", fields(person_id = self.delegate.id().external()))]
    fn replace_route(&mut self, _now: SimTime) {
        if self.route_receiver.is_none() {
            // No route request in progress, nothing to replace.
            return;
        }

        let response = self.blocking_recv(_now);

        trace!(uuid = response.request_id.as_u128());

        self.replace_next_trip(response, _now);
    }

    #[tracing::instrument(level = "trace", fields(person_id = self.delegate.id().external()))]
    fn blocking_recv(&mut self, _now: SimTime) -> InternalRoutingResponse {
        let receiver = self.route_receiver.take().unwrap();
        Self::receive(receiver)
    }

    /// Like `blocking_recv`, for the answer to a request from the vehicle (see `wants_to_alight`). A span of its own, so
    /// that profiling can tell the two apart.
    #[tracing::instrument(level = "trace", skip(receiver), fields(person_id = self.delegate.id().external()))]
    fn blocking_recv_transfer(
        &self,
        receiver: Receiver<InternalRoutingResponse>,
        _now: SimTime,
    ) -> InternalRoutingResponse {
        Self::receive(receiver)
    }

    fn receive(receiver: Receiver<InternalRoutingResponse>) -> InternalRoutingResponse {
        let response = receiver
            .blocking_recv()
            .expect("InternalRoutingRequest channel closed unexpectedly");

        trace!(uuid = response.request_id.as_u128());

        response
    }

    /// Replaces the next trip in the plan with the legs and activities from the given InternalRoutingResponse.
    #[tracing::instrument(level = "trace", skip(response), fields(person_id = self.delegate.id().external()))]
    fn replace_next_trip(&mut self, response: InternalRoutingResponse, _now: SimTime) {
        trace!(uuid = response.request_id.as_u128());

        if response.elements.is_empty() {
            // If the response is empty, we do not replace anything.
            return;
        }

        let start_index = self.delegate.curr_plan_element;
        let elements = self.delegate.elements_mut();

        let span = find_trip_span_starting_at_activity_default(elements, start_index)
            .expect("No trip found starting at the current plan element");

        // Replace the trip elements (legs and intermediate activities) with the new response
        span.replace_trip_elements(elements, response.elements);
    }

    /// The trip that the current pt leg belongs to.
    fn current_trip_span(&self) -> TripSpan {
        let elements = self.delegate.elements();
        let origin = (0..self.delegate.curr_plan_element)
            .rev()
            .find(|&index| {
                elements[index]
                    .as_activity()
                    .is_some_and(|activity| !activity.is_interaction())
            })
            .expect("A leg must follow an activity that is not an interaction");
        find_trip_span_starting_at_activity_default(elements, origin)
            .expect("No trip found for the current leg")
    }

    /// The transfer that the plan has after the current pt leg, within the same trip: the planned
    /// boarding time of the next pt leg and the sum of the planned travel times of the legs between
    /// the two pt legs (the walk between the vehicles; a missing travel time counts as 0). `None`
    /// if the trip has no further pt leg.
    fn planned_transfer(&self) -> Option<(Option<SimTime>, Duration)> {
        let mut walk = Duration::ZERO;
        for element in &self.delegate.elements()[self.delegate.curr_plan_element + 1..] {
            match element {
                InternalPlanElement::Activity(activity) if !activity.is_interaction() => {
                    return None;
                }
                InternalPlanElement::Activity(_) => {}
                InternalPlanElement::Leg(leg) => {
                    if let Some(pt) = leg.route.as_ref().and_then(InternalRoute::as_pt) {
                        return Some((pt.description.boarding_time, walk));
                    }
                    walk += leg.trav_time.unwrap_or_default();
                }
            }
        }
        None
    }

    /// Asks the router for the rest of the trip from the transfer stop, for a passenger who will
    /// reach the stop at `arrival` (t_w) and has a transfer planned there, and remembers that the
    /// current pt leg has asked.
    #[tracing::instrument(level = "trace", skip(self, comp_env), fields(person_id = self.delegate.id().external()))]
    fn call_router_from_transfer_stop(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        transfer_stop: &Id<TransitStopFacility>,
        arrival: SimTime,
        now: SimTime,
    ) {
        let span = self.current_trip_span();
        let elements = self.delegate.elements();
        let mode = identify_main_mode(span.trip_elements(elements)).unwrap_or_else(|| {
            panic!(
                "Could not identify main mode for the trip of agent {:?}",
                self.delegate.id()
            )
        });

        let scenario_core = comp_env.scenario_core();
        let facility = scenario_core
            .transit_schedule
            .facility(transfer_stop)
            .unwrap_or_else(|| panic!("Unknown transfer stop {}", transfer_stop.external()));
        let from = (
            facility
                .link_ref_id
                .as_ref()
                .unwrap_or_else(|| panic!("Transfer stop {} has no link", transfer_stop.external()))
                .external()
                .to_string(),
            facility.coord.clone(),
        );
        let to = routing_location(scenario_core, span.destination(elements), &mode);

        self.transfer_receiver =
            Some(self.send_routing_request(comp_env, from, to, mode, arrival, now));
        self.asked_pt_leg = Some(self.delegate.curr_plan_element);
    }

    /// Replaces the rest of the trip after the transfer stop with the elements of the response.
    /// They start and end with a leg and replace everything from the leg after the interaction
    /// activity at the transfer stop (the one that directly follows the current pt leg) up to the
    /// destination of the trip, exclusive. An empty response keeps the plan.
    fn replace_rest_of_trip(
        &mut self,
        response: InternalRoutingResponse,
        transfer_link: &Id<Link>,
    ) {
        if response.elements.is_empty() {
            return;
        }

        let span = self.current_trip_span();
        let interaction_index = self.delegate.curr_plan_element + 1;
        let elements = self.delegate.elements_mut();
        assert!(
            elements[interaction_index]
                .as_activity()
                .is_some_and(
                    |activity| activity.is_interaction() && activity.link_id() == transfer_link
                ),
            "The element after the current pt leg must be an interaction activity at the transfer stop"
        );
        elements.splice(
            interaction_index + 1..span.destination_index(),
            response.elements,
        );
    }
}

impl Identifiable<InternalPerson> for AdaptivePlanBasedSimulationLogic {
    fn id(&self) -> &Id<InternalPerson> {
        self.delegate.id()
    }
}

impl SimulationAgentLogic for AdaptivePlanBasedSimulationLogic {
    fn into_person(self: Box<Self>) -> Option<InternalPerson> {
        Some(self.delegate.person.into_inner())
    }
}

impl ActivityLogic for AdaptivePlanBasedSimulationLogic {
    fn act_type(&self) -> &Id<String> {
        self.delegate.act_type()
    }
    fn link_id(&self) -> &Id<Link> {
        self.delegate.link_id()
    }
    fn coord(&self) -> &Coordinate {
        self.delegate.coord()
    }
    fn has_next_leg(&self) -> bool {
        self.delegate.has_next_leg()
    }
    fn has_activity_events(&self) -> bool {
        self.delegate.has_activity_events()
    }
    fn end_time(&self, activity_start: SimTime) -> SimTime {
        self.delegate.end_time(activity_start)
    }

    fn next_wakeup(&self, _: SimTime) -> Option<SimTime> {
        if self.route_receiver.is_some() {
            // The response is read in `notify_finished`, so another wake-up has nothing to do.
            return None;
        }
        let horizon = self.preplanning_horizon()?;
        let end = self.delegate.activity_end_time.unwrap();
        // if horizon is larger than the current end time, then end - h would be negative (might be the case at the very beginning of the simulation)
        // and thus the subtraction saturates at zero, so that the agent wakes up right away.
        Some(end.saturating_sub(Duration::from_secs(horizon as u64)))
    }

    // The adaptive logic reacts first and then lets the plan logic handle the same callback.
    fn notify_started(&mut self, comp_env: &mut ThreadLocalComputationalEnvironment, now: SimTime) {
        self.delegate.notify_started(comp_env, now);
        if self.delegate.curr_act().is_interaction() {
            return;
        }
        if let Some((receiver, predicted_end_time)) = self.early_answer.take() {
            let actual_end_time = self.delegate.activity_end_time.unwrap().max(now);

            if self
                .early_requests
                .is_some_and(|early| early.adopts(predicted_end_time, actual_end_time))
            {
                self.route_receiver = Some(receiver);
            }
            // Otherwise the receiver is dropped and the wake-up asks again. Note that this still might lead to blocking requests
            // if the predicted end time was worse than tolerance.
        }
    }
    fn notify_wakeup(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        end_time: SimTime,
        now: SimTime,
    ) {
        self.react_to_woke_up(comp_env, end_time, now);
        self.delegate.notify_wakeup(comp_env, end_time, now);
    }
    fn notify_finished(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        now: SimTime,
    ) {
        self.replace_route(now);
        self.delegate.notify_finished(comp_env, now);
        if self.early_requests.is_some() && !self.delegate.curr_act().is_interaction() {
            self.ask_early(comp_env, now);
        }
    }
    fn finish_activity(mut self: Box<Self>, now: SimTime) -> NextPhase {
        if self.delegate.advance(now) {
            NextPhase::Leg(self)
        } else {
            NextPhase::Stuck(self)
        }
    }
}

impl LegLogic for AdaptivePlanBasedSimulationLogic {
    fn mode(&self) -> &Id<String> {
        self.delegate.mode()
    }
    fn routing_mode(&self) -> Option<&Id<String>> {
        self.delegate.routing_mode()
    }
    fn departure_link(&self) -> &Id<Link> {
        self.delegate.departure_link()
    }
    fn curr_link_id(&self) -> Option<&Id<Link>> {
        self.delegate.curr_link_id()
    }
    fn try_into_network(self: Box<Self>) -> Result<NetworkDriverAgent, LegAgent> {
        if self.delegate.has_network_route {
            Ok(self)
        } else {
            Err(self)
        }
    }
    fn try_into_teleportation(self: Box<Self>) -> Result<TeleportationAgent, LegAgent> {
        Ok(self)
    }
    fn try_into_passenger(self: Box<Self>) -> Result<PassengerAgent, LegAgent> {
        if self.delegate.has_pt_route() {
            Ok(self)
        } else {
            Err(self)
        }
    }
    fn try_into_transit_driver(self: Box<Self>) -> Result<TransitDriverAgent, LegAgent> {
        Err(self)
    }
    fn finish_leg(mut self: Box<Self>, now: SimTime) -> NextPhase {
        if self.delegate.advance(now) {
            NextPhase::Activity(self)
        } else {
            NextPhase::Stuck(self)
        }
    }
}

impl NetworkDriverLogic for AdaptivePlanBasedSimulationLogic {
    fn planned_vehicle_id(&self) -> Option<&Id<InternalVehicle>> {
        self.delegate.planned_vehicle_id()
    }
    fn peek_next_link_id(&self) -> Option<&Id<Link>> {
        self.delegate.peek_next_link_id()
    }
    fn is_wanting_to_arrive_on_current_link(&self) -> bool {
        self.delegate.is_wanting_to_arrive_on_current_link()
    }
    fn notify_move_over_node(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        next: &Id<Link>,
        now: SimTime,
    ) {
        self.delegate.notify_move_over_node(comp_env, next, now);
    }
}

impl TeleportationLogic for AdaptivePlanBasedSimulationLogic {
    fn destination_link(&self) -> &Id<Link> {
        self.delegate.destination_link()
    }
    fn arrival_time(&self, departure: SimTime) -> SimTime {
        self.delegate.arrival_time(departure)
    }
    fn distance(&self) -> Option<f64> {
        self.delegate.distance()
    }
    fn transit(&self) -> Option<TransitTeleportation<'_>> {
        self.delegate.transit()
    }
    fn notify_begin_teleportation(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        now: SimTime,
    ) {
        self.delegate.notify_begin_teleportation(comp_env, now);
    }
}

impl PassengerLogic for AdaptivePlanBasedSimulationLogic {
    fn access_stop(&self) -> Id<TransitStopFacility> {
        self.delegate.access_stop()
    }
    fn egress_stop(&self) -> Id<TransitStopFacility> {
        self.delegate.egress_stop()
    }
    fn wants_to_board(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        line: &Id<TransitLine>,
        stops_to_come: &[Id<TransitStopFacility>],
        now: SimTime,
    ) -> bool {
        self.delegate
            .wants_to_board(comp_env, line, stops_to_come, now)
    }
    fn wants_to_alight(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        stop: &Id<TransitStopFacility>,
        now: SimTime,
    ) -> bool {
        let alight = self.delegate.wants_to_alight(comp_env, stop, now);
        if alight && let Some(transfer_stop) = self.pending_transfer_request.take() {
            // synchronous rerouting: ask for the rest of the trip from now on and wait for the
            // answer below
            self.call_router_from_transfer_stop(comp_env, &transfer_stop, now, now);
        }
        if alight && let Some(receiver) = self.transfer_receiver.take() {
            let response = self.blocking_recv_transfer(receiver, now);
            let transfer_link = comp_env
                .scenario_core()
                .transit_schedule
                .stop_link(stop)
                .unwrap_or_else(|| panic!("Transfer stop {} has no link", stop.external()))
                .clone();
            self.replace_rest_of_trip(response, &transfer_link);
        }
        alight
    }
    fn notify_left_vehicle(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        now: SimTime,
    ) {
        self.delegate.notify_left_vehicle(comp_env, now);
    }

    /// A passenger who will likely miss its planned transfer asks the router for the rest of its
    /// trip from the transfer stop, at the latest departure of its vehicle that is still at least
    /// g (the information delay), or g + Δ with a snapshot interval Δ (see [`InVehicleRerouting`]),
    /// before the expected arrival t_w at the transfer stop. It adopts the
    /// answer when it alights there, see `wants_to_alight`. With synchronous rerouting, it only
    /// decides here and sends the request when it alights.
    fn notify_vehicle_departed(
        &mut self,
        comp_env: &mut ThreadLocalComputationalEnvironment,
        departure: &VehicleDeparture,
    ) {
        let Some(setting) = self.in_vehicle_rerouting else {
            // not configured routing from transfer stop
            return;
        };
        if self.asked_pt_leg == Some(self.delegate.curr_plan_element) {
            // already sent a request for the current pt leg, do not send another one
            return;
        }

        let transfer_stop = self.delegate.egress_stop();
        let Some(position) = departure
            .upcoming_stops
            .iter()
            .position(|stop| *stop == transfer_stop)
        else {
            return;
        };

        let arrival = departure.expected[position].arrival;
        let Some((boarding_time, walk)) = self.planned_transfer() else {
            // No further pt leg in the trip, so no transfer to miss.
            return;
        };

        // Decide at the last departure that is at least the lead (g, or g + Δ) before t_w: the next
        // stop is the transfer stop, or the next departure is less than the lead before t_w.
        // Earlier departures leave it to a later one, which knows more.
        let lead = setting.information_delay + setting.snapshot_interval.unwrap_or_default();

        // true if next stop is the transfer stop.
        let next_stop_arrival = position == 0;

        // true if next stop departure is too late for the information delay. Idea: wait as much as
        // one can in order to shoot the requests (otherwise, routing information might be outdated).
        // This is the case if arrival - lead is less than the next departure time.
        // In this case, it couldn't be ensured that there is no busy waiting.
        let next_departure_too_late =
            departure.expected[0].departure > arrival.saturating_sub(lead);
        let latest = next_stop_arrival || next_departure_too_late;
        if !latest {
            return;
        }

        // Not asked yet: a later departure may show a larger delay.
        if boarding_time.is_some_and(|boarding| arrival.saturating_add(walk) <= boarding) {
            // If the agent can still reach the next leg in time, it does not ask for a new route.
            return;
        }
        if setting.synchronous {
            self.pending_transfer_request = Some(transfer_stop);
            self.asked_pt_leg = Some(self.delegate.curr_plan_element);
            return;
        }
        self.call_router_from_transfer_stop(comp_env, &transfer_stop, arrival, departure.time);
    }
}

impl StuckLogic for AdaptivePlanBasedSimulationLogic {
    fn stuck_link(&self) -> Option<&Id<Link>> {
        self.delegate.stuck_link()
    }
    fn stuck_mode(&self) -> Option<&Id<String>> {
        self.delegate.stuck_mode()
    }
}

/// Returns the link and coordinate under which `activity` is sent to the routing service for a trip
/// with routing `mode`.
///
/// Activities at a facility are connected to the network via the facility's modal link for `mode`,
/// exactly as in the in-process routing (see [`Facility::modal_link`], which falls back to the base
/// link). Activities without a facility use their own link.
fn routing_location(
    scenario_core: &ScenarioCore,
    activity: &InternalActivity,
    mode: &str,
) -> (String, Coordinate) {
    let Some(facility_id) = &activity.facility_id else {
        return (
            activity.link_id().external().to_string(),
            activity.coord().clone(),
        );
    };

    let facility = scenario_core
        .facilities
        .get(facility_id)
        .unwrap_or_else(|| {
            panic!(
                "Activity of type {} references unknown facility {}. Facilities are checked in prepare_for_sim.",
                activity.act_type.external(),
                facility_id.external()
            )
        });
    let facility = Facility::ActivityFacility(facility);
    (
        facility
            .modal_link(&Id::get_from_ext(mode))
            .external()
            .to_string(),
        facility.coord().clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_services::routing::InternalRoutingResponse;
    use crate::simulation::InternalAttributes;
    use crate::simulation::id::Id;
    use crate::simulation::scenario::Coordinate;
    use crate::simulation::scenario::facilities::{ActivityFacilities, ActivityFacility};
    use crate::simulation::scenario::population::{
        InternalActivity, InternalLeg, InternalPlan, InternalRoute,
    };
    use macros::deterministic_id_test;
    use nohash_hasher::IntMap;
    use std::sync::Arc;
    use uuid::Uuid;

    /// A core with the facility "f1" at (1, 2) whose base link is "base" and whose modal links are
    /// given as `(mode, link)` pairs.
    fn scenario_core_with_facility(modal_links: &[(&str, &str)]) -> ScenarioCore {
        let mode_to_link: IntMap<_, _> = modal_links
            .iter()
            .map(|(mode, link)| (Id::create(mode), Id::create(link)))
            .collect();
        let mut facilities = ActivityFacilities::default();
        facilities.add_facility(ActivityFacility {
            id: Id::create("f1"),
            coord: Coordinate::new_2d(1.0, 2.0),
            base_link: Some(Id::create("base")),
            mode_to_link,
            desc: None,
            activities: Vec::new(),
            attributes: InternalAttributes::default(),
        });
        ScenarioCore {
            facilities: Arc::new(facilities),
            ..Default::default()
        }
    }

    fn make_facility_activity(facility: &str, link: &str) -> InternalActivity {
        InternalActivity {
            facility_id: Some(Id::create(facility)),
            ..make_activity("work", link)
        }
    }

    #[deterministic_id_test]
    fn routing_location_uses_modal_link_of_facility() {
        let core = scenario_core_with_facility(&[("car", "car-link")]);
        // After prepare_for_sim, the link of an activity at a facility is the facility's base link.
        let activity = make_facility_activity("f1", "base");

        let (link, coord) = routing_location(&core, &activity, "car");

        assert_eq!("car-link", link);
        assert_eq!(Coordinate::new_2d(1.0, 2.0), coord);
    }

    #[deterministic_id_test]
    fn routing_location_falls_back_to_base_link_without_modal_link() {
        let core = scenario_core_with_facility(&[("car", "car-link")]);
        Id::<String>::create("bike");
        let activity = make_facility_activity("f1", "base");

        let (link, coord) = routing_location(&core, &activity, "bike");

        assert_eq!("base", link);
        assert_eq!(Coordinate::new_2d(1.0, 2.0), coord);
    }

    #[deterministic_id_test]
    fn routing_location_uses_activity_link_without_facility() {
        let core = scenario_core_with_facility(&[("car", "car-link")]);
        let activity = make_activity("home", "l1");

        let (link, coord) = routing_location(&core, &activity, "car");

        assert_eq!("l1", link);
        assert_eq!(Coordinate::default(), coord);
    }

    #[deterministic_id_test]
    #[should_panic(expected = "references unknown facility missing")]
    fn routing_location_panics_for_unknown_facility() {
        let core = scenario_core_with_facility(&[("car", "car-link")]);
        let activity = make_facility_activity("missing", "base");

        routing_location(&core, &activity, "car");
    }

    fn make_activity(act_type: &str, link: &str) -> InternalActivity {
        InternalActivity {
            act_type: Id::create(act_type),
            link_id: Some(Id::create(link)),
            coord: Some(Coordinate::default()),
            facility_id: None,
            start_time: None,
            end_time: None,
            max_dur: None,
            attributes: Default::default(),
        }
    }

    fn make_leg(mode: &str) -> InternalLeg {
        InternalLeg {
            mode: Id::create(mode),
            routing_mode: Some(Id::create(mode)),
            dep_time: None,
            trav_time: Some(Duration::from_secs(10)),
            route: Some(InternalRoute::Generic(
                crate::simulation::scenario::population::InternalGenericRoute::new(
                    Id::create("l1"),
                    Id::create("l2"),
                    Some(Duration::from_secs(10)),
                    Some(100.0),
                    None,
                ),
            )),
            attributes: Default::default(),
        }
    }

    fn person_with_leg(route: InternalRoute) -> InternalPerson {
        let mut plan = InternalPlan::default();
        let mut first = make_activity("home", "l1");
        first.max_dur = Some(Duration::from_secs(10));
        plan.add_act(first);
        let mut leg = make_leg("car");
        leg.route = Some(route);
        plan.add_leg(leg);
        let mut last = make_activity("work", "l2");
        last.max_dur = Some(Duration::from_secs(7));
        plan.add_act(last);
        InternalPerson::new(Id::create("person"), plan)
    }

    fn generic_route() -> crate::simulation::scenario::population::InternalGenericRoute {
        crate::simulation::scenario::population::InternalGenericRoute::new(
            Id::create("l1"),
            Id::create("l2"),
            Some(Duration::from_secs(10)),
            Some(100.0),
            None,
        )
    }

    #[deterministic_id_test]
    fn phases_preserve_times_and_materialize_the_complete_person() {
        for adaptive in [false, true] {
            let person = person_with_leg(InternalRoute::Generic(generic_route()));
            let expected = person.clone();
            let mut agent = if adaptive {
                AdaptivePlanBasedSimulationLogic::new_agent(person)
            } else {
                PlanBasedSimulationLogic::new_agent(person)
            };
            let original = std::ptr::from_ref(agent.as_ref()).cast::<()>();
            let activity = agent.as_ref();
            assert_eq!(activity.act_type().external(), "home");
            assert_eq!(activity.link_id().external(), "l1");
            assert_eq!(activity.coord(), &Coordinate::default());
            assert!(activity.has_next_leg());
            assert_eq!(
                activity.end_time(SimTime::default()),
                SimTime::from_secs(10)
            );
            assert_eq!(activity.next_wakeup(SimTime::default()), None);
            agent.notify_finished(&mut Default::default(), SimTime::from_secs(10));
            // Completion callbacks do not switch phase before the receiving engine runs.
            assert_eq!(agent.act_type().external(), "home");
            let agent = agent.finish_activity(SimTime::from_secs(10)).expect_leg();
            let leg = agent.as_ref();
            assert_eq!(leg.mode().external(), "car");
            assert_eq!(leg.routing_mode().map(Id::external), Some("car"));
            assert_eq!(leg.departure_link().external(), "l1");
            assert_eq!(leg.curr_link_id(), Some(&Id::get_from_ext("l1")));
            let mut agent = agent
                .try_into_network()
                .unwrap_err()
                .try_into_teleportation()
                .unwrap();
            assert_eq!(
                agent.arrival_time(SimTime::from_secs(10)),
                SimTime::from_secs(20)
            );
            assert_eq!(agent.distance(), Some(100.0));
            assert!(agent.transit().is_none());
            agent.notify_begin_teleportation(&mut Default::default(), SimTime::from_secs(10));
            assert_eq!(agent.curr_link_id(), Some(&Id::get_from_ext("l2")));
            assert_eq!(agent.mode().external(), "car");
            let agent = agent.finish_leg(SimTime::from_secs(21)).expect_activity();
            // The last activity never ends, although the plan gives it a maximum duration.
            assert_eq!(
                agent.end_time(SimTime::from_secs(100)),
                SimTime::from_nanos(u64::MAX)
            );
            assert_eq!(agent.act_type().external(), "work");
            assert!(!agent.has_next_leg());
            assert_eq!(original, std::ptr::from_ref(agent.as_ref()).cast::<()>());
            assert_eq!(agent.into_person(), Some(expected));
        }
    }

    #[deterministic_id_test]
    fn network_roles_follow_route_positions_including_round_trips_and_single_link_routes() {
        use crate::simulation::scenario::population::InternalNetworkRoute;
        for adaptive in [false, true] {
            for links in [vec!["l1"], vec!["l1", "l2"], vec!["l1", "l2", "l1"]] {
                let generic = crate::simulation::scenario::population::InternalGenericRoute::new(
                    Id::create("l1"),
                    Id::create(links.last().unwrap()),
                    Some(Duration::from_secs(10)),
                    Some(100.0),
                    Some(Id::create("vehicle")),
                );
                let route = InternalRoute::Network(InternalNetworkRoute::new(
                    generic,
                    links.iter().map(|id| Id::get_from_ext(id)).collect(),
                ));
                let person = person_with_leg(route);
                let agent = if adaptive {
                    AdaptivePlanBasedSimulationLogic::new_agent(person)
                } else {
                    PlanBasedSimulationLogic::new_agent(person)
                };
                let agent = agent.finish_activity(SimTime::default()).expect_leg();
                let mut agent = agent.try_into_network().unwrap();
                assert_eq!(
                    agent.planned_vehicle_id().map(Id::external),
                    Some("vehicle")
                );
                for (index, link) in links.iter().enumerate() {
                    assert_eq!(agent.curr_link_id().unwrap().external(), *link);
                    let driver = agent.as_ref();
                    assert_eq!(
                        driver.is_wanting_to_arrive_on_current_link(),
                        index + 1 == links.len()
                    );
                    assert_eq!(
                        driver.peek_next_link_id().map(Id::external),
                        links.get(index + 1).copied()
                    );
                    if let Some(next) = driver.peek_next_link_id().cloned() {
                        agent.notify_move_over_node(
                            &mut Default::default(),
                            &next,
                            SimTime::default(),
                        );
                    }
                }
                let mut agent = agent.try_into_teleportation().unwrap();
                agent.notify_begin_teleportation(&mut Default::default(), SimTime::default());
                assert_eq!(
                    agent.curr_link_id().unwrap().external(),
                    *links.last().unwrap()
                );
                assert_eq!(agent.destination_link().external(), *links.last().unwrap());
            }
        }
    }

    #[deterministic_id_test]
    fn owned_roles_follow_route_capabilities_and_preserve_allocation() {
        use crate::simulation::scenario::population::{
            InternalNetworkRoute, InternalPtRoute, InternalPtRouteDescription,
        };
        let pt = InternalRoute::Pt(InternalPtRoute {
            generic_delegate: generic_route(),
            description: InternalPtRouteDescription {
                transit_route_id: Id::create("route"),
                boarding_time: None,
                transit_line_id: Id::create("line"),
                access_facility_id: Id::create("from"),
                egress_facility_id: Id::create("to"),
            },
        });
        let network = InternalRoute::Network(InternalNetworkRoute::new(
            generic_route(),
            vec![Id::get_from_ext("l1"), Id::get_from_ext("l2")],
        ));
        for (route, drives) in [
            (InternalRoute::Generic(generic_route()), false),
            (network, true),
            (pt, false),
        ] {
            for adaptive in [false, true] {
                let person = person_with_leg(route.clone());
                let agent = if adaptive {
                    AdaptivePlanBasedSimulationLogic::new_agent(person)
                } else {
                    PlanBasedSimulationLogic::new_agent(person)
                };
                let agent = agent.finish_activity(SimTime::default()).expect_leg();
                let original = std::ptr::from_ref(agent.as_ref()).cast::<()>();
                let agent: LegAgent = match agent.try_into_network() {
                    Ok(driver) => {
                        assert!(drives);
                        driver
                    }
                    Err(agent) => {
                        assert!(!drives);
                        agent
                    }
                };
                assert_eq!(original, std::ptr::from_ref(agent.as_ref()).cast::<()>());
                let mut agent = agent.try_into_teleportation().unwrap();
                assert_eq!(original, std::ptr::from_ref(agent.as_ref()).cast::<()>());
                agent.notify_begin_teleportation(&mut Default::default(), SimTime::default());
                assert!(agent.curr_link_id().is_some());
            }
        }
    }

    #[deterministic_id_test]
    fn pt_routes_only_offer_teleportation_and_keep_their_metadata() {
        use crate::simulation::scenario::population::{
            InternalPtRoute, InternalPtRouteDescription,
        };
        let route = InternalRoute::Pt(InternalPtRoute {
            generic_delegate: generic_route(),
            description: InternalPtRouteDescription {
                transit_route_id: Id::create("route"),
                boarding_time: Some(SimTime::from_secs(12)),
                transit_line_id: Id::create("line"),
                access_facility_id: Id::create("from"),
                egress_facility_id: Id::create("to"),
            },
        });
        let agent = PlanBasedSimulationLogic::new_agent(person_with_leg(route.clone()));
        let agent = agent.finish_activity(SimTime::default()).expect_leg();
        let mut agent = agent
            .try_into_network()
            .unwrap_err()
            .try_into_teleportation()
            .unwrap();
        assert_eq!(
            agent.transit(),
            Some(TransitTeleportation {
                line: &Id::get_from_ext("line"),
                route: &Id::get_from_ext("route"),
                boarding_time: Some(SimTime::from_secs(12)),
                access_facility: &Id::get_from_ext("from"),
                egress_facility: &Id::get_from_ext("to"),
            })
        );
        assert_eq!(agent.distance(), Some(100.0));
        assert_eq!(agent.destination_link(), route.end_link());
        agent.notify_begin_teleportation(&mut Default::default(), SimTime::default());
        assert_eq!(agent.curr_link_id(), Some(route.end_link()));
    }

    fn make_activity_with_horizon(act_type: &str, link: &str, horizon: u32) -> InternalActivity {
        let mut activity = make_activity(act_type, link);
        activity.max_dur = Some(Duration::from_secs(10));
        activity.attributes.add(
            crate::simulation::scenario::population::PREPLANNING_HORIZON,
            horizon,
        );
        activity
    }

    fn person_with_horizon(horizon: u32) -> InternalPerson {
        let mut plan = InternalPlan::default();
        plan.add_act(make_activity_with_horizon("home", "1", horizon));
        plan.add_leg(make_leg("car"));
        plan.add_act(make_activity_with_horizon("work", "2", horizon));
        InternalPerson::new(Id::create("p1"), plan)
    }

    #[deterministic_id_test]
    fn plan_agent_requests_no_wakeup() {
        let logic = PlanBasedSimulationLogic::new(person_with_horizon(3));
        assert_eq!(logic.next_wakeup(SimTime::default()), None);
    }

    #[deterministic_id_test]
    fn adaptive_agent_requests_a_wakeup_at_its_preplanning_horizon() {
        let logic = AdaptivePlanBasedSimulationLogic::new(person_with_horizon(3));
        assert_eq!(
            logic.next_wakeup(SimTime::default()),
            Some(SimTime::from_secs(7))
        );
    }

    #[deterministic_id_test]
    fn adaptive_agent_with_a_horizon_beyond_its_end_requests_a_wakeup_at_zero() {
        let logic = AdaptivePlanBasedSimulationLogic::new(person_with_horizon(30));
        assert_eq!(
            logic.next_wakeup(SimTime::default()),
            Some(SimTime::default())
        );
    }

    #[deterministic_id_test]
    fn adaptive_agent_without_horizon_requests_no_wakeup() {
        let person = person_with_leg(InternalRoute::Generic(generic_route()));
        let logic = AdaptivePlanBasedSimulationLogic::new(person);
        assert_eq!(logic.next_wakeup(SimTime::default()), None);
    }

    #[deterministic_id_test]
    fn adaptive_agent_requests_no_wakeup_for_its_last_activity() {
        let mut plan = InternalPlan::default();
        plan.add_act(make_activity_with_horizon("home", "1", 3));
        let logic =
            AdaptivePlanBasedSimulationLogic::new(InternalPerson::new(Id::create("p1"), plan));
        assert_eq!(logic.next_wakeup(SimTime::default()), None);
    }

    #[deterministic_id_test]
    fn adaptive_agent_requests_no_wakeup_while_a_route_is_pending() {
        let mut logic = AdaptivePlanBasedSimulationLogic::new(person_with_horizon(3));
        let (_send, recv) = tokio::sync::oneshot::channel();
        logic.route_receiver = Some(recv);
        assert_eq!(logic.next_wakeup(SimTime::default()), None);
    }

    #[deterministic_id_test]
    fn ready_route_is_installed_when_the_activity_finishes_not_at_wakeup() {
        let mut plan = InternalPlan::default();
        plan.add_act(make_activity("home", "1"));
        plan.add_leg(make_leg("car"));
        plan.add_act(make_activity("work", "2"));
        let mut logic =
            AdaptivePlanBasedSimulationLogic::new(InternalPerson::new(Id::create("p1"), plan));
        let (send, recv) = tokio::sync::oneshot::channel();
        assert!(
            send.send(InternalRoutingResponse {
                elements: vec![InternalPlanElement::Leg(make_leg("bike"))],
                request_id: Uuid::now_v7(),
            })
            .is_ok()
        );
        logic.route_receiver = Some(recv);
        let next_mode = |logic: &AdaptivePlanBasedSimulationLogic| {
            logic
                .delegate
                .next_leg()
                .unwrap()
                .mode
                .external()
                .to_owned()
        };

        let mut env = ThreadLocalComputationalEnvironment::default();
        logic.notify_wakeup(&mut env, SimTime::from_secs(5), SimTime::from_secs(5));
        assert_eq!(next_mode(&logic), "car");
        logic.notify_finished(&mut Default::default(), SimTime::from_secs(10));
        assert_eq!(next_mode(&logic), "bike");
    }

    #[deterministic_id_test]
    fn materialization_preserves_unfinished_routes_and_all_plans() {
        use crate::simulation::scenario::population::InternalNetworkRoute;
        for adaptive in [false, true] {
            let mut plan = InternalPlan::default();
            plan.add_act(make_activity("home", "a"));
            let mut leg = make_leg("car");
            leg.route = Some(InternalRoute::Network(InternalNetworkRoute::new(
                generic_route(),
                ["a", "b", "c"].into_iter().map(Id::create).collect(),
            )));
            plan.add_leg(leg);
            plan.add_act(make_activity("work", "c"));
            let mut person = InternalPerson::new(Id::create("person"), plan);
            person.plans_mut()[0].score = Some(42.0);
            let mut unselected = person.plans()[0].clone();
            unselected.selected = false;
            unselected.score = Some(-1.0);
            unselected.elements[1].as_leg_mut().unwrap().route = None;
            // The selected plan is not the first one, so the agent must not assume index 0.
            person.plans_mut().insert(0, unselected);
            let expected = person.clone();
            let agent = if adaptive {
                AdaptivePlanBasedSimulationLogic::new_agent(person)
            } else {
                PlanBasedSimulationLogic::new_agent(person)
            };
            let agent = agent.finish_activity(SimTime::from_secs(5)).expect_leg();
            let mut agent = agent.try_into_network().unwrap();
            agent.notify_move_over_node(
                &mut Default::default(),
                &Id::get_from_ext("b"),
                SimTime::from_secs(6),
            );
            assert_eq!(agent.curr_link_id().unwrap().external(), "b");
            assert_eq!(agent.into_person(), Some(expected));
        }
    }

    #[deterministic_id_test]
    fn outer_owner_and_adaptive_receiver_survive_multiple_phase_cycles() {
        use crate::simulation::scenario::population::InternalNetworkRoute;
        for adaptive in [false, true] {
            let mut plan = InternalPlan::default();
            plan.add_act(make_activity("home", "a"));
            let mut first_leg = make_leg("car");
            first_leg.route = Some(InternalRoute::Network(InternalNetworkRoute::new(
                generic_route(),
                ["a", "b"].into_iter().map(Id::create).collect(),
            )));
            plan.add_leg(first_leg);
            plan.add_act(make_activity("work", "b"));
            plan.add_leg(make_leg("walk"));
            plan.add_act(make_activity("home", "a"));
            let person = InternalPerson::new(Id::create("person"), plan);
            let agent: ActivityAgent = if adaptive {
                let mut logic = AdaptivePlanBasedSimulationLogic::new(person);
                let (send, recv) = tokio::sync::oneshot::channel();
                send.send(InternalRoutingResponse {
                    elements: vec![InternalPlanElement::Leg(make_leg("bike"))],
                    request_id: Uuid::now_v7(),
                })
                .unwrap();
                // Deliberately carry a ready receiver through the first leg. The next
                // activity's callback must still run on the adaptive outer facade.
                logic.route_receiver = Some(recv);
                Box::new(logic)
            } else {
                Box::new(PlanBasedSimulationLogic::new(person))
            };
            let original = std::ptr::from_ref(agent.as_ref()).cast::<()>();
            let mut driver = agent
                .finish_activity(SimTime::default())
                .expect_leg()
                .try_into_network()
                .unwrap();
            assert_eq!(original, std::ptr::from_ref(driver.as_ref()).cast::<()>());
            driver.notify_move_over_node(
                &mut Default::default(),
                &Id::get_from_ext("b"),
                SimTime::from_secs(1),
            );
            let mut activity = driver.finish_leg(SimTime::from_secs(2)).expect_activity();
            assert_eq!(original, std::ptr::from_ref(activity.as_ref()).cast::<()>());
            activity.notify_finished(&mut Default::default(), SimTime::from_secs(3));
            let leg = activity.finish_activity(SimTime::from_secs(3)).expect_leg();
            assert_eq!(
                leg.mode().external(),
                if adaptive { "bike" } else { "walk" }
            );
            let mut traveler = leg.try_into_teleportation().unwrap();
            assert_eq!(original, std::ptr::from_ref(traveler.as_ref()).cast::<()>());
            traveler.notify_begin_teleportation(&mut Default::default(), SimTime::from_secs(3));
            let final_activity = traveler.finish_leg(SimTime::from_secs(4)).expect_activity();
            assert_eq!(
                original,
                std::ptr::from_ref(final_activity.as_ref()).cast::<()>()
            );
            assert!(!final_activity.has_next_leg());
            // The agent took the replaced leg, but the person keeps its plan.
            assert_eq!(
                final_activity.into_person().unwrap().plans()[0].elements[3]
                    .as_leg()
                    .unwrap()
                    .mode
                    .external(),
                "walk"
            );
        }
    }

    #[deterministic_id_test]
    fn rejected_conversion_keeps_owner_and_current_leg() {
        for adaptive in [false, true] {
            let person = person_with_leg(InternalRoute::Generic(generic_route()));
            let expected = person.clone();
            let activity = if adaptive {
                AdaptivePlanBasedSimulationLogic::new_agent(person)
            } else {
                PlanBasedSimulationLogic::new_agent(person)
            };
            let original = std::ptr::from_ref(activity.as_ref()).cast::<()>();
            let agent = activity.finish_activity(SimTime::default()).expect_leg();
            let agent = agent.try_into_network().unwrap_err();
            let agent = agent.try_into_passenger().unwrap_err();
            assert_eq!(original, std::ptr::from_ref(agent.as_ref()).cast::<()>());
            assert_eq!(agent.mode().external(), "car");
            assert_eq!(agent.curr_link_id().unwrap().external(), "l1");
            assert_eq!(agent.into_person(), Some(expected));
        }
    }

    #[deterministic_id_test]
    fn passengers_board_the_planned_line_while_it_serves_their_egress_stop() {
        use crate::simulation::scenario::population::{
            InternalPtRoute, InternalPtRouteDescription,
        };
        let stops = |ids: &[&str]| ids.iter().map(|id| Id::create(id)).collect::<Vec<_>>();
        // The schedule creates the ids of the stops.
        stops(&["1", "2a", "2b", "3"]);
        for adaptive in [false, true] {
            let person = person_with_leg(InternalRoute::Pt(InternalPtRoute {
                generic_delegate: generic_route(),
                description: InternalPtRouteDescription {
                    transit_route_id: Id::create("1to3"),
                    boarding_time: None,
                    transit_line_id: Id::create("Blue Line"),
                    access_facility_id: Id::get_from_ext("1"),
                    egress_facility_id: Id::get_from_ext("3"),
                },
            }));
            let activity = if adaptive {
                AdaptivePlanBasedSimulationLogic::new_agent(person)
            } else {
                PlanBasedSimulationLogic::new_agent(person)
            };
            let leg = activity.finish_activity(SimTime::default()).expect_leg();
            let mut passenger = leg.try_into_passenger().unwrap();
            assert_eq!(passenger.access_stop().external(), "1");
            assert_eq!(passenger.egress_stop().external(), "3");

            let env = &mut Default::default();
            let now = SimTime::default();
            let blue = Id::create("Blue Line");
            assert!(passenger.wants_to_board(env, &blue, &stops(&["2a", "3"]), now));
            // Another line, or a vehicle that no longer serves the egress stop.
            assert!(!passenger.wants_to_board(env, &Id::create("Red Line"), &stops(&["3"]), now));
            assert!(!passenger.wants_to_board(env, &blue, &stops(&["2b", "1"]), now));

            assert!(!passenger.wants_to_alight(env, &Id::create("2a"), now));
            assert!(passenger.wants_to_alight(env, &Id::create("3"), now));
            passenger.notify_left_vehicle(&mut Default::default(), now);
            assert_eq!(passenger.curr_link_id().unwrap().external(), "l2");
        }
    }

    #[deterministic_id_test]
    fn test_replace_next_trip_basic() {
        // Plan: home --leg1--> work --leg2--> shop
        let mut plan = InternalPlan::default();
        plan.add_act(make_activity("home", "1"));
        plan.add_leg(make_leg("car"));
        plan.add_act(make_activity("work", "2"));
        plan.add_leg(make_leg("walk"));
        plan.add_act(make_activity("home", "3"));
        let person = InternalPerson::new(Id::create("p1"), plan);
        let mut logic = AdaptivePlanBasedSimulationLogic::new(person);

        // Replace the first trip (home->work)
        let response = InternalRoutingResponse {
            elements: vec![InternalPlanElement::Leg(make_leg("bike"))],
            request_id: Uuid::now_v7(),
        };

        logic.replace_next_trip(response.clone(), SimTime::default());
        let elements = logic.delegate.elements();

        assert_eq!(
            elements[0].as_activity().unwrap().act_type.external(),
            "home"
        );
        assert_eq!(elements[1].as_leg().unwrap().mode.external(), "bike");
        assert_eq!(
            elements[2].as_activity().unwrap().act_type.external(),
            "work"
        );
        assert_eq!(elements[3].as_leg().unwrap().mode.external(), "walk");
        assert_eq!(
            elements[4].as_activity().unwrap().act_type.external(),
            "home"
        );

        // The replaced trip is gone after the iteration.
        let person = Box::new(logic).into_person().unwrap();
        let elements = &person.selected_plan().unwrap().elements;
        assert_eq!(elements[1].as_leg().unwrap().mode.external(), "car");
    }

    #[deterministic_id_test]
    fn an_agent_copies_its_plan_only_when_it_changes_it() {
        let person = person_with_leg(InternalRoute::Generic(generic_route()));
        let mut logic = AdaptivePlanBasedSimulationLogic::new(person);
        assert!(logic.delegate.replanned_elements.is_none());

        let empty_response = InternalRoutingResponse {
            elements: vec![],
            request_id: Uuid::now_v7(),
        };
        logic.replace_next_trip(empty_response, SimTime::default());
        assert!(logic.delegate.replanned_elements.is_none());

        let response = InternalRoutingResponse {
            elements: vec![InternalPlanElement::Leg(make_leg("bike"))],
            request_id: Uuid::now_v7(),
        };
        logic.replace_next_trip(response, SimTime::default());
        assert!(logic.delegate.replanned_elements.is_some());
    }
}
