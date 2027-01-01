use std::path::Path;
use std::sync::Arc;

use crate::{AsyncHostCapability, HostCapability, HostCapabilityRegistry};

pub(crate) type NetworkFactory = fn(usize) -> Box<dyn crate::host::async_driver::NetworkDriver>;
pub(crate) type ClockFactory = fn() -> HostCapabilityRegistry;
pub(crate) type RandomFactory = fn(Option<u64>) -> Arc<dyn HostCapability>;
pub(crate) type ConfigFactory =
    fn(Option<&[String]>, Option<&Path>) -> Result<Arc<dyn HostCapability>, String>;
pub(crate) type StoreFactory = fn(&Path) -> std::io::Result<Arc<dyn AsyncHostCapability>>;
pub(crate) type LogFactory = fn() -> Arc<dyn AsyncHostCapability>;
pub(crate) type PortFactory =
    fn(&str, Option<&Path>) -> Result<crate::host::port::PortConfig, String>;

/// Execution-layer host factories consumed directly by [`crate::Scheduler`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SchedulerDrivers {
    pub(crate) network: Option<NetworkFactory>,
    pub(crate) inbound: Option<NetworkFactory>,
    pub(crate) clock: Option<ClockFactory>,
    pub(crate) random: Option<RandomFactory>,
}

impl SchedulerDrivers {
    pub fn full() -> Self {
        let mut drivers = Self::default();
        drivers.outbound();
        drivers.inbound();
        drivers.time();
        drivers.random();
        drivers
    }

    pub fn outbound(&mut self) {
        self.network = Some(crate::host::tcp_io::network);
    }

    pub fn inbound(&mut self) {
        self.inbound = Some(crate::host::tcp_listen::inbound_network);
    }

    pub fn time(&mut self) {
        self.clock = Some(HostCapabilityRegistry::with_builtins);
    }

    pub fn random(&mut self) {
        self.random = Some(|seed| match seed {
            Some(seed) => Arc::new(crate::RandomCapability::deterministic(seed)),
            None => Arc::new(crate::RandomCapability::secure()),
        });
    }
}

/// Host capability factories registered by the startup layer without pulling in
/// CLI protocol listeners.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostDrivers {
    pub(crate) scheduler: SchedulerDrivers,
    pub(crate) config: Option<ConfigFactory>,
    pub(crate) store: Option<StoreFactory>,
    pub(crate) log: Option<LogFactory>,
    pub(crate) port: Option<PortFactory>,
}

impl HostDrivers {
    pub fn full() -> Self {
        let mut drivers = Self::default();
        drivers.outbound();
        drivers.inbound();
        drivers.storage();
        drivers.time();
        drivers.random();
        drivers.config();
        drivers.logging();
        drivers.ports();
        drivers
    }

    pub fn outbound(&mut self) {
        self.scheduler.outbound();
    }

    pub fn inbound(&mut self) {
        self.scheduler.inbound();
    }

    pub fn storage(&mut self) {
        self.store = Some(|path| Ok(Arc::new(crate::StoreCapability::open(path)?)));
    }

    pub fn time(&mut self) {
        self.scheduler.time();
    }

    pub fn random(&mut self) {
        self.scheduler.random();
    }

    pub fn config(&mut self) {
        self.config = Some(|env_keys, secrets_dir| {
            Ok(Arc::new(crate::ConfigCapability::load(
                env_keys,
                secrets_dir,
            )?))
        });
    }

    pub fn logging(&mut self) {
        self.log = Some(|| Arc::new(crate::LogCapability));
    }

    pub fn ports(&mut self) {
        self.port = Some(crate::host::port::PortConfig::new);
    }
}
