use clap::Parser;
use matsim_rust::external_services::routing::RoutingServiceAdapterFactory;
use matsim_rust::external_services::{AsyncExecutor, ExternalServiceType};
use matsim_rust::simulation::build_info::GIT_VERSION;
use matsim_rust::simulation::config::Config;
use matsim_rust::simulation::controller::ExternalServices;
use matsim_rust::simulation::controller::controller::ControllerBuilder;
use matsim_rust::simulation::logging::init_std_out_logging_thread_local;
use matsim_rust::simulation::population::agent_source::PreplanningHorizonAgentSource;
use matsim_rust::simulation::scenario::Scenario;
use std::sync::Arc;
use tracing::info;

#[derive(Parser, Debug, Clone)]
#[command(author, version = GIT_VERSION, about, long_about = None)]
struct RoutingCommandLineArgs {
    #[clap(long, short, num_args = 1.., value_delimiter = ' ')]
    router_ip: Vec<String>,
    #[clap(flatten)]
    delegate: matsim_rust::simulation::config::CommandLineArgs,
}

#[hotpath::main]
fn main() {
    let _guard = init_std_out_logging_thread_local();
    let args = RoutingCommandLineArgs::parse();

    info!("Starting with args: {:?}", args);

    let config = Arc::new(Config::from_args(args.delegate));

    // Configuring the routing adapter. We need
    // - the IP address of the router service
    // - the configuration of the simulation
    // - the shutdown handles of the executor (= receiver of shutdown signals from the controller)
    // The AsyncExecutor will spawn a thread for the routing service adapter and an async runtime.
    let executor = AsyncExecutor::from_config(&config);
    let factory = RoutingServiceAdapterFactory::new(
        args.router_ip,
        config.clone(),
        executor.shutdown_handles(),
    );

    // Spawning the routing service adapter in a separate thread. The adapter will be run in its own tokio runtime.
    // This function returns
    // - the adapter handle, which the controller needs to wait until the adapter is ready and for a regulated
    //   shutdown of the adapter thread. Otherwise, the adapter might be stuck in a loop.
    // - a channel for sending requests to the adapter
    let (router_handle, send) = executor.spawn_thread("router", factory);

    // The request sender is passed to the controller.
    let mut services = ExternalServices::default();
    services.insert(ExternalServiceType::Routing("pt".into()), send.into());

    // Load mod
    let scenario = Scenario::load(config);

    // Create controller
    let controller = ControllerBuilder::default_with_scenario(scenario)
        .external_services(services)
        .agent_sources(vec![Arc::new(PreplanningHorizonAgentSource::default())])
        .adapter_handles(vec![router_handle])
        .build()
        .unwrap();

    // Run controller
    controller.run();
}
