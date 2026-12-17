use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, mpsc};

use super::poller::ReactorPoller;
use super::reactor::{ReactorConn, run_reactor_shard};
use super::slab::{ChargedVec, ConnSlab};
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

pub(super) struct Connections {
    pub(super) limits: ConnectionLimits,
    active: Arc<AtomicUsize>,
    pub(super) storage: ResourceAccount,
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
    incoming: Mutex<ChargedVec<Box<ReactorConn>>>,
    shard: usize,
    handle: SchedulerHandle,
}

impl HandoffQueue {
    fn new(shard: usize, handle: &SchedulerHandle) -> Arc<Self> {
        Arc::new(Self {
            incoming: Mutex::new(ChargedVec::default()),
            shard,
            handle: handle.clone(),
        })
    }

    fn push_and_wake(
        &self,
        storage: &ResourceAccount,
        conn: Box<ReactorConn>,
    ) -> Result<(), Box<ReactorConn>> {
        let mut incoming = self.incoming.lock().unwrap_or_else(|err| err.into_inner());
        incoming.push(storage, conn)?;
        drop(incoming);
        self.wake();
        Ok(())
    }

    pub(super) fn wake(&self) {
        self.handle.notify_reactor_shard(self.shard);
    }

    pub(super) fn drain_into(&self, out: &mut ChargedVec<Box<ReactorConn>>) {
        let mut guard = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.items.is_empty() {
            std::mem::swap(out, &mut *guard);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor(
    protocol: ServeProtocol,
    network: Network,
    app_tenant: &ResourceAccount,
    entry: ShardEntry<'_>,
    supervisor: &mut SchedulerSupervisor,
    local: Option<&mut wings_vm::LocalWorker>,
    max_steps: u64,
) -> Result<(), String> {
    let addr = match network.endpoint {
        ListenEndpoint::Tcp(addr) | ListenEndpoint::Http(addr) => addr,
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
        network.reactors.into(),
        network.connections,
        &SHUTDOWN_REQUESTED,
        Some(signal_guard.wake_fd()),
        app_tenant,
        Some((entry, supervisor)),
        local,
        &handle,
        max_steps,
    )
}

struct ReactorGroup<'worker> {
    local: Option<&'worker mut wings_vm::LocalWorker>,
    stop: &'worker AtomicBool,
}

impl Drop for ReactorGroup<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.local.as_ref() {
            worker.close();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor_on_listener(
    protocol: ServeProtocol,
    listener: TcpListener,
    desired_shards: usize,
    limits: ConnectionLimits,
    stop_flag: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entries: Option<(ShardEntry<'_>, &mut SchedulerSupervisor)>,
    local: Option<&mut wings_vm::LocalWorker>,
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
    if local.is_some() && (supervisor.is_none() || reply_wake_0.is_none()) {
        return Err("local HTTP requires a supervisor and a wake pipe".into());
    }

    let connections = Connections {
        limits,
        active: Arc::new(AtomicUsize::new(0)),
        storage: app_tenant.process_accounted(Resources {
            bytes: app_tenant.limit().bytes,
            ..Resources::default()
        })?,
    };
    let shard_stop = AtomicBool::new(false);

    thread::scope(|scope| -> Result<(), String> {
        let mut group = ReactorGroup {
            local,
            stop: &shard_stop,
        };
        let (running, finished) = mpsc::channel::<()>();
        let mut handoff_tx: Vec<Arc<HandoffQueue>> = Vec::new();
        let mut worker_handles = Vec::new();

        for shard_idx in 1..desired_shards {
            let stack_bytes = if group.local.is_some() {
                0
            } else {
                (REACTOR_THREAD_STACK + 65536) as u64
            };
            let Ok(worker_account) = app_tenant.process_accounted(Resources {
                bytes: CONNECTION_QUOTA_BYTES + stack_bytes,
                ..Resources::default()
            }) else {
                break;
            };
            let Ok(stack_charge) = worker_account.reserve(Resources {
                bytes: stack_bytes,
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
            let shared = &connections;
            let shard_stop_ref = &shard_stop;

            let (ready, startup) = mpsc::channel();
            let active = running.clone();
            let run = move |worker: Option<&mut wings_vm::LocalWorker>| {
                let _active = active;
                let _account = worker_account;
                let _stack = stack_charge;
                let wake = worker_wake;
                let result = run_reactor_shard(
                    shard_idx as u8,
                    protocol,
                    None,
                    Some(&queue_rx),
                    &[],
                    shared,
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
                    worker,
                    Some(ready),
                );
                if result.is_err() {
                    shard_stop_ref.store(true, Ordering::Release);
                    handle.notify_reactor_shard(0);
                }
                result
            };
            let spawned = match (group.local.as_deref_mut(), supervisor.as_deref()) {
                (Some(primary), Some(supervisor)) => {
                    primary.spawn_peer(scope, supervisor, shard_idx, move |worker| {
                        run(Some(worker))
                    })
                }
                _ => thread::Builder::new()
                    .name(format!("wings-reactor-{shard_idx}"))
                    .stack_size(REACTOR_THREAD_STACK)
                    .spawn_scoped(scope, move || run(None))
                    .map_err(|error| error.to_string()),
            };
            worker_handles.push(spawned?);
            if startup.recv().is_err() {
                break;
            }
            handoff_tx.push(queue);
        }
        drop(running);

        let res = (|| {
            if handoff_tx.len() + 1 != desired_shards {
                return Err(format!("could not start {desired_shards} network reactors"));
            }
            run_reactor_shard(
                0,
                protocol,
                Some(&listener),
                None,
                &handoff_tx,
                &connections,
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
                group.local.as_deref_mut(),
                None,
            )
        })();

        shard_stop.store(true, Ordering::Release);
        for tx in &handoff_tx {
            tx.wake();
        }
        let timeout = GRACEFUL_DRAIN_TIMEOUT.min(Duration::from_millis(250));
        let local_report = if let Some(worker) = group.local.as_deref_mut().filter(|_| res.is_ok())
        {
            while matches!(
                finished.recv_timeout(Duration::from_micros(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                worker.drive()?;
            }
            Some(worker.drain(timeout)?)
        } else {
            None
        };
        drop(group);
        for join_handle in worker_handles {
            join_handle.join().map_err(|_| "network reactor failed")??;
        }
        res?;
        let report = local_report.unwrap_or_else(|| handle.drain(timeout));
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
    connections: &Connections,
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
        let Some(ticket) =
            ActiveConnTicket::try_acquire(&connections.active, connections.limits.max as usize)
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
        let Ok(charge) = conn_account.reserve(Resources {
            bytes: size_of::<ReactorConn>() as u64,
            ..Resources::default()
        }) else {
            protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
            continue;
        };
        let conn = Box::new(ReactorConn::new(stream, conn_account, ticket, charge));
        let target = *rr_cursor % total_shards;
        *rr_cursor = rr_cursor.wrapping_add(1);
        if target == 0 {
            slab.register(conn, poller, protocol);
        } else if let Err(mut conn) =
            handoff_tx[target - 1].push_and_wake(&connections.storage, conn)
        {
            protocol.write_rejection(&mut conn.stream, b"{\"error\":\"resource_exhausted\"}\n");
        }
    }
}
