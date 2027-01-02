use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_sessions() -> Arc<Sessions> {
    let policy = OutboundTcpPolicy::allow_all();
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

fn accounts(bytes: u64) -> (ResourceAccount, ResourceAccount) {
    let limits = Resources {
        bytes,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let actor = runtime.tenant(limits).unwrap().process(limits).unwrap();
    (runtime, actor)
}

fn open_write_packet(lane: u8, flags: u8, addr: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(11 + addr.len() + body.len());
    out.push(lane);
    out.push(OPEN_WRITE);
    out.push(flags);
    out.extend_from_slice(&(addr.len() as u64).to_be_bytes());
    out.extend_from_slice(addr.as_bytes());
    out.extend_from_slice(body);
    out
}

fn write_only_packet(lane: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + body.len());
    out.push(lane);
    out.push(WRITE_ONLY);
    out.extend_from_slice(body);
    out
}

fn read_cap_packet(lane: u8, cap: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    out.push(lane);
    out.push(READ);
    out.extend_from_slice(&cap.to_be_bytes());
    out
}

async fn run_op(
    sessions: &Arc<Sessions>,
    actor: &ResourceAccount,
    permits: &Arc<Semaphore>,
    payload: &[u8],
    limit: usize,
) -> Result<HostcallResponse, HostcallError> {
    let req = sessions.request(actor, payload)?;
    let mut job = req.start(
        actor,
        payload,
        Instant::now() + Duration::from_secs(5),
        limit,
        permits.clone(),
    )?;
    job.run().await
}

#[tokio::test]
async fn streaming_open_write_write_only_and_sized_read_exceed_64kib() {
    let (runtime, actor) = accounts(4 << 20);
    let baseline = runtime.used();
    let sessions = make_sessions();
    let permits = Arc::new(Semaphore::new(2));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    // Stream 220 KiB in 5 chunks (OPEN_WRITE + 4x WRITE_ONLY), echo it back,
    // and read with cap=65536 to confirm larger chunks work end-to-end.
    const TOTAL: usize = 220 * 1024;
    let payload_all: Vec<u8> = (0..TOTAL).map(|i| ((i * 31) & 0xff) as u8).collect();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut received = vec![0u8; TOTAL];
        stream.read_exact(&mut received).await.unwrap();
        stream.write_all(&received).await.unwrap();
        stream.shutdown().await.unwrap();
    });

    let first = open_write_packet(7, 0, &addr, &payload_all[..40 * 1024]);
    let resp = run_op(&sessions, &actor, &permits, &first, 65_536)
        .await
        .unwrap();
    assert!(resp.as_slice().is_empty());
    drop(resp);

    for chunk in payload_all[40 * 1024..].chunks(45 * 1024) {
        let pkt = write_only_packet(7, chunk);
        let resp = run_op(&sessions, &actor, &permits, &pkt, 65_536)
            .await
            .unwrap();
        assert!(resp.as_slice().is_empty());
        drop(resp);
    }

    let mut echoed = Vec::with_capacity(TOTAL);
    let mut max_chunk_seen = 0usize;
    let read_pkt = read_cap_packet(7, 65_536);
    loop {
        let resp = run_op(&sessions, &actor, &permits, &read_pkt, 65_536)
            .await
            .unwrap();
        if resp.as_slice().is_empty() {
            break;
        }
        max_chunk_seen = max_chunk_seen.max(resp.as_slice().len());
        echoed.extend_from_slice(resp.as_slice());
    }
    assert_eq!(echoed, payload_all);
    assert!(
        max_chunk_seen > READ_CHUNK,
        "expected READ cap=65536 to read more than default 16 KiB chunk, got {max_chunk_seen}"
    );

    // Invalid flags / READ caps / closed lane WRITE_ONLY are rejected cleanly.
    assert!(sessions.request(&actor, &read_cap_packet(7, 0)).is_err());
    assert!(
        sessions
            .request(&actor, &read_cap_packet(7, (MAX_READ_CHUNK + 1) as u32))
            .is_err()
    );
    assert!(sessions.request(&actor, &[7, READ, 0, 1]).is_err());
    assert!(
        run_op(
            &sessions,
            &actor,
            &permits,
            &open_write_packet(7, 0x04, &addr, b""),
            65_536,
        )
        .await
        .is_err()
    );
    assert!(
        run_op(
            &sessions,
            &actor,
            &permits,
            &write_only_packet(7, b"x"),
            65_536
        )
        .await
        .is_err()
    );

    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(permits.available_permits(), 2);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn starttls_upgrade_verifies_peer_and_refunds_on_quota_exhaustion() {
    use tokio_rustls::rustls::{
        RootCertStore, ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer,
    };

    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let der = cert.cert.der().clone();

    let server_config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key.into())
            .unwrap(),
    );

    // 1. Happy path: plain OPEN_WRITE ("SSLREQ") -> READ ('S') -> TLS_UPGRADE -> encrypted exchange.
    {
        let (runtime, actor) = accounts(4 << 20);
        let baseline = runtime.used();
        let sessions = make_sessions();
        let mut roots = RootCertStore::empty();
        roots.add(der.clone()).unwrap();
        sessions
            .network
            .tls
            .get_or_init(|| transport::connector(roots))
            .as_ref()
            .unwrap();
        let permits = Arc::new(Semaphore::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let cfg = server_config.clone();

        let server = tokio::spawn(async move {
            let (mut plain, _) = listener.accept().await.unwrap();
            let mut hello = [0u8; 8];
            plain.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello, b"SSLREQ01");
            plain.write_all(b"S").await.unwrap();
            let mut tls = tokio_rustls::TlsAcceptor::from(cfg)
                .accept(plain)
                .await
                .unwrap();
            let mut secret = [0u8; 5];
            tls.read_exact(&mut secret).await.unwrap();
            assert_eq!(&secret, b"hello");
            tls.write_all(b"world").await.unwrap();
            tls.flush().await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let open = open_write_packet(3, 0, &addr, b"SSLREQ01");
        assert!(
            run_op(&sessions, &actor, &permits, &open, 65_536)
                .await
                .unwrap()
                .as_slice()
                .is_empty()
        );
        let ack = run_op(&sessions, &actor, &permits, &[3, READ], 65_536)
            .await
            .unwrap();
        assert_eq!(ack.as_slice(), b"S");
        drop(ack);

        // Upgrade to TLS.
        assert!(
            run_op(&sessions, &actor, &permits, &[3, TLS_UPGRADE], 65_536)
                .await
                .unwrap()
                .as_slice()
                .is_empty()
        );
        // Double TLS_UPGRADE on an already-secure lane must fail and close cleanly (tested below separately).
        let enc_write = write_only_packet(3, b"hello");
        assert!(
            run_op(&sessions, &actor, &permits, &enc_write, 65_536)
                .await
                .unwrap()
                .as_slice()
                .is_empty()
        );
        let enc_reply = run_op(&sessions, &actor, &permits, &[3, READ], 65_536)
            .await
            .unwrap();
        assert_eq!(enc_reply.as_slice(), b"world");
        drop(enc_reply);
        // EOF closes lane.
        assert!(
            run_op(&sessions, &actor, &permits, &[3, READ], 65_536)
                .await
                .unwrap()
                .as_slice()
                .is_empty()
        );

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(runtime.used(), baseline);
    }

    // 2. Quota exhaustion during TLS_UPGRADE closes lane and refunds every byte & permit.
    {
        // Enough for plain connect (4 KiB + request/job overhead), too small for +252 KiB TLS delta.
        let (runtime, actor) = accounts(32 << 10);
        let baseline = runtime.used();
        let sessions = make_sessions();
        let permits = Arc::new(Semaphore::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let open = open_write_packet(5, 0, &addr, b"");
        run_op(&sessions, &actor, &permits, &open, 4096)
            .await
            .unwrap();
        let err = run_op(&sessions, &actor, &permits, &[5, TLS_UPGRADE], 4096)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, HostcallError::ResourceExhausted(_)),
            "{err:?}"
        );

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(runtime.used(), baseline);
    }
}
