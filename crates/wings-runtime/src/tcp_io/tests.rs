use super::*;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

fn sessions() -> Arc<Sessions> {
    Arc::new(Sessions(
        Mutex::default(),
        Arc::new(Network {
            runtime: Mutex::new(None),
            sockets: Arc::new(Semaphore::new(16)),
        }),
    ))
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
