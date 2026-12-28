use std::sync::RwLock;
use std::sync::atomic::AtomicU64;

use super::*;
use cli::args::{MAX_ENTRY_INSTANCES, Network};
use wings_runtime::{RestartPolicy, SchedulerRestartStatus};

const POLICY: RestartPolicy = RestartPolicy::OnFailure {
    max_restarts: 3,
    within: Duration::from_secs(60),
};

#[derive(Default)]
struct EntrySlot {
    pid: RwLock<Option<SchedulerPid>>,
    fast_cap: AtomicU64,
    scheduler: AtomicU64,
}

impl EntrySlot {
    fn new(pid: Option<SchedulerPid>) -> Self {
        let slot = Self::default();
        slot.store(pid);
        slot
    }

    fn store(&self, pid: Option<SchedulerPid>) {
        *self.pid.write().unwrap_or_else(|error| error.into_inner()) = pid;
        match pid {
            Some(pid) => {
                self.scheduler.store(pid.scheduler_id(), Ordering::Relaxed);
                let cap = pid.encode_capability_raw() as u64;
                self.fast_cap.store(cap, Ordering::Release);
            }
            None => {
                self.fast_cap.store(0, Ordering::Release);
            }
        }
    }

    #[inline]
    fn pid(&self) -> Option<SchedulerPid> {
        let cap = self.fast_cap.load(Ordering::Acquire);
        if cap != 0 {
            let sched = self.scheduler.load(Ordering::Relaxed);
            if let Some(pid) = SchedulerPid::decode_raw(sched, cap as i64) {
                return Some(pid);
            }
        }
        *self.pid.read().unwrap_or_else(|error| error.into_inner())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ShardEntry<'app> {
    pub(super) module: &'app ScalarModule,
    pub(super) allowlist: RpcAllowlist,
    pub(super) route: Option<&'app HttpRoute<'app>>,
    pub(super) keyed: bool,
    slots: &'app [EntrySlot],
    current: &'app EntrySlot,
}

impl ShardEntry<'_> {
    pub(super) fn for_shard(self, shard: u8) -> Self {
        Self {
            current: reactor_pool::entry_for_shard(self.slots, shard),
            ..self
        }
    }

    pub(super) fn pid(self) -> Result<SchedulerPid, RpcError> {
        self.current.pid().ok_or(RpcError::Unavailable)
    }

    pub(super) fn pid_for_key(self, key: i64) -> Result<SchedulerPid, RpcError> {
        if !self.keyed {
            return self.pid();
        }
        let index = key.rem_euclid(self.slots.len() as i64) as usize;
        self.slots[index].pid().ok_or(RpcError::Unavailable)
    }

    pub(super) fn ready(self, handle: &SchedulerHandle) -> bool {
        self.slots.iter().all(|slot| {
            slot.pid()
                .is_some_and(|pid| handle.snapshot(pid).is_ok_and(|actor| !actor.stopping))
        })
    }

    pub(super) fn refresh(self, supervisor: &mut SchedulerSupervisor) {
        for _ in self.slots {
            let Some(event) = supervisor.poll() else {
                break;
            };
            if let Some(slot) = self.slots.iter().find(|slot| slot.pid() == Some(event.pid)) {
                let replacement = match event.restart {
                    SchedulerRestartStatus::Restarted(pid) => Some(pid),
                    _ => None,
                };
                slot.store(replacement);
            }
        }
    }
}

/// Bundled configuration and runtime handles for `serve_network`.
pub struct NetworkServeRequest<'a> {
    pub network: Network,
    pub admin_addr: Option<SocketAddr>,
    pub tenant: &'a ResourceAccount,
    pub module: &'a ScalarModule,
    pub instances: usize,
    pub limits: Resources,
    pub heap: Option<usize>,
    pub allowlist: RpcAllowlist,
    pub route: Option<HttpRoute<'a>>,
    pub supervisor: &'a mut SchedulerSupervisor,
    pub local: Option<&'a mut wings_runtime::LocalWorker>,
    pub max_steps: u64,
}

pub fn serve_network<const HTTP: bool>(req: NetworkServeRequest<'_>) -> Result<(), String> {
    let NetworkServeRequest {
        network,
        admin_addr,
        tenant,
        module,
        instances,
        limits,
        heap,
        allowlist,
        route,
        supervisor,
        local,
        max_steps,
    } = req;
    let mut storage: [EntrySlot; MAX_ENTRY_INSTANCES] = Default::default();
    let slots = &mut storage[..instances];
    for slot in slots.iter_mut() {
        let child = match heap {
            Some(records) => supervisor.spawn_with_heap(module, limits, records, POLICY)?,
            None => supervisor.spawn(module, limits, POLICY)?,
        };
        *slot = EntrySlot::new(Some(supervisor.current_pid(child)?));
    }
    let entry = ShardEntry {
        module,
        allowlist,
        route: route.as_ref(),
        keyed: network.keyed,
        slots,
        current: &slots[0],
    };
    let protocol = if HTTP {
        ServeProtocol::HTTP
    } else {
        ServeProtocol::TCP
    };
    reactor_pool::serve_reactor(reactor_pool::ServeReactorConfig {
        protocol,
        network,
        admin_addr,
        app_tenant: tenant,
        entry,
        supervisor,
        local,
        max_steps,
    })
}
