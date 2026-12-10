//! Scenario `pt_delays` (`assets/pt_delays`, see its README): a small transit network with
//! alternatives between routes and transfers, for the development of exogenous transit delays (see
//! `docs/exogenous-pt-delays.md` in `parallel-qsim-berlin`). The tests cover the base case without
//! delays and the delay variants of the README, in which one departure has delays at one stop of
//! its route (its attribute `delays`, see `STOP_DELAYS_ATTRIBUTE`), which the drivers of
//! `StopDelayDriverAgentSource` carry out. The persons follow their plans: a
//! passenger boards the next vehicle of its planned line that serves its egress stop.
//!
//! Each test runs with one partition and with two, where hub is on a partition of its own (see
//! [`put_hub_on_partition_1`]), and compares the events of both with the expected ones in
//! `assets/pt_delays/expected_events_<test>`. After an intended change of the result, replace the
//! reference with the events of the run with one partition, e.g. with `merge_events --folder
//! <output>/output_events --output assets/pt_delays/expected_events_<test>/events.0.xml`.

use crate::recording_router::RecordingRouter;
use macros::deterministic_id_test;
use matsim_rust::external_services::routing::timetable_adapter::{
    TimetableRoutingAdapterFactory, send_timetable_fn,
};
use matsim_rust::external_services::{AdapterHandleBuilder, AsyncExecutor, ExternalServiceType};
use matsim_rust::generated::routing::timetable_update::Update;
use matsim_rust::simulation::agents::agent_logic::InVehicleRerouting;
use matsim_rust::simulation::config::{CommandLineArgs, Config, PartitionMethod};
use matsim_rust::simulation::controller::ExternalServices;
use matsim_rust::simulation::controller::controller::ControllerBuilder;
use matsim_rust::simulation::events::utils::{compare_event_folder, merge_event_folder};
use matsim_rust::simulation::id::Id;
use matsim_rust::simulation::population::agent_source::PreplanningHorizonAgentSource;
use matsim_rust::simulation::pt::snapshot_thread::timetable_snapshots;
use matsim_rust::simulation::pt::stop_delays::{STOP_DELAYS_ATTRIBUTE, StopDelayDriverAgentSource};
use matsim_rust::simulation::scenario::Scenario;
use matsim_rust::simulation::scenario::network::{Network, Node};
use matsim_rust::simulation::scenario::population::{
    InternalPlanElement, InternalRoute, PREPLANNING_HORIZON,
};
use matsim_rust::simulation::scenario::transit::{TransitDeparture, TransitLine, TransitRoute};
use matsim_rust::simulation::scenario::trip_structure_utils::{
    get_trip_spans_default, identify_main_mode,
};
use matsim_rust::simulation::time::SimTime;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Duration;

/// Delays of one departure at stops of its route, as in the attributes of the departure.
struct Delay {
    /// The external id of the departure; the ids of this scenario are unique across routes.
    departure: &'static str,
    /// The value of its attribute `delays`: a JSON array with the stops and their offsets.
    delays: &'static str,
}

/// Runs the scenario with `delays` with one partition and with two, and compares the events of
/// both with `assets/pt_delays/expected_events_<name>`.
fn run_and_compare(name: &str, delays: &[Delay]) {
    for parts in [1, 2] {
        let mut config = Config::from_args(CommandLineArgs::new_with_path(
            "./assets/pt_delays/pt_delays_config.yml",
        ));
        if parts == 2 {
            config.partitioning_mut().num_parts = 2;
            config.partitioning_mut().method = PartitionMethod::None;
        }
        let output_dir =
            PathBuf::from(format!("./test_output/simulation/pt_delays_{name}_{parts}"));
        config.output_mut().output_dir = output_dir.clone();

        let mut scenario = Scenario::load(config);
        if parts == 2 {
            put_hub_on_partition_1(&mut scenario.network);
        }
        for delay in delays {
            set_delay(&mut scenario, delay);
        }
        ControllerBuilder::default_with_scenario(scenario)
            .add_agent_source(StopDelayDriverAgentSource)
            .build()
            .unwrap()
            .run();
        compare_event_folder(
            format!("./assets/pt_delays/expected_events_{name}"),
            output_dir.join("output_events"),
        )
        .unwrap();
    }
}

/// Sets the attribute of `delay` on its departure.
fn set_delay(scenario: &mut Scenario, delay: &Delay) {
    let id = Id::<TransitDeparture>::get_from_ext(delay.departure);
    let schedule = &mut scenario.transit_schedule;
    let (index, _) = schedule
        .indexed_departures()
        .find(|(_, departure)| departure.id == id)
        .unwrap_or_else(|| panic!("No departure {}.", delay.departure));
    schedule
        .departure_mut(index)
        .attributes
        .insert(STOP_DELAYS_ATTRIBUTE, delay.delays);
}

/// Without delays, each person rides the departures that its name describes, and every vehicle
/// arrives at and departs from each stop at the planned time, with delay 0.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_base_case() {
    run_and_compare("base_case", &[]);
}

/// `express_0805` reaches center 10 minutes late, at 08:25 (delay 600).
/// `takes_later_but_faster_express` still rides it and starts work at 08:25:02.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_express_0805_late() {
    run_and_compare(
        "express_0805_late",
        &[Delay {
            departure: "express_0805",
            delays: r#"[{"stopIndex":1,"arrivalDelayOffset":600}]"#,
        }],
    );
}

/// `feeder_0800` reaches hub 3 minutes late, at 08:09, after `trunk_0808` left at 08:08.
/// `transfers_with_two_minutes_at_hub` takes the next trunk, `trunk_0815`, and reaches center at
/// 08:21 instead of 08:14.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_feeder_0800_late() {
    run_and_compare(
        "feeder_0800_late",
        &[Delay {
            departure: "feeder_0800",
            delays: r#"[{"stopIndex":1,"arrivalDelayOffset":180}]"#,
        }],
    );
}

/// `trunk_0815` leaves hub 2 minutes late, at 08:17. `waits_at_hub_after_just_missing_trunk`,
/// who reaches hub at 08:16, now catches it and reaches center at 08:23 instead of 08:28.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_trunk_0815_late_2min() {
    run_and_compare(
        "trunk_0815_late_2min",
        &[Delay {
            departure: "trunk_0815",
            delays: r#"[{"stopIndex":0,"departureDelayOffset":120}]"#,
        }],
    );
}

/// `trunk_0815` leaves hub 5 minutes late, at 08:20. `starts_at_hub_after_trunk_departed`, who
/// leaves home at 08:18, and `waits_at_hub_after_just_missing_trunk` both catch it and reach center
/// at 08:26 instead of 08:28.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_trunk_0815_late_5min() {
    run_and_compare(
        "trunk_0815_late_5min",
        &[Delay {
            departure: "trunk_0815",
            delays: r#"[{"stopIndex":0,"departureDelayOffset":300}]"#,
        }],
    );
}

/// `local_0800` leaves suburb 5 minutes late, at 08:05. `local_0802`, scheduled two minutes later,
/// does not overtake it: it leaves suburb and reaches every stop after `local_0800`.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_local_0800_late() {
    run_and_compare(
        "local_0800_late",
        &[Delay {
            departure: "local_0800",
            delays: r#"[{"stopIndex":0,"departureDelayOffset":300}]"#,
        }],
    );
}

/// `local_0800` takes 4 minutes longer from hub to center and reaches center at 08:24; `local_0802`
/// waits in front of center until then. With two partitions, the driver crosses from partition 0
/// to hub on partition 1 and back, and the delay takes effect when it leaves hub on partition 1, so
/// the events show that the delay travels with the driver.
#[deterministic_id_test(matsim_rust)]
fn pt_delays_local_0800_late_before_center() {
    run_and_compare(
        "local_0800_late_before_center",
        &[Delay {
            departure: "local_0800",
            delays: r#"[{"stopIndex":3,"arrivalDelayOffset":240}]"#,
        }],
    );
}

/// The case `local_0800_late` with a routing adapter that streams the timetable snapshots to a
/// router that records them: the base timetable, the start of the iteration and the deltas, whose
/// changes name `local_0800`.
#[deterministic_id_test(matsim_rust)]
fn timetable_updates_reach_the_router() {
    let (address, updates, _) = RecordingRouter::start();

    let mut config = Config::from_args(CommandLineArgs::new_with_path(
        "./assets/pt_delays/pt_delays_config.yml",
    ));
    config.output_mut().output_dir =
        PathBuf::from("./test_output/simulation/pt_delays_timetable_updates");
    let config = Arc::new(config);

    // One thread for each partition and one for the adapter, as in `local_qsim_routing`.
    let barrier = Arc::new(Barrier::new(config.partitioning().num_parts as usize + 1));
    let executor = AsyncExecutor::from_config(&config, barrier.clone());
    let interval = Duration::from_secs(60);
    let factory = TimetableRoutingAdapterFactory::new(
        vec![address],
        config.clone(),
        executor.shutdown_handles(),
        interval,
        Duration::ZERO,
    );
    let (router_handle, send, send_sd) = executor.spawn_thread("router", factory);
    let adapters = vec![
        AdapterHandleBuilder::default()
            .shutdown_sender(send_sd)
            .handle(router_handle)
            .build()
            .unwrap(),
    ];

    let mut scenario = Scenario::load(config);
    set_delay(
        &mut scenario,
        &Delay {
            departure: "local_0800",
            delays: r#"[{"stopIndex":0,"departureDelayOffset":300}]"#,
        },
    );
    let (extension, snapshots) = timetable_snapshots(interval, send_timetable_fn(send.clone()));
    ControllerBuilder::default_with_scenario(scenario)
        .add_agent_source(StopDelayDriverAgentSource)
        .extension(extension)
        .global_barrier(barrier)
        .adapter_handles(adapters)
        .build()
        .unwrap()
        .run();
    snapshots.join();

    let updates: Vec<_> = updates
        .lock()
        .unwrap()
        .iter()
        .map(|update| update.update.clone().expect("An update without content."))
        .collect();

    // Snapshot 0: four routes with nine departures, numbered in the order they are sent.
    let base_routes: Vec<_> = updates
        .iter()
        .map_while(|update| match update {
            Update::BaseRoute(route) => Some(route),
            _ => None,
        })
        .collect();
    assert_eq!(4, base_routes.len());
    let departure_ids: Vec<_> = base_routes
        .iter()
        .flat_map(|route| route.departures.iter().map(|d| d.departure_id.as_str()))
        .collect();
    assert_eq!(9, departure_ids.len());
    let local_0800 = departure_ids
        .iter()
        .position(|id| *id == "local_0800")
        .expect("No departure local_0800 in the base timetable.") as u32;

    // Then the start of iteration 0 and only deltas of it with consecutive snapshot ids. The last
    // deltas of a run may be missing, so their number is not checked.
    match &updates[base_routes.len()] {
        Update::IterationStart(start) => assert_eq!(0, start.iteration),
        other => panic!("Expected the start of iteration 0, got {other:?}."),
    }
    let mut local_0800_changed = false;
    for (i, update) in updates[base_routes.len() + 1..].iter().enumerate() {
        let Update::Delta(delta) = update else {
            panic!("Expected a delta, got {update:?}.");
        };
        assert_eq!(0, delta.iteration);
        assert_eq!(i as u32 + 1, delta.snapshot_id);
        // With an information delay of 0, one snapshot of grace.
        assert_eq!(
            delta.snapshot_id.saturating_sub(1),
            delta.oldest_needed_snapshot_id
        );
        local_0800_changed |= delta.trips.iter().any(|t| t.departure == local_0800);
    }
    assert!(local_0800_changed, "No delta changes local_0800.");
}

/// The case `local_0800_late` with two partitions, a routing adapter that streams the snapshots
/// and routes the pt trips with a preplanning horizon of 10 minutes, against a router that records
/// the requests. Every request names the version of its departure time minus the information
/// delay, and never one that the router had already dropped.
#[deterministic_id_test(matsim_rust)]
fn versioned_requests_reach_the_router() {
    const INTERVAL: Duration = Duration::from_secs(60);
    const INFORMATION_DELAY: Duration = Duration::from_secs(120);

    let (address, _, requests) = RecordingRouter::start();

    let mut config = Config::from_args(CommandLineArgs::new_with_path(
        "./assets/pt_delays/pt_delays_config.yml",
    ));
    config.partitioning_mut().num_parts = 2;
    config.partitioning_mut().method = PartitionMethod::None;
    let output_dir = PathBuf::from("./test_output/simulation/pt_delays_versioned_requests");
    config.output_mut().output_dir = output_dir.clone();
    let config = Arc::new(config);

    // One thread for each partition and one for the adapter, as in `local_qsim_routing`.
    let barrier = Arc::new(Barrier::new(config.partitioning().num_parts as usize + 1));
    let executor = AsyncExecutor::from_config(&config, barrier.clone());
    let factory = TimetableRoutingAdapterFactory::new(
        vec![address],
        config.clone(),
        executor.shutdown_handles(),
        INTERVAL,
        INFORMATION_DELAY,
    );
    let (router_handle, send, send_sd) = executor.spawn_thread("router", factory);
    let adapters = vec![
        AdapterHandleBuilder::default()
            .shutdown_sender(send_sd)
            .handle(router_handle)
            .build()
            .unwrap(),
    ];
    let mut services = ExternalServices::default();
    services.insert(
        ExternalServiceType::Routing("pt".into()),
        send.clone().into(),
    );

    let mut scenario = Scenario::load(config);
    put_hub_on_partition_1(&mut scenario.network);
    set_delay(
        &mut scenario,
        &Delay {
            departure: "local_0800",
            delays: r#"[{"stopIndex":0,"departureDelayOffset":300}]"#,
        },
    );
    let pt_persons = mark_pt_trips_with_horizon(&mut scenario, 600);
    assert!(!pt_persons.is_empty(), "No person with a pt trip.");

    let (extension, snapshots) = timetable_snapshots(INTERVAL, send_timetable_fn(send));
    ControllerBuilder::default_with_scenario(scenario)
        .agent_sources(vec![Arc::new(PreplanningHorizonAgentSource::default())])
        .add_agent_source(StopDelayDriverAgentSource)
        .extension(extension)
        .external_services(services)
        .global_barrier(barrier)
        .adapter_handles(adapters)
        .build()
        .unwrap()
        .run();
    snapshots.join();
    merge_event_folder(
        output_dir.join("output_events"),
        output_dir.join("output_events.xml.zst"),
        false,
    )
    .unwrap();

    // Requests with the same departure time arrive in no fixed order (two partitions and the
    // adapter run in their own threads), so compare them sorted.
    let mut requests = requests.lock().unwrap().clone();
    requests.sort_by(|a, b| {
        (a.departure_time_ns, &a.person_id).cmp(&(b.departure_time_ns, &b.person_id))
    });
    println!("{} recorded requests:", requests.len());
    for request in requests.iter() {
        println!("{request:?}");
    }
    for person in &pt_persons {
        assert!(
            requests.iter().any(|r| &r.person_id == person),
            "No request of {person}."
        );
    }

    let expected = vec![
        ("takes_later_but_faster_express", 0u32, 476u32),
        ("transfers_with_two_minutes_at_hub", 0, 476),
        ("waits_at_hub_after_just_missing_trunk", 0, 486),
        ("starts_at_hub_after_trunk_departed", 0, 496),
    ];

    for (i, request) in requests.iter().enumerate() {
        println!("Request {}: {request:?}", i);

        assert_eq!(
            expected[i].0, request.person_id,
            "Request {i} has wrong person id."
        );
        assert_eq!(
            expected[i].1,
            request.snapshot_version.as_ref().map(|(i, _)| *i).unwrap(),
            "Request {i} has wrong iteration."
        );
        assert_eq!(
            expected[i].2,
            request.snapshot_version.as_ref().map(|(_, v)| *v).unwrap(),
            "Request {i} has wrong snapshot id."
        );
    }
}

/// `feeder_0800` leaves village 3 minutes late, so `transfers_with_two_minutes_at_hub` will reach
/// hub at 08:09, after `trunk_0808` left at 08:08. With an information delay of 2 minutes, the
/// departure of `feeder_0800` from village at 08:03 is the last one at least that long before the
/// arrival at hub (the next stop is hub, so it is the departure that decides). The passenger asks
/// the router (which answers with `local_0800`, reaching center at 08:20) for the rest of its trip
/// from hub at 08:09 and adopts the answer when it alights there. The other persons do not ask:
/// their transfers are on time, or they have none.
///
/// Compared with the same delay without rerouting, only the events of this passenger after hub
/// differ in `expected_events_in_vehicle_rerouting`: it enters `local_0800` at 08:10 instead of
/// `trunk_0815` at 08:15 and leaves it at center at 08:20 instead of 08:21, so its arrival, the
/// interaction and the walk at center and the start of work are 60 s earlier (08:20:00 to 08:20:02
/// instead of 08:21:00 to 08:21:02). Its walk and its wait at hub are the same, since the answer
/// starts with the same walk and interaction as the plan.
#[deterministic_id_test(matsim_rust)]
fn a_passenger_reroutes_in_the_vehicle_before_a_missed_transfer() {
    const INTERVAL: Duration = Duration::from_secs(60);
    const INFORMATION_DELAY: Duration = Duration::from_secs(120);
    const PASSENGER: &str = "transfers_with_two_minutes_at_hub";

    for parts in [1, 2] {
        let mut config = Config::from_args(CommandLineArgs::new_with_path(
            "./assets/pt_delays/pt_delays_config.yml",
        ));
        if parts == 2 {
            config.partitioning_mut().num_parts = 2;
            config.partitioning_mut().method = PartitionMethod::None;
        }
        let output_dir = PathBuf::from(format!(
            "./test_output/simulation/pt_delays_in_vehicle_rerouting_{parts}"
        ));
        config.output_mut().output_dir = output_dir.clone();
        let config = Arc::new(config);

        let mut scenario = Scenario::load(config.clone());
        if parts == 2 {
            put_hub_on_partition_1(&mut scenario.network);
        }
        set_delay(
            &mut scenario,
            &Delay {
                departure: "feeder_0800",
                delays: r#"[{"stopIndex":0,"departureDelayOffset":180}]"#,
            },
        );
        let answer = answer_with_local_0800(&scenario, PASSENGER);
        let (address, _, _) =
            RecordingRouter::start_with_answers(HashMap::from([(PASSENGER.to_string(), answer)]));

        // One thread for each partition and one for the adapter, as in `local_qsim_routing`.
        let barrier = Arc::new(Barrier::new(parts + 1));
        let executor = AsyncExecutor::from_config(&config, barrier.clone());
        let factory = TimetableRoutingAdapterFactory::new(
            vec![address],
            config.clone(),
            executor.shutdown_handles(),
            INTERVAL,
            INFORMATION_DELAY,
        );
        let (router_handle, send, send_sd) = executor.spawn_thread("router", factory);
        let adapters = vec![
            AdapterHandleBuilder::default()
                .shutdown_sender(send_sd)
                .handle(router_handle)
                .build()
                .unwrap(),
        ];
        let mut services = ExternalServices::default();
        services.insert(
            ExternalServiceType::Routing("pt".into()),
            send.clone().into(),
        );

        // No preplanning horizon, so the only requests are those from the vehicles.
        let (extension, snapshots) = timetable_snapshots(INTERVAL, send_timetable_fn(send));
        ControllerBuilder::default_with_scenario(scenario)
            .agent_sources(vec![Arc::new(PreplanningHorizonAgentSource {
                in_vehicle_rerouting: Some(InVehicleRerouting {
                    information_delay: INFORMATION_DELAY,
                }),
                early_requests: None,
            })])
            .add_agent_source(StopDelayDriverAgentSource)
            .extension(extension)
            .external_services(services)
            .global_barrier(barrier)
            .adapter_handles(adapters)
            .build()
            .unwrap()
            .run();
        snapshots.join();

        compare_event_folder(
            "./assets/pt_delays/expected_events_in_vehicle_rerouting",
            output_dir.join("output_events"),
        )
        .unwrap();
    }
}

/// The answer of the router to the passenger: the plan elements of the passenger from the walk at
/// hub to the walk at center, with `local_0800` (leaves hub at 08:10) instead of `trunk_0808`. The
/// elements are copies of those of the plan (a walk and an interaction at hub, the pt leg and an
/// interaction and a walk at center).
fn answer_with_local_0800(scenario: &Scenario, person: &str) -> Vec<InternalPlanElement> {
    let person = scenario
        .population
        .persons
        .values()
        .find(|p| p.id().external() == person)
        .unwrap_or_else(|| panic!("No person {person}."));
    let mut answer = person.selected_plan().unwrap().elements[5..10].to_vec();
    let InternalPlanElement::Leg(leg) = &mut answer[2] else {
        panic!("Expected the pt leg.");
    };
    let Some(InternalRoute::Pt(route)) = &mut leg.route else {
        panic!("Expected a pt route.");
    };
    route.description.transit_route_id = Id::<TransitRoute>::get_from_ext("local_suburb_center");
    route.description.transit_line_id = Id::<TransitLine>::get_from_ext("local");
    route.description.boarding_time = Some(SimTime::from_secs(8 * 3600 + 600));
    answer
}

/// Marks the origin activity of every pt trip of the selected plans with `PREPLANNING_HORIZON`
/// (seconds). Returns the ids of the persons with such a trip.
fn mark_pt_trips_with_horizon(scenario: &mut Scenario, horizon: u32) -> BTreeSet<String> {
    let mut persons = BTreeSet::new();
    for person in scenario.population.persons.values_mut() {
        let id = person.id().external().to_string();
        let plan = person.selected_plan_mut();
        for span in get_trip_spans_default(&plan.elements) {
            if identify_main_mode(span.trip_elements(&plan.elements)).is_some_and(|m| m == "pt") {
                span.origin_mut(&mut plan.elements)
                    .attributes
                    .insert(PREPLANNING_HORIZON, horizon);
                persons.insert(id.clone());
            }
        }
    }
    persons
}

/// Puts the node hub and the links into it on partition 1 and leaves everything else on partition 0
/// (a link belongs to the partition of its to-node). So local changes partitions twice, feeder ends
/// on partition 1 and trunk starts there, and the transfers at hub happen on another partition than
/// the trips start.
fn put_hub_on_partition_1(network: &mut Network) {
    let hub = Id::<Node>::get_from_ext("hub");
    network.get_node_mut(&hub).partition = 1;
    for link in network.get_node(&hub).in_links.clone() {
        network.get_link_mut(&link).partition = 1;
    }
}
