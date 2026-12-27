use std::net::SocketAddr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenEndpoint {
    Tcp(SocketAddr),
    Http(SocketAddr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminConfig {
    pub addr: SocketAddr,
    pub token: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Network {
    pub endpoint: ListenEndpoint,
    pub reactors: u8,
    pub connections: ConnectionLimits,
    pub local: bool,
    pub keyed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionLimits {
    pub max: u32,
    pub idle_secs: u32,
}

impl ConnectionLimits {
    pub const MAX: usize = 1 << 20;

    pub(super) fn new(max: Option<usize>, idle_secs: Option<usize>) -> Self {
        Self {
            max: max.unwrap_or(65536) as u32,
            idle_secs: idle_secs.unwrap_or(300) as u32,
        }
    }
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self::new(None, None)
    }
}
