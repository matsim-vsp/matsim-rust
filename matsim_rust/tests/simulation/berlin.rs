use macros::deterministic_id_test;
use matsim_rust::simulation::config::Config;
use matsim_rust::simulation::controller::controller::ControllerBuilder;
use matsim_rust::simulation::events::utils::compare_event_folder;
use matsim_rust::simulation::scenario::Scenario;
use matsim_rust::simulation::scoring::OnlyTravelTimeDependentScoring;
use std::path::PathBuf;

#[deterministic_id_test(matsim_rust)]
fn test_berlin_1() {
    test_berlin(1);
}

// The transit network is not connected to the road network. With `NonMainModeLinks::Include`, METIS
// could therefore create a partition that shares no link with the other one. By default, METIS only
// partitions the road network, and the transit nodes are assigned to the partition of the nearest
// road node.
#[deterministic_id_test(matsim_rust)]
fn test_berlin_2() {
    test_berlin(2);
}

/// Runs the 0.1pct sample of Berlin v6.4 with schedule-based transit (see `config.yml`) and compares
/// the events with the expected ones.
/// Runs only 0-10h because otherwise the events file would be too large (45MB instead of 12MB).
/// Thus, it produces stuckEvents at the end.
fn test_berlin(parts: u32) {
    let mut config = Config::from_path("./assets/berlin-v6.4/config.yml");
    config.partitioning_mut().num_parts = parts;
    let output_dir = PathBuf::from(format!(
        "./test_output/simulation/berlin-v6.4-0.1pct-{}",
        parts
    ));
    config.output_mut().output_dir = output_dir.clone();

    let scenario = Scenario::load(config);
    let controller = ControllerBuilder::default_with_scenario(scenario)
        .scoring_function(Box::new(OnlyTravelTimeDependentScoring))
        .build()
        .unwrap();
    controller.run();

    compare_event_folder(
        "./tests/resources/berlin-v6.4-0.1pct",
        output_dir.join("output_events"),
    )
    .unwrap();
}
