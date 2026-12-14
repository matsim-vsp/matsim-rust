//! A routing adapter that also streams the timetable snapshots to the routers.
//!
//! Besides answering routing requests like [`RoutingServiceAdapter`](super::RoutingServiceAdapter),
//! it sends the messages of the snapshot thread to every router over `TimetableService.UpdateTimetable`.
//! There is one ordered stream per router, which is opened with the first timetable message.

use super::{InternalRoutingResponse, RoutingAdapterMessage};
use crate::external_services::{RequestAdapter, RequestAdapterFactory};
use crate::generated::routing::routing_service_client::RoutingServiceClient;
use crate::generated::routing::timetable_service_client::TimetableServiceClient;
use crate::generated::routing::timetable_update::Update;
use crate::generated::routing::{
    BaseDeparture, BaseRoute, IterationStart, Request, SnapshotVersion, TimetableDelta,
    TimetableUpdate, TripUpdate,
};
use crate::simulation::config::Config;
use crate::simulation::data_structures::RingIter;
use crate::simulation::pt::snapshot_thread::{BaseTimetable, TimetableMessage};
use crate::simulation::pt::snapshots::{Snapshot, SnapshotId};
use crate::simulation::pt::time_rules::StopTimes;
use crate::simulation::time::SimTime;
use futures::StreamExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tracing::{debug, error, info};

/// Answers routing requests and streams the timetable messages to every router, see the module
/// documentation.
pub struct TimetableRoutingAdapter {
    clients: RingIter<RoutingServiceClient<Channel>>,
    /// The timetable connection of each router, in the order of `clients`.
    timetable_connections: Vec<TimetableConnection>,
    /// The number of each departure in the base timetable, by `DepartureIndex`; set by the
    /// `Base` message.
    departure_numbers: Option<Vec<u32>>,
    shutdown_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// The iteration of the last `IterationStart` message.
    iteration: Option<u32>,
    /// The interval of the snapshots, the one that the snapshot thread uses.
    interval: Duration,
    information_delay: Duration,
}

/// The timetable connection of one router.
struct TimetableConnection {
    /// For error messages.
    address: String,
    client: TimetableServiceClient<Channel>,
    /// Opened with the first timetable message.
    stream: Option<TimetableStream>,
}

/// The open `UpdateTimetable` call to one router.
struct TimetableStream {
    /// Tokio sender for the updates. The sender of the oneshot channel fires once the call has
    /// pulled the update from the stream.
    sender: UnboundedSender<(TimetableUpdate, Option<oneshot::Sender<()>>)>,
    /// Ends when the router has answered the call, which it does after the sender is dropped.
    guard: JoinHandle<()>,
}

impl TimetableStream {
    /// Creates a new stream to the router at `address`, with the given client.
    /// All done here is manly due to technical tokio reasons.
    fn new(mut client: TimetableServiceClient<Channel>, address: String) -> Self {
        let (tokio_sender, tokio_receiver) = unbounded_channel();
        // Convert receiver into a stream. Once the next update is pulled from the stream,
        // the oneshot sender is fired. This doesn't necessarily mean that the router has
        // processed the update, but that it has been sent to the router. paul, dec '26.
        let update_stream = UnboundedReceiverStream::new(tokio_receiver).map(
            |(update, taken): (TimetableUpdate, Option<oneshot::Sender<()>>)| {
                // The update is handed to the call now.
                if let Some(taken) = taken {
                    let _ = taken.send(());
                }
                update
            },
        );

        // This task is finished once the sender is dropped.
        let guard = tokio::spawn(async move {
            client
                .update_timetable(update_stream)
                .await
                .unwrap_or_else(|e| {
                    panic!("Timetable stream init to the router {address} failed: {e}")
                });
        });
        TimetableStream {
            sender: tokio_sender,
            guard,
        }
    }
}

/// Returns the function with which the thread of
/// [`timetable_snapshots`](crate::simulation::pt::snapshot_thread::timetable_snapshots) hands its
/// messages to the routing adapter behind `sender`.
///
/// For [`TimetableMessage::IterationStart`], the function returns only once all routers have
/// taken the message. This is after a [`TimetableMessage::Base`] message has been sent.
///
/// The returned function makes sure that the router has received the timetable messages
/// before the simulation starts sending requests for the iteration.
pub(crate) fn send_timetable_fn(
    sender: tokio::sync::mpsc::Sender<RoutingAdapterMessage>,
) -> impl FnMut(TimetableMessage) + Send + 'static {
    move |message| {
        let (taken_sender, taken_receiver) = match &message {
            TimetableMessage::IterationStart(_) => {
                let (taken_sender, taken_receiver) = oneshot::channel();
                (Some(taken_sender), Some(taken_receiver))
            }
            _ => (None, None),
        };
        sender
            .blocking_send(RoutingAdapterMessage::Timetable {
                message,
                taken_sender,
            })
            .expect("The routing adapter has ended, dropping a timetable message");
        if let Some(receiver) = taken_receiver {
            receiver.blocking_recv().unwrap_or_else(|_| {
                panic!(
                    "The routing adapter or a timetable stream to a router has ended before all \
                     routers took the start of an iteration"
                )
            });
        }
    }
}

/// Factory for [`TimetableRoutingAdapter`]. Connects to the routing service at the given IP addresses.
pub struct TimetableRoutingAdapterFactory {
    ip: Vec<String>,
    config: Arc<Config>,
    shutdown_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    interval: Duration,
    information_delay: Duration,
}

impl TimetableRoutingAdapterFactory {
    /// `interval` must be the interval of the snapshots, as given to
    /// [`timetable_snapshots`](crate::simulation::pt::snapshot_thread::timetable_snapshots).
    /// `information_delay` is the time the operator needs to provide information: a request uses
    /// the snapshot with the events up to `information_delay` before its effect time.
    pub fn new(
        ip: Vec<impl Into<String>>,
        config: Arc<Config>,
        shutdown_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
        interval: Duration,
        information_delay: Duration,
    ) -> Self {
        Self {
            ip: ip.into_iter().map(|s| s.into()).collect(),
            config,
            shutdown_handles,
            interval,
            information_delay,
        }
    }
}

impl RequestAdapterFactory<RoutingAdapterMessage> for TimetableRoutingAdapterFactory {
    async fn build(self) -> impl RequestAdapter<RoutingAdapterMessage> {
        let mut clients = Vec::new();
        let mut timetables = Vec::new();
        for ip in self.ip {
            info!("Connecting to routing service at {}", ip);
            let start = std::time::Instant::now();
            let channel;
            loop {
                let connected = match Endpoint::from_shared(ip.clone()) {
                    Ok(endpoint) => endpoint.connect().await,
                    Err(e) => panic!("Invalid address of the routing service {}: {}", ip, e),
                };
                match connected {
                    Ok(c) => {
                        channel = c;
                        break;
                    }
                    Err(e) => {
                        if start.elapsed().as_secs()
                            >= self.config.computational_setup().retry_time_seconds
                        {
                            panic!(
                                "Failed to connect to routing service at {} after configured retry maximum: {}",
                                ip, e
                            );
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
            clients.push(RoutingServiceClient::new(channel.clone()));
            timetables.push(TimetableConnection {
                address: ip,
                client: TimetableServiceClient::new(channel),
                stream: None,
            });
        }
        TimetableRoutingAdapter::new(
            clients,
            timetables,
            self.shutdown_handles,
            self.interval,
            self.information_delay,
        )
    }
}

impl RequestAdapter<RoutingAdapterMessage> for TimetableRoutingAdapter {
    fn on_request(&mut self, message: RoutingAdapterMessage) {
        let internal_req = match message {
            RoutingAdapterMessage::Request(req) => req,
            RoutingAdapterMessage::Timetable {
                message,
                taken_sender: taken,
            } => {
                self.send_timetables(message, taken);
                return;
            }
        };
        let mut client = self.clients.next_cloned();

        // Once the snapshot stream runs, the request names the version it needs.
        let version = self.iteration.map(|iteration| SnapshotVersion {
            iteration,
            snapshot_id: snapshot_id(
                internal_req.payload.departure_time,
                self.information_delay,
                self.interval,
            ),
        });
        let mut request = Request::from(internal_req.payload);
        request.snapshot_version = version;

        // spawn an async task for each request
        tokio::spawn(async move {
            let result = client.get_route(request).await;

            let failure = match result {
                Ok(response) => {
                    let response = response.into_inner();
                    if version.is_some() && response.snapshot_version != version {
                        format!(
                            "requested the version {:?}, got {:?}",
                            version, response.snapshot_version
                        )
                    } else {
                        let internal_res = InternalRoutingResponse::from(response);
                        let _ = internal_req.response_tx.send(internal_res);
                        return;
                    }
                }
                Err(status) => format!("router error: {status}"),
            };
            if internal_req.response_tx.is_closed() {
                // Nobody needs the answer any more, e.g. because the version never came: the
                // request is for a time after the end of the iteration.
                debug!("Dropping a failed routing request that nobody waits for: {failure}");
            } else {
                // The answer is dropped; an agent that waits for it fails itself.
                error!("Routing request failed: {failure}");
            }
        });
    }

    fn on_shutdown(&mut self) {
        for (client, timetable) in (&mut self.clients)
            .into_iter()
            .zip(&mut self.timetable_connections)
        {
            let mut c = client.clone();
            let stream = timetable.stream.take();
            let address = timetable.address.clone();
            let handle = tokio::spawn(async move {
                // The router gets the whole stream before it is shut down.
                if let Some(TimetableStream { sender, guard }) = stream {
                    drop(sender);
                    guard.await.unwrap_or_else(|e| {
                        panic!("The timetable stream to the router {address} failed: {e}")
                    });
                }
                c.shutdown(())
                    .await
                    .expect("Error while shutting down routing service");
            });
            self.shutdown_handles.lock().unwrap().push(handle);
        }
    }
}

impl TimetableRoutingAdapter {
    fn new(
        clients: Vec<RoutingServiceClient<Channel>>,
        timetable_connections: Vec<TimetableConnection>,
        shutdown_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
        interval: Duration,
        information_delay: Duration,
    ) -> Self {
        Self {
            clients: RingIter::new(clients),
            timetable_connections,
            departure_numbers: None,
            shutdown_handles,
            iteration: None,
            interval,
            information_delay,
        }
    }

    /// Sends the message to all routers, over streams that are opened with the first message.
    /// If `taken_sender` is given, it fires once every router has taken the last update of the message
    /// (see [`TimetableStream`]); it is dropped if a stream ends before that.
    fn send_timetables(
        &mut self,
        message: TimetableMessage,
        taken_sender: Option<oneshot::Sender<()>>,
    ) {
        if let TimetableMessage::IterationStart(iteration) = &message {
            self.iteration = Some(*iteration);
        }
        let (information_delay, interval) = (self.information_delay, self.interval);
        let updates =
            convert_timetable_updates(message, &mut self.departure_numbers, |snapshot_id| {
                oldest_needed(snapshot_id, information_delay, interval)
            });

        let mut taken_receivers_per_connection = Vec::new();

        // for every timetable connection, send the update
        for connection in &mut self.timetable_connections {
            // initiate the stream
            let stream = connection.stream.get_or_insert_with(|| {
                TimetableStream::new(connection.client.clone(), connection.address.clone())
            });

            // send each updates to the router, with a oneshot sender for the last one
            for (i, update) in updates.iter().enumerate() {
                // Only the last update of the message is acknowledged: the earlier ones of the
                // same stream have been pulled before it.
                let taken_by_router = if taken_sender.is_some() && i + 1 == updates.len() {
                    let (sender, receiver) = oneshot::channel();
                    taken_receivers_per_connection.push(receiver);
                    Some(sender)
                } else {
                    None
                };
                // If the call has ended, its task has panicked and the shutdown reports it.
                let _ = stream.sender.send((update.clone(), taken_by_router));
            }
        }

        // Fire the taken sender.
        if let Some(taken) = taken_sender {
            // Fires once all routers have taken the message. If a stream has ended, the sender of
            // its receiver is dropped, and so is `taken`, which the waiting snapshot thread reports.
            tokio::spawn(async move {
                let results = futures::future::join_all(taken_receivers_per_connection).await;
                if results.iter().all(|r| r.is_ok()) {
                    let _ = taken.send(());
                }
            });
        }
    }
}

/// Converts a message into the updates of the timetable stream. `departure_numbers` holds the
/// number of each departure (by `DepartureIndex`) once the base timetable is known.
/// `oldest_needed(snapshot_id)` is the oldest version that a delta still needs.
fn convert_timetable_updates(
    message: TimetableMessage,
    departure_numbers: &mut Option<Vec<u32>>,
    oldest_needed: impl FnOnce(SnapshotId) -> SnapshotId,
) -> Vec<TimetableUpdate> {
    let update = |update| TimetableUpdate {
        update: Some(update),
    };
    match message {
        TimetableMessage::Base(base) => {
            let (numbers, routes) = convert_base_routes(base);
            *departure_numbers = Some(numbers);
            routes
                .into_iter()
                .map(|route| update(Update::BaseRoute(route)))
                .collect()
        }
        TimetableMessage::IterationStart(iteration) => {
            vec![update(Update::IterationStart(IterationStart { iteration }))]
        }
        TimetableMessage::Delta {
            iteration,
            snapshot,
        } => {
            let numbers = departure_numbers
                .as_ref()
                .expect("A timetable delta arrived before the base timetable.");
            let oldest_needed = oldest_needed(snapshot.id);
            vec![update(Update::Delta(convert_delta(
                iteration,
                snapshot,
                numbers,
                oldest_needed,
            )))]
        }
    }
}

/// The `BaseRoute`s of the base timetable and the number of each departure by its
/// `DepartureIndex`: the departures are numbered in the order of the routes that are sent.
fn convert_base_routes(base: BaseTimetable) -> (Vec<u32>, Vec<BaseRoute>) {
    let mut numbers = Vec::new();
    let mut next = 0u32;
    let routes = base
        .routes
        .into_iter()
        .map(|route| BaseRoute {
            transit_line_id: route.line.external().to_string(),
            transit_route_id: route.route.external().to_string(),
            stop_facility_ids: route
                .stops
                .iter()
                .map(|stop| stop.external().to_string())
                .collect(),
            departures: route
                .departures
                .into_iter()
                .map(|departure| {
                    let index = departure.index.index();
                    if numbers.len() <= index {
                        numbers.resize(index + 1, 0);
                    }
                    numbers[index] = next;
                    next += 1;
                    let (arrival_times_ns, departure_times_ns) = times_in_ns(&departure.times);
                    BaseDeparture {
                        departure_id: departure.id.external().to_string(),
                        arrival_times_ns,
                        departure_times_ns,
                    }
                })
                .collect(),
        })
        .collect();
    (numbers, routes)
}

fn convert_delta(
    iteration: u32,
    snapshot: Snapshot,
    numbers: &[u32],
    oldest_needed_snapshot_id: SnapshotId,
) -> TimetableDelta {
    TimetableDelta {
        iteration,
        snapshot_id: snapshot.id,
        oldest_needed_snapshot_id,
        trips: snapshot
            .changes
            .into_iter()
            .map(|(departure, change)| {
                let (arrival_times_ns, departure_times_ns) = times_in_ns(&change.times);
                TripUpdate {
                    departure: numbers[departure.index()],
                    from_stop: change.from_stop.index() as u32,
                    arrival_times_ns,
                    departure_times_ns,
                }
            })
            .collect(),
    }
}

fn times_in_ns(times: &[StopTimes]) -> (Vec<u64>, Vec<u64>) {
    (
        times.iter().map(|t| t.arrival.as_nanos()).collect(),
        times.iter().map(|t| t.departure.as_nanos()).collect(),
    )
}

/// The snapshot that a request with the effect time `departure_time` needs: the one with the
/// events up to `information_delay` before it, `max(0, departure_time - information_delay) /
/// interval` rounded down.
fn snapshot_id(
    departure_time: SimTime,
    information_delay: Duration,
    interval: Duration,
) -> SnapshotId {
    let time = departure_time
        .as_duration()
        .saturating_sub(information_delay);
    (time.as_nanos() / interval.as_nanos()) as SnapshotId
}

/// The oldest snapshot that routers must keep when snapshot `snapshot_id` is sent:
/// `snapshot_id` minus `information_delay / interval` rounded up, minus one snapshot of grace,
/// saturating at 0.
///
/// This is built on the contract that the simulation waits for the answer of a requests once it is due.
/// Thus, when a new snapshot is sent, with a grace of 1 the oldest needed is the one before.
fn oldest_needed(
    new_snapshot_id: SnapshotId,
    information_delay: Duration,
    interval: Duration,
) -> SnapshotId {
    let delay_snapshots = information_delay.as_nanos().div_ceil(interval.as_nanos()) as SnapshotId;
    new_snapshot_id.saturating_sub(delay_snapshots + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(60);
    const DELAY: Duration = Duration::from_secs(120);

    fn secs(s: u64) -> SimTime {
        SimTime::from_duration(Duration::from_secs(s))
    }

    #[test]
    fn snapshot_id_of_a_request() {
        assert_eq!(snapshot_id(secs(28800), DELAY, INTERVAL), 478);
        assert_eq!(snapshot_id(secs(100), DELAY, INTERVAL), 0);
        assert_eq!(snapshot_id(secs(179), DELAY, INTERVAL), 0);
        assert_eq!(snapshot_id(secs(180), DELAY, INTERVAL), 1);
    }

    #[test]
    fn oldest_needed_snapshot() {
        assert_eq!(oldest_needed(500, DELAY, INTERVAL), 497);
        // 90 s are 1.5 intervals, rounded up to 2.
        assert_eq!(oldest_needed(500, Duration::from_secs(90), INTERVAL), 497);
        assert_eq!(oldest_needed(500, Duration::ZERO, INTERVAL), 499);
        assert_eq!(oldest_needed(3, DELAY, INTERVAL), 0);
        assert_eq!(oldest_needed(4, DELAY, INTERVAL), 1);
    }
}
