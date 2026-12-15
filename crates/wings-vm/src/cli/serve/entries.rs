use std::sync::RwLock;

use super::*;
use cli::args::{ListenEndpoint, MAX_ENTRY_INSTANCES};
use wings_vm::{RestartPolicy, SchedulerRestartStatus};

const POLICY: RestartPolicy = RestartPolicy::OnFailure {
    max_restarts: 3,
    within: Duration::from_secs(60),
};

#[derive(Default)]
struct EntrySlot(RwLock<Option<SchedulerPid>>);

impl EntrySlot {
    fn pid(&self) -> Option<SchedulerPid> {
        *self.0.read().unwrap_or_else(|error| error.into_inner())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ShardEntry<'app> {
    pub(super) module: &'app ScalarModule,
    pub(super) route: Option<&'app HttpRoute<'app>>,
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
                *slot.0.write().unwrap_or_else(|error| error.into_inner()) = replacement;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn serve_network(
    endpoint: ListenEndpoint,
    tenant: &ResourceAccount,
    module: &ScalarModule,
    instances: usize,
    limits: Resources,
    heap: Option<usize>,
    route: Option<HttpRoute<'_>>,
    supervisor: &mut SchedulerSupervisor,
    max_steps: u64,
) -> Result<(), String> {
    let (protocol, addr) = match endpoint {
        ListenEndpoint::Tcp(addr) => (ServeProtocol::Tcp, addr),
        ListenEndpoint::Http(addr) => (ServeProtocol::Http, addr),
    };
    let mut storage: [EntrySlot; MAX_ENTRY_INSTANCES] = Default::default();
    let slots = &mut storage[..instances];
    for slot in slots.iter_mut() {
        let child = match heap {
            Some(records) => supervisor.spawn_with_heap(module, limits, records, POLICY)?,
            None => supervisor.spawn(module, limits, POLICY)?,
        };
        slot.0 = RwLock::new(Some(supervisor.current_pid(child)?));
    }
    let entry = ShardEntry {
        module,
        route: route.as_ref(),
        slots,
        current: &slots[0],
    };
    reactor_pool::serve_reactor(protocol, addr, tenant, entry, supervisor, max_steps)
}
