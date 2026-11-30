use matsim_rust::generated::routing::routing_service_server::{
    RoutingService, RoutingServiceServer,
};
use matsim_rust::generated::routing::timetable_service_server::{
    TimetableService, TimetableServiceServer,
};
use matsim_rust::generated::routing::{Request, Response, TimetableUpdate};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tonic::transport::Server;
use tonic::{Status, Streaming};

/// A router for tests that records the timetable stream instead of routing.
pub struct RecordingRouter {
    updates: Arc<Mutex<Vec<TimetableUpdate>>>,
}

impl RecordingRouter {
    /// Starts the router on a free port of 127.0.0.1, on a thread of its own that stays detached.
    /// Returns its address (`http://127.0.0.1:<port>`) and the list of the updates that it has
    /// received so far.
    pub fn start() -> (String, Arc<Mutex<Vec<TimetableUpdate>>>) {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let router = Arc::new(RecordingRouter {
            updates: updates.clone(),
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
        (address_rx.recv().unwrap(), updates)
    }
}

#[tonic::async_trait]
impl RoutingService for RecordingRouter {
    async fn get_route(
        &self,
        _request: tonic::Request<Request>,
    ) -> Result<tonic::Response<Response>, Status> {
        Err(Status::unimplemented(
            "The recording router does not route.",
        ))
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
            self.updates.lock().unwrap().push(update);
        }
        Ok(tonic::Response::new(()))
    }
}
