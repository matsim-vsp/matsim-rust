use crate::external_services::routing::RoutingAdapterMessage;
use crate::external_services::routing::timetable_adapter::send_timetable_fn;
use crate::simulation::config::TransitSimulation;
use crate::simulation::controller::controller::Extension;
use crate::simulation::events::{
    EventsManager, VehicleArrivesAtFacilityEvent, VehicleDepartsAtFacilityEvent,
};
use crate::simulation::framework_events::{ControllerEvent, MobsimEvent, MobsimEventsManager};
use crate::simulation::id::Id;
use crate::simulation::logging::init_std_out_logging_thread_local;
use crate::simulation::pt::forecast::{ScheduleForecast, StopEventKind, StopObservation};
use crate::simulation::pt::schedule::TransitSimSchedule;
use crate::simulation::pt::snapshots::{Snapshot, SnapshotId, SnapshotService, TransitStopEvent};
use crate::simulation::pt::time_rules::StopTimes;
use crate::simulation::scenario::ControllerScenario;
use crate::simulation::scenario::transit::{
    DepartureIndex, TransitDeparture, TransitLine, TransitRoute, TransitStopFacility,
};
use crate::simulation::time::SimTime;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::mem;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// What a partition sends after its last step before `snapshot_id · Δ`: the stop events that it
/// produced since its last report. A partition reports every interval, also without events.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionReportMessage {
    pub iteration: u32,
    pub rank: u32,
    /// The snapshot whose bound the partition has reached.
    pub snapshot_id: SnapshotId,
    /// The stop events since the last report, in the order of their production.
    pub events: Vec<TransitStopEvent>,
}

/// The input of the snapshot thread.
#[derive(Debug, Clone)]
pub enum SnapshotInput {
    /// A new iteration starts; the thread starts again from snapshot 0.
    ///
    /// The response gets sent once the gRPC streams to all routers have taken the message (see
    /// [`send_timetable_fn`]).
    IterationStart {
        /// The iteration that starts.
        iteration: u32,
        /// Receives `()` once `IterationStart` has been handed to the output.
        response_sender: Sender<()>,
    },
    /// A report of a partition.
    Report(PartitionReportMessage),
}

/// Snapshot 0: the forecast of all departures before anything is observed, the same in every
/// iteration.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseTimetable {
    /// All routes of the schedule in the order of their `RouteIndex`, also those without
    /// departures.
    pub routes: Vec<BaseRouteTimes>,
}

/// The base times of one route.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseRouteTimes {
    pub line: Id<TransitLine>,
    pub route: Id<TransitRoute>,
    /// The facilities of the stops in the order of the route.
    pub stops: Vec<Id<TransitStopFacility>>,
    /// The departures of the route in the order of their sequence: in this order, no departure
    /// arrives at or leaves a stop earlier than the one before it.
    pub departures: Vec<BaseDepartureTimes>,
}

/// The base times of one departure.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseDepartureTimes {
    /// The index of the departure, which the changes of the snapshots refer to.
    pub index: DepartureIndex,
    pub id: Id<TransitDeparture>,
    /// One entry per stop of the route.
    pub times: Vec<StopTimes>,
}

/// What the snapshot thread sends: snapshot 0 once when it starts, then for every iteration an
/// `IterationStart` and the deltas of its snapshots.
#[derive(Debug, Clone, PartialEq)]
pub enum TimetableMessage {
    /// Snapshot 0, sent once before any other message.
    Base(BaseTimetable),
    /// A new iteration starts; the receiver resets to snapshot 0.
    IterationStart(u32),
    /// The changes that snapshot `snapshot.id` of `iteration` brings.
    Delta { iteration: u32, snapshot: Snapshot },
}

/// Collects the stop events of one partition and sends a [`PartitionReportMessage`] for every snapshot
/// bound that the partition passes, see [`TransitStopEventHandler::register`].
pub(crate) struct TransitStopEventHandler {
    rank: u32,
    interval: Duration,
    /// The id of the snapshot that the next report is for; starts at 1 in every iteration.
    /// 0 corresponds to the base timetable, which is sent once when the snapshot thread starts.
    next_id: SnapshotId,
    /// The stop events since the last report.
    events: Vec<TransitStopEvent>,
    sender: Sender<SnapshotInput>,
}

impl TransitStopEventHandler {
    pub(crate) fn new(rank: u32, interval: Duration, sender: Sender<SnapshotInput>) -> Self {
        Self {
            rank,
            interval,
            next_id: 1,
            events: Vec::new(),
            sender,
        }
    }

    /// Buffers the stop events of the partition and reports them at the snapshot bounds and at
    /// the end of each iteration's mobsim.
    pub(crate) fn register(
        collector: Rc<RefCell<Self>>,
        events: &mut EventsManager,
        mobsim: &mut MobsimEventsManager,
    ) {
        let sink = collector.clone();
        events.on::<VehicleArrivesAtFacilityEvent, _>(move |e| {
            sink.borrow_mut().events.push(TransitStopEvent {
                vehicle: e.vehicle.clone(),
                observation: StopObservation {
                    kind: StopEventKind::Arrival,
                    facility: e.facility.clone(),
                    time: e.time,
                },
            });
        });
        let sink = collector.clone();
        events.on::<VehicleDepartsAtFacilityEvent, _>(move |e| {
            sink.borrow_mut().events.push(TransitStopEvent {
                vehicle: e.vehicle.clone(),
                observation: StopObservation {
                    kind: StopEventKind::Departure,
                    facility: e.facility.clone(),
                    time: e.time,
                },
            });
        });
        mobsim.on_event(move |event| {
            let mut collector = collector.borrow_mut();
            match &event.payload {
                MobsimEvent::BeforeSimStep(step) => {
                    // The step at `step.time` is the first one at or after the bound, so all
                    // buffered events come from earlier steps and lie before the bound.
                    while step.time
                        >= SimTime::from_duration(collector.interval * collector.next_id)
                    {
                        collector.report(event.meta.iteration);
                    }
                }
                MobsimEvent::BeforeCleanup => {
                    // The last, incomplete interval. All partitions run the same ticks, so they
                    // report the same last id.
                    collector.report(event.meta.iteration);
                    collector.next_id = 1;
                }
                _ => {}
            }
        });
    }

    /// Sends the buffered events as the report for `next_id` and advances it. Called once a snapshot
    /// bound is reached.
    fn report(&mut self, iteration: u32) {
        let report = PartitionReportMessage {
            iteration,
            rank: self.rank,
            snapshot_id: self.next_id,
            events: mem::take(&mut self.events),
        };
        self.next_id += 1;
        self.sender
            .send(SnapshotInput::Report(report))
            .expect("The snapshot thread has ended, probably after a panic.");
    }
}

/// Statistics of one iteration.
#[derive(Default)]
struct Statistics {
    snapshots: u32,
    events: usize,
    total: Duration,
    max: Duration,
}

impl Statistics {
    fn log(&self, iteration: u32) {
        let mean = if self.snapshots > 0 {
            self.total / self.snapshots
        } else {
            Duration::ZERO
        };
        info!(
            "Snapshots of iteration {iteration}: {} snapshots, {} stop events, observe and close \
             took {:?} in total, {:?} on average and {:?} at most.",
            self.snapshots, self.events, self.total, mean, self.max
        );
    }
}

/// The state of an iteration.
struct Iteration {
    id: u32,
    service: SnapshotService,
    /// The id of the next snapshot to close.
    next_id: SnapshotId,
    /// The reports of snapshots that are not closed yet, by snapshot id.
    pending: BTreeMap<SnapshotId, Vec<PartitionReportMessage>>,
    statistics: Statistics,
}

/// Snapshot 0 of `schedule`.
fn base_timetable(schedule: &TransitSimSchedule, ticks_per_second: u32) -> BaseTimetable {
    let transit = schedule.schedule();
    let forecast = ScheduleForecast::new(schedule, ticks_per_second);
    let routes = transit
        .indexed_routes()
        .map(|(route_index, route)| {
            let mut departures: Vec<_> = transit.indexed_departures_of(route_index).collect();
            departures.sort_by_key(|(index, _)| schedule.sequence(*index));
            BaseRouteTimes {
                line: route.line.clone(),
                route: route.id.clone(),
                stops: route.stop_facilities.clone(),
                departures: departures
                    .into_iter()
                    .map(|(index, departure)| BaseDepartureTimes {
                        index,
                        id: departure.id.clone(),
                        times: forecast.times(index).to_vec(),
                    })
                    .collect(),
            }
        })
        .collect();
    BaseTimetable { routes }
}

/// Starts the snapshot thread, which sends snapshot 0 to `send_timetable_fn` first.
///
/// `send_timetable_fn` receives the messages in order. The thread ends when all senders of the returned
/// channel are dropped.
fn spawn_snapshot_thread(
    schedule: Arc<TransitSimSchedule>,
    ticks_per_second: u32,
    interval: Duration,
    num_parts: u32,
    mut send_timetable_fn: impl FnMut(TimetableMessage) + Send + 'static,
) -> (Sender<SnapshotInput>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("snapshots".into())
        .spawn(move || {
            let _guard = init_std_out_logging_thread_local();
            send_timetable_fn(TimetableMessage::Base(base_timetable(
                &schedule,
                ticks_per_second,
            )));
            let mut current: Option<Iteration> = None;
            while let Ok(input) = receiver.recv() {
                match input {
                    SnapshotInput::IterationStart {
                        iteration: id,
                        response_sender,
                    } => {
                        if let Some(previous) = &current {
                            previous.statistics.log(previous.id);
                            assert!(
                                previous.pending.is_empty(),
                                "Iteration {id} starts, but iteration {} has pending reports for \
                                 the snapshots {:?}.",
                                previous.id,
                                previous.pending.keys().collect::<Vec<_>>()
                            );
                        }
                        current = Some(Iteration {
                            id,
                            service: SnapshotService::new(&schedule, ticks_per_second, interval),
                            next_id: 1,
                            pending: BTreeMap::new(),
                            statistics: Statistics::default(),
                        });
                        send_timetable_fn(TimetableMessage::IterationStart(id));
                        // The listener of the controller waits for this and has the mobsim
                        // start only afterwards. It is gone only if the controller panicked.
                        response_sender.send(()).unwrap();
                    }
                    SnapshotInput::Report(report) => {
                        let iteration = current
                            .as_mut()
                            .expect("A partition reported before an iteration started.");
                        iteration.add(report, num_parts, &mut send_timetable_fn);
                    }
                }
            }
            if let Some(last) = &current {
                last.statistics.log(last.id);
                if !last.pending.is_empty() {
                    warn!(
                        "The snapshot thread ends with pending reports for the snapshots {:?} of \
                         iteration {}.",
                        last.pending.keys().collect::<Vec<_>>(),
                        last.id
                    );
                }
            }
        })
        .unwrap();
    (sender, handle)
}

/// The handle of the snapshot thread that [`timetable_snapshots`] starts, see
/// [`SnapshotThread::join`].
///
/// Needed because the thread is started when the controller is built.
pub struct SnapshotThread {
    handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl SnapshotThread {
    /// Waits until the snapshot thread has ended. Call it after `Controller::run` returned;
    /// earlier, it blocks, since the partitions and the controller still hold senders.
    ///
    /// Panics if the thread was never started, i.e. the extension was not added to the controller
    /// or the controller was not built, and if the thread panicked.
    pub fn join(self) {
        let handle = self.handle.lock().unwrap().take().expect(
            "The snapshot thread was never started: the extension was not added to the \
                 controller, or the controller was not built.",
        );
        handle.join().expect("The snapshot thread panicked.");
    }
}

/// An extension for [`ControllerBuilder::extension`] that takes a snapshot of the transit
/// forecast every `interval` of simulated time and hands [`TimetableMessage`]s to the routing
/// adapter behind `adapter`, a
/// [`TimetableRoutingAdapter`](crate::external_services::routing::timetable_adapter::TimetableRoutingAdapter):
/// snapshot 0 once when the thread starts, then an `IterationStart` before each mobsim and the
/// changes of each snapshot. Requires schedule-based
/// transit; the extension panics otherwise. The thread starts when the controller is built.
///
/// The mobsim of an iteration starts only once the gRPC streams to all routers have taken its
/// `IterationStart`: the listener at `BeforeMobsim` waits for the snapshot thread. So all requests
/// of the iteration, which the workers send to the routers' adapter directly, name a version of it.
pub fn timetable_snapshots(
    interval: Duration,
    adapter: tokio::sync::mpsc::Sender<RoutingAdapterMessage>,
) -> (
    impl FnOnce(&ControllerScenario) -> Extension + 'static,
    SnapshotThread,
) {
    let slot = Arc::new(Mutex::new(None));
    let thread = SnapshotThread {
        handle: slot.clone(),
    };
    let extension = move |scenario: &ControllerScenario| {
        let config = &scenario.core.config;
        assert!(
            matches!(
                config.transit().simulation,
                TransitSimulation::ScheduleBasedTeleportation
            ),
            "Timetable snapshots require schedule-based transit."
        );
        let num_parts = config.partitioning().num_parts;
        let (sender, handle) = spawn_snapshot_thread(
            scenario.transit_sim_schedule.clone(),
            config.qsim().ticks_per_second,
            interval,
            num_parts,
            send_timetable_fn(adapter),
        );
        *slot.lock().unwrap() = Some(handle);

        let mut extension = Extension::default();
        for rank in 0..num_parts {
            let sender = sender.clone();
            extension.worker_listeners.insert(
                rank,
                vec![Box::new(move |events, mobsim, _, _| {
                    let collector = Rc::new(RefCell::new(TransitStopEventHandler::new(
                        rank, interval, sender,
                    )));
                    TransitStopEventHandler::register(collector, events, mobsim);
                })],
            );
        }
        // The controller listener is dropped with the controller in `Controller::run`, like the
        // collectors with the workers, so the channel closes after `run`.
        extension
            .controller_listeners
            .push(Box::new(move |controller| {
                controller.on_event(move |event| {
                    if let ControllerEvent::BeforeMobsim(_) = &event.payload {
                        let (response_sender, acknowledgement) = mpsc::channel();
                        sender
                            .send(SnapshotInput::IterationStart {
                                iteration: event.meta.iteration,
                                response_sender,
                            })
                            .unwrap();
                        // Returning starts the workers, so wait until the output has accepted
                        // `IterationStart`; with the routing adapter, until the routers' gRPC
                        // streams have taken it.
                        acknowledgement.recv().unwrap();
                    }
                });
            }));
        extension
    };
    (extension, thread)
}

impl Iteration {
    /// Buffers `report` and closes all snapshots that are complete now.
    fn add(
        &mut self,
        report: PartitionReportMessage,
        num_parts: u32,
        send_timetable_fn: &mut impl FnMut(TimetableMessage),
    ) {
        assert_eq!(
            self.id, report.iteration,
            "Partition {} reported snapshot {} of iteration {}, but iteration {} is running.",
            report.rank, report.snapshot_id, report.iteration, self.id
        );
        assert!(
            report.snapshot_id >= self.next_id,
            "Partition {} reported snapshot {}, which is closed already (next is {}).",
            report.rank,
            report.snapshot_id,
            self.next_id
        );
        let reports = self.pending.entry(report.snapshot_id).or_default();
        assert!(
            reports.iter().all(|r| r.rank != report.rank),
            "Partition {} reported snapshot {} twice.",
            report.rank,
            report.snapshot_id
        );
        reports.push(report);

        while self
            .pending
            .get(&self.next_id)
            .is_some_and(|r| r.len() == num_parts as usize)
        {
            let mut reports = self.pending.remove(&self.next_id).unwrap();
            reports.sort_by_key(|r| r.rank);
            let mut events: Vec<TransitStopEvent> =
                reports.into_iter().flat_map(|r| r.events).collect();
            // A vehicle can depart on one partition and arrive on another within the same
            // interval, so the events of the partitions must be merged by time. The events of one
            // vehicle at the same time come from one partition in their order, which the stable
            // sort keeps.
            events.sort_by_key(|e| e.observation.time);

            let start = Instant::now();
            for event in &events {
                self.service.observe(event);
            }
            let snapshot = self.service.close();
            let elapsed = start.elapsed();

            let statistics = &mut self.statistics;
            statistics.snapshots += 1;
            statistics.events += events.len();
            statistics.total += elapsed;
            statistics.max = statistics.max.max(elapsed);

            self.next_id += 1;
            send_timetable_fn(TimetableMessage::Delta {
                iteration: self.id,
                snapshot,
            });
        }
    }
}
