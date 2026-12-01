use matsim_rust::generated::population::{Activity, Leg};
use matsim_rust::generated::routing::routing_service_server::{
    RoutingService, RoutingServiceServer,
};
use matsim_rust::generated::routing::timetable_service_server::{
    TimetableService, TimetableServiceServer,
};
use matsim_rust::generated::routing::timetable_update::Update;
use matsim_rust::generated::routing::{Request, Response, TimetableUpdate};
use matsim_rust::simulation::scenario::population::InternalPlanElement;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tonic::transport::Server;
use tonic::{Status, Streaming};

/// How long a request waits for the timetable version it names before it fails.
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

/// A routing request that the [`RecordingRouter`] has received.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRequest {
    pub person_id: String,
    pub departure_time_ns: u64,
    /// The version of the timetable that the request names, if any, as (iteration, snapshot id).
    pub snapshot_version: Option<(u32, u32)>,
}

/// A router for tests that records the timetable stream and the requests instead of routing. It
/// answers every request after the timetable version that the request names has arrived, with
/// the fixed answer of the person if it has one (see [`RecordingRouter::start_with_answers`]) and
/// with an empty response otherwise.
pub struct RecordingRouter {
    /// The legs and activities of the fixed answers, by person id.
    answers: HashMap<String, (Vec<Leg>, Vec<Activity>)>,
    updates: Arc<Mutex<Vec<TimetableUpdate>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    /// The iteration of the last `IterationStart` and the highest snapshot id that has arrived in
    /// it.
    known: watch::Sender<Option<(u32, u32)>>,
}

impl RecordingRouter {
    /// Starts the router on a free port of 127.0.0.1, on a thread of its own that stays detached.
    /// Returns its address (`http://127.0.0.1:<port>`), the list of the updates that it has
    /// received so far and the list of the requests.
    pub fn start() -> (
        String,
        Arc<Mutex<Vec<TimetableUpdate>>>,
        Arc<Mutex<Vec<RecordedRequest>>>,
    ) {
        Self::start_with_answers(HashMap::new())
    }

    /// Like [`Self::start`], but answers the requests of the persons in `answers` with their
    /// elements (legs and activities, starting and ending with a leg) instead of an empty
    /// response.
    pub fn start_with_answers(
        answers: HashMap<String, Vec<InternalPlanElement>>,
    ) -> (
        String,
        Arc<Mutex<Vec<TimetableUpdate>>>,
        Arc<Mutex<Vec<RecordedRequest>>>,
    ) {
        let answers = answers
            .into_iter()
            .map(|(person, elements)| {
                let legs = elements
                    .iter()
                    .filter_map(InternalPlanElement::as_leg)
                    .map(Leg::from)
                    .collect();
                let activities = elements
                    .iter()
                    .filter_map(InternalPlanElement::as_activity)
                    .map(Activity::from)
                    .collect();
                (person, (legs, activities))
            })
            .collect();
        let updates = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let router = Arc::new(RecordingRouter {
            answers,
            updates: updates.clone(),
            requests: requests.clone(),
            known: watch::channel(None).0,
        });
        let (address_tx, address_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                address_tx
                    .send(format!("http://{}", listener.local_addr().unwrap()))
                    .unwrap();
                let incoming = futures::stream::unfold(listener, |listener| async move {
                    let connection = listener.accept().await.map(|(stream, _)| stream);
                    Some((connection, listener))
                });
                Server::builder()
                    .add_service(RoutingServiceServer::from_arc(router.clone()))
                    .add_service(TimetableServiceServer::from_arc(router))
                    .serve_with_incoming(incoming)
                    .await
                    .unwrap();
            });
        });
        (address_rx.recv().unwrap(), updates, requests)
    }
}

#[tonic::async_trait]
impl RoutingService for RecordingRouter {
    async fn get_route(
        &self,
        request: tonic::Request<Request>,
    ) -> Result<tonic::Response<Response>, Status> {
        let request = request.into_inner();
        let version = request.snapshot_version;
        self.requests.lock().unwrap().push(RecordedRequest {
            person_id: request.person_id.clone(),
            departure_time_ns: request.departure_time_ns,
            snapshot_version: version.map(|v| (v.iteration, v.snapshot_id)),
        });
        if let Some(version) = version {
            let mut known = self.known.subscribe();
            let arrived = tokio::time::timeout(
                VERSION_TIMEOUT,
                known.wait_for(|known| {
                    known.is_some_and(|(iteration, highest)| {
                        iteration == version.iteration && version.snapshot_id <= highest
                    })
                }),
            )
            .await
            .is_ok_and(|result| result.is_ok());
            if !arrived {
                return Err(Status::deadline_exceeded(format!(
                    "The timetable version {version:?} of the request of {} did not arrive within {VERSION_TIMEOUT:?}.",
                    request.person_id
                )));
            }
        }
        let (legs, activities) = self
            .answers
            .get(&request.person_id)
            .cloned()
            .unwrap_or_default();
        Ok(tonic::Response::new(Response {
            request_id: request.request_id,
            snapshot_version: version,
            legs,
            activities,
            ..Default::default()
        }))
    }

    async fn shutdown(&self, _request: tonic::Request<()>) -> Result<tonic::Response<()>, Status> {
        Ok(tonic::Response::new(()))
    }
}

#[tonic::async_trait]
impl TimetableService for RecordingRouter {
    async fn update_timetable(
        &self,
        request: tonic::Request<Streaming<TimetableUpdate>>,
    ) -> Result<tonic::Response<()>, Status> {
        let mut stream = request.into_inner();
        while let Some(update) = stream.message().await? {
            match &update.update {
                Some(Update::IterationStart(start)) => {
                    self.known.send_replace(Some((start.iteration, 0)));
                }
                Some(Update::Delta(delta)) => {
                    self.known
                        .send_replace(Some((delta.iteration, delta.snapshot_id)));
                }
                _ => {}
            }
            self.updates.lock().unwrap().push(update);
        }
        Ok(tonic::Response::new(()))
    }
}
