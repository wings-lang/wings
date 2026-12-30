use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn sessions() -> Arc<Sessions> {
    sessions_with_policy(OutboundTcpPolicy::allow_all())
}

fn sessions_with_policy(policy: OutboundTcpPolicy) -> Arc<Sessions> {
    let net = Arc::new(Network {
        tls: OnceLock::new(),
        closed: AtomicBool::new(false),
        sockets: Arc::new(Semaphore::new(16)),
        inflight_writes: InflightWriteLimiter::new(DEFAULT_MAX_INFLIGHT_WRITE_BYTES),
        policy: OnceLock::new(),
        policy_denied: AtomicU64::new(0),
    });
    let _ = net.policy.set(policy.clone());
    Arc::new(Sessions {
        slots: Mutex::default(),
        network: net,
        policy,
        sweeper: Mutex::default(),
    })
}

#[tokio::test]
async fn tls_checks_peer_before_writing_and_reuses_only_verified_connections() {
    use tokio_rustls::rustls::{
        RootCertStore, ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer,
    };
    for (name, trusted) in [
        ("wrong.test", true),
        ("127.0.0.1", false),
        ("127.0.0.1", true),
    ] {
        let (runtime, actor) = accounts();
        let baseline = runtime.used();
        let sessions = sessions();
        let permits = Arc::new(Semaphore::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut payload = packet(&listener, 4);
        payload[1] = TLS_REUSE;
        let cert = rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let der = cert.cert.der().clone();
        if trusted {
            let mut roots = RootCertStore::empty();
            roots.add(der.clone()).unwrap();
            sessions
                .network
                .tls
                .get_or_init(|| transport::connector(roots))
                .as_ref()
                .unwrap();
        }
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key.into())
            .unwrap();
        let valid = trusted && name == "127.0.0.1";
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let incoming = tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(stream)
                .await;
            if !valid {
                assert!(incoming.is_err());
                return;
            }
            let mut stream = incoming.unwrap();
            for _ in 0..2 {
                assert_eq!(stream.read_u8().await.unwrap(), 4);
                stream.write_all(&[42, 43]).await.unwrap();
                stream.flush().await.unwrap();
            }
            stream.shutdown().await.unwrap();
        });
        let exchange = |bytes: &[u8]| {
            let request = sessions.request(&actor, bytes).unwrap();
            job(request, &actor, bytes, &permits).unwrap()
        };
        if valid {
            for _ in 0..2 {
                assert_eq!(exchange(&payload).run().await.unwrap().as_slice(), &[42]);
                assert_eq!(exchange(&[4, READ]).run().await.unwrap().as_slice(), &[43]);
            }
            assert!(
                exchange(&[4, READ])
                    .run()
                    .await
                    .unwrap()
                    .as_slice()
                    .is_empty()
            );
        } else {
            assert!(matches!(
                exchange(&payload).run().await,
                Err(HostcallError::ExecutionFailed(_))
            ));
        }
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(runtime.used(), baseline);
    }
}

#[tokio::test]
async fn stalled_tls_handshake_releases_lane_and_budget() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let sessions = sessions();
    let permits = Arc::new(Semaphore::new(1));
    for cancel in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut payload = packet(&listener, 0);
        payload[1] = TLS_CONNECT;
        let request = sessions.request(&actor, &payload).unwrap();
        let mut exchange = job(request.clone(), &actor, &payload, &permits).unwrap();
        if !cancel {
            exchange.deadline = Instant::now() + Duration::from_millis(250);
        }
        let task = tokio::spawn(async move { exchange.run().await });
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), stream.read_u8())
                .await
                .unwrap()
                .unwrap(),
            22
        );
        if cancel {
            request.cancel();
        }
        drop(request);
        let outcome = task.await.unwrap();
        assert!(matches!(
            (cancel, outcome),
            (true, Err(HostcallError::Cancelled)) | (false, Err(HostcallError::Timeout))
        ));
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(runtime.used(), baseline);
    }
}

fn accounts() -> (ResourceAccount, ResourceAccount) {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let actor = tenant.process_accounted(limits).unwrap();
    (runtime, actor)
}

fn packet(listener: &TcpListener, lane: u8) -> Vec<u8> {
    let address = listener.local_addr().unwrap().to_string();
    let mut message = vec![lane, REUSE];
    message.extend_from_slice(&(address.len() as u64).to_be_bytes());
    message.extend_from_slice(address.as_bytes());
    message.push(lane);
    message
}

fn job(
    request: Arc<Request>,
    actor: &ResourceAccount,
    payload: &[u8],
    permits: &Arc<Semaphore>,
) -> Result<Job, HostcallError> {
    request.start(
        actor,
        payload,
        Instant::now() + Duration::from_secs(3),
        1,
        permits.clone(),
    )
}

#[tokio::test]
async fn reuse_continuation_cancellation_and_quota_refund() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let sessions = sessions();
    let permits = Arc::new(Semaphore::new(1));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let message = packet(&listener, 4);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        for _ in 0..2 {
            assert_eq!(stream.read_u8().await.unwrap(), 4);
            stream.write_all(&[42, 43]).await.unwrap();
        }
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    });
    let first = sessions.request(&actor, &message).unwrap();
    for _ in 0..2 {
        let request = sessions.request(&actor, &message).unwrap();
        let mut exchange = job(request.clone(), &actor, &message, &permits).unwrap();
        assert!(job(request, &actor, &message, &permits).is_err());
        assert_eq!(exchange.run().await.unwrap().as_slice(), &[42]);
        let read = [4, READ];
        let next = sessions.request(&actor, &read).unwrap();
        let mut continuation = job(next, &actor, &read, &permits).unwrap();
        first.cancel();
        assert_eq!(continuation.run().await.unwrap().as_slice(), &[43]);
    }
    drop(first);
    let read = [4, READ];
    let pending = sessions.request(&actor, &read).unwrap();
    let mut blocked = job(pending.clone(), &actor, &read, &permits).unwrap();
    pending.cancel();
    assert!(matches!(blocked.run().await, Err(HostcallError::Cancelled)));
    drop(blocked);
    drop(pending);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(permits.available_permits(), 1);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn tcp_lanes_make_progress_together() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sessions = sessions();
    let concurrent_lanes: u8 = 32;
    let permits = Arc::new(Semaphore::new(concurrent_lanes as usize));
    let mut jobs = tokio::task::JoinSet::new();
    for lane in 0..concurrent_lanes {
        let message = packet(&listener, lane);
        let request = sessions.request(&actor, &message).unwrap();
        let mut exchange = job(request, &actor, &message, &permits).unwrap();
        jobs.spawn(async move {
            assert_eq!(exchange.run().await.unwrap().as_slice(), &[lane]);
        });
    }
    let mut streams = Vec::new();
    for _ in 0..concurrent_lanes {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let lane = tokio::time::timeout(Duration::from_secs(3), stream.read_u8())
            .await
            .unwrap()
            .unwrap();
        streams.push((stream, lane));
    }
    for (mut stream, lane) in streams.into_iter().rev() {
        stream.write_u8(lane).await.unwrap();
    }
    while let Some(result) = jobs.join_next().await {
        result.unwrap();
    }
    assert_eq!(permits.available_permits(), 0);
    drop(sessions);
    assert_eq!(permits.available_permits(), concurrent_lanes as usize);
    assert_eq!(runtime.used(), baseline);
}

fn packet_for(endpoint: &str, lane: u8) -> Vec<u8> {
    let mut message = vec![lane, CONNECT];
    message.extend_from_slice(&(endpoint.len() as u64).to_be_bytes());
    message.extend_from_slice(endpoint.as_bytes());
    message.push(lane);
    message
}

#[tokio::test]
async fn outbound_tcp_policy_blocks_denied_targets_and_counts_denials() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    // 1. public-only blocks loopback even when dialed via 'localhost'.
    let deny_sessions =
        sessions_with_policy(OutboundTcpPolicy::parse_spec("public-only,localhost").unwrap());
    let permits = Arc::new(Semaphore::new(2));
    let localhost_endpoint = format!("localhost:{port}");
    let msg = packet_for(&localhost_endpoint, 0);
    {
        let req = deny_sessions.request(&actor, &msg).unwrap();
        let mut ex = job(req, &actor, &msg, &permits).unwrap();
        assert!(matches!(
            ex.run().await,
            Err(HostcallError::Unauthorized(_))
        ));
    }
    assert_eq!(
        deny_sessions.network.policy_denied.load(Ordering::Relaxed),
        1
    );
    assert_eq!(permits.available_permits(), 2);

    // 2. CIDR + port allowlist permits matching IPv4 loopback and blocks other ports.
    let allow_spec = format!("127.0.0.0/8:{port}");
    let allow_sessions = sessions_with_policy(OutboundTcpPolicy::parse_spec(&allow_spec).unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let b = stream.read_u8().await.unwrap();
        stream.write_u8(b ^ 0x55).await.unwrap();
    });
    let ok_msg = packet_for(&format!("127.0.0.1:{port}"), 1);
    {
        let req = allow_sessions.request(&actor, &ok_msg).unwrap();
        let mut ex = job(req, &actor, &ok_msg, &permits).unwrap();
        assert_eq!(ex.run().await.unwrap().as_slice(), &[1 ^ 0x55]);
    }
    server.await.unwrap();
    assert_eq!(
        allow_sessions.network.policy_denied.load(Ordering::Relaxed),
        0
    );

    let wrong_port = if port == u16::MAX { port - 1 } else { port + 1 };
    let bad_msg = packet_for(&format!("127.0.0.1:{wrong_port}"), 2);
    {
        let req = allow_sessions.request(&actor, &bad_msg).unwrap();
        let mut ex = job(req, &actor, &bad_msg, &permits).unwrap();
        assert!(matches!(
            ex.run().await,
            Err(HostcallError::Unauthorized(_))
        ));
    }
    assert_eq!(
        allow_sessions.network.policy_denied.load(Ordering::Relaxed),
        1
    );

    drop((deny_sessions, allow_sessions));
    assert_eq!(permits.available_permits(), 2);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn controlled_resolver_dials_only_validated_ipv4_ipv6_and_reuses_allowed() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();

    // Bind a denied listener and an allowed listener on IPv4 loopback.
    let denied_v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let allowed_v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let denied_addr = denied_v4.local_addr().unwrap();
    let allowed_addr = allowed_v4.local_addr().unwrap();
    let port = allowed_addr.port();

    // Resolver returns [blocked_ip_on_same_port, allowed_v4_addr].
    // Policy allows only 127.0.0.1:<port>, blocking 10.0.0.1:<port>.
    let policy = OutboundTcpPolicy::parse_spec(&format!("127.0.0.1:{port}")).unwrap();
    let tls = OnceLock::new();
    let denied_counter = AtomicU64::new(0);

    let accept_task = tokio::spawn(async move {
        let (mut s, _) = allowed_v4.accept().await.unwrap();
        let b = s.read_u8().await.unwrap();
        s.write_u8(b + 1).await.unwrap();
    });

    let fake_blocked: std::net::SocketAddr = format!("10.0.0.1:{port}").parse().unwrap();
    let mut transport = transport::Transport::open_with_resolver(
        &format!("multi.test:{port}"),
        false,
        &tls,
        &policy,
        &denied_counter,
        move |_| async move { Ok(vec![fake_blocked, allowed_addr]) },
    )
    .await
    .unwrap();
    transport.send(&[7]).await.unwrap();
    let mut buf = [0u8; 4];
    let mut read_buf = tokio::io::ReadBuf::new(&mut buf);
    let n = transport.read_buf(&mut read_buf).await.unwrap();
    assert_eq!(&buf[..n], &[8]);
    drop(transport);
    accept_task.await.unwrap();
    assert_eq!(denied_counter.load(Ordering::Relaxed), 0);

    // When ALL resolved addresses are blocked, Transport never dials and increments counter.
    let err = transport::Transport::open_with_resolver(
        &format!("blocked.test:{port}"),
        false,
        &tls,
        &policy,
        &denied_counter,
        move |_| async move { Ok(vec![fake_blocked, denied_addr]) },
    )
    .await;
    assert!(matches!(err, Err(HostcallError::Unauthorized(_))));
    assert_eq!(denied_counter.load(Ordering::Relaxed), 1);
    // Verify denied_v4 never received a connection.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), denied_v4.accept())
            .await
            .is_err()
    );

    // IPv6 loopback test when IPv6 loopback is available on host.
    if let Ok(listener_v6) = TcpListener::bind("[::1]:0").await {
        let v6_addr = listener_v6.local_addr().unwrap();
        let v6_port = v6_addr.port();
        let v6_policy = OutboundTcpPolicy::parse_spec(&format!("[::1/128]:{v6_port}")).unwrap();
        let v6_sessions = sessions_with_policy(v6_policy);
        let permits = Arc::new(Semaphore::new(2));
        let server_v6 = tokio::spawn(async move {
            let (mut s, _) = listener_v6.accept().await.unwrap();
            for _ in 0..2 {
                let b = s.read_u8().await.unwrap();
                s.write_u8(b ^ 0xaa).await.unwrap();
            }
        });
        // Exercise REUSE across two calls on IPv6.
        let ep_v6 = format!("[::1]:{v6_port}");
        let mut reuse_msg = vec![0, REUSE];
        reuse_msg.extend_from_slice(&(ep_v6.len() as u64).to_be_bytes());
        reuse_msg.extend_from_slice(ep_v6.as_bytes());
        reuse_msg.push(0x11);
        for _ in 0..2 {
            let req = v6_sessions.request(&actor, &reuse_msg).unwrap();
            let mut ex = job(req, &actor, &reuse_msg, &permits).unwrap();
            assert_eq!(ex.run().await.unwrap().as_slice(), &[0x11 ^ 0xaa]);
        }
        server_v6.await.unwrap();
        assert_eq!(v6_sessions.network.policy_denied.load(Ordering::Relaxed), 0);
        drop(v6_sessions);
        assert_eq!(permits.available_permits(), 2);
    }
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn read_buffer_charge_tracks_limit_across_wait_and_refunds_on_success_and_cancel() {
    for limit in [64usize, 65536] {
        let (runtime, actor) = accounts();
        let baseline = runtime.used().bytes;
        let sessions = sessions();
        let permits = Arc::new(Semaphore::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let message = packet(&listener, 4);
        let release = Arc::new(Notify::new());
        let release_server = release.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 4);
            stream.write_all(&[42]).await.unwrap();
            release_server.notified().await;
            stream.write_all(&[7]).await.unwrap();
            std::future::pending::<()>().await;
        });

        let request = sessions.request(&actor, &message).unwrap();
        let mut exchange = request
            .clone()
            .start(
                &actor,
                &message,
                Instant::now() + Duration::from_secs(3),
                limit,
                permits.clone(),
            )
            .unwrap();
        let response = exchange.run().await.unwrap();
        assert_eq!(response.as_slice(), &[42]);
        assert_eq!(response.charged_bytes(), limit.min(READ_CHUNK) as u64);
        drop(response);
        drop(exchange);
        drop(request);
        let steady = runtime.used().bytes;
        assert_eq!(steady, baseline + 4096);

        let read = [4u8, READ];
        let read_request = sessions.request(&actor, &read).unwrap();
        let mut read_exchange = read_request
            .clone()
            .start(
                &actor,
                &read,
                Instant::now() + Duration::from_secs(3),
                limit,
                permits.clone(),
            )
            .unwrap();
        let before_wait = runtime.used().bytes;
        let expected = before_wait + limit.min(READ_CHUNK) as u64;
        let task = tokio::spawn(async move { read_exchange.run().await });
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while runtime.used().bytes < expected {
            assert!(tokio::time::Instant::now() < wait_deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(runtime.used().bytes, expected);

        release.notify_one();
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.as_slice(), &[7]);
        assert_eq!(response.charged_bytes(), limit.min(READ_CHUNK) as u64);
        assert_eq!(
            runtime.used().bytes,
            steady + 256 + limit.min(READ_CHUNK) as u64
        );
        drop(response);
        drop(read_request);
        assert_eq!(runtime.used().bytes, steady);

        let cancel_request = sessions.request(&actor, &read).unwrap();
        let mut cancel_exchange = cancel_request
            .clone()
            .start(
                &actor,
                &read,
                Instant::now() + Duration::from_secs(3),
                limit,
                permits.clone(),
            )
            .unwrap();
        let before_cancel = runtime.used().bytes;
        let cancel_task = tokio::spawn(async move { cancel_exchange.run().await });
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while runtime.used().bytes < before_cancel + limit.min(READ_CHUNK) as u64 {
            assert!(tokio::time::Instant::now() < cancel_deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        cancel_request.cancel();
        assert!(matches!(
            cancel_task.await.unwrap(),
            Err(HostcallError::Cancelled)
        ));
        assert_eq!(runtime.used().bytes, baseline + 256);
        drop(cancel_request);
        assert_eq!(runtime.used().bytes, baseline);

        drop(sessions);
        server.abort();
        assert_eq!(permits.available_permits(), 1);
    }
}

#[test]
fn slow_dns_blocking_tasks_do_not_stall_outbound_ip_tcp() {
    let (runtime, actor) = accounts();
    let baseline = runtime.used();
    let driver = AsyncDriver::configured(
        crate::AsyncDriverConfig {
            io_workers: 1,
            ..crate::AsyncDriverConfig::default()
        },
        Some(network),
        None,
    );
    let net = Arc::new(Network {
        tls: OnceLock::new(),
        closed: AtomicBool::new(false),
        sockets: Arc::new(Semaphore::new(16)),
        inflight_writes: InflightWriteLimiter::new(DEFAULT_MAX_INFLIGHT_WRITE_BYTES),
        policy: OnceLock::new(),
        policy_denied: AtomicU64::new(0),
    });
    net.set_outbound_policy(OutboundTcpPolicy::allow_all())
        .unwrap();
    let rt = SharedNetRuntime::handle_for(&driver).unwrap();
    let release = Arc::new(std::sync::Barrier::new(5));

    // Saturate all 4 blocking threads (`max_blocking_threads(4)`) on `wings-net`,
    // matching 4 stuck OS `getaddrinfo` DNS lookups.
    let mut blocking_handles = Vec::new();
    for _ in 0..4 {
        let barrier = release.clone();
        blocking_handles.push(rt.spawn_blocking(move || {
            barrier.wait();
        }));
    }

    // While all 4 blocking threads are occupied, IP-literal outbound TCP on
    // `wings-net` must still connect and complete promptly on the async I/O worker.
    let sessions = Arc::new(Sessions {
        slots: Mutex::default(),
        network: net.clone(),
        policy: OutboundTcpPolicy::allow_all(),
        sweeper: Mutex::default(),
    });
    let elapsed = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let message = packet(&listener, 9);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 9);
            stream.write_all(&[0x5A]).await.unwrap();
        });
        let started = Instant::now();
        let request = sessions.request(&actor, &message).unwrap();
        let mut ex = job(request, &actor, &message, &net.sockets).unwrap();
        let resp = tokio::time::timeout(Duration::from_millis(200), ex.run())
            .await
            .expect("IP-literal outbound TCP stalled behind blocking DNS pool")
            .unwrap();
        assert_eq!(resp.as_slice(), &[0x5A]);
        let elapsed = started.elapsed();
        drop((resp, ex));
        server.await.unwrap();
        elapsed
    });
    assert!(
        elapsed < Duration::from_millis(150),
        "IP-literal TCP took too long under blocking pool saturation: {elapsed:?}"
    );

    release.wait();
    for handle in blocking_handles {
        rt.block_on(handle).unwrap();
    }
    drop(sessions);
    net.shutdown();
    driver.shutdown();
    assert_eq!(runtime.used(), baseline);
}

impl Sessions {
    pub(crate) fn test_with_inflight_limit(
        policy: OutboundTcpPolicy,
        socket_limit: usize,
        inflight_write_limit: usize,
    ) -> Arc<Self> {
        let net = Arc::new(Network {
            tls: OnceLock::new(),
            closed: AtomicBool::new(false),
            sockets: Arc::new(Semaphore::new(socket_limit)),
            inflight_writes: InflightWriteLimiter::new(inflight_write_limit),
            policy: OnceLock::new(),
            policy_denied: AtomicU64::new(0),
        });
        let _ = net.policy.set(policy.clone());
        Arc::new(Self {
            slots: Mutex::default(),
            network: net,
            policy,
            sweeper: Mutex::default(),
        })
    }

    pub(crate) fn test_inflight_write_bytes(&self) -> usize {
        self.network.inflight_writes.current_bytes()
    }

    pub(crate) fn test_sockets(&self) -> Arc<Semaphore> {
        self.network.sockets.clone()
    }

    pub(crate) fn test_set_tls_roots(
        &self,
        roots: tokio_rustls::rustls::RootCertStore,
    ) -> Result<(), String> {
        self.network
            .tls
            .get_or_init(|| transport::connector(roots))
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    pub(crate) fn test_request_lane(
        self: &Arc<Self>,
        account: &ResourceAccount,
        lane: u8,
    ) -> Result<Arc<Request>, HostcallError> {
        if usize::from(lane) >= MAX_LANES {
            return Err(failed("invalid TCP lane"));
        }
        let charge = reserve(account, 256)?;
        Ok(Arc::new(Request {
            sessions: self.clone(),
            lane,
            signal: Arc::new(Notify::new()),
            _charge: charge,
        }))
    }
}
