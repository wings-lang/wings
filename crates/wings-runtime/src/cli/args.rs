use std::ffi::OsString;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;

use wings_abi::DEFAULT_MAX_STEPS;
use wings_runtime::{Reservation, ResourceAccount, ResourceLevel, Resources};

mod network;
pub use network::{ConnectionLimits, ListenEndpoint, Network};

macro_rules! serve_usage {
    ($prefix:literal) => {
        concat!(
            $prefix,
            " [--workers <1..=16>] [--spin-us <0..=1500>] [--max-steps <u64>] [--heap-records <1..=1024>]",
            " [--actors <1..=2097152>] [--messages <1..=16384>] [--requests <1..=16384>]",
            " [--entry-instances <1..=16>] [--reactors <1..=workers>] [--tcp <ip:port> | --http <ip:port>]",
            " [--max-connections <1..=1048576>] [--idle-timeout-secs <1..=86400>]",
            " [--inbound-max-sockets <1..=65536>] [--io-workers <1..=8>]",
            " [--http-mode <split|local>] [--http-partition first-int] [--http-route <lookup:Actor:handler,...> [--route-messages <1..=16384>]]",
            " [--rpc <handler,...>]",
            " [--host-io io.tcp,io.tcp.listen,clock.now_ms,clock.monotonic_ms,log.json] [--journal-dir <directory>]",
            " [--native <alias>[=<config>]] [--port <name>=<program>]"
        )
    };
}

pub const USAGE: &str = serve_usage!(
    "Usage: wings-runtime run --trusted <artifact-directory> [--max-steps <u64>] [--heap-records <1..=1024>]\n       wings-runtime serve --trusted <bundle-or-artifact>"
);
pub const APP_USAGE: &str = serve_usage!("Usage: <application>");
const MAX_ARGUMENTS: usize = 43;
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
const MAX_BYTES: usize = 16 << 10;
const CONTROL_BYTES: usize = 4 << 10;
const STARTUP_BYTES: u64 = (MAX_BYTES + CONTROL_BYTES) as u64;

pub struct Startup {
    command: Command,
    _charge: Reservation,
}

#[derive(Clone, Copy)]
pub struct Embedded {
    pub manifest: &'static [u8],
    pub object: &'static [u8],
}

pub enum Application {
    Directory(OsString),
    Embedded(Embedded),
}

#[allow(clippy::large_enum_variant)]
pub enum Command {
    Help,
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
        actors: usize,
        messages: usize,
        requests: usize,
        entry_instances: usize,
        rpc: Option<Box<str>>,
        http_route: Option<Box<str>>,
        route_messages: Option<usize>,
        listen: Option<Network>,
        inbound_max_sockets: usize,
        io_workers: u8,
        host_io: Vec<String>,
        journal_dir: Option<OsString>,
    },
}

struct Arguments<'argument> {
    values: [&'argument [u8]; MAX_ARGUMENTS],
    length: usize,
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
        } else {
            let (is_serve, options) = if embedded.is_some() {
                if values.len() % 2 != 0 || values.len() > MAX_ARGUMENTS - 3 {
                    return Err(APP_USAGE.into());
                }
                (true, values)
            } else {
                match values {
                    [b"run", b"--trusted", _, rest @ ..] if matches!(rest.len(), 0 | 2 | 4) => {
                        (false, rest)
                    }
                    [b"serve", b"--trusted", _, rest @ ..] if rest.len() % 2 == 0 => (true, rest),
                    _ => return Err(USAGE.into()),
                }
            };
            let mut steps = None;
            let mut heap_records = None;
            let mut workers = None;
            let mut reactors = None;
            let mut max_connections = None;
            let mut idle_timeout = None;
            let mut inbound_max_sockets = None;
            let mut io_workers = None;
            let mut max_spin = None;
            let mut actors = None;
            let mut messages = None;
            let mut requests = None;
            let mut entry_instances = None;
            let mut rpc = None;
            let mut http_route = None;
            let mut http_local = None;
            let mut keyed = false;
            let mut route_messages = None;
            let mut listen = None;
            let mut host_io: Vec<String> = Vec::new();
            let mut journal_dir = None;
            for option in options.chunks_exact(2) {
                match option[0] {
                    b"--max-steps" if steps.is_none() => {
                        steps = Some(
                            std::str::from_utf8(option[1])
                                .ok()
                                .and_then(|value| value.parse::<u64>().ok())
                                .ok_or("--max-steps must be an unsigned 64-bit integer")?,
                        );
                    }
                    b"--heap-records" if heap_records.is_none() => {
                        heap_records = Some(
                            std::str::from_utf8(option[1])
                                .ok()
                                .and_then(|value| value.parse::<usize>().ok())
                                .filter(|value| (1..=1024).contains(value))
                                .ok_or("--heap-records must be within 1..=1024")?,
                        );
                    }
                    b"--workers" if is_serve && workers.is_none() => {
                        workers = Some(parse_bounded(option[1], 1..=16, "--workers")?);
                    }
                    b"--reactors" if is_serve && reactors.is_none() => {
                        reactors = Some(parse_bounded(
                            option[1],
                            1..=wings_runtime::MAX_REACTOR_SHARDS,
                            "--reactors",
                        )?);
                    }
                    b"--max-connections" if is_serve && max_connections.is_none() => {
                        max_connections = Some(parse_bounded(
                            option[1],
                            1..=ConnectionLimits::MAX,
                            "--max-connections",
                        )?);
                    }
                    b"--idle-timeout-secs" if is_serve && idle_timeout.is_none() => {
                        idle_timeout =
                            Some(parse_bounded(option[1], 1..=86400, "--idle-timeout-secs")?);
                    }
                    b"--io-workers" if is_serve && io_workers.is_none() => {
                        io_workers = Some(parse_bounded(option[1], 1..=8, "--io-workers")?);
                    }
                    b"--inbound-max-sockets" if is_serve && inbound_max_sockets.is_none() => {
                        inbound_max_sockets = Some(parse_bounded(
                            option[1],
                            1..=wings_runtime::MAX_INBOUND_SOCKETS,
                            "--inbound-max-sockets",
                        )?);
                    }
                    b"--spin-us" if is_serve && max_spin.is_none() => {
                        let micros = parse_bounded(option[1], 0..=1500, "--spin-us")?;
                        max_spin = Some(std::time::Duration::from_micros(micros as u64));
                    }
                    b"--actors" if is_serve && actors.is_none() => {
                        actors = Some(parse_bounded(option[1], 1..=MAX_ACTORS, "--actors")?);
                    }
                    b"--messages" if is_serve && messages.is_none() => {
                        messages = Some(parse_bounded(
                            option[1],
                            1..=MAX_ENTRY_MESSAGES,
                            "--messages",
                        )?);
                    }
                    b"--requests" if is_serve && requests.is_none() => {
                        requests = Some(parse_bounded(
                            option[1],
                            1..=MAX_INGRESS_REQUESTS,
                            "--requests",
                        )?);
                    }
                    b"--entry-instances" if is_serve && entry_instances.is_none() => {
                        entry_instances = Some(parse_bounded(
                            option[1],
                            1..=MAX_ENTRY_INSTANCES,
                            "--entry-instances",
                        )?);
                    }
                    b"--http-mode" if is_serve && http_local.is_none() => {
                        http_local = Some(match option[1] {
                            b"local" => true,
                            b"split" => false,
                            _ => return Err("--http-mode must be split or local".into()),
                        });
                    }
                    b"--http-partition" if is_serve && !keyed => {
                        if option[1] != b"first-int" {
                            return Err("--http-partition must be first-int".into());
                        }
                        keyed = true;
                    }
                    b"--rpc" if is_serve && rpc.is_none() => {
                        let spec = std::str::from_utf8(option[1])
                            .map_err(|_| "--rpc requires a UTF-8 handler list")?;
                        rpc = Some(Box::from(spec));
                    }
                    b"--http-route" if is_serve && http_route.is_none() => {
                        let spec = std::str::from_utf8(option[1])
                            .map_err(|_| "--http-route requires a UTF-8 route")?;
                        http_route = Some(Box::from(spec));
                    }
                    b"--route-messages" if is_serve && route_messages.is_none() => {
                        route_messages = Some(parse_bounded(
                            option[1],
                            1..=MAX_ENTRY_MESSAGES,
                            "--route-messages",
                        )?);
                    }
                    b"--tcp" if is_serve && listen.is_none() => {
                        let addr = std::str::from_utf8(option[1])
                            .ok()
                            .and_then(|value| value.parse::<SocketAddr>().ok())
                            .ok_or("--tcp must be an <ip:port> socket address")?;
                        listen = Some(ListenEndpoint::Tcp(addr));
                    }
                    b"--http" if is_serve && listen.is_none() => {
                        let addr = std::str::from_utf8(option[1])
                            .ok()
                            .and_then(|value| value.parse::<SocketAddr>().ok())
                            .ok_or("--http must be an <ip:port> socket address")?;
                        listen = Some(ListenEndpoint::Http(addr));
                    }
                    b"--journal-dir"
                        if is_serve && journal_dir.is_none() && !option[1].is_empty() =>
                    {
                        journal_dir = Some(std::ffi::OsStr::from_bytes(option[1]).to_owned());
                    }
                    b"--native" | b"--port" if is_serve && host_io.len() < 16 => {
                        let spec = std::str::from_utf8(option[1])
                            .map_err(|_| "expected UTF-8 port configuration")?;
                        let prefix = if option[0] == b"--native" {
                            "native"
                        } else {
                            "port"
                        };
                        host_io.push(format!("{prefix}.{spec}"));
                    }
                    b"--host-io" if is_serve => {
                        let spec = std::str::from_utf8(option[1])
                            .map_err(|_| "--host-io requires a UTF-8 capability list")?;
                        for name in spec.split(',').map(str::trim) {
                            if !matches!(
                                name,
                                wings_runtime::TCP_IO_CAPABILITY
                                    | wings_runtime::TCP_LISTEN_CAPABILITY
                                    | "clock.now_ms"
                                    | "clock.monotonic_ms"
                                    | wings_runtime::LOG_CAPABILITY
                            ) {
                                return Err(format!(
                                    "unknown host I/O capability '{name}' (available: io.tcp, io.tcp.listen, clock.now_ms, clock.monotonic_ms, log.json)"
                                ));
                            }
                            if !host_io.iter().any(|seen| seen == name) {
                                host_io.push(name.to_owned());
                            }
                        }
                    }
                    _ => return Err("unknown or duplicate execution option".into()),
                }
            }
            if is_serve {
                if listen.is_none() && (max_connections.is_some() || idle_timeout.is_some()) {
                    return Err("connection limits require --tcp or --http".into());
                }
                if http_local.is_some() && !matches!(listen, Some(ListenEndpoint::Http(_))) {
                    return Err("--http-mode requires --http".into());
                }
                let local = http_local.unwrap_or(false);
                let workers = workers.unwrap_or(if local { 1 } else { 2 });
                if local && (reactors.is_some_and(|count| count != workers) || max_spin.is_some()) {
                    return Err(
                        "--http-mode local requires one reactor per worker and no --spin-us".into(),
                    );
                }
                let actors = actors.unwrap_or(DEFAULT_ACTORS);
                let entry_instances = entry_instances.unwrap_or(1);
                if route_messages.is_some() && !matches!(listen, Some(ListenEndpoint::Http(_))) {
                    return Err("--route-messages requires --http".into());
                }
                if keyed
                    && (!matches!(listen, Some(ListenEndpoint::Http(_))) || entry_instances < 2)
                {
                    return Err(
                        "--http-partition requires --http and multiple entry instances".into(),
                    );
                }
                if http_route.is_some() && !matches!(listen, Some(ListenEndpoint::Http(_))) {
                    return Err("--http-route requires --http".into());
                }
                if http_route.is_some() && entry_instances > 1 && !keyed {
                    return Err(
                        "multiple --http-route entries require --http-partition first-int".into(),
                    );
                }
                if entry_instances > workers {
                    return Err("--entry-instances must not exceed --workers".into());
                }
                if entry_instances > actors {
                    return Err("--entry-instances must not exceed --actors".into());
                }
                if let Some(count) = reactors {
                    if listen.is_none() || !(entry_instances..=workers).contains(&count) {
                        return Err("--reactors requires --tcp or --http and a count between --entry-instances and --workers".into());
                    }
                }
                Command::Serve {
                    application: match embedded {
                        Some(data) => Application::Embedded(data),
                        None => {
                            Application::Directory(std::ffi::OsStr::from_bytes(values[2]).into())
                        }
                    },
                    workers: workers as u8,
                    max_spin: max_spin.unwrap_or_else(|| match listen {
                        Some(ListenEndpoint::Http(_)) if local => std::time::Duration::ZERO,
                        Some(ListenEndpoint::Http(_)) => std::time::Duration::from_micros(8),
                        _ => wings_runtime::SchedulerConfig::default().max_spin,
                    }),
                    max_steps: steps.unwrap_or(DEFAULT_MAX_STEPS),
                    heap_records,
                    actors,
                    messages: messages.unwrap_or(DEFAULT_ENTRY_MESSAGES),
                    requests: requests.unwrap_or(DEFAULT_INGRESS_REQUESTS),
                    entry_instances,
                    rpc,
                    http_route,
                    route_messages,
                    listen: listen.map(|endpoint| Network {
                        endpoint,
                        reactors: reactors.unwrap_or(workers) as u8,
                        connections: ConnectionLimits::new(max_connections, idle_timeout),
                        local,
                        keyed,
                    }),
                    inbound_max_sockets: inbound_max_sockets
                        .unwrap_or(wings_runtime::DEFAULT_INBOUND_MAX_SOCKETS),
                    io_workers: io_workers.unwrap_or(1) as u8,
                    host_io,
                    journal_dir,
                }
            } else {
                Command::Run {
                    directory: std::ffi::OsStr::from_bytes(values[2]).to_os_string(),
                    max_steps: steps.unwrap_or(DEFAULT_MAX_STEPS),
                    heap_records,
                }
            }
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

fn native() -> Result<Arguments<'static>, String> {
    let (count, pointers) = platform::raw();
    unsafe { Arguments::from_raw(count, pointers) }
}

fn parse_bounded(
    raw: &[u8],
    range: std::ops::RangeInclusive<usize>,
    name: &str,
) -> Result<usize, String> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| range.contains(value))
        .ok_or_else(|| format!("{name} must be within {}..={}", range.start(), range.end()))
}

impl<'argument> Arguments<'argument> {
    unsafe fn from_raw(
        count: libc::c_int,
        pointers: *const *const libc::c_char,
    ) -> Result<Self, String> {
        if count < 1 || count as usize > MAX_ARGUMENTS + 1 {
            return Err("invalid CLI argument count".into());
        }
        if pointers.is_null() {
            return Err("CLI argument pointers unavailable".into());
        }
        let mut arguments = Self {
            values: [&[]; MAX_ARGUMENTS],
            length: count as usize - 1,
        };
        let mut remaining = MAX_BYTES;
        for index in 0..arguments.length {
            let pointer = unsafe { pointers.add(index + 1).read() };
            if pointer.is_null() {
                return Err("CLI argument pointer unavailable".into());
            }
            let mut length = 0;
            loop {
                if length == remaining {
                    return Err("CLI arguments exceed 16 KiB".into());
                }
                if unsafe { pointer.add(length).read() } == 0 {
                    break;
                }
                length += 1;
            }
            arguments.values[index] = unsafe { std::slice::from_raw_parts(pointer.cast(), length) };
            remaining -= length + 1;
        }
        Ok(arguments)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    pub fn raw() -> (libc::c_int, *const *const libc::c_char) {
        unsafe { (libc::_NSGetArgc().read(), libc::_NSGetArgv().read().cast()) }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod platform {
    use std::ptr;
    use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

    static COUNT: AtomicI32 = AtomicI32::new(0);
    static POINTERS: AtomicPtr<*const libc::c_char> = AtomicPtr::new(ptr::null_mut());

    #[used]
    #[unsafe(link_section = ".init_array.00100")]
    static ARGUMENTS: extern "C" fn(
        libc::c_int,
        *const *const libc::c_char,
        *const *const libc::c_char,
    ) = capture;

    extern "C" fn capture(
        count: libc::c_int,
        pointers: *const *const libc::c_char,
        _environment: *const *const libc::c_char,
    ) {
        POINTERS.store(pointers.cast_mut(), Ordering::Relaxed);
        COUNT.store(count, Ordering::Relaxed);
    }

    pub fn raw() -> (libc::c_int, *const *const libc::c_char) {
        (
            COUNT.load(Ordering::Relaxed),
            POINTERS.load(Ordering::Relaxed).cast_const(),
        )
    }
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
compile_error!("bounded CLI startup arguments require macOS or Linux glibc");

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
        Startup::read(account, None, || unsafe {
            Arguments::from_raw(pointers.len() as libc::c_int, pointers.as_ptr())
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
                b"1024",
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
                    assert_eq!(*heap_records, Some(1024));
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
                vec![b"0".as_slice(), b"1025", b"-1", b"", b"\xff"],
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
            assert!(unsafe { Arguments::from_raw(count, std::ptr::null()) }.is_err());
        }
        assert!(unsafe { Arguments::from_raw(1, std::ptr::null()) }.is_err());
        assert!(
            unsafe { Arguments::from_raw(2, [std::ptr::null(), std::ptr::null()].as_ptr()) }
                .is_err()
        );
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
}
