use crate::external_services::AdapterHandle;
use crate::simulation::config::{
    CompressionType, Config, Logging, OverwriteFiles, ScoringMode, TransitSimulation, WriteEvents,
    write_config,
};
use crate::simulation::controller::{
    ExternalServices, MobsimWorkerPool, MobsimWorkerPoolArgumentsBuilder, ReplanningPool,
    ScoringPool,
};
use crate::simulation::framework_events::{
    ControllerEvent, ControllerEventsManager, ControllerListenerRegisterFn,
    WorkerListenerRegisterFunction,
};
use crate::simulation::id::Id;
use crate::simulation::io::OutputFile;
use crate::simulation::network::LinkStorageCapacities;
use crate::simulation::population::agent_source::{
    DynAgentSource, IntoDynAgentSource, TransitDriverAgentSource, default_agent_sources,
};
use crate::simulation::replanning::routing::a_star::{AStar, AltHeuristic};
use crate::simulation::replanning::routing::cost::ScoringBasedTravelTimeAndDisutility;
use crate::simulation::replanning::routing::network_routing::NetworkRoutingModule;
use crate::simulation::replanning::routing::teleportation::TeleportationRoutingModule;
use crate::simulation::replanning::routing::travel_time_calculator::{
    GlobalTravelTimeCalculator, PartitionTravelTimeCollector,
};
use crate::simulation::replanning::routing::{RoutingModule, TripRouter};
use crate::simulation::scenario::population::Population;
use crate::simulation::scenario::prepare::prepare_for_mobsim::prepare_for_mobsim;
use crate::simulation::scenario::prepare::prepare_for_sim::prepare_for_sim;
use crate::simulation::scenario::vehicles;
use crate::simulation::scenario::{ControllerScenario, Scenario};
use crate::simulation::scoring;
use crate::simulation::scoring::{PersonExperiences, PlanScorer, write_scoring_parameter_sets};
use crate::simulation::{id, io, logging};
use derive_more::Debug;
use fs_extra::dir::CopyOptions;
use itertools::Itertools;
use nohash_hasher::IntMap;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Barrier};
use std::time::Duration;
use std::{fs, mem};
use tracing::{info, warn};

#[derive(Debug)]
pub struct Controller {
    scenario: ControllerScenario,
    link_storage_capacities: LinkStorageCapacities,
    config: Arc<Config>,
    #[debug(skip)]
    agent_sources: Vec<DynAgentSource>,
    controller_events_manager: ControllerEventsManager,
    #[debug(skip)]
    worker_listener: HashMap<u32, Vec<Box<WorkerListenerRegisterFunction>>>,
    external_services: ExternalServices,
    global_barrier: Arc<Barrier>,
    adapter_handles: Vec<AdapterHandle>,
    trip_router: TripRouter,
    #[debug(skip)]
    experienced_plan_collection: scoring::ExperiencedPlansCollection,
    #[debug(skip)]
    scoring_function: Option<Box<dyn PlanScorer>>,
}

/// Registrations that an extension adds to the controller once the scenario is prepared, see
/// [`ControllerBuilder::extension`].
#[derive(Default)]
pub struct Extension {
    pub worker_listeners: HashMap<u32, Vec<Box<WorkerListenerRegisterFunction>>>,
    pub controller_listeners: Vec<Box<ControllerListenerRegisterFn>>,
}

pub struct ControllerBuilder {
    scenario: Scenario,
    agent_sources: Vec<DynAgentSource>,
    controller_event_register_fn: Vec<Box<ControllerListenerRegisterFn>>,
    worker_listener_register_fn: HashMap<u32, Vec<Box<WorkerListenerRegisterFunction>>>,
    external_services: ExternalServices,
    adapter_handles: Vec<AdapterHandle>,
    scoring_function: Option<Box<dyn PlanScorer>>,
    /// Network mode -> mode whose observed travel times its router uses, see
    /// [`ControllerBuilder::travel_time_mode`].
    travel_time_modes: HashMap<String, String>,
    extensions: Vec<Box<dyn FnOnce(&ControllerScenario) -> Extension>>,
}

impl ControllerBuilder {
    pub fn default_with_scenario(scenario: Scenario) -> Self {
        ControllerBuilder {
            scenario,
            agent_sources: default_agent_sources(),
            controller_event_register_fn: Vec::new(),
            worker_listener_register_fn: HashMap::new(),
            external_services: ExternalServices::default(),
            adapter_handles: Vec::new(),
            scoring_function: None,
            travel_time_modes: HashMap::new(),
            extensions: Vec::new(),
        }
    }

    // Implementing a custom build function in order to set the barrier if not set by the user.
    pub fn build(mut self) -> Result<Controller, String> {
        let bin_size = self
            .scenario
            .config
            .travel_time_calculator()
            .bin_duration(self.scenario.config.qsim().ticks_per_second)?;
        let num_parts = self.scenario.config.partitioning().num_parts;
        let end_time = self.scenario.config.qsim().end_time;

        // the barrier of the mobsim workers, which they wait at before their first iteration
        let barrier = Arc::new(Barrier::new(num_parts as usize));

        let mut controller_event_manager = ControllerEventsManager::default();
        for register_fn in self.controller_event_register_fn {
            register_fn(&mut controller_event_manager);
        }

        // Prepare the scenario once, before it is shared, e.g. with the routing modules. The
        // scoring registrations below also need the resolved activity links.
        prepare_for_sim(&mut self.scenario)
            .unwrap_or_else(|err| panic!("{err}: {:?}", err.issues()));

        let link_storage_capacities = LinkStorageCapacities::from_network(
            &self.scenario.network,
            self.scenario.config.qsim(),
        );
        let scenario: ControllerScenario = self.scenario.into();
        let config = scenario.core.config.clone();

        for extension in mem::take(&mut self.extensions) {
            let extension = extension(&scenario);
            for (rank, listeners) in extension.worker_listeners {
                self.worker_listener_register_fn
                    .entry(rank)
                    .or_default()
                    .extend(listeners);
            }
            for register_fn in extension.controller_listeners {
                register_fn(&mut controller_event_manager);
            }
        }

        // Without scoring, no backpacking engines are registered and no experienced plans are collected.
        let experienced_plans = if config.scoring().mode == ScoringMode::Enabled {
            let (worker_registrations, controller_registration, experienced_plans) =
                scoring::create_registrations(&scenario);
            for (rank, registrations) in worker_registrations {
                self.worker_listener_register_fn
                    .entry(rank)
                    .or_default()
                    .extend(registrations);
            }
            controller_registration(&mut controller_event_manager);
            experienced_plans
        } else {
            scoring::ExperiencedPlansCollection::default()
        };

        let global_ttc = Arc::new(GlobalTravelTimeCalculator::new(
            num_parts as usize,
            bin_size,
            Duration::from_secs(u64::from(config.qsim().end_time)),
        ));
        let router = Self::create_trip_router(
            config.as_ref(),
            &scenario,
            global_ttc.clone(),
            &self.travel_time_modes,
        )?;

        for i in 0..num_parts {
            let net = scenario.core.network.clone();
            let global_ttc = global_ttc.clone();
            let travel_time_collector = move || {
                Rc::new(RefCell::new(PartitionTravelTimeCollector::new(
                    bin_size,
                    Duration::from_secs(u64::from(end_time)),
                )))
            };
            self.worker_listener_register_fn
                .entry(i)
                .or_default()
                .push(Box::new(move |events, mobsim, partition, _migration| {
                    let ttc = travel_time_collector();
                    PartitionTravelTimeCollector::register_events(&ttc, events);
                    PartitionTravelTimeCollector::register_travel_time_publication(
                        &ttc, global_ttc, net, i, mobsim,
                    );
                    PartitionTravelTimeCollector::register_partition_events(&ttc, partition);
                }));
        }

        let mut agent_sources = self.agent_sources;
        if matches!(
            config.transit().simulation,
            TransitSimulation::ScheduleBasedTeleportation
        ) && !agent_sources
            .iter()
            .any(|source| source.creates_transit_drivers())
        {
            agent_sources.push(Arc::new(TransitDriverAgentSource));
        }

        Ok(Controller {
            scenario,
            link_storage_capacities,
            config,
            agent_sources,
            controller_events_manager: controller_event_manager,
            worker_listener: self.worker_listener_register_fn,
            external_services: self.external_services,
            global_barrier: barrier,
            adapter_handles: self.adapter_handles,
            trip_router: router,
            experienced_plan_collection: experienced_plans,
            scoring_function: self.scoring_function,
        })
    }

    /// Adds an extension. It is called in [`ControllerBuilder::build`], after the scenario is
    /// prepared, and its registrations are added to the others. Can be called several times.
    pub fn extension(
        mut self,
        extension: impl FnOnce(&ControllerScenario) -> Extension + 'static,
    ) -> Self {
        self.extensions.push(Box::new(extension));
        self
    }

    pub fn controller_event_register_fn(
        mut self,
        v: Vec<Box<ControllerListenerRegisterFn>>,
    ) -> Self {
        self.controller_event_register_fn = v;
        self
    }

    /// Replaces the agent sources, by default [`default_agent_sources`]. A mobsim asks them one
    /// after the other. For schedule-based transit, [`Self::build`] adds a
    /// [`TransitDriverAgentSource`](crate::simulation::population::agent_source::TransitDriverAgentSource)
    /// unless one of the sources creates the transit drivers.
    pub fn agent_sources(mut self, sources: Vec<DynAgentSource>) -> Self {
        self.agent_sources = sources;
        self
    }

    pub fn add_agent_source(mut self, source: impl IntoDynAgentSource) -> Self {
        self.agent_sources.push(source.into_dyn_agent_source());
        self
    }

    pub fn scoring_function(mut self, scoring_function: Box<dyn PlanScorer>) -> Self {
        self.scoring_function = Some(scoring_function);
        self
    }

    pub fn external_services(mut self, e: ExternalServices) -> Self {
        self.external_services = e;
        self
    }

    /// Lets the router of the network mode `mode` use the observed travel times of
    /// `travel_time_mode`, like MATSim's `addTravelTimeBinding(mode).to(...)`. This is meant for
    /// modes that the mobsim does not move on the network, so that no travel times are observed for
    /// them, e.g. ride teleported along its network route, which should see the travel times of car.
    /// The cost factors stay those of `mode`. The mapping is not chained: if `travel_time_mode` is
    /// mapped itself, `mode` still uses the travel times observed for `travel_time_mode`. A later
    /// call for the same `mode` replaces the earlier one.
    pub fn travel_time_mode(mut self, mode: &str, travel_time_mode: &str) -> Self {
        self.travel_time_modes
            .insert(mode.to_string(), travel_time_mode.to_string());
        self
    }

    pub fn adapter_handles(mut self, v: Vec<AdapterHandle>) -> Self {
        self.adapter_handles = v;
        self
    }

    pub fn worker_listener_register_fn(
        mut self,
        worker_listener_register_fn: HashMap<u32, Vec<Box<WorkerListenerRegisterFunction>>>,
    ) -> Self {
        self.worker_listener_register_fn = worker_listener_register_fn;
        self
    }

    fn create_trip_router(
        config: &Config,
        controller_scenario: &ControllerScenario,
        global_ttc: Arc<GlobalTravelTimeCalculator>,
        travel_time_modes: &HashMap<String, String>,
    ) -> Result<TripRouter, String> {
        check_travel_time_modes(config, travel_time_modes)?;

        let mut routers: IntMap<Id<String>, Arc<dyn RoutingModule>> = IntMap::default();

        // for every teleported mode, create the corresponding router.
        for t in &config.routing().teleported_mode_params {
            let id = Id::create(&t.mode);

            let module = Arc::new(TeleportationRoutingModule::new(
                id.clone(),
                t.beeline_distance_factor,
                t.teleported_mode_speed,
            ));

            routers.insert(id, module);
        }

        let access_egress_mode = Id::create(&config.routing().access_egress_mode);

        for mode in &config.routing().network_modes {
            let id = Id::create(mode);
            let Some(access_egress) = routers.get(&access_egress_mode).cloned() else {
                return Err(format!(
                    "No {} access/egress router found for mode {}. Please ensure that the teleported mode params include the configured access/egress mode.",
                    access_egress_mode.external(),
                    id.external(),
                ));
            };
            let mut time_utility = ScoringBasedTravelTimeAndDisutility::new(
                &controller_scenario.core.scoring_parameters,
                id.clone(),
                global_ttc.clone(),
            );
            if let Some(travel_time_mode) = travel_time_modes.get(mode) {
                info!(
                    "The router of mode {mode} uses the observed travel times of mode {travel_time_mode}."
                );
                time_utility = time_utility.with_travel_time_mode(Id::create(travel_time_mode));
            }
            let time_utility = Arc::new(time_utility);
            let astar = AStar::<AltHeuristic>::new(
                controller_scenario.core.network.clone(),
                Some(id.clone()),
                time_utility.clone(),
                time_utility,
            )
            .map_err(|error| {
                format!(
                    "Failed to create network router for mode {}: {error}",
                    id.external()
                )
            })?;

            let module: Arc<dyn RoutingModule> = Arc::new(NetworkRoutingModule::new(
                id.clone(),
                access_egress,
                Box::new(astar),
                controller_scenario.core.clone(),
            ));

            routers.insert(id, module);
        }

        Ok(TripRouter::new(routers))
    }
}

#[hotpath::measure_all]
impl Controller {
    /// Runs the simulation and joins all threads before returning.
    pub fn run(mut self) {
        let first_iteration = self.config.controller().first_iteration;
        let last_iteration = self.config.controller().last_iteration;
        assert!(
            first_iteration <= last_iteration,
            "Invalid simulation iteration range: first_iteration ({first_iteration}) must be less than or equal to last_iteration ({last_iteration})."
        );
        assert!(
            self.config.output().write_events == WriteEvents::None
                || self.config.controller().write_events_interval > 0,
            "Invalid controller config: write_events_interval must be greater than 0 when event writing is enabled."
        );
        assert!(
            self.config.controller().write_plans_interval > 0,
            "Invalid controller config: write_plans_interval must be greater than 0."
        );

        self.controller_events_manager
            .reset_iteration(first_iteration);
        self.controller_events_manager
            .process_event(ControllerEvent::startup(first_iteration == last_iteration));

        let output_path = io::resolve_path(self.config.context(), &self.config.output().output_dir);
        let iters_path = output_path.join("ITERS");

        prepare_output_directory(&output_path, self.config.output().overwrite_files)
            .unwrap_or_else(|err| panic!("{err}"));
        fs::create_dir_all(&iters_path).expect("Failed to create iters output path");

        if Logging::Info == self.config.output().logging {
            let log_path = output_path.join("logs");
            fs::create_dir_all(&log_path).expect("Failed to create logs output path");
        }

        // Initialized after the output directory is prepared, so the controller files are not deleted.
        let _log_guards = logging::init_controller_logging(&self.config);

        let mut mobsim_workers = self.start_mobsim_workers();
        let scoring_pool = ScoringPool::new(&self.scenario.core, self.scoring_function.take());
        let replanning_pool = ReplanningPool::new(&self.scenario.core, self.trip_router.clone());

        // The start-up of external services (e.g. connecting to routers) belongs to no phase.
        if !self.adapter_handles.is_empty() {
            info!(
                "Waiting for {} external service adapter(s) to be ready",
                self.adapter_handles.len()
            );
            for adapter in &mut self.adapter_handles {
                adapter.wait_until_ready();
            }
            info!("All external service adapters are ready");
        }

        for iteration in first_iteration..=last_iteration {
            if iteration != first_iteration {
                self.controller_events_manager.reset_iteration(iteration);
            }
            self.run_iteration(
                iteration,
                last_iteration,
                &mut mobsim_workers,
                &scoring_pool,
                &replanning_pool,
                &iters_path,
            );
        }

        mobsim_workers.shutdown();

        info!("Writing output files:");
        if self.config.output().compression_type.is_protobuf() {
            info!("    ... ID store ...");
            self.write_output_id_store(&output_path);
        }
        info!("    ... Config ...");
        self.write_output_config(output_path.clone());
        self.write_output_scoring_parameters(&output_path);
        info!("    ... Network ...");
        self.write_output_network(output_path.clone());
        info!("    ... Facilities ...");
        self.write_output_facilities(&output_path);
        info!("    ... Vehicles ...");
        self.write_output_vehicles(&output_path);
        info!("    ... Population ...");
        self.write_output_population(output_path.clone());
        // Like MATSim, the transit files are only written if transit is used: with a schedule as input, also if
        // transit is teleported, or if it is simulated schedule based.
        if self.config.transit().schedule_path.is_some()
            || matches!(
                self.config.transit().simulation,
                TransitSimulation::ScheduleBasedTeleportation
            )
        {
            info!("    ... Transit schedule and vehicles ...");
            self.write_output_transit(&output_path);
        }

        if self.config.output().write_events == WriteEvents::File {
            info!("Copying events to main output directory");
            self.copy_events_file(output_path.clone(), last_iteration);
        }

        self.controller_events_manager
            .process_event(ControllerEvent::shutdown(true));

        // Last, so that external services such as routers, which end on Shutdown, end together with the simulation
        // and not while it still writes its output. This waits until the adapters have sent Shutdown.
        self.shutdown_adapters();
    }

    fn run_iteration(
        &mut self,
        iteration: u32,
        end_iter: u32,
        mobsim_workers: &mut MobsimWorkerPool,
        scoring_pool: &ScoringPool,
        replanning_pool: &ReplanningPool,
        iters_path: impl AsRef<Path>,
    ) {
        let is_last_iteration = iteration == end_iter;
        info!("=========== Start Iteration {} ===========", iteration);

        self.controller_events_manager
            .process_event(ControllerEvent::iteration_starts(is_last_iteration));

        let population = self.run_mobsim_phase(iteration, is_last_iteration, mobsim_workers);
        let (population, experienced_plans) =
            self.run_scoring_phase(iteration, is_last_iteration, scoring_pool, population);

        if let Some(experienced_plans) = experienced_plans
            && self.config.scoring().write_experienced_plans
            && self
                .config
                .controller()
                .should_write_plans(iteration, is_last_iteration)
        {
            self.write_experienced_plans(
                iteration,
                is_last_iteration,
                experienced_plans,
                &population,
            );
        }

        if self
            .config
            .controller()
            .should_write_plans(iteration, is_last_iteration)
        {
            self.write_iteration_files(iteration, iters_path, &population);
        }

        let population = if is_last_iteration {
            population
        } else {
            self.run_replanning_phase(iteration, replanning_pool, population)
        };

        self.scenario.replace_population(population);

        self.controller_events_manager
            .process_event(ControllerEvent::iteration_ends(is_last_iteration));

        info!("=========== End Iteration {} ===========", iteration);
    }

    #[tracing::instrument(level = "info", skip_all, fields(iteration = iteration))]
    fn run_mobsim_phase(
        &mut self,
        iteration: u32,
        is_last_iteration: bool,
        mobsim_workers: &mut MobsimWorkerPool,
    ) -> Population {
        info!("Starting mobsim phase for iteration {iteration}");

        self.controller_events_manager
            .process_event(ControllerEvent::before_mobsim(is_last_iteration));

        prepare_for_mobsim(&mut self.scenario, &self.trip_router)
            .unwrap_or_else(|err| panic!("{err}: {:?}", err.issues()));
        let inputs = self
            .scenario
            .split_for_mobsim(&self.link_storage_capacities);
        let agents = mobsim_workers.run_mobsim(iteration, is_last_iteration, inputs);

        self.controller_events_manager
            .process_event(ControllerEvent::after_mobsim(is_last_iteration));

        Population::from_agents(agents)
    }

    #[tracing::instrument(level = "info", skip_all, fields(iteration = iteration))]
    fn run_scoring_phase(
        &mut self,
        iteration: u32,
        is_last_iteration: bool,
        scoring_pool: &ScoringPool,
        mut population: Population,
    ) -> (Population, Option<Vec<PersonExperiences>>) {
        info!("Starting scoring phase for iteration {iteration}");

        self.controller_events_manager
            .process_event(ControllerEvent::scoring(is_last_iteration));

        if self.config.scoring().mode == ScoringMode::Disabled {
            info!("Scoring is disabled. Selected plans receive no score in iteration {iteration}");
            for person in population.persons.values_mut() {
                person.selected_plan_mut().score = None;
            }
            return (population, None);
        }

        let mut experienced_plans = self.experienced_plan_collection.take(iteration);
        assert_eq!(
            population.persons.len(),
            experienced_plans.iter().map(|e| e.len()).sum::<usize>(),
            "Experienced population size differs from the mobsim population in iteration {iteration}."
        );

        info!(
            "Scoring population of {} persons in iteration {iteration}",
            population.persons.len()
        );
        scoring_pool.score_population(&mut experienced_plans, &mut population, iteration);
        info!("Finished scoring population in iteration {iteration}");

        (population, Some(experienced_plans))
    }

    /// Writes the experienced plans of the iteration. A span of its own, so that the scoring phase does not include
    /// the writing.
    #[tracing::instrument(level = "info", skip_all, fields(iteration = iteration))]
    fn write_experienced_plans(
        &self,
        iteration: u32,
        is_last_iteration: bool,
        experienced_plans: Vec<PersonExperiences>,
        population: &Population,
    ) {
        let output_path = io::resolve_path(self.config.context(), &self.config.output().output_dir);
        write_experienced_population(
            experienced_plans,
            population,
            &self.config,
            &output_path,
            iteration,
            is_last_iteration,
        );
    }

    #[tracing::instrument(level = "info", skip_all, fields(iteration = iteration))]
    fn run_replanning_phase(
        &mut self,
        iteration: u32,
        replanning_pool: &ReplanningPool,
        population: Population,
    ) -> Population {
        info!("Starting replanning phase for iteration {iteration}");

        self.controller_events_manager
            .process_event(ControllerEvent::replanning(false));

        let res = replanning_pool.replan(
            population,
            iteration,
            self.config.computational_setup().random_seed,
        );
        info!("Ending replanning phase for iteration {iteration}");
        res
    }

    fn start_mobsim_workers(&mut self) -> MobsimWorkerPool {
        let args = MobsimWorkerPoolArgumentsBuilder::default()
            .scenario_core(self.scenario.core.clone())
            .agent_sources(self.agent_sources.clone())
            .external_services(self.external_services.clone())
            .worker_listener(mem::take(&mut self.worker_listener))
            .global_barrier(self.global_barrier.clone())
            .build()
            .unwrap();

        MobsimWorkerPool::spawn(args)
    }

    fn shutdown_adapters(&mut self) {
        for adapter in mem::take(&mut self.adapter_handles) {
            adapter.shutdown_sender.send(true).unwrap();
            let name = adapter
                .handle
                .thread()
                .name()
                .unwrap_or("unnamed_thread")
                .to_string();
            adapter
                .handle
                .join()
                .unwrap_or_else(|_| panic!("Error in adapter thread {:?}", name));
        }
    }

    fn write_output_config(&mut self, output_path: PathBuf) {
        write_config(self.config.as_ref(), output_path);
    }

    /// Writes the scoring parameter sets of the scenario, also the default set if the config names no
    /// file. The output config keeps the path of the input file, as it does for the network.
    fn write_output_scoring_parameters(&self, output_path: impl AsRef<Path>) {
        let path = output_path
            .as_ref()
            .join(OutputFile::ScoringParameters.output_file_name(
                self.config.output().compression_type,
                self.config.output().run_id.as_deref(),
            ));
        write_scoring_parameter_sets(&self.scenario.core.scoring_parameters, &path);
    }

    fn write_output_network(&mut self, output_path: PathBuf) {
        let net_out_path = output_path.join(OutputFile::Network.output_file_name(
            self.config.output().compression_type,
            self.config.output().run_id.as_deref(),
        ));

        let attribute_overrides = self.link_storage_capacities.attribute_overrides();
        self.scenario
            .core
            .network
            .to_file_with_link_attribute_overrides(&net_out_path, &attribute_overrides);
    }

    /// Writes the facilities as `prepare_for_sim` prepared them, i.e. with the base links that it assigned.
    fn write_output_facilities(&self, output_path: impl AsRef<Path>) {
        let path = output_path
            .as_ref()
            .join(OutputFile::Facilities.output_file_name(
                self.config.output().compression_type,
                self.config.output().run_id.as_deref(),
            ));
        self.scenario.core.facilities.to_file(&path);
    }

    /// Writes the vehicles of the persons, also those created during scenario preparation.
    fn write_output_vehicles(&self, output_path: impl AsRef<Path>) {
        let path = output_path
            .as_ref()
            .join(OutputFile::Vehicles.output_file_name(
                self.config.output().compression_type,
                self.config.output().run_id.as_deref(),
            ));
        vehicles::to_file(&self.scenario.core.garage, &path);
    }

    fn write_output_transit(&self, output_path: impl AsRef<Path>) {
        let compression_type = self.config.output().compression_type;
        let run_id = self.config.output().run_id.as_deref();
        let schedule_path = output_path
            .as_ref()
            .join(OutputFile::TransitSchedule.output_file_name(compression_type, run_id));
        self.scenario.core.transit_schedule.to_file(&schedule_path);
        let vehicles_path = output_path
            .as_ref()
            .join(OutputFile::TransitVehicles.output_file_name(compression_type, run_id));
        vehicles::to_file(&self.scenario.core.transit_garage, &vehicles_path);
    }

    fn write_output_population(&mut self, output_path: impl AsRef<Path>) {
        let pop_out_path = output_path
            .as_ref()
            .join(OutputFile::Plans.output_file_name(
                self.config.output().compression_type,
                self.config.output().run_id.as_deref(),
            ));

        self.scenario.population.to_file(&pop_out_path);
    }

    fn copy_events_file(&mut self, output_path: impl AsRef<Path>, last_iteration: u32) {
        let events_folder = output_path
            .as_ref()
            .join("ITERS")
            .join(format!("it.{}", last_iteration))
            .join("events");

        // The contents go to `output_events`, which fs_extra creates itself.
        let events_target = output_path.as_ref().join("output_events");
        let options = CopyOptions::new().overwrite(true).content_only(true);
        fs_extra::dir::copy(&events_folder, &events_target, &options).unwrap_or_else(|error| {
            panic!(
                "Failed to copy events folder from {} to {}: {error}",
                events_folder.display(),
                events_target.display()
            )
        });
    }

    fn write_output_id_store(&self, output_path: impl AsRef<Path>) {
        id::store_to_file(&output_path.as_ref().join(OutputFile::Ids.output_file_name(
            CompressionType::Proto,
            self.config.output().run_id.as_deref(),
        )));
    }

    fn write_iteration_files(
        &self,
        iteration: u32,
        iters_path: impl AsRef<Path>,
        population: &Population,
    ) {
        let iter_path = iters_path.as_ref().join(format!("it.{}", iteration));
        population.to_file(&iter_path.join(OutputFile::Plans.iteration_file_name(
            self.config.output().compression_type,
            self.config.output().run_id.as_deref(),
            iteration,
        )));
    }
}

fn prepare_output_directory(
    output_path: &Path,
    overwrite_files: OverwriteFiles,
) -> Result<(), String> {
    if output_path.exists() {
        match overwrite_files {
            OverwriteFiles::DeleteDirectoryIfExists => {
                fs::remove_dir_all(output_path).map_err(|err| {
                    format!(
                        "Failed to delete existing output directory {}: {}",
                        output_path.display(),
                        err
                    )
                })?
            }
            OverwriteFiles::FailIfDirectoryExists => {
                return Err(format!(
                    "Output directory already exists: {}",
                    output_path.display()
                ));
            }
            OverwriteFiles::OverwriteExistingFiles => {}
        }
    }

    fs::create_dir_all(output_path).map_err(|err| {
        format!(
            "Failed to create output path {}: {}",
            output_path.display(),
            err
        )
    })?;

    Ok(())
}

pub(crate) fn write_experienced_population(
    experienced_plans: Vec<PersonExperiences>,
    original_population: &Population,
    config: &Config,
    output_path: &Path,
    iteration: u32,
    is_last_iteration: bool,
) {
    let persons: Vec<_> = experienced_plans
        .into_iter()
        .flat_map(|e| e.into_iter())
        .map(|(person_id, experience)| {
            let original = original_population
                .persons
                .get(&person_id)
                .unwrap_or_else(|| {
                    panic!(
                        "No original person {} is available for experienced-plan output.",
                        person_id.external()
                    )
                });
            experience.convert_to_person(original)
        })
        .sorted_by(|a, b| a.id().cmp(&b.id()))
        .collect();
    let compression = config.output().compression_type;
    let run_id = config.output().run_id.as_deref();
    let iteration_path = output_path
        .join("ITERS")
        .join(format!("it.{iteration}"))
        .join(OutputFile::ExperiencedPlans.iteration_file_name(compression, run_id, iteration));
    info!("Writing experienced plans to {}", iteration_path.display());
    let population = Population::from_persons(persons);
    population.to_file(&iteration_path);

    if is_last_iteration {
        let root_path =
            output_path.join(OutputFile::ExperiencedPlans.output_file_name(compression, run_id));
        info!("Writing experienced plans to {}", root_path.display());
        population.to_file(&root_path);
    }
}

/// Checks the mapping of [`ControllerBuilder::travel_time_mode`]: every mapped mode must be a
/// network mode. Warns about target modes that the mobsim does not move on the network, because no
/// travel times are observed for them, so their routers would only see free speed travel times.
fn check_travel_time_modes(
    config: &Config,
    travel_time_modes: &HashMap<String, String>,
) -> Result<(), String> {
    // sorted, so that errors and warnings do not depend on the iteration order of the map
    for (mode, travel_time_mode) in travel_time_modes.iter().sorted() {
        if !config.routing().network_modes.contains(mode) {
            return Err(format!(
                "Travel times of mode {travel_time_mode} are mapped to mode {mode}, which is not a network mode (routing.network_modes)."
            ));
        }
        if !config.qsim().main_modes.contains(travel_time_mode) {
            warn!(
                "The router of mode {mode} uses the travel times of mode {travel_time_mode}, which is not a main mode of the mobsim (qsim.main_modes), so no travel times are observed for it."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_travel_time_modes;
    use super::prepare_output_directory;
    use crate::simulation::config::OverwriteFiles;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn delete_directory_if_exists_recreates_output_dir() {
        let dir = tempdir().unwrap();
        let output_dir = dir.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();
        let stale_file = output_dir.join("stale.txt");
        fs::write(&stale_file, "stale").unwrap();

        prepare_output_directory(&output_dir, OverwriteFiles::DeleteDirectoryIfExists).unwrap();

        assert!(output_dir.exists());
        assert!(!stale_file.exists());
    }

    #[test]
    fn fail_if_directory_exists_returns_error() {
        let dir = tempdir().unwrap();
        let output_dir = dir.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();

        let result = prepare_output_directory(&output_dir, OverwriteFiles::FailIfDirectoryExists);

        assert!(result.is_err());
    }

    #[test]
    fn overwrite_existing_files_keeps_existing_directory_contents() {
        let dir = tempdir().unwrap();
        let output_dir = dir.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();
        let existing_file = output_dir.join("existing.txt");
        fs::write(&existing_file, "keep").unwrap();

        prepare_output_directory(&output_dir, OverwriteFiles::OverwriteExistingFiles).unwrap();

        assert!(output_dir.exists());
        assert!(existing_file.exists());
    }

    #[test]
    fn travel_time_modes_must_map_network_modes() {
        let mut config = crate::simulation::config::Config::default();
        config.routing_mut().network_modes = vec!["car".to_string(), "ride".to_string()];
        config.qsim_mut().main_modes = vec!["car".to_string()];

        let mapping = |mode: &str, travel_time_mode: &str| {
            std::collections::HashMap::from([(mode.to_string(), travel_time_mode.to_string())])
        };
        assert!(check_travel_time_modes(&config, &mapping("ride", "car")).is_ok());
        // a target without observed travel times only warns
        assert!(check_travel_time_modes(&config, &mapping("ride", "bike")).is_ok());
        let error = check_travel_time_modes(&config, &mapping("bike", "car")).unwrap_err();
        assert!(error.contains("bike"), "{error}");
    }
}
