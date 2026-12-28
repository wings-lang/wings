//! Zero-overhead system profiler instrumentation (`kdebug_signpost` on macOS,
//! `ftrace` `trace_marker` on Linux).
//!
//! Disabled by default. When disabled, each span site performs a single
//! relaxed `AtomicBool` load and skips all OS calls and formatting. Enable at
//! runtime via `WINGS_PROFILER=1` (initialized once at scheduler/reactor start)
//! or programmatically via [`set_enabled`].

use std::sync::Once;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

static PROFILER_ENABLED: AtomicBool = AtomicBool::new(false);
static ENV_INIT: Once = Once::new();
#[cfg(test)]
static TEST_SPAN_COUNT: AtomicU64 = AtomicU64::new(0);

/// Kernel timeline span categories for hot runtime paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum SpanKind {
    WorkerClaim = 1,
    ActorGc = 2,
    SafepointPreempt = 3,
    ReactorPoll = 4,
}

impl SpanKind {
    #[cfg(target_os = "linux")]
    #[inline]
    const fn ftrace_name(self) -> &'static [u8] {
        match self {
            Self::WorkerClaim => b"wings_worker_claim",
            Self::ActorGc => b"wings_actor_gc",
            Self::SafepointPreempt => b"wings_safepoint_preempt",
            Self::ReactorPoll => b"wings_reactor_poll",
        }
    }
}

/// Initializes profiler state once from `WINGS_PROFILER` (`1` / `true` / `on`).
#[inline]
pub(crate) fn init_from_env() {
    ENV_INIT.call_once(|| {
        if let Ok(value) = std::env::var("WINGS_PROFILER") {
            let enabled = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            );
            if enabled {
                PROFILER_ENABLED.store(true, Ordering::Relaxed);
            }
        }
    });
}

/// Returns whether system profiler spans are currently enabled.
#[inline(always)]
pub fn is_enabled() -> bool {
    PROFILER_ENABLED.load(Ordering::Relaxed)
}

/// Enables or disables system profiler span emission.
pub fn set_enabled(enabled: bool) {
    PROFILER_ENABLED.store(enabled, Ordering::Relaxed);
}

/// RAII span guard that emits begin/end markers only when profiling is enabled.
pub(crate) struct SpanGuard {
    kind: SpanKind,
    active: bool,
}

impl SpanGuard {
    #[inline(always)]
    pub(crate) fn enter(kind: SpanKind) -> Self {
        if !is_enabled() {
            return Self {
                kind,
                active: false,
            };
        }
        Self::enter_slow(kind)
    }

    #[cold]
    #[inline(never)]
    fn enter_slow(kind: SpanKind) -> Self {
        #[cfg(test)]
        TEST_SPAN_COUNT.fetch_add(1, Ordering::Relaxed);
        platform::begin(kind);
        Self { kind, active: true }
    }
}

impl Drop for SpanGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.active {
            Self::exit_slow(self.kind);
        }
    }
}

impl SpanGuard {
    #[cold]
    #[inline(never)]
    fn exit_slow(kind: SpanKind) {
        platform::end(kind);
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::SpanKind;

    unsafe extern "C" {
        fn kdebug_signpost_start(
            code: u32,
            arg1: usize,
            arg2: usize,
            arg3: usize,
            arg4: usize,
        ) -> libc::c_int;
        fn kdebug_signpost_end(
            code: u32,
            arg1: usize,
            arg2: usize,
            arg3: usize,
            arg4: usize,
        ) -> libc::c_int;
    }

    // Base code in the kdebug user signpost range (0..16383).
    const SIGNPOST_BASE: u32 = 0x1000;

    #[inline]
    pub(super) fn begin(kind: SpanKind) {
        // SAFETY: `kdebug_signpost_start` accepts integer codes/args with no pointer arguments.
        unsafe {
            let _ = kdebug_signpost_start(SIGNPOST_BASE + kind as u32, 0, 0, 0, 0);
        }
    }

    #[inline]
    pub(super) fn end(kind: SpanKind) {
        // SAFETY: `kdebug_signpost_end` accepts integer codes/args with no pointer arguments.
        unsafe {
            let _ = kdebug_signpost_end(SIGNPOST_BASE + kind as u32, 0, 0, 0, 0);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::SpanKind;
    use std::sync::OnceLock;

    static TRACE_MARKER_FD: OnceLock<Option<libc::c_int>> = OnceLock::new();

    fn trace_marker_fd() -> Option<libc::c_int> {
        *TRACE_MARKER_FD.get_or_init(|| {
            for path in [
                c"/sys/kernel/tracing/trace_marker",
                c"/sys/kernel/debug/tracing/trace_marker",
            ] {
                // SAFETY: `path` is a static NUL-terminated `CStr`; flags require no mode argument.
                let fd = unsafe {
                    libc::open(
                        path.as_ptr(),
                        libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
                    )
                };
                if fd >= 0 {
                    return Some(fd);
                }
            }
            None
        })
    }

    fn write_pid(buf: &mut [u8], mut offset: usize) -> usize {
        // SAFETY: `getpid()` has no pointer arguments or preconditions.
        let mut pid = unsafe { libc::getpid() } as u64;
        let mut digits = [0u8; 20];
        let mut count = 0usize;
        if pid == 0 {
            digits[0] = b'0';
            count = 1;
        } else {
            while pid > 0 {
                digits[count] = b'0' + (pid % 10) as u8;
                pid /= 10;
                count += 1;
            }
        }
        for i in (0..count).rev() {
            buf[offset] = digits[i];
            offset += 1;
        }
        offset
    }

    #[inline]
    pub(super) fn begin(kind: SpanKind) {
        let Some(fd) = trace_marker_fd() else {
            return;
        };
        let mut buf = [0u8; 64];
        buf[0] = b'B';
        buf[1] = b'|';
        let mut len = write_pid(&mut buf, 2);
        buf[len] = b'|';
        len += 1;
        let name = kind.ftrace_name();
        let end = (len + name.len()).min(buf.len() - 1);
        buf[len..end].copy_from_slice(&name[..end - len]);
        buf[end] = b'\n';
        // SAFETY: `fd` is the process-lifetime `trace_marker` fd and `end + 1 <= buf.len()`.
        let _ = unsafe { libc::write(fd, buf.as_ptr().cast(), end + 1) };
    }

    #[inline]
    pub(super) fn end(_kind: SpanKind) {
        let Some(fd) = trace_marker_fd() else {
            return;
        };
        let mut buf = [0u8; 32];
        buf[0] = b'E';
        buf[1] = b'|';
        let len = write_pid(&mut buf, 2);
        buf[len] = b'\n';
        // SAFETY: `fd` is the process-lifetime `trace_marker` fd and `len + 1 <= buf.len()`.
        let _ = unsafe { libc::write(fd, buf.as_ptr().cast(), len + 1) };
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::SpanKind;

    #[inline]
    pub(super) fn begin(_kind: SpanKind) {}

    #[inline]
    pub(super) fn end(_kind: SpanKind) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_guard_is_noop_and_enabled_guard_emits_spans() {
        set_enabled(false);
        let before = TEST_SPAN_COUNT.load(Ordering::Relaxed);
        {
            let _g = SpanGuard::enter(SpanKind::WorkerClaim);
            assert!(!_g.active);
        }
        assert_eq!(TEST_SPAN_COUNT.load(Ordering::Relaxed), before);

        set_enabled(true);
        {
            let _g1 = SpanGuard::enter(SpanKind::WorkerClaim);
            let _g2 = SpanGuard::enter(SpanKind::ActorGc);
            let _g3 = SpanGuard::enter(SpanKind::SafepointPreempt);
            let _g4 = SpanGuard::enter(SpanKind::ReactorPoll);
            assert!(_g1.active && _g2.active && _g3.active && _g4.active);
        }
        assert!(TEST_SPAN_COUNT.load(Ordering::Relaxed) >= before + 4);
        set_enabled(false);
    }
}
