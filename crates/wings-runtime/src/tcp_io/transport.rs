use super::{HostcallError, OnceLock, TlsConnector, failed};
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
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
    ) -> Result<Self, HostcallError> {
        let stream = TcpStream::connect(endpoint).await.map_err(failed)?;
        stream.set_nodelay(true).map_err(failed)?;
        if !secure {
            return Ok(Self::Plain(stream));
        }
        let (host, _) = endpoint
            .rsplit_once(':')
            .ok_or_else(|| failed("missing TLS port"))?;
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

    pub(super) async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.write_all(bytes).await,
            Self::Secure(stream) => {
                stream.write_all(bytes).await?;
                stream.flush().await
            }
        }
    }

    pub(super) async fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(bytes).await,
            Self::Secure(stream) => stream.read(bytes).await,
        }
    }
}
