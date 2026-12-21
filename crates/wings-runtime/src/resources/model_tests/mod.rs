//! P0.2 differential and boundary tests for three-level resource quota conservation.

mod cases;
mod reference;

use super::*;
use reference::{Dim4, ModelError, ReferenceModel, inspect_without_drain};

#[derive(Clone, Copy, Debug)]
enum Mode {
    StepDrain,
    Continuous,
}

#[derive(Clone, Debug)]
enum Op {
    Reserve { acct: usize, amount: Resources },
    ReserveBytes { acct: usize, bytes: u64 },
    MergeSameAccount { dst_idx: usize, src_idx: usize },
    ResizeBytes { ticket_idx: usize, target_bytes: u64 },
    Transfer { ticket_idx: usize, target: usize },
    ReserveRequestEnvelope { acct: usize, bytes: u64 },
    ForwardRequest { req_idx: usize, target: usize, publish_ok: bool },
    ConvertEnvelopeRoundtrip { env_idx: usize, release_raw: bool },
    ReserveActor { acct: usize, bytes: u64 },
    ReleaseReservation { ticket_idx: usize },
    ReleaseRawEnvelope { env_idx: usize },
    ReleaseActor { actor_idx: usize },
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn map_runtime_error(err: crate::RuntimeError) -> ModelError {
    match err {
        crate::RuntimeError::ResourceExhausted(level) => ModelError::Exhausted(level),
        crate::RuntimeError::Other(_) => ModelError::CrossRuntime,
        other => panic!("unexpected runtime error: {other:?}"),
    }
}

fn assert_reconciled(model: &ReferenceModel, accounts: &[ResourceAccount], mode: Mode, ctx: &str) {
    for (idx, account) in accounts.iter().enumerate() {
        let expected = model.expected_usage(idx);
        match mode {
            Mode::StepDrain => {
                let actual = Dim4::from_resources(account.used());
                assert_eq!(
                    actual, expected,
                    "{ctx}: step-drain mismatch on account {idx} ({:?})",
                    account.level()
                );
            }
            Mode::Continuous => {
                let (central, credits) = inspect_without_drain(account);
                assert!(
                    central.bytes >= credits.bytes
                        && central.messages >= credits.messages
                        && central.requests >= credits.requests,
                    "{ctx}: credits exceed central on account {idx}: central={central:?} credits={credits:?}"
                );
                let net = central.sub(credits);
                assert_eq!(
                    net, expected,
                    "{ctx}: continuous net mismatch on account {idx}: central={central:?} credits={credits:?}"
                );
            }
        }
    }
}

fn assert_final_drained(model: &ReferenceModel, accounts: &[ResourceAccount], ctx: &str) {
    for (idx, account) in accounts.iter().enumerate() {
        let expected = model.expected_usage(idx);
        let used = Dim4::from_resources(account.used());
        assert_eq!(used, expected, "{ctx}: final used mismatch on account {idx}");
        let (central, credits) = inspect_without_drain(account);
        assert_eq!(
            credits,
            Dim4::default(),
            "{ctx}: non-zero credits after drain on account {idx}"
        );
        assert_eq!(central, expected, "{ctx}: central != expected after drain on account {idx}");
    }
}

fn build_topology() -> (ReferenceModel, Vec<ResourceAccount>) {
    let bootstrap = ResourceAccount::runtime_accounted(Resources {
        bytes: 1 << 20,
        ..Resources::default()
    })
    .unwrap()
    .used()
    .bytes;
    let tenant_meta = arc_inner_bytes::<AccountNode>() + SHARD_TABLE_BYTES as u64;
    let process_meta = arc_inner_bytes::<AccountNode>();

    let rt_limit = Resources {
        bytes: bootstrap + 2 * tenant_meta + 4 * process_meta + 160 * 1024,
        processes: 6,
        messages: 24,
        requests: 12,
    };
    let t_limit = Resources {
        bytes: 2 * process_meta + 100 * 1024,
        processes: 4,
        messages: 16,
        requests: 8,
    };
    let p_limit = Resources {
        bytes: 64 * 1024,
        processes: 3,
        messages: 10,
        requests: 5,
    };
    let other_rt_limit = Resources {
        bytes: bootstrap + tenant_meta + process_meta + 64 * 1024,
        processes: 4,
        messages: 10,
        requests: 6,
    };

    let rt0 = ResourceAccount::runtime_accounted(rt_limit).unwrap();
    let t0 = rt0.tenant_accounted(t_limit).unwrap();
    let t1 = rt0.tenant_accounted(t_limit).unwrap();
    let p00 = t0.process_accounted(p_limit).unwrap();
    let p01 = t0.process_accounted(p_limit).unwrap();
    let p10 = t1.process_accounted(p_limit).unwrap();
    let p11 = t1.process_accounted(p_limit).unwrap();
    let rt1 = ResourceAccount::runtime_accounted(other_rt_limit).unwrap();
    let ot0 = rt1.tenant_accounted(t_limit).unwrap();
    let op0 = ot0.process_accounted(p_limit).unwrap();

    let mut model = ReferenceModel::new();
    let m_rt0 = model.add_runtime(rt_limit, bootstrap);
    let m_t0 = model.add_child(m_rt0, ResourceLevel::Tenant, t_limit, tenant_meta);
    let m_t1 = model.add_child(m_rt0, ResourceLevel::Tenant, t_limit, tenant_meta);
    let _m_p00 = model.add_child(m_t0, ResourceLevel::Process, p_limit, process_meta);
    let _m_p01 = model.add_child(m_t0, ResourceLevel::Process, p_limit, process_meta);
    let _m_p10 = model.add_child(m_t1, ResourceLevel::Process, p_limit, process_meta);
    let _m_p11 = model.add_child(m_t1, ResourceLevel::Process, p_limit, process_meta);
    let m_rt1 = model.add_runtime(other_rt_limit, bootstrap);
    let m_ot0 = model.add_child(m_rt1, ResourceLevel::Tenant, t_limit, tenant_meta);
    let _m_op0 = model.add_child(m_ot0, ResourceLevel::Process, p_limit, process_meta);

    let accounts = vec![rt0, t0, t1, p00, p01, p10, p11, rt1, ot0, op0];
    (model, accounts)
}

fn replay_sequence(ops: &[Op], mode: Mode, seed: u64) {
    let (mut model, accounts) = build_topology();
    let baseline: Vec<Dim4> = (0..accounts.len())
        .map(|i| model.expected_usage(i))
        .collect();
    assert_reconciled(&model, &accounts, mode, "initial");

    struct LiveRes {
        id: usize,
        owner: usize,
        res: Reservation,
    }
    struct LiveRawEnv {
        id: usize,
        owner: usize,
        bytes: u32,
        has_msg: bool,
        gated: bool,
    }
    struct LiveActor {
        id: usize,
        owner: usize,
        bytes: u64,
    }

    let mut reservations: Vec<LiveRes> = Vec::new();
    let mut raw_envs: Vec<LiveRawEnv> = Vec::new();
    let mut actors: Vec<LiveActor> = Vec::new();

    for (step, op) in ops.iter().enumerate() {
        let ctx = format!("seed={seed} mode={mode:?} step={step} op={op:?}");
        match *op {
            Op::Reserve { acct, amount } => {
                let exp = model.reserve(acct, amount);
                let act = accounts[acct].reserve_checked(amount);
                match (exp, act) {
                    (Ok(id), Ok(res)) => {
                        assert_eq!(res.amount(), amount, "{ctx}");
                        assert!(res.account().same(&accounts[acct]), "{ctx}");
                        reservations.push(LiveRes {
                            id,
                            owner: acct,
                            res,
                        });
                    }
                    (Err(e), Err(a)) => assert_eq!(map_runtime_error(a), e, "{ctx}"),
                    (e, a) => panic!("{ctx}: reserve mismatch exp={e:?} act={:?}", a.err()),
                }
            }
            Op::ReserveBytes { acct, bytes } => {
                let amount = Resources {
                    bytes,
                    ..Resources::default()
                };
                let exp = model.reserve(acct, amount);
                let act = accounts[acct].reserve_bytes(bytes);
                match (exp, act) {
                    (Ok(id), Ok(res)) => {
                        assert_eq!(res.amount(), amount, "{ctx}");
                        reservations.push(LiveRes {
                            id,
                            owner: acct,
                            res,
                        });
                    }
                    (Err(_), Err(_)) => {}
                    (e, a) => panic!("{ctx}: reserve_bytes mismatch exp={e:?} act={:?}", a.err()),
                }
            }
            Op::MergeSameAccount { dst_idx, src_idx } => {
                if reservations.len() >= 2 {
                    let d = dst_idx % reservations.len();
                    let mut s = src_idx % reservations.len();
                    if s == d {
                        s = (s + 1) % reservations.len();
                    }
                    if reservations[d].owner == reservations[s].owner {
                        let (hi, lo) = if s > d { (s, d) } else { (d, s) };
                        let src = reservations.remove(hi);
                        let dst = &mut reservations[lo];
                        model.merge(dst.id, src.id);
                        dst.res.merge(src.res);
                        assert_eq!(
                            Dim4::from_resources(dst.res.amount()),
                            model.tickets[&dst.id].amount,
                            "{ctx}"
                        );
                    }
                }
            }
            Op::ResizeBytes { ticket_idx, target_bytes } => {
                let bytes_only: Vec<usize> = reservations
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        let a = r.res.amount();
                        a.processes == 0 && a.messages == 0 && a.requests == 0
                    })
                    .map(|(i, _)| i)
                    .collect();
                if !bytes_only.is_empty() {
                    let idx = bytes_only[ticket_idx % bytes_only.len()];
                    let before = reservations[idx].res.amount();
                    let id = reservations[idx].id;
                    let exp = model.resize_bytes(id, target_bytes);
                    let act = reservations[idx].res.resize_bytes(target_bytes);
                    match (exp, act) {
                        (Ok(()), Ok(())) => {
                            assert_eq!(reservations[idx].res.amount().bytes, target_bytes, "{ctx}");
                        }
                        (Err(_), Err(_)) => {
                            assert_eq!(reservations[idx].res.amount(), before, "{ctx}");
                        }
                        (e, a) => panic!("{ctx}: resize_bytes mismatch exp={e:?} act={a:?}"),
                    }
                }
            }
            Op::Transfer { ticket_idx, target } => {
                if !reservations.is_empty() {
                    let idx = ticket_idx % reservations.len();
                    let id = reservations[idx].id;
                    let before_owner = reservations[idx].owner;
                    let before_amount = reservations[idx].res.amount();
                    let exp = model.transfer(id, target);
                    let act = reservations[idx].res.transfer_checked(&accounts[target]);
                    match (exp, act) {
                        (Ok(()), Ok(())) => {
                            reservations[idx].owner = target;
                            assert!(reservations[idx].res.account().same(&accounts[target]), "{ctx}");
                            assert_eq!(reservations[idx].res.amount(), before_amount, "{ctx}");
                        }
                        (Err(e), Err(a)) => {
                            assert_eq!(map_runtime_error(a), e, "{ctx}");
                            assert!(
                                reservations[idx].res.account().same(&accounts[before_owner]),
                                "{ctx}"
                            );
                            assert_eq!(reservations[idx].res.amount(), before_amount, "{ctx}");
                        }
                        (e, a) => panic!("{ctx}: transfer mismatch exp={e:?} act={a:?}"),
                    }
                }
            }
            Op::ReserveRequestEnvelope { acct, bytes } => {
                let exp = model.reserve_request_envelope_raw(acct, bytes);
                let act = accounts[acct].reserve_request_envelope_raw(bytes);
                match (exp, act) {
                    (Ok((env_id, req_id)), Ok((compact_bytes, req_res))) => {
                        assert_eq!(u64::from(compact_bytes), bytes, "{ctx}");
                        assert_eq!(req_res.amount().requests, 1, "{ctx}");
                        raw_envs.push(LiveRawEnv {
                            id: env_id,
                            owner: acct,
                            bytes: compact_bytes,
                            has_msg: true,
                            gated: false,
                        });
                        reservations.push(LiveRes {
                            id: req_id,
                            owner: acct,
                            res: req_res,
                        });
                    }
                    (Err(e), Err(a)) => assert_eq!(map_runtime_error(a), e, "{ctx}"),
                    (e, a) => panic!("{ctx}: req_env mismatch exp={e:?} act={:?}", a.err()),
                }
            }
            Op::ForwardRequest { req_idx, target, publish_ok } => {
                let req_candidates: Vec<usize> = reservations
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.res.amount().single_dimension() == Some((3, 1)))
                    .map(|(i, _)| i)
                    .collect();
                if !req_candidates.is_empty() {
                    let idx = req_candidates[req_idx % req_candidates.len()];
                    let id = reservations[idx].id;
                    let before_owner = reservations[idx].owner;
                    let exp_ok = model.forward_request(id, target, publish_ok);
                    let act = reservations[idx].res.forward_request(&accounts[target], || {
                        publish_ok.then_some(42usize)
                    });
                    assert_eq!(act.is_some(), exp_ok, "{ctx}");
                    if exp_ok {
                        reservations[idx].owner = target;
                        assert!(reservations[idx].res.account().same(&accounts[target]), "{ctx}");
                    } else {
                        assert!(
                            reservations[idx].res.account().same(&accounts[before_owner]),
                            "{ctx}"
                        );
                    }
                }
            }
            Op::ConvertEnvelopeRoundtrip { env_idx, release_raw } => {
                if !raw_envs.is_empty() {
                    let idx = env_idx % raw_envs.len();
                    let item = raw_envs.remove(idx);
                    let charge = EnvelopeCharge::from_raw(
                        &accounts[item.owner],
                        item.bytes,
                        item.has_msg,
                        item.gated,
                    );
                    assert_reconciled(&model, &accounts, mode, &format!("{ctx} after from_raw"));
                    let res = charge.into_reservation();
                    assert_reconciled(&model, &accounts, mode, &format!("{ctx} after into_res"));
                    let charge2 = EnvelopeCharge::from_reservation(res);
                    assert_reconciled(&model, &accounts, mode, &format!("{ctx} after from_res"));
                    if release_raw {
                        let (b, hm, g) = charge2.into_raw();
                        assert_reconciled(&model, &accounts, mode, &format!("{ctx} after into_raw"));
                        accounts[item.owner].release_envelope_raw(u64::from(b), u64::from(hm), g);
                    } else {
                        drop(charge2);
                    }
                    model.release(item.id);
                }
            }
            Op::ReserveActor { acct, bytes } => {
                let exp = model.reserve_actor(acct, bytes);
                let act = accounts[acct].reserve_actor(bytes);
                match (exp, act) {
                    (Ok(id), Ok(res)) => {
                        let raw_bytes = res.into_raw_actor_bytes();
                        assert_eq!(raw_bytes, bytes, "{ctx}");
                        actors.push(LiveActor {
                            id,
                            owner: acct,
                            bytes: raw_bytes,
                        });
                    }
                    (Err(e), Err(a)) => assert_eq!(map_runtime_error(a), e, "{ctx}"),
                    (e, a) => panic!("{ctx}: reserve_actor mismatch exp={e:?} act={:?}", a.err()),
                }
            }
            Op::ReleaseReservation { ticket_idx } => {
                if !reservations.is_empty() {
                    let idx = ticket_idx % reservations.len();
                    let item = reservations.remove(idx);
                    drop(item.res);
                    model.release(item.id);
                }
            }
            Op::ReleaseRawEnvelope { env_idx } => {
                if !raw_envs.is_empty() {
                    let idx = env_idx % raw_envs.len();
                    let item = raw_envs.remove(idx);
                    accounts[item.owner].release_envelope_raw(
                        u64::from(item.bytes),
                        u64::from(item.has_msg),
                        item.gated,
                    );
                    model.release(item.id);
                }
            }
            Op::ReleaseActor { actor_idx } => {
                if !actors.is_empty() {
                    let idx = actor_idx % actors.len();
                    let item = actors.remove(idx);
                    accounts[item.owner].refund_actor(item.bytes);
                    model.release(item.id);
                }
            }
        }
        assert_reconciled(&model, &accounts, mode, &ctx);
    }

    // Release all remaining business tickets in varied order.
    while let Some(item) = raw_envs.pop() {
        accounts[item.owner].release_envelope_raw(
            u64::from(item.bytes),
            u64::from(item.has_msg),
            item.gated,
        );
        model.release(item.id);
    }
    while let Some(item) = reservations.pop() {
        drop(item.res);
        model.release(item.id);
    }
    while let Some(item) = actors.pop() {
        accounts[item.owner].refund_actor(item.bytes);
        model.release(item.id);
    }

    assert_reconciled(&model, &accounts, mode, &format!("seed={seed} after cleanup"));
    assert_final_drained(&model, &accounts, &format!("seed={seed} final drain"));
    for (idx, account) in accounts.iter().enumerate() {
        assert_eq!(
            Dim4::from_resources(account.used()),
            baseline[idx],
            "seed={seed}: account {idx} did not return to topology baseline"
        );
    }
}

fn generate_ops(seed: u64, count: usize) -> Vec<Op> {
    let mut rng = Rng::new(seed);
    let mut ops = Vec::with_capacity(count);
    let acct_count = 10; // rt0, t0, t1, p00, p01, p10, p11, rt1, ot0, op0
    for _ in 0..count {
        let op = match rng.range(12) {
            0 => {
                let acct = rng.range(acct_count);
                let bytes = [0, 64, 4096, 32 * 1024, 70 * 1024][rng.range(5)];
                let processes = [0, 0, 1][rng.range(3)];
                let messages = [0, 1, 2][rng.range(3)];
                let requests = [0, 1, 2][rng.range(3)];
                Op::Reserve {
                    acct,
                    amount: Resources {
                        bytes,
                        processes,
                        messages,
                        requests,
                    },
                }
            }
            1 => Op::ReserveBytes {
                acct: rng.range(acct_count),
                bytes: [0, 128, 8192, 48 * 1024][rng.range(4)],
            },
            2 => Op::MergeSameAccount {
                dst_idx: rng.range(32),
                src_idx: rng.range(32),
            },
            3 => Op::ResizeBytes {
                ticket_idx: rng.range(32),
                target_bytes: [0, 64, 2048, 40 * 1024, 80 * 1024][rng.range(5)],
            },
            4 => Op::Transfer {
                ticket_idx: rng.range(32),
                target: rng.range(acct_count),
            },
            5 => Op::ReserveRequestEnvelope {
                acct: 3 + rng.range(4), // processes under rt0
                bytes: [64, 512, 16 * 1024][rng.range(3)],
            },
            6 => Op::ForwardRequest {
                req_idx: rng.range(32),
                target: 3 + rng.range(4),
                publish_ok: rng.range(2) == 0,
            },
            7 => Op::ConvertEnvelopeRoundtrip {
                env_idx: rng.range(32),
                release_raw: rng.range(2) == 0,
            },
            8 => Op::ReserveActor {
                acct: 3 + rng.range(4),
                bytes: [128, 4096, 70 * 1024][rng.range(3)],
            },
            9 => Op::ReleaseReservation {
                ticket_idx: rng.range(32),
            },
            10 => Op::ReleaseRawEnvelope {
                env_idx: rng.range(32),
            },
            _ => Op::ReleaseActor {
                actor_idx: rng.range(32),
            },
        };
        ops.push(op);
    }
    ops
}

