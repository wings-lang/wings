use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::HostcallError;
use crate::host::async_driver::{AsyncDriver, NetPoolShutdown};

/// Lazily started Tokio runtime shared across outbound (`io.tcp`) and inbound
/// (`io.tcp.listen`) network drivers belonging to the same `AsyncDriver`.
///
/// Only referenced by `tcp_io` and `tcp_listen`, so standalone `build-exe`
/// binaries that link neither network driver continue to dead-strip Tokio.
pub(crate) struct SharedNetRuntime {
    handle: OnceLock<tokio::runtime::Handle>,
    closed: AtomicBool,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl SharedNetRuntime {
    fn new() -> Self {
        Self {
            handle: OnceLock::new(),
            closed: AtomicBool::new(false),
            runtime: Mutex::new(None),
        }
    }

    pub(crate) fn handle_for(
        driver: &AsyncDriver,
    ) -> Result<tokio::runtime::Handle, HostcallError> {
        let pool = driver
            .shared_net_pool(|| Arc::new(Self::new()))
            .ok_or(HostcallError::Cancelled)?;
        let shared = pool
            .as_any()
            .downcast_ref::<Self>()
            .ok_or_else(|| HostcallError::ExecutionFailed("invalid shared network pool".into()))?;
        shared.runtime_handle(driver.io_workers())
    }

    fn runtime_handle(&self, io_workers: usize) -> Result<tokio::runtime::Handle, HostcallError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HostcallError::Cancelled);
        }
        if let Some(handle) = self.handle.get() {
            return Ok(handle.clone());
        }
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(HostcallError::Cancelled);
        }
        if runtime.is_none() {
            let built = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(io_workers)
                .thread_stack_size(2 << 20)
                .max_blocking_threads(4)
                .thread_name("wings-net")
                .enable_io()
                .enable_time()
                .build()
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let _ = self.handle.set(built.handle().clone());
            *runtime = Some(built);
        }
        runtime
            .as_ref()
            .ok_or(HostcallError::Cancelled)
            .map(|rt| rt.handle().clone())
    }
}

impl NetPoolShutdown for SharedNetRuntime {
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::async_driver::AsyncDriverConfig;
    use crate::host::{tcp_io, tcp_listen};

    #[test]
    fn outbound_and_inbound_drivers_share_one_lazy_tokio_runtime_and_shutdown_cleanly() {
        let driver = AsyncDriver::configured(
            AsyncDriverConfig {
                io_workers: 2,
                ..AsyncDriverConfig::default()
            },
            Some(tcp_io::network),
            Some(tcp_listen::inbound_network),
        );

        // Before any network op, no Tokio runtime exists yet (lazy startup).
        let h1 = SharedNetRuntime::handle_for(&driver).unwrap();
        let h2 = SharedNetRuntime::handle_for(&driver).unwrap();
        assert_eq!(
            h1.id(),
            h2.id(),
            "inbound and outbound must share one runtime"
        );

        driver.shutdown();
        // Post-shutdown requests are rejected cleanly as Cancelled.
        assert!(matches!(
            SharedNetRuntime::handle_for(&driver),
            Err(HostcallError::Cancelled)
        ));
    }

    #[test]
    fn non_network_driver_never_creates_net_pool() {
        let driver = AsyncDriver::configured(AsyncDriverConfig::default(), None, None);
        driver.shutdown();
        assert!(matches!(
            SharedNetRuntime::handle_for(&driver),
            Err(HostcallError::Cancelled)
        ));
    }
}
