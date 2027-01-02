use std::net::SocketAddr;
use std::time::Duration;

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
    pub drain_timeout_secs: u32,
    pub http_max_body_bytes: u32,
    pub http_max_response_bytes: u32,
}

impl ConnectionLimits {
    pub const MAX: usize = 1 << 20;
    pub const DEFAULT_DRAIN_TIMEOUT_SECS: u32 = 5;
    pub const MAX_DRAIN_TIMEOUT_SECS: usize = 300;
    pub const DEFAULT_HTTP_MAX_BODY_BYTES: usize = 64 << 10;
    pub const MAX_HTTP_BODY_BYTES_LIMIT: usize = 4 << 20;
    pub const DEFAULT_HTTP_MAX_RESPONSE_BYTES: usize = 128 << 10;
    pub const MAX_HTTP_RESPONSE_BYTES_LIMIT: usize = 4 << 20;

    pub(super) fn new(
        max: Option<usize>,
        idle_secs: Option<usize>,
        drain_timeout_secs: Option<usize>,
        http_max_body_bytes: Option<usize>,
        http_max_response_bytes: Option<usize>,
    ) -> Self {
        Self {
            max: max.unwrap_or(65536) as u32,
            idle_secs: idle_secs.unwrap_or(300) as u32,
            drain_timeout_secs: drain_timeout_secs
                .unwrap_or(Self::DEFAULT_DRAIN_TIMEOUT_SECS as usize)
                as u32,
            http_max_body_bytes: http_max_body_bytes.unwrap_or(Self::DEFAULT_HTTP_MAX_BODY_BYTES)
                as u32,
            http_max_response_bytes: http_max_response_bytes
                .unwrap_or(Self::DEFAULT_HTTP_MAX_RESPONSE_BYTES)
                as u32,
        }
    }

    pub fn drain_timeout(self) -> Duration {
        Duration::from_secs(u64::from(self.drain_timeout_secs))
    }
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self::new(None, None, None, None, None)
    }
}
