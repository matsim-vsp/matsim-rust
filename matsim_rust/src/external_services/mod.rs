use crate::simulation::config::Config;
use crate::simulation::logging::init_std_out_logging_thread_local;
use futures::future::join_all;
use std::fmt::Debug;
use std::sync::mpsc::{Receiver as ReadyReceiver, Sender as ReadySender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use tokio::sync::mpsc;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::{error, info, warn};

pub mod routing;

/// This trait is a marker trait for requests that can be sent to an adapter.
pub trait RequestToAdapter: Debug + Send {}

/// This struct is a wrapper around the JoinHandle of the adapter thread. Additionally, it holds a shutdown sender for the adapter
/// and the readiness signal of the adapter.
/// The purpose of this struct is to manage the lifecycle of the adapter thread: waiting until the adapter is ready, and sending
/// shutdown signals before waiting for the thread to finish.
#[derive(Debug)]
pub struct AdapterHandle {
    pub(super) handle: JoinHandle<()>,
    pub(super) shutdown_sender: tokio::sync::watch::Sender<bool>,
    name: String,
    /// Receives `()` once the adapter has been built; `None` after that signal has been received.
    ready: Option<ReadyReceiver<()>>,
}

impl AdapterHandle {
    /// Blocks until the adapter has been built, e.g. connected to its external service. The first call waits for the
    /// signal, later calls return at once.
    ///
    /// # Panics
    /// If the adapter thread ended or panicked before it was ready.
    pub fn wait_until_ready(&mut self) {
        if let Some(ready) = &self.ready {
            if ready.recv().is_err() {
                panic!("adapter {} stopped before it was ready", self.name);
            }
            self.ready = None;
        }
    }
}

/// This enum defines the types of external services that can be used in the simulation.
/// It works as a key for different service adapters in the simulation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExternalServiceType {
    Routing(String),
}

/// This trait defines a factory for creating request adapters.
pub trait RequestAdapterFactory<T: RequestToAdapter>: Send {
    /// This method builds the request adapter. It returns a future that resolves to the adapter instance.
    fn build(self) -> impl std::future::Future<Output = impl RequestAdapter<T>>;

    /// This method creates a channel for sending requests to the adapter.
    fn request_channel(&self, buffer: usize) -> (Sender<T>, Receiver<T>) {
        mpsc::channel(buffer)
    }
}

/// This trait defines the behavior of a request adapter. A request adapter processes incoming requests of type T.
/// One request adapter instance is run in a separate thread with its own tokio runtime. It might use multiple threads internally for the tokio runtime.
///
/// Design thoughts:
/// - This trait does not depend on async/await directly to allow for more flexibility in implementations.
///   I.e. it should allow sync implementations which should not have dependencies on async concepts.
/// - The on_request/on_shutdown method can spawn async tasks internally if needed.
pub trait RequestAdapter<T: RequestToAdapter> {
    fn on_request(&mut self, req: T);

    // This doesn't have the return value Vec<tokio::task::JoinHandle<()>> on purpose. See above design thoughts.
    fn on_shutdown(&mut self) {
        info!("Adapter is shutting down");
    }
}

/// Runs the [`RequestAdapter`] of an external service (e.g. the client of external routers) on a thread of its own,
/// with its own tokio runtime, so that the synchronous mobsim workers can use an async client.
///
/// On its thread, the executor
/// 1. builds the adapter with the [`RequestAdapterFactory`],
/// 2. signals that it is ready, see [`AdapterHandle::wait_until_ready`]. The controller waits for this signal before
///    its first iteration, so the time measured for the mobsim does not include waiting for the external service.
///    The thread does not wait itself: messages that were sent before the mobsim starts (e.g. the base timetable) are
///    processed as soon as the adapter is connected.
/// 3. hands every request to [`RequestAdapter::on_request`] until the shutdown signal arrives. The adapter answers
///    them in async tasks on the runtime, which has `worker_threads` threads.
/// 4. on the shutdown signal calls [`RequestAdapter::on_shutdown`], waits for the tasks that it put into
///    `shutdown_handles`.
#[derive(Debug)]
pub struct AsyncExecutor {
    worker_threads: u32,
    // This field holds shutdown handles and will be filled if shutdown is called.
    shutdown_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl AsyncExecutor {
    /// Spawns a thread running a routing service adapter.
    pub fn spawn_thread<R: RequestToAdapter + 'static, F: RequestAdapterFactory<R> + 'static>(
        self,
        name: &str,
        request_adapter_factory: F,
    ) -> (AdapterHandle, Sender<R>) {
        let (send, recv) = request_adapter_factory.request_channel(10000);
        let (send_sd, recv_sd) = self.shutdown_channel();

        let (ready_send, ready_recv) = std::sync::mpsc::channel();

        let handle = thread::Builder::new()
            .name(name.into())
            .spawn(move || self.execute_adapter(recv, request_adapter_factory, recv_sd, ready_send))
            .unwrap();

        let adapter_handle = AdapterHandle {
            handle,
            shutdown_sender: send_sd,
            name: name.into(),
            ready: Some(ready_recv),
        };
        (adapter_handle, send)
    }

    /// This function executes the adapter in a separate thread with its own tokio runtime.
    fn execute_adapter<T: RequestToAdapter>(
        self,
        mut receiver: Receiver<T>,
        req_adapter_factory: impl RequestAdapterFactory<T>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
        ready: ReadySender<()>,
    ) {
        let _guard = init_std_out_logging_thread_local();
        info!("Starting adapter");

        let mut builder = if self.worker_threads > 0 {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(self.worker_threads as usize);
            b
        } else {
            warn!(
                "Starting adapter with current_thread runtime, this might lead to performance drops. Use carefully."
            );
            tokio::runtime::Builder::new_current_thread()
        };

        let rt = builder.enable_all().build().unwrap();

        rt.block_on(async move {
            let mut req_adapter = req_adapter_factory.build().await;
            let _ = ready.send(());

            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            info!("Shutdown signal received, exiting adapter.");
                            req_adapter.on_shutdown();
                            break;
                        }
                    }
                    maybe_req = receiver.recv() => {
                        if let Some(req) = maybe_req {
                            req_adapter.on_request(req);
                        }
                    }
                }
            }
            // destroy the mutex lock and join all tasks spawned by the adapter
            // Needing this block to drop the guard explicitly: https://rust-lang.github.io/rust-clippy/master/index.html#await_holding_lock
            let vec;
            {
                let mut guard = self.shutdown_handles.lock().unwrap();
                vec = std::mem::take(&mut *guard);
            }

            // If we don't wait here, the runtime will exit before the shutdown tasks are joined.
            let mut failed = 0;
            for r in join_all(vec).await {
                if let Err(e) = r {
                    error!("task failed: {e}");
                    failed += 1;
                }
            }

            // The controller joins this thread and panics if this thread panicked, so the run fails.
            if failed > 0 {
                panic!("{failed} shutdown task(s) of the adapter failed, see the errors above.");
            }
            info!("All shutdown tasks finished, exiting adapter.");
        });
        drop(_guard);
    }

    /// This method creates a shutdown channel for the adapter.
    fn shutdown_channel(
        &self,
    ) -> (
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        tokio::sync::watch::channel(false)
    }

    pub fn new(worker_threads: u32) -> Self {
        Self {
            worker_threads,
            shutdown_handles: Arc::new(Mutex::new(vec![])),
        }
    }

    pub fn from_config(config: &Config) -> Self {
        Self {
            worker_threads: config.computational_setup().adapter_worker_threads,
            shutdown_handles: Arc::new(Mutex::new(vec![])),
        }
    }

    pub fn shutdown_handles(&self) -> Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> {
        self.shutdown_handles.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn test_execute_adapter() {
        let counter = Arc::new(Mutex::new(0));
        let handler = MockRequestAdapterBuilder(counter.clone());
        let (mut adapter_handle, tx) = AsyncExecutor::new(1).spawn_thread("mock", handler);

        // The adapter signals that it is ready without any barrier.
        adapter_handle.wait_until_ready();
        // A second call returns at once.
        adapter_handle.wait_until_ready();

        // Send a request
        let (send, recv) = tokio::sync::oneshot::channel();
        tx.blocking_send(MockRequest {
            payload: String::from("Test Payload"),
            response_tx: send,
        })
        .unwrap();

        let string = recv.blocking_recv().unwrap();
        assert_eq!(string, String::from("Ok"));
        assert_eq!(*counter.lock().unwrap(), 1);
        adapter_handle.shutdown_sender.send(true).unwrap();

        adapter_handle.handle.join().unwrap();
    }

    #[test]
    #[should_panic(expected = "adapter failing stopped before it was ready")]
    fn wait_until_ready_panics_if_the_adapter_fails() {
        let (mut adapter_handle, _tx) =
            AsyncExecutor::new(1).spawn_thread("failing", FailingFactory);
        // The thread panics in `build`, which drops the sender of the signal, so this does not hang.
        adapter_handle.wait_until_ready();
    }

    struct FailingFactory;

    impl RequestAdapterFactory<MockRequest> for FailingFactory {
        async fn build(self) -> impl RequestAdapter<MockRequest> {
            if true {
                panic!("cannot connect");
            }
            MockRequestAdapter(Arc::new(Mutex::new(0)))
        }
    }

    #[derive(Debug)]
    struct MockRequest {
        payload: String,
        response_tx: tokio::sync::oneshot::Sender<String>,
    }

    impl RequestToAdapter for MockRequest {}

    struct MockRequestAdapter(Arc<Mutex<usize>>);

    impl RequestAdapter<MockRequest> for MockRequestAdapter {
        fn on_request(&mut self, req: MockRequest) {
            let arc = self.0.clone();
            tokio::spawn(async move {
                {
                    let mut guard = arc.lock().unwrap();
                    *guard += 1;
                }
                println!("Mock handler received request: {}", req.payload);
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await; // Simulate some processing delay
                req.response_tx.send(String::from("Ok")).unwrap();
            });
        }
    }

    struct MockRequestAdapterBuilder(Arc<Mutex<usize>>);

    impl RequestAdapterFactory<MockRequest> for MockRequestAdapterBuilder {
        async fn build(self) -> impl RequestAdapter<MockRequest> {
            MockRequestAdapter(self.0)
        }
    }
}
