use super::*;

pub(crate) struct Job {
    pub(super) request: Arc<Request>,
    pub(super) connection: Option<Connection>,
    pub(super) account: ResourceAccount,
    pub(super) operation: TcpOperation,
    pub(super) write_buf: Option<IoBuf>,
    pub(super) inflight_write: Option<InflightWriteGuard>,
    pub(super) deadline: Instant,
    pub(super) limit: usize,
    pub(super) sockets: Arc<Semaphore>,
    pub(super) _charge: Reservation,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.write_buf = None;
        self.inflight_write = None;
        self.request.remove(true);
    }
}

impl Job {
    pub(crate) async fn run(&mut self) -> Result<HostcallResponse, HostcallError> {
        if Instant::now() >= self.deadline {
            return Err(HostcallError::Timeout);
        }
        let signal = self.request.signal.clone();
        tokio::select! {
            biased;
            _ = signal.notified() => Err(HostcallError::Cancelled),
            _ = tokio::time::sleep_until(self.deadline.into()) => Err(HostcallError::Timeout),
            result = self.exchange() => result,
        }
    }

    async fn open_or_reuse(
        &mut self,
        endpoint: &str,
        secure: bool,
        reuse: bool,
    ) -> Result<Connection, HostcallError> {
        let mut idle = self.connection.take().filter(|connection| {
            reuse
                && connection.endpoint == endpoint
                && connection.stream.secure() == secure
                && connection.last_read.elapsed() < IDLE_TIMEOUT
        });
        if let Some(connection) = &mut idle
            && !connection.stream.quiet().await
        {
            idle = None;
        }
        match idle {
            Some(connection) => Ok(connection),
            None => {
                let permit =
                    self.sockets.clone().try_acquire_owned().map_err(|_| {
                        HostcallError::ResourceExhausted("TCP connection limit".into())
                    })?;
                let charge = reserve(
                    &self.account,
                    if secure {
                        TLS_CONN_BYTES
                    } else {
                        PLAIN_CONN_BYTES
                    },
                )?;
                let stream = Transport::open(
                    endpoint,
                    secure,
                    &self.request.sessions.network.tls,
                    &self.request.sessions.policy,
                    &self.request.sessions.network.policy_denied,
                )
                .await?;
                Ok(Connection {
                    stream,
                    endpoint: endpoint.to_owned(),
                    last_read: Instant::now(),
                    _permit: permit,
                    _charge: charge,
                })
            }
        }
    }

    fn park_idle(&self, mut connection: Connection) -> Result<(), HostcallError> {
        connection.last_read = Instant::now();
        {
            let mut slots = self
                .request
                .sessions
                .slots
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let slot = slots
                .get_mut(&self.request.lane)
                .filter(|slot| Arc::ptr_eq(&slot.signal, &self.request.signal))
                .ok_or(HostcallError::Cancelled)?;
            slot.idle = Some(connection);
        }
        self.request.sessions.ensure_sweeper();
        Ok(())
    }

    async fn exchange(&mut self) -> Result<HostcallResponse, HostcallError> {
        let (mut connection, read_cap) = match &self.operation {
            TcpOperation::Close => {
                self.write_buf = None;
                self.inflight_write = None;
                return HostcallResponse::from_bytes(&self.account, self.limit, &[]);
            }
            TcpOperation::Read { cap } => {
                let cap = *cap;
                let conn = self
                    .connection
                    .take()
                    .ok_or_else(|| failed("TCP lane closed"))?;
                (conn, cap)
            }
            TcpOperation::WriteOnly => {
                let mut conn = self
                    .connection
                    .take()
                    .ok_or_else(|| failed("TCP lane closed"))?;
                if let Some(buf) = self.write_buf.take() {
                    let _inflight = self.inflight_write.take();
                    conn.stream.send_buf(&buf).await.map_err(failed)?;
                }
                self.park_idle(conn)?;
                return HostcallResponse::from_bytes(&self.account, self.limit, &[]);
            }
            TcpOperation::OpenWrite {
                endpoint,
                secure,
                reuse,
            } => {
                let endpoint = endpoint.clone();
                let mut conn = self.open_or_reuse(&endpoint, *secure, *reuse).await?;
                if let Some(buf) = self.write_buf.take() {
                    let _inflight = self.inflight_write.take();
                    conn.stream.send_buf(&buf).await.map_err(failed)?;
                }
                self.park_idle(conn)?;
                return HostcallResponse::from_bytes(&self.account, self.limit, &[]);
            }
            TcpOperation::TlsUpgrade => {
                let mut conn = self
                    .connection
                    .take()
                    .ok_or_else(|| failed("TCP lane closed"))?;
                if conn.stream.secure() {
                    return Err(failed("TCP connection is already using TLS"));
                }
                let extra = reserve(&self.account, TLS_CONN_BYTES - PLAIN_CONN_BYTES)?;
                conn._charge.merge(extra);
                conn.stream = conn
                    .stream
                    .upgrade_to_tls(&conn.endpoint, &self.request.sessions.network.tls)
                    .await?;
                self.park_idle(conn)?;
                return HostcallResponse::from_bytes(&self.account, self.limit, &[]);
            }
            TcpOperation::WriteAndRead {
                endpoint,
                secure,
                reuse,
            } => {
                let endpoint = endpoint.clone();
                let mut conn = self.open_or_reuse(&endpoint, *secure, *reuse).await?;
                if let Some(buf) = self.write_buf.take() {
                    let _inflight = self.inflight_write.take();
                    conn.stream.send_buf(&buf).await.map_err(failed)?;
                }
                (conn, READ_CHUNK)
            }
        };
        {
            let limit = self.limit.min(read_cap);
            let mut buffer_charge = reserve(&self.account, limit)?;
            let mut buffer = Vec::new();
            buffer
                .try_reserve_exact(limit)
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let capacity = buffer.capacity();
            if capacity > limit {
                buffer_charge.merge(reserve(&self.account, capacity - limit)?);
            }
            let length = {
                let mut read_buf =
                    tokio::io::ReadBuf::uninit(&mut buffer.spare_capacity_mut()[..limit]);
                let n = connection
                    .stream
                    .read_buf(&mut read_buf)
                    .await
                    .map_err(failed)?;
                debug_assert_eq!(n, read_buf.filled().len());
                read_buf.filled().len()
            };
            // SAFETY: `Transport::read_buf` delegates to `AsyncRead::poll_read`, which
            // guarantees that the first `length <= limit <= buffer.capacity()` bytes of
            // `buffer.spare_capacity_mut()` were initialized.
            unsafe {
                buffer.set_len(length);
            }
            let response = HostcallResponse::from_reserved_vec(self.limit, buffer, buffer_charge)?;
            if length != 0 {
                self.park_idle(connection)?;
            }
            Ok(response)
        }
    }
}
