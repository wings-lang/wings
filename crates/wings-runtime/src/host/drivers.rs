use std::path::Path;
use std::sync::Arc;

use crate::cli::{
    args::Network,
    serve::{HttpRoute, RpcAllowlist},
};
use crate::{
    AsyncHostCapability, HostCapabilityRegistry, LocalWorker, ResourceAccount, Resources,
    ScalarModule, SchedulerSupervisor,
};

pub(crate) type NetworkFactory = fn(usize) -> Box<dyn crate::host::async_driver::NetworkDriver>;
type StoreFactory = fn(&Path) -> std::io::Result<Arc<dyn AsyncHostCapability>>;
type PortFactory = fn(&str, Option<&Path>) -> Result<crate::host::port::PortConfig, String>;
type Listener = fn(
    Network,
    Option<std::net::SocketAddr>,
    &ResourceAccount,
    &ScalarModule,
    usize,
    Resources,
    Option<usize>,
    RpcAllowlist,
    Option<HttpRoute<'_>>,
    &mut SchedulerSupervisor,
    Option<&mut LocalWorker>,
    u64,
) -> Result<(), String>;

#[derive(Clone, Copy, Debug, Default)]
pub struct Drivers {
    pub(crate) network: Option<NetworkFactory>,
    pub(crate) inbound: Option<NetworkFactory>,
    pub(crate) store: Option<StoreFactory>,
    pub(crate) clock: Option<fn() -> HostCapabilityRegistry>,
    pub(crate) log: Option<fn() -> Arc<dyn AsyncHostCapability>>,
    pub(crate) port: Option<PortFactory>,
    pub(crate) http: Option<Listener>,
    pub(crate) tcp: Option<Listener>,
}

impl Drivers {
    pub fn full() -> Self {
        let mut drivers = Self::default();
        drivers.outbound();
        drivers.inbound();
        drivers.storage();
        drivers.time();
        drivers.logging();
        drivers.ports();
        drivers.http_listener();
        drivers.tcp_listener();
        drivers
    }

    pub fn outbound(&mut self) {
        self.network = Some(crate::host::tcp_io::network);
    }

    pub fn inbound(&mut self) {
        self.inbound = Some(crate::host::tcp_listen::inbound_network);
    }

    pub fn storage(&mut self) {
        self.store = Some(|path| Ok(Arc::new(crate::StoreCapability::open(path)?)));
    }

    pub fn time(&mut self) {
        self.clock = Some(HostCapabilityRegistry::with_builtins);
    }

    pub fn logging(&mut self) {
        self.log = Some(|| Arc::new(crate::LogCapability));
    }

    pub fn ports(&mut self) {
        self.port = Some(crate::host::port::PortConfig::new);
    }

    pub fn tcp_listener(&mut self) {
        self.tcp = Some(crate::cli::serve::serve_network::<false>);
    }

    pub fn http_listener(&mut self) {
        self.http = Some(crate::cli::serve::serve_network::<true>);
    }
}
