use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

pub(super) const TOKEN_LISTENER: usize = usize::MAX;
pub(super) const TOKEN_REPLY_WAKE: usize = usize::MAX - 1;
pub(super) const TOKEN_SIGNAL_WAKE: usize = usize::MAX - 2;

#[derive(Clone, Copy, Debug)]
pub(super) struct PollerEvent {
    pub(super) token: usize,
    pub(super) readable: bool,
    pub(super) writable: bool,
    pub(super) error: bool,
    pub(super) hangup: bool,
}

pub(super) const MAX_BATCH_EVENTS: usize = 128;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
mod imp {
    use super::*;

    pub(in crate::cli::serve) struct ReactorPoller {
        kq: OwnedFd,
        changes: Vec<libc::kevent>,
        raw_events: Box<[libc::kevent; MAX_BATCH_EVENTS]>,
    }

    impl ReactorPoller {
        pub(in crate::cli::serve) fn new() -> Result<Self, String> {
            // SAFETY: `kqueue()` takes no pointers and returns a new fd or -1.
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return Err(format!(
                    "failed to create kqueue: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: `fd >= 0` is a freshly created, exclusively owned kqueue descriptor.
            let kq = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: `kq` is a live owned descriptor; sets `FD_CLOEXEC`.
            unsafe {
                let flags = libc::fcntl(kq.as_raw_fd(), libc::F_GETFD);
                if flags >= 0 {
                    let _ = libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
            let zero_ev = libc::kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            Ok(Self {
                kq,
                changes: Vec::with_capacity(64),
                raw_events: Box::new([zero_ev; MAX_BATCH_EVENTS]),
            })
        }

        pub(in crate::cli::serve) fn register_fixed(&mut self, fd: RawFd, token: usize) {
            self.push_change(fd, libc::EVFILT_READ, libc::EV_ADD, token);
        }

        pub(in crate::cli::serve) fn register_conn(&mut self, fd: RawFd, token: usize) -> bool {
            self.push_change(fd, libc::EVFILT_READ, libc::EV_ADD, token);
            true
        }

        pub(in crate::cli::serve) fn update_conn(
            &mut self,
            fd: RawFd,
            token: usize,
            cur_read: bool,
            cur_write: bool,
            want_read: bool,
            want_write: bool,
        ) {
            if cur_read != want_read {
                let flags = if want_read {
                    libc::EV_ADD
                } else {
                    libc::EV_DELETE
                };
                self.push_change(fd, libc::EVFILT_READ, flags, token);
            }
            if cur_write != want_write {
                let flags = if want_write {
                    libc::EV_ADD
                } else {
                    libc::EV_DELETE
                };
                self.push_change(fd, libc::EVFILT_WRITE, flags, token);
            }
        }

        pub(in crate::cli::serve) fn remove_conn(&mut self, fd: RawFd) {
            let ident = fd as libc::uintptr_t;
            self.changes.retain(|ev| ev.ident != ident);
        }

        pub(in crate::cli::serve) fn wait(
            &mut self,
            timeout: Duration,
            out: &mut Vec<PollerEvent>,
        ) {
            out.clear();
            let ts = libc::timespec {
                tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
                tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
            };
            let nchanges = self.changes.len().min(libc::c_int::MAX as usize) as libc::c_int;
            let change_ptr = if nchanges == 0 {
                std::ptr::null()
            } else {
                self.changes.as_ptr()
            };
            // SAFETY: `change_ptr` is null or valid for `nchanges` entries, `raw_events` holds
            // `MAX_BATCH_EVENTS` entries, and `&ts` is a valid `timespec`.
            let ready = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    change_ptr,
                    nchanges,
                    self.raw_events.as_mut_ptr(),
                    MAX_BATCH_EVENTS as libc::c_int,
                    &ts,
                )
            };
            if ready < 0 {
                // Keep pending changes on EINTR/EINVAL (kevent did not consume
                // changelist); clear them on other errors (e.g. EBADF) so a bad
                // change cannot spin the reactor forever.
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted
                    && err.raw_os_error() != Some(libc::EINVAL)
                {
                    self.changes.clear();
                }
                return;
            }
            self.changes.clear();
            if ready == 0 {
                return;
            }
            for ev in &self.raw_events[..ready as usize] {
                let error = (ev.flags & libc::EV_ERROR) != 0;
                let readable = ev.filter == libc::EVFILT_READ;
                let writable = ev.filter == libc::EVFILT_WRITE;
                if readable || writable {
                    out.push(PollerEvent {
                        token: ev.udata as usize,
                        readable,
                        writable,
                        error,
                        hangup: ev.flags & libc::EV_EOF != 0,
                    });
                }
            }
        }

        #[inline]
        fn push_change(&mut self, fd: RawFd, filter: i16, flags: u16, token: usize) {
            self.changes.push(libc::kevent {
                ident: fd as libc::uintptr_t,
                filter,
                flags,
                fflags: 0,
                data: 0,
                udata: token as *mut libc::c_void,
            });
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::*;

    pub(in crate::cli::serve) struct ReactorPoller {
        epfd: OwnedFd,
        raw_events: Box<[libc::epoll_event; MAX_BATCH_EVENTS]>,
    }

    impl ReactorPoller {
        pub(in crate::cli::serve) fn new() -> Result<Self, String> {
            // SAFETY: `epoll_create1` takes only flags and returns a new fd or -1.
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if fd < 0 {
                return Err(format!(
                    "failed to create epoll: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: `fd >= 0` is a freshly created, exclusively owned epoll descriptor.
            let epfd = unsafe { OwnedFd::from_raw_fd(fd) };
            let zero_ev = libc::epoll_event { events: 0, u64: 0 };
            Ok(Self {
                epfd,
                raw_events: Box::new([zero_ev; MAX_BATCH_EVENTS]),
            })
        }

        pub(in crate::cli::serve) fn register_fixed(&mut self, fd: RawFd, token: usize) {
            self.ctl(libc::EPOLL_CTL_ADD, fd, libc::EPOLLIN as u32, token);
        }

        pub(in crate::cli::serve) fn register_conn(&mut self, fd: RawFd, token: usize) -> bool {
            let mask = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
            self.ctl(libc::EPOLL_CTL_ADD, fd, mask, token)
        }

        pub(in crate::cli::serve) fn update_conn(
            &mut self,
            fd: RawFd,
            token: usize,
            cur_read: bool,
            cur_write: bool,
            want_read: bool,
            want_write: bool,
        ) {
            if cur_read == want_read && cur_write == want_write {
                return;
            }
            let mut mask = 0u32;
            if want_read {
                mask |= (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
            }
            if want_write {
                mask |= libc::EPOLLOUT as u32;
            }
            self.ctl(libc::EPOLL_CTL_MOD, fd, mask, token);
        }

        pub(in crate::cli::serve) fn remove_conn(&mut self, fd: RawFd) {
            // SAFETY: `self.epfd` is a valid epoll fd; Linux `EPOLL_CTL_DEL` ignores a null event pointer.
            unsafe {
                let _ = libc::epoll_ctl(
                    self.epfd.as_raw_fd(),
                    libc::EPOLL_CTL_DEL,
                    fd,
                    std::ptr::null_mut(),
                );
            }
        }

        pub(in crate::cli::serve) fn wait(
            &mut self,
            timeout: Duration,
            out: &mut Vec<PollerEvent>,
        ) {
            out.clear();
            let timeout_ms = libc::c_int::try_from(timeout.as_nanos().div_ceil(1_000_000))
                .unwrap_or(libc::c_int::MAX);
            // SAFETY: `self.epfd` is live and `self.raw_events` is valid for `MAX_BATCH_EVENTS` writes.
            let ready = unsafe {
                libc::epoll_wait(
                    self.epfd.as_raw_fd(),
                    self.raw_events.as_mut_ptr(),
                    MAX_BATCH_EVENTS as libc::c_int,
                    timeout_ms,
                )
            };
            if ready <= 0 {
                return;
            }
            for ev in &self.raw_events[..ready as usize] {
                let flags = ev.events;
                let hup = (flags & (libc::EPOLLHUP | libc::EPOLLRDHUP) as u32) != 0;
                let readable = (flags & libc::EPOLLIN as u32) != 0 || hup;
                let writable = (flags & libc::EPOLLOUT as u32) != 0;
                let error = (flags & libc::EPOLLERR as u32) != 0 && !readable && !writable;
                out.push(PollerEvent {
                    token: ev.u64 as usize,
                    readable,
                    writable,
                    error,
                    hangup: hup,
                });
            }
        }

        #[inline]
        fn ctl(&self, op: libc::c_int, fd: RawFd, events: u32, token: usize) -> bool {
            let mut ev = libc::epoll_event {
                events,
                u64: token as u64,
            };
            // SAFETY: `self.epfd` is live and `&mut ev` points to a valid `epoll_event`.
            unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), op, fd, &mut ev) == 0 }
        }
    }
}

pub(super) use imp::ReactorPoller;
