use super::*;

#[test]
fn spawn_heaps_are_bounded_and_unique_per_actor() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle", b"--spawn-heap"];
    for invalid in ["=5", "View", "View=", "View=0", "View=65537", "View=-1"] {
        assert!(parse(&account, &[base, &[invalid.as_bytes()]].concat()).is_err());
    }
    let options: &[&[u8]] = &[b"View=65536", b"--spawn-heap"];
    assert!(parse(&account, &[base, options, &[b"View=1"]].concat()).is_err());
    let args = [base, options, &[b"Outbox=64"]].concat();
    let startup = parse(&account, &args).unwrap();
    let Command::Serve { spawn_heaps, .. } = startup.command() else {
        panic!("expected serve");
    };
    assert_eq!(
        spawn_heaps,
        &[("View".into(), 65536), ("Outbox".into(), 64)]
    );
}

#[test]
fn spin_limit_accepts_zero_and_rejects_duplicates_and_overflow() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let disabled: &[&[u8]] = &[b"--spin-us", b"0"];
    let http: &[&[u8]] = &[b"--http", b"127.0.0.1:0"];
    for (options, micros) in [
        (base.to_vec(), 1500),
        ([base, http].concat(), 8),
        ([base, disabled, http].concat(), 0),
    ] {
        let startup = parse(&account, &options).unwrap();
        assert!(
            matches!(startup.command(), Command::Serve { max_spin, .. } if max_spin.as_micros() == micros)
        );
    }
    let startup = parse(&account, &[base, disabled].concat()).unwrap();
    assert!(matches!(startup.command(), Command::Serve { max_spin, .. } if max_spin.is_zero()));
    assert!(parse(&account, &[base, disabled, disabled].concat()).is_err());
    assert!(parse(&account, &[base, &[b"--spin-us", b"1501"]].concat()).is_err());
}

#[test]
fn virtual_time_flag_requires_stdio_and_parses_boolean() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let enabled = parse(&account, &[base, &[b"--virtual-time", b"1"]].concat()).unwrap();
    assert!(matches!(
        enabled.command(),
        Command::Serve {
            virtual_time: true,
            ..
        }
    ));
    let disabled = parse(&account, &[base, &[b"--virtual-time", b"0"]].concat()).unwrap();
    assert!(matches!(
        disabled.command(),
        Command::Serve {
            virtual_time: false,
            ..
        }
    ));
    assert!(parse(&account, &[base, &[b"--virtual-time", b"yes"]].concat()).is_err());
    assert!(
        parse(
            &account,
            &[base, &[b"--virtual-time", b"1"], &[b"--virtual-time", b"1"]].concat()
        )
        .is_err()
    );
    assert!(
        parse(
            &account,
            &[
                base,
                &[b"--virtual-time", b"1"],
                &[b"--http", b"127.0.0.1:0"]
            ]
            .concat()
        )
        .is_err()
    );
    let traced = parse(
        &account,
        &[
            base,
            &[
                b"--virtual-time",
                b"1",
                b"--trace-out",
                b"trace.json",
                b"--trace-capacity",
                b"128",
            ],
        ]
        .concat(),
    )
    .unwrap();
    assert!(matches!(
        traced.command(),
        Command::Serve {
            virtual_time: true,
            trace_out: Some(_),
            trace_capacity: 128,
            ..
        }
    ));
    assert!(parse(&account, &[base, &[b"--trace-out", b"trace.json"]].concat()).is_err());
    assert!(parse(&account, &[base, &[b"--trace-capacity", b"128"]].concat()).is_err());
}

#[test]
fn serve_capacity_flags_default_validate_and_bind_entry_instances_to_workers() {
    let (_, _, account) = accounts();
    let defaults = parse(
        &account,
        &[b"serve", b"--trusted", b"bundle", b"--http", b"127.0.0.1:0"],
    )
    .unwrap();
    let Command::Serve {
        actors,
        messages,
        requests,
        entry_instances,
        ..
    } = defaults.command()
    else {
        panic!("expected serve")
    };
    assert_eq!(
        (*actors, *messages, *requests, *entry_instances),
        (
            DEFAULT_ACTORS,
            DEFAULT_ENTRY_MESSAGES,
            DEFAULT_INGRESS_REQUESTS,
            1
        )
    );
    drop(defaults);

    let explicit = parse(
        &account,
        &[
            b"serve",
            b"--trusted",
            b"bundle",
            b"--workers",
            b"4",
            b"--actors",
            b"65536",
            b"--messages",
            b"256",
            b"--requests",
            b"16384",
            b"--entry-instances",
            b"4",
            b"--tcp",
            b"127.0.0.1:0",
        ],
    )
    .unwrap();
    assert!(matches!(
        explicit.command(),
        Command::Serve {
            workers: 4,
            actors: 65536,
            messages: 256,
            requests: 16384,
            entry_instances: 4,
            ..
        }
    ));
    drop(explicit);

    for (option, values) in [
        (
            b"--actors".as_slice(),
            vec![b"0".as_slice(), b"2097153", b"-1", b"", b"\xff"],
        ),
        (
            b"--messages".as_slice(),
            vec![b"0".as_slice(), b"16385", b"-1", b"", b"\xff"],
        ),
        (b"--requests", vec![b"0".as_slice(), b"16385", b"-1", b""]),
        (
            b"--entry-instances",
            vec![b"0".as_slice(), b"17", b"-1", b""],
        ),
    ] {
        for value in values {
            let before = account.used();
            assert!(
                parse(
                    &account,
                    &[
                        b"serve",
                        b"--trusted",
                        b"bundle",
                        b"--workers",
                        b"4",
                        option,
                        value
                    ]
                )
                .is_err()
            );
            assert_eq!(account.used(), before);
        }
        assert!(parse(&account, &[b"run", b"--trusted", b"artifact", option, b"1"]).is_err());
    }
    for (option, value) in [
        (b"--actors".as_slice(), b"1024".as_slice()),
        (b"--messages".as_slice(), b"256".as_slice()),
        (b"--requests", b"1024"),
        (b"--entry-instances", b"1"),
    ] {
        assert!(
            parse(
                &account,
                &[
                    b"serve",
                    b"--trusted",
                    b"bundle",
                    option,
                    value,
                    option,
                    value
                ]
            )
            .is_err()
        );
    }

    let before = account.used();
    assert_eq!(
        parse(
            &account,
            &[
                b"serve",
                b"--trusted",
                b"bundle",
                b"--workers",
                b"2",
                b"--entry-instances",
                b"3",
            ]
        )
        .err()
        .unwrap(),
        "--entry-instances must not exceed --workers"
    );
    assert_eq!(
        parse(
            &account,
            &[
                b"serve",
                b"--trusted",
                b"bundle",
                b"--workers",
                b"4",
                b"--actors",
                b"2",
                b"--entry-instances",
                b"3",
            ]
        )
        .err()
        .unwrap(),
        "--entry-instances must not exceed --actors"
    );
    assert_eq!(account.used(), before);
}

#[test]
fn message_transfer_budget_flags_validate_bounds_and_defaults() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let default_startup = parse(&account, base).unwrap();
    assert!(matches!(
        default_startup.command(),
        Command::Serve {
            transfer_budget,
            ..
        } if *transfer_budget == wings_runtime::MessageTransferBudget::default()
    ));

    let custom = parse(
        &account,
        &[
            base,
            &[
                b"--message-nodes",
                b"262144",
                b"--message-bytes",
                b"4194304",
            ],
        ]
        .concat(),
    )
    .unwrap();
    assert!(matches!(
        custom.command(),
        Command::Serve {
            transfer_budget,
            ..
        } if transfer_budget.max_nodes == wings_runtime::MAX_MESSAGE_NODES_LIMIT
            && transfer_budget.max_bytes == wings_runtime::MAX_MESSAGE_BYTES_LIMIT
    ));

    for bad in [
        &[b"--message-nodes".as_slice(), b"0"][..],
        &[b"--message-nodes", b"262145"],
        &[b"--message-bytes", b"0"],
        &[b"--message-bytes", b"4194305"],
        &[b"--message-nodes", b"1024", b"--message-nodes", b"2048"],
        &[b"--message-bytes", b"65536", b"--message-bytes", b"131072"],
    ] {
        assert!(parse(&account, &[base, bad].concat()).is_err());
    }
}

#[test]
fn random_and_config_flags_validate_allowlists_and_denylists() {
    let (_, _, account) = accounts();
    let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle"];
    let run: &[&[u8]] = &[b"run", b"--trusted", b"artifact"];

    let rand_ok = parse(&account, &[base, &[b"--host-io", b"rand.bytes"]].concat()).unwrap();
    assert!(matches!(
        rand_ok.command(),
        Command::Serve { host_io, .. } if host_io == &["rand.bytes"]
    ));

    let cfg_ok = parse(
        &account,
        &[
            base,
            &[b"--config-env", b"APP_KEY, DB_URL"],
            &[b"--secrets-dir", b"/run/secrets"],
        ]
        .concat(),
    )
    .unwrap();
    assert!(matches!(
        cfg_ok.command(),
        Command::Serve {
            config_env: Some(keys),
            secrets_dir: Some(dir),
            ..
        } if keys == &["APP_KEY", "DB_URL"] && dir == "/run/secrets"
    ));

    for bad in [
        [run, &[b"--config-env", b"APP_KEY"]].concat(),
        [run, &[b"--secrets-dir", b"/run/secrets"]].concat(),
        [base, &[b"--config-env", b""]].concat(),
        [base, &[b"--config-env", b"WINGS_ADMIN_TOKEN"]].concat(),
        [base, &[b"--config-env", b"wings_admin_extra"]].concat(),
        [base, &[b"--config-env", b"A,A"]].concat(),
        [base, &[b"--config-env", b"BAD/KEY"]].concat(),
        [base, &[b"--config-env", b".HIDDEN"]].concat(),
        [base, &[b"--config-env", b"A"], &[b"--config-env", b"B"]].concat(),
        [base, &[b"--secrets-dir", b"/a"], &[b"--secrets-dir", b"/b"]].concat(),
        [base, &[b"--secrets-dir", b""]].concat(),
    ] {
        assert!(parse(&account, &bad).is_err());
    }
}
