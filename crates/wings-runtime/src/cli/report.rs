use std::fmt;
use std::fs::File;
use std::io::{self, Write};

use wings_runtime::{Reservation, ResourceAccount, ResourceLevel, Resources};

use super::args::{APP_USAGE, USAGE};
use super::io::duplicate;

const REPORT_BYTES: u64 = 8 << 10;
const MAX_DIAGNOSTIC: usize = 4096;
const TRUNCATED: &[u8] = b"... [truncated]";
const HELP: &[u8] = b"\n\nWings Runtime executes native code for this host. Use only trusted builds; the runtime is not a sandbox. Reads bounded JSON lines from stdin. Each handler defaults to 1000000 execution steps. The default logical byte limit is 16 MiB per runtime, tenant, and process. Startup arguments are limited to 16 KiB including terminators, excluding the executable name.\n";

pub struct Reporter {
    buffer: Diagnostic,
    output: File,
    _charge: Reservation,
}

struct Diagnostic {
    bytes: [u8; MAX_DIAGNOSTIC],
    length: usize,
    truncated: bool,
}

impl Reporter {
    pub fn new(runtime: &ResourceAccount) -> Result<Self, String> {
        Self::open(runtime, || duplicate(libc::STDERR_FILENO))
    }

    fn open(
        runtime: &ResourceAccount,
        output: impl FnOnce() -> io::Result<File>,
    ) -> Result<Self, String> {
        if runtime.level() != ResourceLevel::Runtime {
            return Err("CLI reporting requires a runtime resource account".into());
        }
        let charge = runtime.reserve(Resources {
            bytes: REPORT_BYTES,
            ..Resources::default()
        })?;
        let output = output().map_err(|error| format!("CLI stderr: {error}"))?;
        Ok(Self {
            buffer: Diagnostic::new(),
            output,
            _charge: charge,
        })
    }

    pub fn report(&mut self, arguments: fmt::Arguments<'_>) {
        let bytes = self.buffer.format(arguments);
        let _ = self.output.write_all(bytes);
    }

    pub fn help(&self, embedded: bool) -> io::Result<()> {
        let mut output = duplicate(libc::STDOUT_FILENO)?;
        if embedded {
            return writeln!(
                output,
                "{APP_USAGE}\n\nReads JSON lines from stdin by default."
            );
        }
        write_help(&mut output)
    }
}

fn write_help(output: &mut impl Write) -> io::Result<()> {
    output.write_all(USAGE.as_bytes())?;
    output.write_all(HELP)
}

pub fn startup_failed() {
    let bytes = b"wings-runtime: startup resource or diagnostic initialization failed\n";
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: `bytes[written..]` is a valid static byte slice of `bytes.len() - written` bytes.
        let count = unsafe {
            libc::write(
                libc::STDERR_FILENO,
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };
        if count > 0 {
            written += count as usize;
        } else if count == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
}

impl Diagnostic {
    fn new() -> Self {
        Self {
            bytes: [0; MAX_DIAGNOSTIC],
            length: 0,
            truncated: false,
        }
    }

    fn format(&mut self, arguments: fmt::Arguments<'_>) -> &[u8] {
        self.length = 0;
        self.truncated = false;
        let _ = fmt::write(self, arguments);
        if self.truncated {
            self.bytes[self.length..self.length + TRUNCATED.len()].copy_from_slice(TRUNCATED);
            self.length += TRUNCATED.len();
        }
        self.bytes[self.length] = b'\n';
        self.length += 1;
        &self.bytes[..self.length]
    }
}

impl fmt::Write for Diagnostic {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let available = MAX_DIAGNOSTIC - TRUNCATED.len() - 1 - self.length;
        let mut length = value.len().min(available);
        while !value.is_char_boundary(length) {
            length -= 1;
        }
        self.bytes[self.length..self.length + length].copy_from_slice(&value.as_bytes()[..length]);
        self.length += length;
        if length != value.len() {
            self.truncated = true;
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Read;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    fn bytes(amount: u64) -> Resources {
        Resources {
            bytes: amount,
            ..Resources::default()
        }
    }

    fn null() -> io::Result<File> {
        File::options().read(true).write(true).open("/dev/null")
    }

    #[test]
    fn fixed_report_storage_fits_admission() {
        assert!(std::mem::size_of::<Reporter>() + 512 <= REPORT_BYTES as usize);
    }

    #[test]
    fn root_admission_precedes_open_and_exact_budget_cleans_up() {
        let runtime = ResourceAccount::runtime_accounted(bytes(1 << 20)).unwrap();
        let baseline = runtime.used();
        let tenant = runtime.tenant_accounted(bytes(1 << 19)).unwrap();
        let account = tenant.process_accounted(bytes(1 << 18)).unwrap();
        for invalid in [&tenant, &account] {
            assert!(Reporter::open(invalid, || panic!("opened stderr")).is_err());
        }
        drop((account, tenant));
        assert_eq!(runtime.used(), baseline);
        for remaining in [0, REPORT_BYTES - 1, REPORT_BYTES] {
            let fill = runtime
                .reserve(bytes(
                    runtime.limit().bytes - runtime.used().bytes - remaining,
                ))
                .unwrap();
            let before = runtime.used();
            let opened = Cell::new(false);
            let result = Reporter::open(&runtime, || {
                opened.set(true);
                null()
            });
            if remaining < REPORT_BYTES {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .contains("resource_exhausted at Runtime account")
                );
                assert!(!opened.get());
            } else {
                let reporter = result.unwrap();
                assert!(opened.get());
                assert_eq!(reporter._charge.amount(), bytes(REPORT_BYTES));
                assert_eq!(runtime.used().bytes, runtime.limit().bytes);
                drop(reporter);
            }
            assert_eq!(runtime.used(), before);
            drop(fill);
            assert_eq!(runtime.used(), baseline);
        }
        assert!(
            Reporter::open(&runtime, || Err(io::Error::from_raw_os_error(libc::EMFILE))).is_err()
        );
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn diagnostics_reuse_fixed_storage_and_truncate_at_utf8_boundaries() {
        let mut buffer = Diagnostic::new();
        let storage = buffer.bytes.as_ptr();
        let body_limit = MAX_DIAGNOSTIC - TRUNCATED.len() - 1;
        for value in [
            "plain".to_owned(),
            "x".repeat(body_limit),
            "é🦀".repeat(MAX_DIAGNOSTIC),
        ] {
            let result = buffer.format(format_args!("{value}"));
            assert!(result.len() <= MAX_DIAGNOSTIC && result.ends_with(b"\n"));
            assert!(std::str::from_utf8(result).is_ok());
            if value.len() <= body_limit {
                assert_eq!(result, format!("{value}\n").as_bytes());
            } else {
                assert!(result.ends_with(b"... [truncated]\n"));
            }
            assert_eq!(buffer.bytes.as_ptr(), storage);
        }
        let prefix = "x".repeat(body_limit - 1);
        assert!(
            buffer
                .format(format_args!("{prefix}é"))
                .ends_with(b"... [truncated]\n")
        );
        assert_eq!(buffer.format(format_args!("next {}", 7)), b"next 7\n");
    }

    #[test]
    fn reporter_writes_without_flush_closes_copy_and_ignores_broken_diagnostic_output() {
        let runtime = ResourceAccount::runtime_accounted(bytes(1 << 20)).unwrap();
        let baseline = runtime.used();
        let (mut peer, original) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let output = duplicate(original.as_raw_fd()).unwrap();
        let mut reporter = Reporter::open(&runtime, || Ok(output)).unwrap();
        reporter.report(format_args!("wings-runtime: error {}", 7));
        const EXPECTED: &[u8] = b"wings-runtime: error 7\n";
        let mut received = [0; EXPECTED.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, EXPECTED);
        drop(reporter);
        assert_eq!(runtime.used(), baseline);
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(original);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        let (peer, output) = UnixStream::pair().unwrap();
        let mut reporter =
            Reporter::open(&runtime, || Ok(File::from(OwnedFd::from(output)))).unwrap();
        drop(peer);
        reporter.report(format_args!("broken"));
        assert_eq!(runtime.used().bytes, baseline.bytes + REPORT_BYTES);
        drop(reporter);
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn help_write_failure_is_returned_without_panicking() {
        let (peer, output) = UnixStream::pair().unwrap();
        drop(peer);
        let mut output = File::from(OwnedFd::from(output));
        assert_eq!(
            write_help(&mut output).unwrap_err().raw_os_error(),
            Some(libc::EPIPE)
        );
        let mut output = Vec::new();
        write_help(&mut output).unwrap();
        assert!(output.starts_with(USAGE.as_bytes()) && output.ends_with(b"\n"));
        assert!(output.len() < MAX_DIAGNOSTIC);
    }
}
