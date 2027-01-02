use std::ffi::OsString;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;

use wings_abi::DEFAULT_MAX_STEPS;
use wings_runtime::{Reservation, ResourceAccount, ResourceLevel, Resources};

mod network;
mod parse;
mod platform;
pub use network::{AdminConfig, ConnectionLimits, ListenEndpoint, Network};
use parse::ParsedOptions;
use platform::{
    Arguments, MAX_ARGUMENTS, MAX_BYTES, env_admin_token, native, parse_non_empty_utf8,
    parse_socket_addr,
};

macro_rules! serve_usage {
    ($prefix:literal) => {
        concat!(
            $prefix,
            " [--workers <1..=16>] [--spin-us <0..=1500>] [--max-steps <u64>] [--heap-records <1..=65536>]",
            " [--spawn-heap <Actor=1..=65536>]",
            " [--actors <1..=2097152>] [--messages <1..=16384>] [--requests <1..=16384>]",
            " [--message-nodes <1..=262144>] [--message-bytes <1..=4194304>]",
            " [--entry-instances <1..=16>] [--reactors <1..=workers>] [--tcp <ip:port> | --http <ip:port>]",
            " [--admin-http <ip:port>] [--admin-token <token>]",
            " [--max-connections <1..=1048576>] [--idle-timeout-secs <1..=86400>] [--drain-timeout-secs <1..=300>]",
            " [--http-max-body-bytes <65536..=4194304>] [--http-max-response-bytes <131072..=4194304>]",
            " [--inbound-max-sockets <1..=65536>] [--io-workers <1..=8>]",
            " [--http-mode <split|local>] [--http-partition first-int] [--http-route <lookup:Actor:handler,...> [--route-messages <1..=16384>]]",
            " [--rpc <handler,...>] [--virtual-time <0|1>] [--hash-seed <u64>] [--trace-out <path>] [--trace-capacity <1..=65536>]",
            " [--host-io io.tcp,io.tcp.listen,clock.now_ms,clock.monotonic_ms,rand.bytes,log.json] [--tcp-allow <rule,...>] [--store-dir <directory>]",
            " [--config-env <KEY,...>] [--secrets-dir <directory>]",
            " [--native <alias>[=<config>]] [--port <name>=<program>]"
        )
    };
}

pub const USAGE: &str = serve_usage!(
    "Usage: wings-runtime run --trusted <artifact-directory> [--max-steps <u64>] [--heap-records <1..=65536>]\n       wings-runtime inspect <ip:port> [--token <token>] [--json]\n       wings-runtime serve --trusted <bundle-or-artifact>"
);
pub const APP_USAGE: &str = serve_usage!("Usage: <application>");
/// Scheduler actor slot hard cap (`wings_abi::MAX_ACTOR_SLOTS`).
pub const MAX_ACTORS: usize = wings_abi::MAX_ACTOR_SLOTS as usize;
/// Entry actor message quota ceiling (`--messages`).
pub const MAX_ENTRY_MESSAGES: usize = 16384;
/// Ingress reply table hard cap (`wings_abi::MAX_REQUEST_SLOTS`).
pub const MAX_INGRESS_REQUESTS: usize = wings_abi::MAX_REQUEST_SLOTS as usize;
pub const MAX_ENTRY_INSTANCES: usize = 16;
pub const DEFAULT_ACTORS: usize = 256;
pub const DEFAULT_ENTRY_MESSAGES: usize = 256;
pub const DEFAULT_INGRESS_REQUESTS: usize = 1024;
const CONTROL_BYTES: usize = 4 << 10;
const STARTUP_BYTES: u64 = (MAX_BYTES + CONTROL_BYTES) as u64;

pub struct Startup {
    command: Command,
    _charge: Reservation,
}

#[derive(Clone, Copy)]
pub struct Embedded {
    pub manifest: &'static [u8],
    pub actors: &'static [crate::LinkedActor],
    pub image_bytes: u64,
}

pub enum Application {
    Directory(OsString),
    Embedded(Embedded),
}

#[allow(clippy::large_enum_variant)]
pub enum Command {
    Help,
    Inspect {
        addr: SocketAddr,
        token: Option<String>,
        json: bool,
    },
    Run {
        directory: OsString,
        max_steps: u64,
        heap_records: Option<usize>,
    },
    Serve {
        application: Application,
        workers: u8,
        max_spin: std::time::Duration,
        max_steps: u64,
        heap_records: Option<usize>,
        spawn_heaps: Vec<(String, usize)>,
        actors: usize,
        messages: usize,
        requests: usize,
        transfer_budget: wings_runtime::MessageTransferBudget,
        entry_instances: usize,
        rpc: Option<Box<str>>,
        http_route: Option<Box<str>>,
        route_messages: Option<usize>,
        listen: Option<Network>,
        admin: Option<AdminConfig>,
        inbound_max_sockets: usize,
        io_workers: u8,
        host_io: Vec<String>,
        tcp_allow: Option<wings_runtime::OutboundTcpPolicy>,
        store_dir: Option<OsString>,
        config_env: Option<Vec<String>>,
        secrets_dir: Option<OsString>,
        virtual_time: bool,
        hash_seed: Option<u64>,
        trace_out: Option<OsString>,
        trace_capacity: usize,
    },
}

impl Startup {
    pub fn new(account: &ResourceAccount, embedded: Option<Embedded>) -> Result<Self, String> {
        Self::read(account, embedded, native)
    }

    fn read<'argument>(
        account: &ResourceAccount,
        embedded: Option<Embedded>,
        source: impl FnOnce() -> Result<Arguments<'argument>, String>,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("CLI startup requires a process resource account".into());
        }
        let charge = account.reserve(Resources {
            bytes: STARTUP_BYTES,
            ..Resources::default()
        })?;
        let arguments = source()?;
        let values = &arguments.values[..arguments.length];
        let command = if matches!(values, [b"--help"] | [b"-h"]) {
            Command::Help
        } else if embedded.is_none()
            && let [b"inspect", raw_addr, rest @ ..] = values
        {
            parse_inspect(raw_addr, rest)?
        } else {
            parse_run_or_serve(values, embedded)?
        };
        Ok(Self {
            command,
            _charge: charge,
        })
    }

    pub fn command(&self) -> &Command {
        &self.command
    }
}

fn parse_inspect(raw_addr: &[u8], rest: &[&[u8]]) -> Result<Command, String> {
    let addr = parse_socket_addr(raw_addr, "inspect requires an <ip:port> admin address")?;
    let mut token: Option<String> = None;
    let mut json = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            b"--json" if !json => {
                json = true;
                i += 1;
            }
            b"--token" if token.is_none() && i + 1 < rest.len() => {
                token = Some(parse_non_empty_utf8(rest[i + 1], "--token")?);
                i += 2;
            }
            _ => return Err("unknown or duplicate inspect option".into()),
        }
    }
    Ok(Command::Inspect {
        addr,
        token: token.or_else(env_admin_token),
        json,
    })
}

fn parse_run_or_serve(values: &[&[u8]], embedded: Option<Embedded>) -> Result<Command, String> {
    let (is_serve, options) = if embedded.is_some() {
        if !values.len().is_multiple_of(2) || values.len() > MAX_ARGUMENTS - 3 {
            return Err(APP_USAGE.into());
        }
        (true, values)
    } else {
        match values {
            [b"run", b"--trusted", _, rest @ ..] if matches!(rest.len(), 0 | 2 | 4) => {
                (false, rest)
            }
            [b"serve", b"--trusted", _, rest @ ..] if rest.len().is_multiple_of(2) => (true, rest),
            _ => return Err(USAGE.into()),
        }
    };
    let mut parsed = ParsedOptions::default();
    for option in options.as_chunks::<2>().0 {
        parsed.apply(option[0], option[1], is_serve)?;
    }
    if is_serve {
        let application = match embedded {
            Some(data) => Application::Embedded(data),
            None => Application::Directory(std::ffi::OsStr::from_bytes(values[2]).into()),
        };
        parsed.into_serve(application)
    } else {
        Ok(Command::Run {
            directory: std::ffi::OsStr::from_bytes(values[2]).to_os_string(),
            max_steps: parsed.steps.unwrap_or(DEFAULT_MAX_STEPS),
            heap_records: parsed.heap_records,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ffi::CString;

    fn bytes(amount: u64) -> Resources {
        Resources {
            bytes: amount,
            ..Resources::default()
        }
    }

    fn accounts() -> (ResourceAccount, ResourceAccount, ResourceAccount) {
        let runtime = ResourceAccount::runtime_accounted(bytes(8 << 20)).unwrap();
        let tenant = runtime.tenant_accounted(bytes(4 << 20)).unwrap();
        let account = tenant.process_accounted(bytes(2 << 20)).unwrap();
        (runtime, tenant, account)
    }

    fn parse(account: &ResourceAccount, values: &[&[u8]]) -> Result<Startup, String> {
        let strings = std::iter::once(CString::new("program").unwrap())
            .chain(values.iter().map(|value| CString::new(*value).unwrap()))
            .collect::<Vec<_>>();
        let pointers = strings
            .iter()
            .map(|value| value.as_ptr())
            .collect::<Vec<_>>();
        Startup::read(account, None, || {
            // SAFETY: `pointers` holds `pointers.len()` live NUL-terminated `CString` pointers for this call.
            unsafe { Arguments::from_raw(pointers.len() as libc::c_int, pointers.as_ptr()) }
        })
    }

    #[test]
    fn fixed_argument_views_and_owned_directory_fit_admission() {
        assert!(
            std::mem::size_of::<Startup>() + std::mem::size_of::<Arguments<'_>>() + 512
                <= CONTROL_BYTES
        );
        assert_eq!(STARTUP_BYTES, 20 << 10);
    }

    #[test]
    fn admission_checks_each_level_before_reading_arguments_and_cleans_up() {
        let (runtime, tenant, account) = accounts();
        let baseline = [account.used(), tenant.used(), runtime.used()];
        for invalid in [&runtime, &tenant] {
            assert!(Startup::read(invalid, None, || panic!("read arguments")).is_err());
        }
        for owner in [&account, &tenant, &runtime] {
            for remaining in [0, STARTUP_BYTES - 1, STARTUP_BYTES] {
                let fill = owner
                    .reserve(bytes(owner.limit().bytes - owner.used().bytes - remaining))
                    .unwrap();
                let before = [account.used(), tenant.used(), runtime.used()];
                let read = Cell::new(false);
                let result = Startup::read(&account, None, || {
                    read.set(true);
                    Ok(Arguments {
                        values: std::array::from_fn(|i| {
                            if i == 0 { b"--help".as_slice() } else { &[] }
                        }),
                        length: 1,
                    })
                });
                if remaining < STARTUP_BYTES {
                    let error = result.err().unwrap();
                    assert!(error.contains(&format!(
                        "resource_exhausted at {:?} account",
                        owner.level()
                    )));
                    assert!(!read.get());
                } else {
                    let startup = result.unwrap();
                    assert!(read.get());
                    assert!(matches!(startup.command(), Command::Help));
                    assert_eq!(startup._charge.amount(), bytes(STARTUP_BYTES));
                    for (used, previous) in [account.used(), tenant.used(), runtime.used()]
                        .into_iter()
                        .zip(before)
                    {
                        assert_eq!(used, bytes(previous.bytes + STARTUP_BYTES));
                    }
                    drop(startup);
                }
                assert_eq!([account.used(), tenant.used(), runtime.used()], before);
                drop(fill);
                assert_eq!([account.used(), tenant.used(), runtime.used()], baseline);
            }
        }
    }

    #[test]
    fn original_commands_options_and_numeric_boundaries_are_preserved() {
        let (_, _, account) = accounts();
        for help in [b"--help".as_slice(), b"-h"] {
            assert!(matches!(
                parse(&account, &[help]).unwrap().command(),
                Command::Help
            ));
        }
        for values in [
            vec![b"run".as_slice(), b"--trusted", b"artifact"],
            vec![
                b"run",
                b"--trusted",
                b"artifact",
                b"--max-steps",
                b"18446744073709551615",
                b"--heap-records",
                b"65536",
            ],
            vec![
                b"run",
                b"--trusted",
                b"artifact",
                b"--heap-records",
                b"1",
                b"--max-steps",
                b"0",
            ],
        ] {
            let startup = parse(&account, &values).unwrap();
            let Command::Run {
                directory,
                max_steps,
                heap_records,
            } = startup.command()
            else {
                panic!("expected run")
            };
            assert_eq!(directory, "artifact");
            match values.len() {
                3 => {
                    assert_eq!(*max_steps, DEFAULT_MAX_STEPS);
                    assert_eq!(*heap_records, None);
                }
                _ if values[3] == b"--max-steps" => {
                    assert_eq!(*max_steps, u64::MAX);
                    assert_eq!(*heap_records, Some(65536));
                }
                _ => {
                    assert_eq!(*max_steps, 0);
                    assert_eq!(*heap_records, Some(1));
                }
            }
        }
        for values in [
            vec![],
            vec![b"run".as_slice()],
            vec![b"serve".as_slice()],
            vec![b"serve", b"--trusted"],
            vec![b"--help", b"extra"],
            vec![b"run", b"--untrusted", b"artifact"],
            vec![b"run", b"--trusted", b"artifact", b"--max-steps"],
            vec![b"run", b"--trusted", b"artifact", b"--unknown", b"1"],
            vec![
                b"run",
                b"--trusted",
                b"artifact",
                b"--max-steps",
                b"1",
                b"--max-steps",
                b"2",
            ],
            vec![
                b"run",
                b"--trusted",
                b"artifact",
                b"--heap-records",
                b"1",
                b"--heap-records",
                b"2",
            ],
        ] {
            let before = account.used();
            assert!(parse(&account, &values).is_err());
            assert_eq!(account.used(), before);
        }
        for (option, values) in [
            (
                b"--max-steps".as_slice(),
                vec![
                    b"-1".as_slice(),
                    b"18446744073709551616",
                    b"1.0",
                    b"1e0",
                    b"",
                    b"\xff",
                ],
            ),
            (
                b"--heap-records",
                vec![b"0".as_slice(), b"65537", b"-1", b"", b"\xff"],
            ),
        ] {
            for value in values {
                let before = account.used();
                assert!(
                    parse(
                        &account,
                        &[b"run", b"--trusted", b"artifact", option, value]
                    )
                    .is_err()
                );
                assert_eq!(account.used(), before);
            }
        }
    }

    #[test]
    fn raw_count_null_pointer_and_exact_nul_inclusive_byte_limits_are_checked() {
        for count in [-1, 0, MAX_ARGUMENTS as libc::c_int + 2, libc::c_int::MAX] {
            // SAFETY: Out-of-range `count` is rejected before `pointers` is ever dereferenced.
            assert!(unsafe { Arguments::from_raw(count, std::ptr::null()) }.is_err());
        }
        // SAFETY: Null `pointers` is explicitly checked and rejected before any dereference.
        assert!(unsafe { Arguments::from_raw(1, std::ptr::null()) }.is_err());
        let null_pair = [std::ptr::null(), std::ptr::null()];
        // SAFETY: `null_pair` is valid for 2 pointers; `from_raw` checks the entry for null before reading.
        assert!(unsafe { Arguments::from_raw(2, null_pair.as_ptr()) }.is_err());
        let (_, _, account) = accounts();
        let exact = vec![b'x'; MAX_BYTES - b"run\0--trusted\0".len() - 1];
        let startup = parse(&account, &[b"run", b"--trusted", &exact]).unwrap();
        let Command::Run { directory, .. } = startup.command() else {
            panic!("expected run")
        };
        assert_eq!(directory.as_bytes(), exact);
        drop(startup);
        let before = account.used();
        let too_large = vec![b'x'; exact.len() + 1];
        assert_eq!(
            parse(&account, &[b"run", b"--trusted", &too_large])
                .err()
                .unwrap(),
            "CLI arguments exceed 16 KiB"
        );
        assert_eq!(account.used(), before);
        let first = CString::new("--help").unwrap();
        let pointers = [std::ptr::null(), first.as_ptr()];
        // SAFETY: `pointers` has 2 entries and entry 1 points to the live NUL-terminated `first`.
        let view = unsafe { Arguments::from_raw(2, pointers.as_ptr()) }.unwrap();
        assert_eq!(view.values[0], b"--help");
    }

    #[test]
    fn non_utf8_directory_is_owned_and_errors_do_not_echo_arguments() {
        let (_, _, account) = accounts();
        let baseline = account.used();
        let startup = parse(&account, &[b"run", b"--trusted", b"artifact-\xff"]).unwrap();
        let Command::Run { directory, .. } = startup.command() else {
            panic!("expected run")
        };
        assert_eq!(directory.as_bytes(), b"artifact-\xff");
        assert_eq!(account.used(), bytes(baseline.bytes + STARTUP_BYTES));
        drop(startup);
        assert_eq!(account.used(), baseline);
        assert_eq!(
            parse(&account, &[b"run", b"--trusted", b"path", b"\xff", b"1"])
                .err()
                .unwrap(),
            "unknown or duplicate execution option"
        );
        assert!(Startup::read(&account, None, || Err("source unavailable".into())).is_err());
        assert_eq!(account.used(), baseline);
    }

    #[test]
    fn native_snapshot_is_available_after_standard_rust_startup() {
        let arguments = native().unwrap();
        assert!(arguments.length <= MAX_ARGUMENTS);
    }

    mod network;
    mod serve_options;

    #[test]
    fn route_messages_requires_a_route_and_a_single_bounded_value() {
        let (_, _, account) = accounts();
        let base: &[&[u8]] = &[b"serve", b"--trusted", b"bundle", b"--http", b"127.0.0.1:0"];
        let route: &[&[u8]] = &[b"--http-route", b"rooms:Room:join"];
        let quota: &[&[u8]] = &[b"--route-messages", b"128"];
        assert!(parse(&account, &[base, quota].concat()).is_ok());
        assert!(parse(&account, &[base, route, quota, quota].concat()).is_err());
        for invalid in [b"0".as_slice(), b"16385", b"-1", b""] {
            let options = [base, route, &[b"--route-messages", invalid]].concat();
            assert!(parse(&account, &options).is_err());
        }
        let startup = parse(&account, &[base, quota, route].concat()).unwrap();
        assert!(matches!(
            startup.command(),
            Command::Serve {
                route_messages: Some(128),
                messages: DEFAULT_ENTRY_MESSAGES,
                ..
            }
        ));
    }
}
