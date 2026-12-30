use super::*;

#[tokio::test]
async fn outbound_tcp_first_send_vs_repeated_fanout_zero_copy_peak_memory_and_p99() {
    // Part A: Multi-segment IoBuf (header + 32 KiB SharedBytes body + trailer)
    // first construction vs 16-lane concurrent fanout over real loopback TCP.
    let (runtime, _tenant, actor) = tcp_accounts(32 << 20);
    let baseline = runtime.used();
    let sessions = Sessions::test_with_inflight_limit(OutboundTcpPolicy::allow_all(), 16, 16 << 20);
    let permits = sessions.test_sockets();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();

    let body_raw = patterned_bytes(32 * 1024, 42);
    let shared_body = SharedBytes::try_from_slice(&body_raw).unwrap();
    let trailer = b"\r\nEND-FRAME\r\n";

    let fanout_lanes = 16usize;
    let body_for_server = body_raw.clone();
    let server = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..fanout_lanes {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected_body = body_for_server.clone();
            tasks.spawn(async move {
                let mut head = [0u8; 16];
                stream.read_exact(&mut head).await.unwrap();
                assert_eq!(&head[..14], b"HDR-LANE-0000:");
                let lane = head[14];
                assert_eq!(head[15], b'\n');
                let mut body = vec![0u8; expected_body.len()];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(body, expected_body);
                let mut tail = [0u8; 13];
                stream.read_exact(&mut tail).await.unwrap();
                assert_eq!(&tail, b"\r\nEND-FRAME\r\n");
                stream.write_all(&[lane]).await.unwrap();
            });
        }
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }
    });

    // Build all 16 segmented IoBufs upfront sharing the single 32 KiB body.
    let mut fanout_latencies = Vec::with_capacity(fanout_lanes);
    let mut fanout_jobs = tokio::task::JoinSet::new();
    let mut total_body_owned_bytes = 0usize;
    let mut peak_inflight = 0usize;
    for lane in 0..fanout_lanes {
        let header = [
            b'H', b'D', b'R', b'-', b'L', b'A', b'N', b'E', b'-', b'0', b'0', b'0', b'0', b':',
            lane as u8, b'\n',
        ];
        let mut builder = IoBufBuilder::new(IoBufLimits::for_hostcall());
        builder.push_bytes(&header).unwrap();
        builder
            .push_shared_slice(shared_body.clone(), 0, shared_body.len())
            .unwrap();
        builder.push_bytes(trailer).unwrap();
        let buf = builder.build(&actor).unwrap();
        assert_eq!(buf.segment_count(), 3);
        // Only the 16 B header + 13 B trailer are inline/owned; 0 bytes of the
        // 32 KiB body are copied across all 16 fanout lanes!
        assert_eq!(buf.owned_bytes(), header.len() + trailer.len());
        assert_eq!(buf.retained_backing_bytes(), shared_body.len());
        total_body_owned_bytes += buf.owned_bytes() - (header.len() + trailer.len());

        let req = sessions.test_request_lane(&actor, lane as u8).unwrap();
        let mut job = req
            .start_segmented(
                &actor,
                endpoint.clone(),
                false,
                false,
                buf,
                Instant::now() + Duration::from_secs(5),
                16,
                permits.clone(),
            )
            .unwrap();
        peak_inflight = peak_inflight.max(sessions.test_inflight_write_bytes());
        fanout_jobs.spawn(async move {
            let started = Instant::now();
            let resp = job.run().await.unwrap();
            assert_eq!(resp.as_slice(), &[lane as u8]);
            started.elapsed().as_micros() as u64
        });
    }
    assert_eq!(total_body_owned_bytes, 0);
    assert!(peak_inflight >= fanout_lanes * shared_body.len());

    while let Some(res) = fanout_jobs.join_next().await {
        fanout_latencies.push(res.unwrap());
    }
    server.await.unwrap();
    assert_eq!(shared_body.strong_count(), 1);
    assert_eq!(sessions.test_inflight_write_bytes(), 0);
    let fanout_p99 = p99_micros(&mut fanout_latencies);
    drop(sessions);
    assert_eq!(permits.available_permits(), 16);
    assert_eq!(runtime.used(), baseline);

    // Part B: End-to-end actor `async_hostcall("io.tcp", frame)` comparing first
    // send vs 16 repeated sends of the same 48 KiB frame (reused `SharedBytes`).
    let body_len = 48 * 1024usize;
    let total_sends = 17usize; // 1 first send + 16 repeated fanout sends
    let actor_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let actor_addr = actor_listener.local_addr().unwrap().to_string();
    let actor_server = tokio::spawn(async move {
        let (mut stream, _) = actor_listener.accept().await.unwrap();
        let expected_body = vec![0x5Au8; body_len];
        let mut received = vec![0u8; body_len];
        for _ in 0..total_sends {
            stream.read_exact(&mut received).await.unwrap();
            assert_eq!(received, expected_body);
            stream.write_all(&[0xAC]).await.unwrap();
        }
    });

    let quota = Resources {
        bytes: 64 << 20,
        processes: 8,
        messages: 64,
        requests: 32,
    };
    let (first_us, repeated_p99, peak_after_first, peak_repeated) =
        tokio::task::spawn_blocking(move || {
            let rt_acc = ResourceAccount::runtime(quota);
            let tenant = rt_acc.tenant_accounted(quota).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers: 1,
                    capacity: 8,
                    requests: 16,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            handle
                .set_outbound_tcp_policy(OutboundTcpPolicy::allow_all())
                .unwrap();
            handle.grant_default_capability(crate::TCP_IO_CAPABILITY);

            let sender_mod = tcp_sender_module();
            let build_h = sender_mod.handler("BuildFrame").unwrap();
            let send_h = sender_mod.handler("SendFrame").unwrap();
            let pid = handle.spawn_with_heap(&sender_mod, quota, 64).unwrap();

            // Wire header: [lane=0, op=REUSE(2), addr_len(8 BE), addr_bytes]
            let mut header = vec![0u8, 2u8];
            header.extend_from_slice(&(actor_addr.len() as u64).to_be_bytes());
            header.extend_from_slice(actor_addr.as_bytes());
            let mut req = handle
                .request_values(
                    pid,
                    &build_h,
                    &[
                        MessageValue::Bytes(&header),
                        MessageValue::Int(body_len as i64),
                    ],
                    2_000_000,
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(
                req.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(body_len as i64))
            );
            drop(req);

            ACTOR_IO_DONE.store(0, Ordering::Release);
            let do_send = |expected_done: usize| -> u64 {
                let started = Instant::now();
                let mut r = handle
                    .request(pid, &send_h, &[5_000], 2_000_000, Duration::from_secs(5))
                    .unwrap();
                assert!(matches!(
                    r.wait(Duration::from_secs(5)).unwrap(),
                    Some(RequestOutcome::Reply(id)) if id > 0
                ));
                drop(r);
                let deadline = Instant::now() + Duration::from_secs(5);
                while ACTOR_IO_DONE.load(Ordering::Acquire) < expected_done {
                    assert!(Instant::now() < deadline, "timed out waiting for IoDone");
                    std::thread::sleep(Duration::from_micros(200));
                }
                assert_eq!(ACTOR_IO_LAST_STATUS.load(Ordering::Acquire), 0);
                started.elapsed().as_micros() as u64
            };

            let first_us = do_send(1);
            let peak_after_first = tenant.used().bytes;
            let mut repeated_us = Vec::with_capacity(16);
            let mut peak_repeated = 0u64;
            for i in 2..=total_sends {
                repeated_us.push(do_send(i));
                peak_repeated = peak_repeated.max(tenant.used().bytes);
            }
            let repeated_p99 = p99_micros(&mut repeated_us);
            assert!(
                peak_repeated <= peak_after_first + 4096,
                "repeated fanout grew tenant memory: first={peak_after_first} B vs repeated={peak_repeated} B"
            );

            drop((handle, scheduler, sender_mod, tenant));
            assert_eq!(rt_acc.used(), Resources::default());
            (first_us, repeated_p99, peak_after_first, peak_repeated)
        })
        .await
        .unwrap();

    eprintln!(
        "P1-2 outbound TCP: 16-lane segmented fanout body_copied=0 B p99={fanout_p99} us; actor 48 KiB first={first_us} us vs 16x repeated p99={repeated_p99} us (peak first={peak_after_first} B, repeated={peak_repeated} B)"
    );

    actor_server.await.unwrap();
}

#[tokio::test]
async fn outbound_tcp_slow_client_backpressure_and_inflight_write_queue_bound() {
    let (runtime, _tenant, actor) = tcp_accounts(32 << 20);
    let baseline = runtime.used();

    // Tight inflight write ceiling: 96 KiB -> admits two 48 KiB writes, rejects the 3rd.
    let chunk_size = 48 * 1024usize;
    let inflight_ceiling = chunk_size * 2;
    let sessions =
        Sessions::test_with_inflight_limit(OutboundTcpPolicy::allow_all(), 8, inflight_ceiling);
    let permits = sessions.test_sockets();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();

    let payload_a = SharedBytes::try_from_slice(&patterned_bytes(chunk_size, 71)).unwrap();
    let payload_b = SharedBytes::try_from_slice(&patterned_bytes(chunk_size, 73)).unwrap();
    let release_slow = Arc::new(Notify::new());
    let release_server = release_slow.clone();

    let exp_a = payload_a.as_slice().to_vec();
    let exp_b = payload_b.as_slice().to_vec();
    let server = tokio::spawn(async move {
        let (s1, _) = listener.accept().await.unwrap();
        let (s2, _) = listener.accept().await.unwrap();
        // Hold reads until the test verifies the 3rd write was rejected by the
        // inflight write ceiling, then drain slowly in 2 KiB pieces.
        release_server.notified().await;
        let drain = |mut stream: tokio::net::TcpStream, expected: Vec<u8>| async move {
            let mut got = Vec::with_capacity(expected.len());
            let mut piece = [0u8; 2048];
            while got.len() < expected.len() {
                let n = stream.read(&mut piece).await.unwrap();
                assert!(n > 0);
                got.extend_from_slice(&piece[..n]);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(got, expected);
            stream.write_all(&[0x77]).await.unwrap();
        };
        tokio::join!(drain(s1, exp_a), drain(s2, exp_b));
    });

    let build_buf = |shared: &SharedBytes| {
        let mut b = IoBufBuilder::new(IoBufLimits::for_hostcall());
        b.push_shared_slice(shared.clone(), 0, shared.len())
            .unwrap();
        b.build(&actor).unwrap()
    };

    let req1 = sessions.test_request_lane(&actor, 0).unwrap();
    let mut job1 = req1
        .start_segmented(
            &actor,
            endpoint.clone(),
            false,
            false,
            build_buf(&payload_a),
            Instant::now() + Duration::from_secs(5),
            16,
            permits.clone(),
        )
        .unwrap();
    let req2 = sessions.test_request_lane(&actor, 1).unwrap();
    let mut job2 = req2
        .start_segmented(
            &actor,
            endpoint.clone(),
            false,
            false,
            build_buf(&payload_b),
            Instant::now() + Duration::from_secs(5),
            16,
            permits.clone(),
        )
        .unwrap();
    assert_eq!(sessions.test_inflight_write_bytes(), inflight_ceiling);

    // 3rd concurrent write MUST fail immediately because inflight bytes are at ceiling.
    let req3 = sessions.test_request_lane(&actor, 2).unwrap();
    let err = req3
        .start_segmented(
            &actor,
            endpoint.clone(),
            false,
            false,
            build_buf(&payload_a),
            Instant::now() + Duration::from_secs(5),
            16,
            permits.clone(),
        )
        .err()
        .expect("3rd write must be rejected when inflight write ceiling is full");
    assert!(
        matches!(err, HostcallError::ResourceExhausted(ref msg) if msg.contains("inflight write bytes")),
        "unexpected error: {err:?}"
    );
    assert_eq!(sessions.test_inflight_write_bytes(), inflight_ceiling);

    let t1 = tokio::spawn(async move { job1.run().await });
    let t2 = tokio::spawn(async move { job2.run().await });
    release_slow.notify_one();
    assert_eq!(t1.await.unwrap().unwrap().as_slice(), &[0x77]);
    assert_eq!(t2.await.unwrap().unwrap().as_slice(), &[0x77]);
    server.await.unwrap();

    assert_eq!(sessions.test_inflight_write_bytes(), 0);
    assert_eq!(payload_a.strong_count(), 1);
    assert_eq!(payload_b.strong_count(), 1);

    drop(sessions);
    assert_eq!(permits.available_permits(), 8);
    assert_eq!(runtime.used(), baseline);
}

#[tokio::test]
async fn outbound_tcp_iobuf_releases_buffers_and_quotas_on_complete_tls_timeout_cancel_disconnect_and_exit()
 {
    use tokio_rustls::rustls::{
        RootCertStore, ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer,
    };

    let (runtime, _tenant, actor) = tcp_accounts(32 << 20);
    let baseline = runtime.used();
    let sessions = Sessions::test_with_inflight_limit(OutboundTcpPolicy::allow_all(), 4, 4 << 20);
    let permits = sessions.test_sockets();

    let body = SharedBytes::try_from_slice(&patterned_bytes(32 * 1024, 99)).unwrap();
    let header = b"HDR:";
    let trailer = b":END";
    let mut expected_wire = Vec::new();
    expected_wire.extend_from_slice(header);
    expected_wire.extend_from_slice(body.as_slice());
    expected_wire.extend_from_slice(trailer);

    let make_buf = || {
        let mut b = IoBufBuilder::new(IoBufLimits::for_hostcall());
        b.push_bytes(header).unwrap();
        b.push_shared_slice(body.clone(), 0, body.len()).unwrap();
        b.push_bytes(trailer).unwrap();
        b.build(&actor).unwrap()
    };

    // 1. Plain TCP completion: write buffer + inflight guard release BEFORE the
    //    server even sends back its response!
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = listener.local_addr().unwrap().to_string();
        let allow_reply = Arc::new(Notify::new());
        let allow_reply_srv = allow_reply.clone();
        let write_received = Arc::new(AtomicBool::new(false));
        let write_received_srv = write_received.clone();
        let exp = expected_wire.clone();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut got = vec![0u8; exp.len()];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(got, exp);
            write_received_srv.store(true, Ordering::Release);
            allow_reply_srv.notified().await;
            s.write_all(&[0x11]).await.unwrap();
        });
        let req = sessions.test_request_lane(&actor, 0).unwrap();
        let mut job = req
            .start_segmented(
                &actor,
                ep,
                false,
                false,
                make_buf(),
                Instant::now() + Duration::from_secs(5),
                16,
                permits.clone(),
            )
            .unwrap();
        assert_eq!(body.strong_count(), 2);
        assert!(sessions.test_inflight_write_bytes() >= body.len());
        let task = tokio::spawn(async move { job.run().await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !write_received.load(Ordering::Acquire) || body.strong_count() > 1 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Released BEFORE response arrives!
        assert_eq!(body.strong_count(), 1);
        assert_eq!(sessions.test_inflight_write_bytes(), 0);
        allow_reply.notify_one();
        assert_eq!(task.await.unwrap().unwrap().as_slice(), &[0x11]);
        srv.await.unwrap();
    }

    // 2. Real TLS (`write_iobuf_chunked`) over 3-segment IoBuf.
    {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let der = cert.cert.der().clone();
        let mut roots = RootCertStore::empty();
        roots.add(der.clone()).unwrap();
        sessions.test_set_tls_roots(roots).unwrap();
        let tls_cfg = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key.into())
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = listener.local_addr().unwrap().to_string();
        let exp = expected_wire.clone();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg))
                .accept(s)
                .await
                .unwrap();
            let mut got = vec![0u8; exp.len()];
            tls.read_exact(&mut got).await.unwrap();
            assert_eq!(got, exp);
            tls.write_all(&[0x22]).await.unwrap();
            tls.flush().await.unwrap();
            tls.shutdown().await.unwrap();
        });
        let req = sessions.test_request_lane(&actor, 1).unwrap();
        let mut job = req
            .start_segmented(
                &actor,
                ep,
                true,
                false,
                make_buf(),
                Instant::now() + Duration::from_secs(5),
                16,
                permits.clone(),
            )
            .unwrap();
        assert_eq!(job.run().await.unwrap().as_slice(), &[0x22]);
        drop(job);
        srv.await.unwrap();
        assert_eq!(body.strong_count(), 1);
        assert_eq!(sessions.test_inflight_write_bytes(), 0);
    }

    // 3. Timeout & 4. Cancellation while server stalls before reading/replying.
    for is_cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(Notify::new());
        let accepted_srv = accepted.clone();
        let srv = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            accepted_srv.notify_one();
            std::future::pending::<()>().await;
        });
        let req = sessions.test_request_lane(&actor, 2).unwrap();
        let deadline = if is_cancel {
            Instant::now() + Duration::from_secs(5)
        } else {
            Instant::now() + Duration::from_millis(80)
        };
        let mut job = req
            .clone()
            .start_segmented(
                &actor,
                ep,
                false,
                false,
                make_buf(),
                deadline,
                16,
                permits.clone(),
            )
            .unwrap();
        let task = tokio::spawn(async move { job.run().await });
        accepted.notified().await;
        if is_cancel {
            req.cancel();
        }
        let outcome = task.await.unwrap();
        if is_cancel {
            assert!(matches!(outcome, Err(HostcallError::Cancelled)));
        } else {
            assert!(matches!(outcome, Err(HostcallError::Timeout)));
        }
        srv.abort();
        drop(req);
        assert_eq!(body.strong_count(), 1);
        assert_eq!(sessions.test_inflight_write_bytes(), 0);
    }

    // 5. Peer disconnect immediately after accept.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = listener.local_addr().unwrap().to_string();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            drop(s);
        });
        let req = sessions.test_request_lane(&actor, 3).unwrap();
        let mut job = req
            .start_segmented(
                &actor,
                ep,
                false,
                false,
                make_buf(),
                Instant::now() + Duration::from_secs(5),
                16,
                permits.clone(),
            )
            .unwrap();
        // Either write fails on reset or read returns empty EOF; in both cases
        // buffers, inflight guard, and quotas must fully release.
        let _ = job.run().await;
        drop(job);
        srv.await.unwrap();
        assert_eq!(body.strong_count(), 1);
        assert_eq!(sessions.test_inflight_write_bytes(), 0);
    }

    drop(sessions);
    assert_eq!(permits.available_permits(), 4);
    assert_eq!(runtime.used(), baseline);

    // 6. Actor exit while a 32 KiB shared TCP request is in flight: actor stops
    //    cleanly and all three account levels return to zero.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(AtomicBool::new(false));
        let accepted_srv = accepted.clone();
        let srv = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            accepted_srv.store(true, Ordering::Release);
            std::future::pending::<()>().await;
        });

        let accepted_wait = accepted.clone();
        tokio::task::spawn_blocking(move || {
            let quota = Resources {
                bytes: 32 << 20,
                processes: 8,
                messages: 32,
                requests: 16,
            };
            let rt_acc = ResourceAccount::runtime(quota);
            let tenant = rt_acc.tenant_accounted(quota).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers: 1,
                    capacity: 8,
                    requests: 16,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            handle
                .set_outbound_tcp_policy(OutboundTcpPolicy::allow_all())
                .unwrap();
            handle.grant_default_capability(crate::TCP_IO_CAPABILITY);

            let sender_mod = tcp_sender_module();
            let build_h = sender_mod.handler("BuildFrame").unwrap();
            let send_h = sender_mod.handler("SendFrame").unwrap();
            let pid = handle.spawn_with_heap(&sender_mod, quota, 64).unwrap();

            let mut hdr = vec![0u8, 1u8]; // lane=0, CONNECT(1)
            hdr.extend_from_slice(&(ep.len() as u64).to_be_bytes());
            hdr.extend_from_slice(ep.as_bytes());
            let mut r = handle
                .request_values(
                    pid,
                    &build_h,
                    &[MessageValue::Bytes(&hdr), MessageValue::Int(32 * 1024)],
                    2_000_000,
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(
                r.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(32 * 1024))
            );
            drop(r);

            let mut send_req = handle
                .request(pid, &send_h, &[10_000], 2_000_000, Duration::from_secs(5))
                .unwrap();
            assert!(matches!(
                send_req.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(id)) if id > 0
            ));
            drop(send_req);

            // Wait until the outbound socket connected to the stalled server, then stop actor.
            let conn_deadline = Instant::now() + Duration::from_secs(3);
            while !accepted_wait.load(Ordering::Acquire) {
                assert!(Instant::now() < conn_deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            handle.stop(pid).unwrap();
            let stop_deadline = Instant::now() + Duration::from_secs(3);
            while handle.snapshot(pid).is_ok() {
                assert!(Instant::now() < stop_deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            drop((handle, scheduler, sender_mod, tenant));
            assert_eq!(rt_acc.used(), Resources::default());
        })
        .await
        .unwrap();
        srv.abort();
    }
}
