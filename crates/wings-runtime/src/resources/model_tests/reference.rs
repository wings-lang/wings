//! P0.2 deterministic reference model and differential tests for three-level
//! resource quota conservation (`Runtime -> Tenant -> Process`).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use super::super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Dim4 {
    pub(super) bytes: u128,
    pub(super) processes: u128,
    pub(super) messages: u128,
    pub(super) requests: u128,
}

impl Dim4 {
    pub(super) fn from_resources(r: Resources) -> Self {
        Self {
            bytes: u128::from(r.bytes),
            processes: u128::from(r.processes),
            messages: u128::from(r.messages),
            requests: u128::from(r.requests),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            processes: self.processes + other.processes,
            messages: self.messages + other.messages,
            requests: self.requests + other.requests,
        }
    }

    pub(super) fn sub(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            processes: self.processes - other.processes,
            messages: self.messages - other.messages,
            requests: self.requests - other.requests,
        }
    }

    fn le(self, limit: Self) -> bool {
        self.bytes <= limit.bytes
            && self.processes <= limit.processes
            && self.messages <= limit.messages
            && self.requests <= limit.requests
    }

    fn is_zero(self) -> bool {
        self.bytes == 0 && self.processes == 0 && self.messages == 0 && self.requests == 0
    }
}

fn saturated_limit(r: Resources) -> Dim4 {
    Dim4 {
        bytes: u128::from(r.bytes.min(BYTES_FIELD_MAX)),
        processes: u128::from(r.processes.min(COUNT_FIELD_MAX)),
        messages: u128::from(r.messages.min(MESSAGES_FIELD_MAX)),
        requests: u128::from(r.requests.min(COUNT_FIELD_MAX)),
    }
}

fn delta_within_field_widths(r: Resources) -> bool {
    r.bytes <= BYTES_FIELD_MAX
        && r.processes <= COUNT_FIELD_MAX
        && r.messages <= MESSAGES_FIELD_MAX
        && r.requests <= COUNT_FIELD_MAX
}

/// Read-only inspection of central counters and shard credits without calling
/// `drain_credits()`. Valid at quiescent checkpoints with no in-flight ops.
pub(super) fn inspect_without_drain(account: &ResourceAccount) -> (Dim4, Dim4) {
    let w0 = account.node.used[0].load(Ordering::Acquire);
    let w1 = account.node.used[1].load(Ordering::Acquire);
    let central = Dim4 {
        bytes: u128::from(packed_bytes(w0)),
        processes: u128::from(counted_processes(w1)),
        messages: u128::from(packed_messages(w0)),
        requests: u128::from(counted_requests(w1)),
    };
    let mut credits = Dim4::default();
    if let Some(shards) = account.credits() {
        for shard in shards.iter() {
            let s0 = shard.0.load(Ordering::Acquire);
            let s1 = shard.1.load(Ordering::Acquire);
            credits.bytes += u128::from(packed_bytes(s0));
            credits.messages += u128::from(packed_messages(s0));
            credits.requests += u128::from(s1);
        }
    }
    (central, credits)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModelError {
    Exhausted(ResourceLevel),
    CrossRuntime,
}

#[derive(Clone, Debug)]
struct ModelAccount {
    parent: Option<usize>,
    root: usize,
    level: ResourceLevel,
    limit: Dim4,
    base_overhead: Dim4,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ModelTicket {
    pub(super) owner: usize,
    pub(super) amount: Dim4,
}

pub(super) struct ReferenceModel {
    accounts: Vec<ModelAccount>,
    pub(super) tickets: BTreeMap<usize, ModelTicket>,
    next_ticket_id: usize,
}

impl ReferenceModel {
    pub(super) fn new() -> Self {
        Self {
            accounts: Vec::new(),
            tickets: BTreeMap::new(),
            next_ticket_id: 1,
        }
    }

    pub(super) fn add_runtime(&mut self, limit: Resources, bootstrap_bytes: u64) -> usize {
        let id = self.accounts.len();
        self.accounts.push(ModelAccount {
            parent: None,
            root: id,
            level: ResourceLevel::Runtime,
            limit: saturated_limit(limit),
            base_overhead: Dim4 {
                bytes: u128::from(bootstrap_bytes),
                ..Dim4::default()
            },
        });
        id
    }

    pub(super) fn add_child(
        &mut self,
        parent: usize,
        level: ResourceLevel,
        limit: Resources,
        parent_metadata_bytes: u64,
    ) -> usize {
        let root = self.accounts[parent].root;
        let id = self.accounts.len();
        // Accounted children charge their metadata bytes along the parent path.
        if parent_metadata_bytes != 0 {
            let mut cur = Some(parent);
            while let Some(anc) = cur {
                self.accounts[anc].base_overhead.bytes += u128::from(parent_metadata_bytes);
                cur = self.accounts[anc].parent;
            }
        }
        self.accounts.push(ModelAccount {
            parent: Some(parent),
            root,
            level,
            limit: saturated_limit(limit),
            base_overhead: Dim4::default(),
        });
        id
    }

    fn path(&self, id: usize) -> Vec<usize> {
        let mut out = Vec::with_capacity(3);
        let mut cur = Some(id);
        while let Some(node) = cur {
            out.push(node);
            cur = self.accounts[node].parent;
        }
        out
    }

    pub(super) fn expected_usage(&self, account_id: usize) -> Dim4 {
        let mut total = self.accounts[account_id].base_overhead;
        for ticket in self.tickets.values() {
            if self.path(ticket.owner).contains(&account_id) {
                total = total.add(ticket.amount);
            }
        }
        total
    }

    fn check_add(&self, account_id: usize, delta: Resources) -> Result<(), ModelError> {
        if !delta_within_field_widths(delta) {
            return Err(ModelError::Exhausted(self.accounts[account_id].level));
        }
        let d = Dim4::from_resources(delta);
        if d.is_zero() {
            return Ok(());
        }
        for node in self.path(account_id) {
            let next = self.expected_usage(node).add(d);
            if !next.le(self.accounts[node].limit) {
                return Err(ModelError::Exhausted(self.accounts[node].level));
            }
        }
        Ok(())
    }

    fn insert_ticket(&mut self, owner: usize, amount: Dim4) -> usize {
        let id = self.next_ticket_id;
        self.next_ticket_id += 1;
        self.tickets.insert(id, ModelTicket { owner, amount });
        id
    }

    pub(super) fn reserve(
        &mut self,
        account_id: usize,
        amount: Resources,
    ) -> Result<usize, ModelError> {
        self.check_add(account_id, amount)?;
        Ok(self.insert_ticket(account_id, Dim4::from_resources(amount)))
    }

    pub(super) fn reserve_actor(
        &mut self,
        account_id: usize,
        bytes: u64,
    ) -> Result<usize, ModelError> {
        let proc_one = Resources {
            processes: 1,
            ..Resources::default()
        };
        self.check_add(account_id, proc_one)?;
        let bytes_only = Resources {
            bytes,
            ..Resources::default()
        };
        self.check_add(account_id, bytes_only)?;
        Ok(self.insert_ticket(
            account_id,
            Dim4 {
                bytes: u128::from(bytes),
                processes: 1,
                ..Dim4::default()
            },
        ))
    }

    pub(super) fn reserve_request_envelope_raw(
        &mut self,
        account_id: usize,
        bytes: u64,
    ) -> Result<(usize, usize), ModelError> {
        if u32::try_from(bytes).is_err() {
            return Err(ModelError::Exhausted(self.accounts[account_id].level));
        }
        let combined = Resources {
            bytes,
            messages: 1,
            requests: 1,
            ..Resources::default()
        };
        self.check_add(account_id, combined)?;
        let env_id = self.insert_ticket(
            account_id,
            Dim4 {
                bytes: u128::from(bytes),
                messages: 1,
                ..Dim4::default()
            },
        );
        let req_id = self.insert_ticket(
            account_id,
            Dim4 {
                requests: 1,
                ..Dim4::default()
            },
        );
        Ok((env_id, req_id))
    }

    pub(super) fn merge(&mut self, dst: usize, src: usize) {
        let src_ticket = self.tickets.remove(&src).unwrap();
        let dst_ticket = self.tickets.get_mut(&dst).unwrap();
        assert_eq!(dst_ticket.owner, src_ticket.owner);
        dst_ticket.amount = dst_ticket.amount.add(src_ticket.amount);
    }

    pub(super) fn resize_bytes(&mut self, id: usize, target_bytes: u64) -> Result<(), ModelError> {
        let ticket = self.tickets[&id];
        assert_eq!(ticket.amount.processes, 0);
        assert_eq!(ticket.amount.messages, 0);
        assert_eq!(ticket.amount.requests, 0);
        let cur = ticket.amount.bytes as u64;
        if target_bytes > cur {
            let extra = Resources {
                bytes: target_bytes - cur,
                ..Resources::default()
            };
            self.check_add(ticket.owner, extra)?;
            self.tickets.get_mut(&id).unwrap().amount.bytes = u128::from(target_bytes);
        } else if target_bytes < cur {
            self.tickets.get_mut(&id).unwrap().amount.bytes = u128::from(target_bytes);
        }
        Ok(())
    }

    pub(super) fn transfer(&mut self, id: usize, target: usize) -> Result<(), ModelError> {
        let ticket = self.tickets[&id];
        if ticket.owner == target {
            return Ok(());
        }
        if self.accounts[ticket.owner].root != self.accounts[target].root {
            return Err(ModelError::CrossRuntime);
        }
        if ticket.amount.is_zero() {
            self.tickets.get_mut(&id).unwrap().owner = target;
            return Ok(());
        }
        let src_path = self.path(ticket.owner);
        let dst_path = self.path(target);
        for &node in &dst_path {
            if !src_path.contains(&node) {
                let next = self.expected_usage(node).add(ticket.amount);
                if !next.le(self.accounts[node].limit) {
                    return Err(ModelError::Exhausted(self.accounts[node].level));
                }
            }
        }
        self.tickets.get_mut(&id).unwrap().owner = target;
        Ok(())
    }

    pub(super) fn forward_request(&mut self, id: usize, target: usize, publish_ok: bool) -> bool {
        let ticket = self.tickets[&id];
        assert_eq!(ticket.amount.requests, 1);
        if ticket.owner == target {
            return publish_ok;
        }
        let Some(src_parent) = self.accounts[ticket.owner].parent else {
            return false;
        };
        if self.accounts[target].parent != Some(src_parent) {
            return false;
        }
        let next = self.expected_usage(target).add(ticket.amount);
        if !next.le(self.accounts[target].limit) {
            return false;
        }
        if !publish_ok {
            return false;
        }
        self.tickets.get_mut(&id).unwrap().owner = target;
        true
    }

    pub(super) fn release(&mut self, id: usize) {
        self.tickets.remove(&id).unwrap();
    }
}
