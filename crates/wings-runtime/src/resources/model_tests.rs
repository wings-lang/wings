//! P0.2 differential and boundary tests for three-level resource quota conservation.

mod cases;
mod reference;
mod replay;
mod shrink;

use super::*;
use reference::{Dim4, ModelError, ReferenceModel, inspect_without_drain};

#[derive(Clone, Copy, Debug)]
enum Mode {
    StepDrain,
    Continuous,
}

#[derive(Clone, Debug)]
enum Op {
    Reserve {
        acct: usize,
        amount: Resources,
    },
    ReserveBytes {
        acct: usize,
        bytes: u64,
    },
    MergeSameAccount {
        dst_idx: usize,
        src_idx: usize,
    },
    ResizeBytes {
        ticket_idx: usize,
        target_bytes: u64,
    },
    Transfer {
        ticket_idx: usize,
        target: usize,
    },
    ReserveRequestEnvelope {
        acct: usize,
        bytes: u64,
    },
    ForwardRequest {
        req_idx: usize,
        target: usize,
        publish_ok: bool,
    },
    ConvertEnvelopeRoundtrip {
        env_idx: usize,
        release_raw: bool,
    },
    ReserveActor {
        acct: usize,
        bytes: u64,
    },
    ReleaseReservation {
        ticket_idx: usize,
    },
    ReleaseRawEnvelope {
        env_idx: usize,
    },
    ReleaseActor {
        actor_idx: usize,
    },
}

impl Op {
    const fn kind(&self) -> &'static str {
        match self {
            Self::Reserve { .. } => "reserve",
            Self::ReserveBytes { .. } => "reserve_bytes",
            Self::MergeSameAccount { .. } => "merge_same_account",
            Self::ResizeBytes { .. } => "resize_bytes",
            Self::Transfer { .. } => "transfer",
            Self::ReserveRequestEnvelope { .. } => "reserve_request_envelope",
            Self::ForwardRequest { .. } => "forward_request",
            Self::ConvertEnvelopeRoundtrip { .. } => "convert_envelope_roundtrip",
            Self::ReserveActor { .. } => "reserve_actor",
            Self::ReleaseReservation { .. } => "release_reservation",
            Self::ReleaseRawEnvelope { .. } => "release_raw_envelope",
            Self::ReleaseActor { .. } => "release_actor",
        }
    }
}

const SUITE_NAME: &str = "quota_differential";

fn fail_hit(op_kind: &'static str, invariant: &'static str, detail: String) -> shrink::FailureHit {
    shrink::FailureHit {
        id: shrink::FailureId {
            suite: SUITE_NAME,
            op_kind,
            invariant,
        },
        detail,
    }
}

fn map_runtime_error(
    err: crate::RuntimeError,
    op_kind: &'static str,
    ctx: &str,
) -> Result<ModelError, shrink::FailureHit> {
    match err {
        crate::RuntimeError::ResourceExhausted(detail) => Ok(ModelError::Exhausted(detail.level)),
        crate::RuntimeError::Other(_) => Ok(ModelError::CrossRuntime),
        other => Err(fail_hit(
            op_kind,
            "unexpected_runtime_error",
            format!("{ctx}: unexpected runtime error: {other:?}"),
        )),
    }
}

fn check_reconciled(
    model: &ReferenceModel,
    accounts: &[ResourceAccount],
    mode: Mode,
    op_kind: &'static str,
    ctx: &str,
) -> Result<(), shrink::FailureHit> {
    for (idx, account) in accounts.iter().enumerate() {
        let expected = model.expected_usage(idx);
        match mode {
            Mode::StepDrain => {
                let actual = Dim4::from_resources(account.used());
                if actual != expected {
                    return Err(fail_hit(
                        op_kind,
                        "step_drain_reconcile",
                        format!(
                            "{ctx}: step-drain mismatch on account {idx} ({:?}): actual={actual:?} expected={expected:?}",
                            account.level()
                        ),
                    ));
                }
            }
            Mode::Continuous => {
                let (central, credits) = inspect_without_drain(account);
                if central.bytes < credits.bytes
                    || central.messages < credits.messages
                    || central.requests < credits.requests
                {
                    return Err(fail_hit(
                        op_kind,
                        "continuous_credits_exceed_central",
                        format!(
                            "{ctx}: credits exceed central on account {idx}: central={central:?} credits={credits:?}"
                        ),
                    ));
                }
                let net = central.sub(credits);
                if net != expected {
                    return Err(fail_hit(
                        op_kind,
                        "continuous_net_reconcile",
                        format!(
                            "{ctx}: continuous net mismatch on account {idx}: net={net:?} expected={expected:?} central={central:?} credits={credits:?}"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_final_drained(
    model: &ReferenceModel,
    accounts: &[ResourceAccount],
    ctx: &str,
) -> Result<(), shrink::FailureHit> {
    for (idx, account) in accounts.iter().enumerate() {
        let expected = model.expected_usage(idx);
        let used = Dim4::from_resources(account.used());
        if used != expected {
            return Err(fail_hit(
                "final_drain",
                "final_used_mismatch",
                format!(
                    "{ctx}: final used mismatch on account {idx}: actual={used:?} expected={expected:?}"
                ),
            ));
        }
        let (central, credits) = inspect_without_drain(account);
        if credits != Dim4::default() {
            return Err(fail_hit(
                "final_drain",
                "final_non_zero_credits",
                format!(
                    "{ctx}: non-zero credits after drain on account {idx}: credits={credits:?}"
                ),
            ));
        }
        if central != expected {
            return Err(fail_hit(
                "final_drain",
                "final_central_mismatch",
                format!(
                    "{ctx}: central != expected after drain on account {idx}: central={central:?} expected={expected:?}"
                ),
            ));
        }
    }
    Ok(())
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
