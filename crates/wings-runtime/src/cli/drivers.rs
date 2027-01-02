use crate::cli::serve::NetworkServeRequest;
use crate::host::drivers::HostDrivers;

pub(crate) type Listener = fn(NetworkServeRequest<'_>) -> Result<(), String>;

/// Startup driver table combining host capability factories and CLI `serve`
/// network listeners. Standalone `build-exe` binaries start from `Default` and
/// install only the linked entries via `wings_link_*` hooks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Drivers {
    pub(crate) host: HostDrivers,
    pub(crate) http: Option<Listener>,
    pub(crate) tcp: Option<Listener>,
}

impl Drivers {
    pub fn full() -> Self {
        let mut drivers = Self {
            host: HostDrivers::full(),
            http: None,
            tcp: None,
        };
        drivers.http_listener();
        drivers.tcp_listener();
        drivers
    }

    pub fn outbound(&mut self) {
        self.host.outbound();
    }

    pub fn inbound(&mut self) {
        self.host.inbound();
    }

    pub fn storage(&mut self) {
        self.host.storage();
    }

    pub fn time(&mut self) {
        self.host.time();
    }

    pub fn random(&mut self) {
        self.host.random();
    }

    pub fn config(&mut self) {
        self.host.config();
    }

    pub fn logging(&mut self) {
        self.host.logging();
    }

    pub fn ports(&mut self) {
        self.host.ports();
    }

    pub fn tcp_listener(&mut self) {
        self.tcp = Some(crate::cli::serve::serve_network::<false>);
    }

    pub fn http_listener(&mut self) {
        self.http = Some(crate::cli::serve::serve_network::<true>);
    }
}
