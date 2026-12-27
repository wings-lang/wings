use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn sessions() -> Arc<Sessions> {
    sessions_with_policy(None)
}

fn sessions_with_policy(policy: Option<OutboundTcpPolicy>) -> Arc<Sessions> {
    Arc::new(Sessions(
        Mutex::default(),
        Arc::new(Network {
            tls: OnceLock::new(),
            runtime: Mutex::new(None),
            sockets: Arc::new(Semaphore::new(16)),
            policy: RwLock::new(policy),
            policy_denied: AtomicU64::new(0),
        }),
    ))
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
                .1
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
    let permits = Arc::new(Semaphore::new(LANES as usize));
    let mut jobs = tokio::task::JoinSet::new();
    for lane in 0..LANES {
        let message = packet(&listener, lane);
        let request = sessions.request(&actor, &message).unwrap();
        let mut exchange = job(request, &actor, &message, &permits).unwrap();
        jobs.spawn(async move {
            assert_eq!(exchange.run().await.unwrap().as_slice(), &[lane]);
        });
    }
    let mut streams = Vec::new();
    for _ in 0..LANES {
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
    assert_eq!(permits.available_permits(), LANES as usize);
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
    let deny_sessions = sessions_with_policy(Some(
        OutboundTcpPolicy::parse_spec("public-only,localhost").unwrap(),
    ));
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
    assert_eq!(deny_sessions.1.policy_denied.load(Ordering::Relaxed), 1);
    assert_eq!(permits.available_permits(), 2);

    // 2. CIDR + port allowlist permits matching IPv4 loopback and blocks other ports.
    let allow_spec = format!("127.0.0.0/8:{port}");
    let allow_sessions =
        sessions_with_policy(Some(OutboundTcpPolicy::parse_spec(&allow_spec).unwrap()));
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
    assert_eq!(allow_sessions.1.policy_denied.load(Ordering::Relaxed), 0);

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
    assert_eq!(allow_sessions.1.policy_denied.load(Ordering::Relaxed), 1);

    drop((deny_sessions, allow_sessions));
    assert_eq!(permits.available_permits(), 2);
    assert_eq!(runtime.used(), baseline);
}
