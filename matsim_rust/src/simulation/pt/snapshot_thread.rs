//! A thread that closes the snapshots of the transit forecast while the mobsim runs.
//!
//! The mobsim runs on `P` partition threads. Once per snapshot interval Δ, a collector on each
//! partition sends a [`PartitionReport`]: after its last step before `k · Δ`, it reports the stop
//! events that it produced since its last report, also if there are none. Partitions may run
//! ahead of each other, so the thread buffers the reports. Snapshot `k` is closed as soon as all
//! `P` partitions reported it, and its [`Snapshot`] is handed to the `output` closure as a
//! [`TimetableMessage::Delta`].
//!
//! At the start of each iteration (the controller's before-mobsim step), the thread gets
//! [`SnapshotInput::IterationStart`] and starts again from snapshot 0. Snapshot 0 itself is not
//! sent, since it can be computed from the schedule.
//!
//! The channel to the thread is unbounded, so that partitions never wait for it. The thread ends
//! when all senders are dropped.

use crate::simulation::logging::init_std_out_logging_thread_local;
use crate::simulation::pt::schedule::TransitSimSchedule;
use crate::simulation::pt::snapshots::{Snapshot, SnapshotService, StopEvent};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// What a partition sends after its last step before `snapshot_id · Δ`: the stop events that it
/// produced since its last report. A partition reports every interval, also without events.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionReport {
    /// The iteration of the mobsim that produced the events.
    pub iteration: u32,
    /// The rank of the reporting partition.
    pub rank: u32,
    /// The snapshot whose bound the partition has reached.
    pub snapshot_id: u32,
    /// The stop events since the last report, in the order of their production.
    pub events: Vec<StopEvent>,
}

/// The input of the snapshot thread.
#[derive(Debug, Clone, PartialEq)]
pub enum SnapshotInput {
    /// A new iteration starts; the thread starts again from snapshot 0.
    IterationStart(u32),
    /// A report of a partition.
    Report(PartitionReport),
}

/// What the snapshot thread sends. Snapshot 0 is not sent, since it can be computed from the
/// schedule.
#[derive(Debug, Clone, PartialEq)]
pub enum TimetableMessage {
    /// A new iteration starts; the receiver resets to snapshot 0.
    IterationStart(u32),
    /// The changes that snapshot `snapshot.id` of `iteration` brings.
    Delta { iteration: u32, snapshot: Snapshot },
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
    next_id: u32,
    /// The reports of snapshots that are not closed yet, by snapshot id.
    pending: BTreeMap<u32, Vec<PartitionReport>>,
    statistics: Statistics,
}

/// Starts the snapshot thread.
///
/// `output` receives the messages in order. The thread ends when all senders of the returned
/// channel are dropped.
pub fn spawn_snapshot_thread(
    schedule: Arc<TransitSimSchedule>,
    ticks_per_second: u32,
    interval: Duration,
    num_parts: u32,
    mut output: impl FnMut(TimetableMessage) + Send + 'static,
) -> (Sender<SnapshotInput>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("snapshots".into())
        .spawn(move || {
            let _guard = init_std_out_logging_thread_local();
            let mut current: Option<Iteration> = None;
            while let Ok(input) = receiver.recv() {
                match input {
                    SnapshotInput::IterationStart(id) => {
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
                        output(TimetableMessage::IterationStart(id));
                    }
                    SnapshotInput::Report(report) => {
                        let iteration = current
                            .as_mut()
                            .expect("A partition reported before an iteration started.");
                        iteration.add(report, num_parts, &mut output);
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

impl Iteration {
    /// Buffers `report` and closes all snapshots that are complete now.
    fn add(
        &mut self,
        report: PartitionReport,
        num_parts: u32,
        output: &mut impl FnMut(TimetableMessage),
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
            let mut events: Vec<StopEvent> = reports.into_iter().flat_map(|r| r.events).collect();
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
            output(TimetableMessage::Delta {
                iteration: self.id,
                snapshot,
            });
        }
    }
}
