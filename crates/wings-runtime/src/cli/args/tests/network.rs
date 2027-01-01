use super::*;

#[test]
fn http_route_requires_http_and_explicit_partitioning_for_multiple_entries() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[
        b"serve",
        b"--trusted",
        b"bundle",
        b"--http-route",
        b"rooms:Room:join",
    ];
    for options in [
        &[] as &[&[u8]],
        &[b"--tcp", b"127.0.0.1:0"],
        &[b"--http", b"127.0.0.1:0", b"--entry-instances", b"2"],
        &[
            b"--http",
            b"127.0.0.1:0",
            b"--http-route",
            b"other:Room:leave",
        ],
    ] {
        assert!(parse(&account, &[base, options].concat()).is_err());
    }
}

#[test]
fn serve_accepts_tcp_or_http_and_rejects_conflicts_or_run_listeners() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let tcp: &[&[u8]] = &[b"--tcp", b"127.0.0.1:9001"];
    let http: &[&[u8]] = &[b"--http", b"127.0.0.1:0"];
    let startup = parse(&account, &[base, tcp, &[b"--workers", b"4"]].concat()).unwrap();
    assert!(matches!(
        startup.command(),
        Command::Serve {
            workers: 4,
            listen: Some(Network { endpoint: ListenEndpoint::Tcp(addr), reactors: 4, local: false, keyed: false, connections }),
            ..
        } if addr.port() == 9001 && connections.max == 65536 && connections.idle_secs == 300
    ));

    let flags: &[&[u8]] = &[
        b"--reactors",
        b"1",
        b"--workers",
        b"2",
        b"--max-steps",
        b"5000",
        b"--heap-records",
        b"128",
    ];
    let startup = parse(&account, &[base, flags, http].concat()).unwrap();
    assert!(matches!(
        startup.command(),
        Command::Serve {
            workers: 2,
            max_steps: 5000,
            heap_records: Some(128),
            listen: Some(Network { endpoint: ListenEndpoint::Http(addr), reactors: 1, local: false, keyed: false, .. }),
            ..
        } if addr.port() == 0
    ));

    let run: &[&[u8]] = &[b"run", b"--trusted", b"artifact"];
    let single: &[&[u8]] = &[b"--reactors", b"1"];
    for invalid in [
        [base, tcp, http].concat(),
        [base, &[b"--http", b"not-an-addr"]].concat(),
        [run, tcp].concat(),
        [run, http].concat(),
        [run, single].concat(),
        [base, single].concat(),
        [base, tcp, single, single].concat(),
        [base, http, &[b"--reactors", b"0"]].concat(),
        [base, http, &[b"--reactors", b"3"]].concat(),
        [base, tcp, single, &[b"--entry-instances", b"2"]].concat(),
    ] {
        assert!(parse(&account, &invalid).is_err());
    }
}

#[test]
fn connection_limits_are_bounded_and_require_a_network_listener() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let run: &[&[u8]] = &[b"run", b"--trusted", b"artifact"];
    let tcp: &[&[u8]] = &[b"--tcp", b"127.0.0.1:0"];
    let http: &[&[u8]] = &[b"--http", b"127.0.0.1:0"];
    for (listener, max, idle, drain) in [(tcp, 1, 1, 1), (http, 1048576, 86400, 300)] {
        let count = max.to_string();
        let secs = idle.to_string();
        let drain_secs = drain.to_string();
        let args = [
            base,
            &[b"--max-connections", count.as_bytes()],
            listener,
            &[b"--idle-timeout-secs", secs.as_bytes()],
            &[b"--drain-timeout-secs", drain_secs.as_bytes()],
        ]
        .concat();
        let startup = parse(&account, &args).unwrap();
        assert!(
            matches!(startup.command(), Command::Serve { listen: Some(Network { connections, .. }), .. }
            if connections.max == max
                && connections.idle_secs == idle
                && connections.drain_timeout_secs == drain)
        );
    }
    let default_net = parse(&account, &[base, http].concat()).unwrap();
    assert!(matches!(
        default_net.command(),
        Command::Serve {
            listen: Some(Network { connections, .. }),
            ..
        } if connections.drain_timeout_secs == ConnectionLimits::DEFAULT_DRAIN_TIMEOUT_SECS
            && connections.http_max_body_bytes as usize == ConnectionLimits::DEFAULT_HTTP_MAX_BODY_BYTES
            && connections.http_max_response_bytes as usize == ConnectionLimits::DEFAULT_HTTP_MAX_RESPONSE_BYTES
    ));

    let large_http = parse(
        &account,
        &[
            base,
            http,
            &[b"--http-max-body-bytes", b"4194304"],
            &[b"--http-max-response-bytes", b"4194304"],
        ]
        .concat(),
    )
    .unwrap();
    assert!(matches!(
        large_http.command(),
        Command::Serve {
            listen: Some(Network { connections, .. }),
            ..
        } if connections.http_max_body_bytes == 4_194_304
            && connections.http_max_response_bytes == 4_194_304
    ));

    for bad in [
        [base, &[b"--http-max-body-bytes", b"65536"]].concat(),
        [base, tcp, &[b"--http-max-body-bytes", b"65536"]].concat(),
        [base, http, &[b"--http-max-body-bytes", b"65535"]].concat(),
        [base, http, &[b"--http-max-body-bytes", b"4194305"]].concat(),
        [base, &[b"--http-max-response-bytes", b"131072"]].concat(),
        [base, tcp, &[b"--http-max-response-bytes", b"131072"]].concat(),
        [base, http, &[b"--http-max-response-bytes", b"131071"]].concat(),
        [base, http, &[b"--http-max-response-bytes", b"4194305"]].concat(),
    ] {
        assert!(parse(&account, &bad).is_err());
    }
    for (flag, overflow) in [
        (b"--max-connections".as_slice(), b"1048577".as_slice()),
        (b"--idle-timeout-secs", b"86401"),
        (b"--drain-timeout-secs", b"301"),
    ] {
        let option: &[&[u8]] = &[flag, b"1"];
        for invalid in [
            [base, option].concat(),
            [run, option].concat(),
            [base, http, option, option].concat(),
        ] {
            assert!(parse(&account, &invalid).is_err());
        }
        for value in [overflow, b"0", b"-1", b"bad"] {
            assert!(parse(&account, &[base, tcp, &[flag, value]].concat()).is_err());
        }
    }
}

#[test]
fn partitioning_requires_multiple_http_entries_and_a_known_key() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let http: &[&[u8]] = &[b"--http", b"127.0.0.1:0"];
    let entries: &[&[u8]] = &[b"--entry-instances", b"2"];
    let partition: &[&[u8]] = &[b"--http-partition", b"first-int"];
    let route: &[&[u8]] = &[b"--http-route", b"rooms:Room:join"];
    let startup = parse(&account, &[base, http, entries, partition, route].concat()).unwrap();
    assert!(matches!(
        startup.command(),
        Command::Serve {
            entry_instances: 2,
            listen: Some(Network { keyed: true, .. }),
            ..
        }
    ));
    for invalid in [
        [base, http, partition].concat(),
        [base, entries, partition].concat(),
        [base, entries, partition, &[b"--tcp", b"127.0.0.1:0"]].concat(),
        [base, http, entries, partition, partition].concat(),
        [base, http, entries, &[b"--http-partition", b"random"]].concat(),
    ] {
        assert!(parse(&account, &invalid).is_err());
    }
}

#[test]
fn local_http_owns_one_worker_per_reactor_and_does_not_spin() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle", b"--http-mode", b"local"];
    let http: &[&[u8]] = &[b"--http", b"127.0.0.1:0"];
    let startup = parse(&account, &[base, http].concat()).unwrap();
    assert!(matches!(startup.command(), Command::Serve {
        workers: 1, max_spin, listen: Some(Network { reactors: 1, local: true, .. }), ..
    } if max_spin.is_zero()));
    let workers: &[&[u8]] = &[b"--workers", b"2"];
    let startup = parse(&account, &[base, http, workers].concat()).unwrap();
    assert!(matches!(startup.command(), Command::Serve {
        workers: 2, max_spin, listen: Some(Network { reactors: 2, local: true, .. }), ..
    } if max_spin.is_zero()));
    for invalid in [
        base.to_vec(),
        [base, &[b"--tcp", b"127.0.0.1:0"]].concat(),
        [base, http, &[b"--http-mode", b"split"]].concat(),
        [base, http, workers, &[b"--reactors", b"1"]].concat(),
        [base, http, &[b"--reactors", b"2"]].concat(),
        [base, http, &[b"--spin-us", b"0"]].concat(),
        [base, http, &[b"--entry-instances", b"2"]].concat(),
    ] {
        assert!(parse(&account, &invalid).is_err());
    }
}

#[test]
fn network_workers_are_bounded_and_serve_only() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let option: &[&[u8]] = &[b"--io-workers", b"3"];
    assert!(matches!(
        parse(&account, base).unwrap().command(),
        Command::Serve { io_workers: 1, .. }
    ));
    assert!(matches!(
        parse(&account, &[base, option].concat()).unwrap().command(),
        Command::Serve { io_workers: 3, .. }
    ));
    assert!(parse(&account, &[base, option, option].concat()).is_err());
    for invalid in ["0", "9", "bad"] {
        assert!(
            parse(
                &account,
                &[base, &[b"--io-workers", invalid.as_bytes()]].concat()
            )
            .is_err()
        );
    }
    assert!(
        parse(
            &account,
            &[b"run", b"--trusted", b"artifact", b"--io-workers", b"2"]
        )
        .is_err()
    );
}

#[test]
fn inbound_max_sockets_is_bounded_and_serve_only() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let run: &[&[u8]] = &[b"run", b"--trusted", b"artifact"];

    let default_startup = parse(&account, base).unwrap();
    assert!(matches!(
        default_startup.command(),
        Command::Serve {
            inbound_max_sockets,
            ..
        } if *inbound_max_sockets == crate::DEFAULT_INBOUND_MAX_SOCKETS
    ));

    for valid in [1usize, 1024, crate::MAX_INBOUND_SOCKETS] {
        let value = valid.to_string();
        let startup = parse(
            &account,
            &[base, &[b"--inbound-max-sockets", value.as_bytes()]].concat(),
        )
        .unwrap();
        assert!(matches!(
            startup.command(),
            Command::Serve {
                inbound_max_sockets,
                ..
            } if *inbound_max_sockets == valid
        ));
    }

    let overflow = (crate::MAX_INBOUND_SOCKETS + 1).to_string();
    let option: &[&[u8]] = &[b"--inbound-max-sockets", b"2048"];
    for invalid in [
        [run, option].concat(),
        [base, option, option].concat(),
        [base, &[b"--inbound-max-sockets", b"0"]].concat(),
        [base, &[b"--inbound-max-sockets", b"-1"]].concat(),
        [base, &[b"--inbound-max-sockets", b"bad"]].concat(),
        [base, &[b"--inbound-max-sockets", overflow.as_bytes()]].concat(),
    ] {
        assert!(parse(&account, &invalid).is_err());
    }
}

#[test]
fn rpc_flag_is_serve_only_and_single_occurrence() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let run: &[&[u8]] = &[b"run", b"--trusted", b"artifact"];
    let opt: &[&[u8]] = &[b"--rpc", b"stats,broadcast"];

    let startup = parse(&account, &[base, opt].concat()).unwrap();
    assert!(matches!(
        startup.command(),
        Command::Serve { rpc: Some(spec), .. } if spec.as_ref() == "stats,broadcast"
    ));

    assert!(parse(&account, &[run, opt].concat()).is_err());
    assert!(parse(&account, &[base, opt, opt].concat()).is_err());
}

#[test]
fn outbound_tcp_requires_explicit_tcp_allow_policy() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let tcp_io: &[&[u8]] = &[b"--host-io", b"io.tcp"];

    // Granting io.tcp without --tcp-allow must fail at startup.
    let err = parse(&account, &[base, tcp_io].concat()).err().unwrap();
    assert!(err.contains("--tcp-allow"), "unexpected error: {err}");

    // --tcp-allow without --host-io io.tcp must also fail.
    assert!(
        parse(
            &account,
            &[base, &[b"--tcp-allow", b"127.0.0.1:9000"]].concat()
        )
        .is_err()
    );

    // Unrestricted outbound access must be opted into explicitly via --tcp-allow '*'.
    let unrestricted = parse(&account, &[base, tcp_io, &[b"--tcp-allow", b"*"]].concat()).unwrap();
    assert!(matches!(
        unrestricted.command(),
        Command::Serve { tcp_allow: Some(policy), .. } if policy.is_unrestricted()
    ));

    // Scoped policy succeeds.
    let scoped = parse(
        &account,
        &[
            base,
            tcp_io,
            &[b"--tcp-allow", b"public-only,api.example.com:443"],
        ]
        .concat(),
    )
    .unwrap();
    assert!(matches!(
        scoped.command(),
        Command::Serve { tcp_allow: Some(policy), .. } if !policy.is_unrestricted()
    ));
}
