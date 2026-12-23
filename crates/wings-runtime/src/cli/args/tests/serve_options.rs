use super::*;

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
}
