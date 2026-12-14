//! One simulation run with timetable snapshots that are streamed to external routers. Persons with
//! a preplanning horizon send routing requests that name a timetable version, and the drivers
//! carry out the stop delays of the departures' `delays` attribute. `--interval` is passed to both
//! the snapshots and the adapter, so there is only one place to set it and the two cannot differ.
//! With `--in-vehicle-rerouting`, pt passengers also ask the routers for the rest of their trip in
//! their vehicle when they will likely miss a planned transfer. With `--early-requests`, agents ask for
//! the trip after their next activity when they leave the current one, if they will arrive late.

use clap::Parser;
use matsim_rust::external_services::routing::timetable_adapter::{
    TimetableRoutingAdapterFactory, send_timetable_fn,
};
use matsim_rust::external_services::{AdapterHandleBuilder, AsyncExecutor, ExternalServiceType};
use matsim_rust::simulation::agents::agent_logic::{EarlyRequests, InVehicleRerouting};
use matsim_rust::simulation::build_info::GIT_VERSION;
use matsim_rust::simulation::config::Config;
use matsim_rust::simulation::controller::ExternalServices;
use matsim_rust::simulation::controller::controller::ControllerBuilder;
use matsim_rust::simulation::logging::init_std_out_logging_thread_local;
use matsim_rust::simulation::population::agent_source::PreplanningHorizonAgentSource;
use matsim_rust::simulation::pt::snapshot_thread::timetable_snapshots;
use matsim_rust::simulation::pt::stop_delays::StopDelayDriverAgentSource;
use matsim_rust::simulation::scenario::Scenario;
use matsim_rust::simulation::scenario::population::PREPLANNING_HORIZON;
use matsim_rust::simulation::scenario::trip_structure_utils::{
    get_trip_spans_default, identify_main_mode,
};
use std::sync::{Arc, Barrier};
use std::time::Duration;
use tracing::info;

#[derive(Parser, Debug, Clone)]
#[command(author, version = GIT_VERSION, about, long_about = None)]
struct TimetableRoutingCommandLineArgs {
    /// Addresses of the external routers.
    #[clap(long, short, num_args = 1.., value_delimiter = ' ')]
    router_ip: Vec<String>,
    /// Interval of the timetable snapshots in seconds (the snapshot interval).
    #[clap(long)]
    interval: u64,
    /// Time in seconds by which information about the timetable reaches the router.
    #[clap(long)]
    information_delay: u64,
    /// Preplanning horizon of pt trips in seconds. Without it, no person asks before its trips.
    /// Without it and without `--in-vehicle-rerouting`, no person sends routing requests and only
    /// the timetable stream runs.
    #[clap(long)]
    horizon: Option<u32>,
    /// pt passengers ask the routers in their vehicle for the rest of their trip when they will
    /// likely miss a planned transfer, with the information delay of `--information-delay`.
    #[clap(long)]
    in_vehicle_rerouting: bool,
    /// Agents ask for the trip after their next activity when they leave the current one if they will arrive after
    /// its wake-up, and adopt the answer if they depart at most this many seconds after or before the predicted
    /// departure, before it at most `--information-delay` (see `EarlyRequests`). Needs `--horizon` to have an effect.
    #[clap(long)]
    early_requests: Option<u64>,
    #[clap(flatten)]
    delegate: matsim_rust::simulation::config::CommandLineArgs,
}

#[hotpath::main]
fn main() {
    let _guard = init_std_out_logging_thread_local();
    let args = TimetableRoutingCommandLineArgs::parse();

    info!("Starting with args: {:?}", args);

    let config = Arc::new(Config::from_args(args.delegate));
    let interval = Duration::from_secs(args.interval);
    let information_delay = Duration::from_secs(args.information_delay);

    // One thread for each partition and one for the adapter.
    let total_thread_count = config.partitioning().num_parts + 1;
    let barrier = Arc::new(Barrier::new(total_thread_count as usize));

    let executor = AsyncExecutor::from_config(&config, barrier.clone());
    let factory = TimetableRoutingAdapterFactory::new(
        args.router_ip,
        config.clone(),
        executor.shutdown_handles(),
        interval,
        information_delay,
    );
    let (router_handle, send, send_sd) = executor.spawn_thread("router", factory);

    // Creating the adapter handle. This is necessary for regulated shutdown of the adapter thread.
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
    if let Some(horizon) = args.horizon {
        let marked = mark_pt_trips_with_horizon(&mut scenario, horizon);
        info!("{marked} pt trips got the preplanning horizon of {horizon} s.");
    }

    let (extension, snapshots) = timetable_snapshots(interval, send_timetable_fn(send));
    let in_vehicle_rerouting = args.in_vehicle_rerouting.then(|| {
        info!("pt passengers reroute in their vehicle, information delay {information_delay:?}.");
        InVehicleRerouting { information_delay }
    });
    let early_requests = args.early_requests.map(|tolerance| {
        info!("agents ask early, tolerance {tolerance} s.");
        EarlyRequests {
            tolerance: Duration::from_secs(tolerance),
            information_delay: Some(information_delay),
        }
    });
    let agent_source = PreplanningHorizonAgentSource {
        in_vehicle_rerouting,
        early_requests,
    };
    ControllerBuilder::default_with_scenario(scenario)
        .agent_sources(vec![Arc::new(agent_source)])
        .add_agent_source(StopDelayDriverAgentSource)
        .extension(extension)
        .external_services(services)
        .global_barrier(barrier)
        .adapter_handles(adapters)
        .build()
        .unwrap()
        .run();
    snapshots.join();
}

/// Marks the origin activity of every pt trip of the selected plans with `PREPLANNING_HORIZON`
/// (seconds). Returns the number of marked trips.
fn mark_pt_trips_with_horizon(scenario: &mut Scenario, horizon: u32) -> usize {
    let mut marked = 0;
    for person in scenario.population.persons.values_mut() {
        let plan = person.selected_plan_mut();
        for span in get_trip_spans_default(&plan.elements) {
            if identify_main_mode(span.trip_elements(&plan.elements)).is_some_and(|m| m == "pt") {
                span.origin_mut(&mut plan.elements)
                    .attributes
                    .insert(PREPLANNING_HORIZON, horizon);
                marked += 1;
            }
        }
    }
    marked
}
