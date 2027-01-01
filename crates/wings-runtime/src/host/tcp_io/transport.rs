use super::policy::{OutboundTcpPolicy, split_endpoint};
use super::{HostcallError, OnceLock, TlsConnector, failed};
use crate::host::io_buf::{IoBuf, write_iobuf_chunked, write_iobuf_vectored};
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
#[cfg(test)]
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::{
    ClientConfig, RootCertStore, client::Resumption, pki_types::ServerName,
};

pub(super) enum Transport {
    Plain(TcpStream),
    Secure(Box<TlsStream<TcpStream>>),
}

pub(super) fn connector(roots: RootCertStore) -> Result<TlsConnector, String> {
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| err.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    Ok(TlsConnector::from(Arc::new(config)))
}

impl Transport {
    pub(super) async fn open(
        endpoint: &str,
        secure: bool,
        tls: &OnceLock<Result<TlsConnector, String>>,
        policy: &OutboundTcpPolicy,
        denied: &AtomicU64,
    ) -> Result<Self, HostcallError> {
        Self::open_with_resolver(endpoint, secure, tls, policy, denied, |ep| async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host(ep).await.map_err(failed)?.collect();
            Ok(addrs)
        })
        .await
    }

    pub(super) async fn open_with_resolver<F, Fut>(
        endpoint: &str,
        secure: bool,
        tls: &OnceLock<Result<TlsConnector, String>>,
        policy: &OutboundTcpPolicy,
        denied: &AtomicU64,
        resolve: F,
    ) -> Result<Self, HostcallError>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<SocketAddr>, HostcallError>>,
    {
        let (host, port) = split_endpoint(endpoint).map_err(failed)?;
        let resolved = resolve(endpoint.to_owned()).await?;
        if resolved.is_empty() {
            return Err(failed("DNS resolution returned no addresses"));
        }
        let allowed: Vec<SocketAddr> = resolved
            .into_iter()
            .filter(|addr| policy.allows(host, port, *addr))
            .collect();
        if allowed.is_empty() {
            denied.fetch_add(1, Ordering::Relaxed);
            return Err(HostcallError::Unauthorized(format!(
                "io.tcp target '{endpoint}' blocked by outbound TCP policy"
            )));
        }
        let mut last_err = None;
        let mut connected = None;
        for addr in allowed {
            match TcpStream::connect(addr).await {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let stream = connected.ok_or_else(|| {
            failed(last_err.map_or_else(
                || "outbound TCP connect failed".to_owned(),
                |err| err.to_string(),
            ))
        })?;
        stream.set_nodelay(true).map_err(failed)?;
        if !secure {
            return Ok(Self::Plain(stream));
        }
        Self::connect_tls(host, stream, tls).await
    }

    async fn connect_tls(
        host: &str,
        stream: TcpStream,
        tls: &OnceLock<Result<TlsConnector, String>>,
    ) -> Result<Self, HostcallError> {
        let host = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        let name = ServerName::try_from(host.to_owned()).map_err(failed)?;
        let client = tls.get_or_init(|| {
            connector(RootCertStore::from_iter(
                webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
            ))
        });
        let stream = client
            .as_ref()
            .map_err(failed)?
            .connect(name, stream)
            .await
            .map_err(failed)?;
        Ok(Self::Secure(Box::new(stream)))
    }

    pub(super) async fn upgrade_to_tls(
        self,
        endpoint: &str,
        tls: &OnceLock<Result<TlsConnector, String>>,
    ) -> Result<Self, HostcallError> {
        let Self::Plain(stream) = self else {
            return Err(failed("TCP connection is already using TLS"));
        };
        let (host, _) = split_endpoint(endpoint).map_err(failed)?;
        Self::connect_tls(host, stream, tls).await
    }

    pub(super) fn secure(&self) -> bool {
        matches!(self, Self::Secure(_))
    }

    pub(super) async fn quiet(&mut self) -> bool {
        poll_fn(|context| {
            let mut byte = [0];
            let mut buffer = ReadBuf::new(&mut byte);
            let result = match self {
                Self::Plain(stream) => Pin::new(stream).poll_read(context, &mut buffer),
                Self::Secure(stream) => Pin::new(stream).poll_read(context, &mut buffer),
            };
            Poll::Ready(result.is_pending())
        })
        .await
    }

    #[cfg(test)]
    pub(super) async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.write_all(bytes).await,
            Self::Secure(stream) => {
                stream.write_all(bytes).await?;
                stream.flush().await
            }
        }
    }

    pub(super) async fn send_buf(&mut self, buf: &IoBuf) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        match self {
            Self::Plain(stream) => write_iobuf_vectored(stream, buf).await,
            Self::Secure(stream) => write_iobuf_chunked(stream, buf).await,
        }
    }

    pub(super) async fn read_buf(&mut self, buffer: &mut ReadBuf<'_>) -> io::Result<usize> {
        let before = buffer.filled().len();
        poll_fn(|context| match self {
            Self::Plain(stream) => Pin::new(stream).poll_read(context, buffer),
            Self::Secure(stream) => Pin::new(stream).poll_read(context, buffer),
        })
        .await?;
        Ok(buffer.filled().len() - before)
    }
}
