//! Shared multi-threaded tokio runtime and connection task spawning.

use std::sync::OnceLock;

use tokio::runtime::Runtime;

use crate::source_hub::EventSink as Sink;

/// The shared multi-threaded tokio runtime (one for the whole app).
pub fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
}

pub(super) fn spawn_connection(
    tx: &Sink,
    work: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let tx = tx.clone();
    runtime().spawn(async move {
        tokio::select! {
            _ = tx.closed() => {},
            _ = work => {},
        }
    });
}
