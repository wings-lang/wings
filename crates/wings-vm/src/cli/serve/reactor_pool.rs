use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use super::poller::{ConnSlab, ReactorPoller};
use super::reactor::{MAX_REACTOR_CONNECTIONS, ReactorConn, run_reactor_shard};
use super::*;
use cli::args::{ListenEndpoint, Network};

const REACTOR_THREAD_STACK: usize = 512 << 10;

pub(super) fn reply_wait_timeout(
    handle: &SchedulerHandle,
    pipe: bool,
    pending: bool,
    limit: Duration,
) -> Duration {
    if pipe && !handle.arm_reactor_wait() {
        Duration::ZERO
    } else if !pipe && pending {
        limit.min(Duration::from_millis(1))
    } else {
        limit
    }
}

/// Binds reactor shard `shard` to one entry instance for the shard's lifetime.
#[inline]
pub(super) fn entry_for_shard<T>(entries: &[T], shard: u8) -> &T {
    &entries[usize::from(shard) % entries.len()]
}

pub(super) struct ActiveConnTicket(Arc<AtomicUsize>);

impl ActiveConnTicket {
    pub(super) fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        while cur < limit {
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => cur = actual,
            }
        }
        None
    }
}

impl Drop for ActiveConnTicket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct ReplyWakePipe<'a> {
    pub(super) shard: usize,
    pub(super) read_fd: libc::c_int,
    pub(super) write_fd: libc::c_int,
    handle: &'a SchedulerHandle,
}

impl<'a> ReplyWakePipe<'a> {
    pub(super) fn install_shard(handle: &'a SchedulerHandle, shard: usize) -> Option<Self> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for &fd in &fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
        }
        handle.set_reply_wake_fd_shard(shard, fds[1]);
        Some(Self {
            shard,
            read_fd: fds[0],
            write_fd: fds[1],
            handle,
        })
    }

    pub(super) fn begin_poll(&self, ready: bool) {
        if ready {
            self.drain();
        }
        self.handle.ack_reply_wake_shard(self.shard);
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < buf.len() as isize {
                break;
            }
        }
    }
}

impl Drop for ReplyWakePipe<'_> {
    fn drop(&mut self) {
        self.handle.set_reply_wake_fd_shard(self.shard, -1);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

pub(super) struct HandoffQueue {
    incoming: Mutex<Vec<ReactorConn>>,
    shard: usize,
    handle: SchedulerHandle,
}

impl HandoffQueue {
    fn new(shard: usize, handle: &SchedulerHandle) -> Arc<Self> {
        Arc::new(Self {
            incoming: Mutex::new(Vec::new()),
            shard,
            handle: handle.clone(),
        })
    }

    pub(super) fn push_and_wake(&self, conn: ReactorConn) {
        self.incoming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(conn);
        self.wake();
    }

    pub(super) fn wake(&self) {
        self.handle.notify_reactor_shard(self.shard);
    }

    pub(super) fn drain_into(&self, out: &mut Vec<ReactorConn>) {
        let mut guard = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
        out.append(&mut *guard);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor(
    network: Network,
    app_tenant: &ResourceAccount,
    entry: ShardEntry<'_>,
    supervisor: &mut SchedulerSupervisor,
    local: Option<&mut wings_vm::LocalWorker>,
    max_steps: u64,
) -> Result<(), String> {
    let (protocol, addr) = match network.endpoint {
        ListenEndpoint::Tcp(addr) => (ServeProtocol::Tcp, addr),
        ListenEndpoint::Http(addr) => (ServeProtocol::Http, addr),
    };
    let listener = TcpListener::bind(addr)
        .map_err(|e| format!("failed to bind {} {addr}: {e}", protocol.label()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure {} listener: {e}", protocol.label()))?;
    let signal_guard = ShutdownSignalGuard::install();
    let handle = supervisor.handle();
    serve_reactor_on_listener(
        protocol,
        listener,
        network.reactors,
        &SHUTDOWN_REQUESTED,
        Some(signal_guard.wake_fd()),
        app_tenant,
        Some((entry, supervisor)),
        local,
        &handle,
        max_steps,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor_on_listener(
    protocol: ServeProtocol,
    listener: TcpListener,
    desired_shards: usize,
    stop_flag: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entries: Option<(ShardEntry<'_>, &mut SchedulerSupervisor)>,
    mut local: Option<&mut wings_vm::LocalWorker>,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let (entry, supervisor) = entries.unzip();
    let adapter_account = app_tenant.process_accounted(Resources {
        bytes: CONNECTION_QUOTA_BYTES,
        ..Resources::default()
    })?;
    let adapter = cli::Adapter::new(&adapter_account)?;
    let reply_wake_0 = ReplyWakePipe::install_shard(handle, 0);
    if local.is_some() && (desired_shards != 1 || reply_wake_0.is_none()) {
        return Err("local HTTP requires one reactor with a wake pipe".into());
    }

    let active_conns = Arc::new(AtomicUsize::new(0));
    let shard_stop = AtomicBool::new(false);

    thread::scope(|scope| -> Result<(), String> {
        let mut handoff_tx: Vec<Arc<HandoffQueue>> = Vec::new();
        let mut worker_handles = Vec::new();

        for shard_idx in 1..desired_shards {
            let Ok(worker_account) = app_tenant.process_accounted(Resources {
                bytes: CONNECTION_QUOTA_BYTES + (REACTOR_THREAD_STACK + 65536) as u64,
                ..Resources::default()
            }) else {
                break;
            };
            let Ok(stack_charge) = worker_account.reserve(Resources {
                bytes: (REACTOR_THREAD_STACK + 65536) as u64,
                ..Resources::default()
            }) else {
                break;
            };
            let Ok(worker_adapter) = cli::Adapter::new(&worker_account) else {
                break;
            };
            let Some(worker_wake) = ReplyWakePipe::install_shard(handle, shard_idx) else {
                break;
            };
            let queue = HandoffQueue::new(shard_idx, handle);
            let queue_rx = Arc::clone(&queue);
            let active_clone = Arc::clone(&active_conns);
            let shard_stop_ref = &shard_stop;

            let spawned = thread::Builder::new()
                .name(format!("wings-reactor-{shard_idx}"))
                .stack_size(REACTOR_THREAD_STACK)
                .spawn_scoped(scope, move || {
                    let _account = worker_account;
                    let _stack = stack_charge;
                    let wake = worker_wake;
                    let _ = run_reactor_shard(
                        shard_idx as u8,
                        protocol,
                        None,
                        Some(&queue_rx),
                        &[],
                        &active_clone,
                        stop_flag,
                        shard_stop_ref,
                        None,
                        app_tenant,
                        entry.map(|entry| entry.for_shard(shard_idx as u8)),
                        None,
                        handle,
                        max_steps,
                        &worker_adapter,
                        Some(&wake),
                        None,
                    );
                });
            match spawned {
                Ok(join_handle) => {
                    handoff_tx.push(queue);
                    worker_handles.push(join_handle);
                }
                Err(_) => break,
            }
        }

        let res = (|| {
            if handoff_tx.len() + 1 != desired_shards {
                return Err(format!("could not start {desired_shards} network reactors"));
            }
            if entry.is_some() {
                let local_addr = listener.local_addr().map_err(|e| e.to_string())?;
                announce_listening(protocol.scheme(), local_addr)?;
            }
            run_reactor_shard(
                0,
                protocol,
                Some(&listener),
                None,
                &handoff_tx,
                &active_conns,
                stop_flag,
                &shard_stop,
                wake_fd,
                app_tenant,
                entry,
                supervisor,
                handle,
                max_steps,
                &adapter,
                reply_wake_0.as_ref(),
                local.as_deref_mut(),
            )
        })();

        shard_stop.store(true, Ordering::Release);
        for tx in &handoff_tx {
            tx.wake();
        }
        for join_handle in worker_handles {
            let _ = join_handle.join();
        }
        res?;

        let timeout = GRACEFUL_DRAIN_TIMEOUT.min(Duration::from_millis(250));
        let report = if let Some(worker) = local {
            worker.drain(timeout)?
        } else {
            handle.drain(timeout)
        };
        if !report.drained {
            eprintln!("wings-vm: scheduler drain incomplete: {report:?}");
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn accept_connections(
    protocol: ServeProtocol,
    listener: &TcpListener,
    app_tenant: &ResourceAccount,
    active_conns: &Arc<AtomicUsize>,
    handoff_tx: &[Arc<HandoffQueue>],
    rr_cursor: &mut usize,
    slab: &mut ConnSlab,
    poller: &mut ReactorPoller,
) {
    let total_shards = 1 + handoff_tx.len();
    for _ in 0..super::poller::MAX_BATCH_EVENTS {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let Some(ticket) = ActiveConnTicket::try_acquire(active_conns, MAX_REACTOR_CONNECTIONS)
        else {
            let _ = stream.set_nonblocking(true);
            protocol.write_rejection(&mut stream, b"{\"error\":\"server_busy\"}\n");
            continue;
        };
        let conn_account = match app_tenant.process_accounted(Resources {
            bytes: CONNECTION_QUOTA_BYTES,
            ..Resources::default()
        }) {
            Ok(acc) => acc,
            Err(_) => {
                drop(ticket);
                let _ = stream.set_nonblocking(true);
                protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        let conn = ReactorConn::new(stream, conn_account, ticket);
        let target = *rr_cursor % total_shards;
        *rr_cursor = rr_cursor.wrapping_add(1);
        if target == 0 {
            let fd = conn.raw_fd();
            let (_slot, token) = slab.insert(conn);
            poller.register_conn(fd, token);
        } else {
            handoff_tx[target - 1].push_and_wake(conn);
        }
    }
}
