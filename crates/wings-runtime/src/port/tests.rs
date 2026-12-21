use super::*;
use crate::ResourceAccount;
use std::time::Instant;

fn account() -> ResourceAccount {
    let limits = Resources {
        bytes: 8 << 20,
        ..Resources::default()
    };
    ResourceAccount::runtime(limits)
        .tenant(limits)
        .unwrap()
        .process(limits)
        .unwrap()
}

fn run(
    port: &Port,
    account: &ResourceAccount,
    token: &CancellationToken,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>, HostcallError> {
    let context = HostcallContext {
        account,
        cancellation: token,
        deadline: Instant::now() + timeout,
        max_response_bytes: limit,
    };
    port.execute(&context, b"hi\0")
        .map(|reply| reply.as_slice().to_vec())
}

fn released(config: &PortConfig) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while config.active.load(Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "port child was not reaped");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn actor_sessions_reuse_only_their_own_child_and_refund_on_rejection() {
    let config = PortConfig::new("port.echo=/bin/cat", None).unwrap();
    let account = account();
    let baseline = account.used();
    let token = CancellationToken::default();
    let first = Port::new(config.clone());
    let second = Port::new(config.clone());
    let timeout = Duration::from_secs(3);
    for port in [&first, &first, &second] {
        assert_eq!(run(port, &account, &token, timeout, 3).unwrap(), b"hi\0");
    }
    assert_eq!(config.active.load(Ordering::Acquire), 2);
    assert_eq!(
        run(&first, &account, &token, timeout, 2),
        Err(HostcallError::PayloadTooLarge)
    );
    drop(second);
    released(&config);
    assert_eq!(account.used(), baseline);
}

#[test]
fn cancellation_and_deadline_interrupt_an_unresponsive_child() {
    let mut config = PortConfig::new("port.wait=/bin/sleep", None).unwrap();
    config.args.push("10".into());
    let account = account();
    let port = Arc::new(Port::new(config.clone()));
    let request = port.request(&account).unwrap();
    let started = Instant::now();
    std::thread::scope(|scope| {
        let running =
            scope.spawn(|| run(&port, &account, &request.token, Duration::from_secs(4), 3));
        while config.active.load(Ordering::Acquire) == 0 {
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        request.cancel();
        assert_eq!(running.join().unwrap(), Err(HostcallError::Cancelled));
    });
    released(&config);
    assert_eq!(
        run(
            &port,
            &account,
            &CancellationToken::default(),
            Duration::from_millis(50),
            3
        ),
        Err(HostcallError::Timeout)
    );
    released(&config);
}

#[test]
fn missing_reply_drops_the_session_and_relative_programs_are_rejected() {
    assert!(PortConfig::new("port.echo=cat", None).is_err());
    let path = if Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else {
        "/bin/true"
    };
    let config = PortConfig::new(&format!("port.exit={path}"), None).unwrap();
    let port = Port::new(config.clone());
    assert!(matches!(
        run(
            &port,
            &account(),
            &CancellationToken::default(),
            Duration::from_secs(3),
            3
        ),
        Err(HostcallError::ExecutionFailed(_))
    ));
    released(&config);
}
