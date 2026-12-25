use super::*;

pub(super) fn replay_sequence(ops: &[Op], mode: Mode, seed: u64) -> Result<(), shrink::FailureHit> {
    let (mut model, accounts) = build_topology();
    let baseline: Vec<Dim4> = (0..accounts.len())
        .map(|i| model.expected_usage(i))
        .collect();
    check_reconciled(&model, &accounts, mode, "initial", "initial")?;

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
        let op_kind = op.kind();
        let ctx = format!("seed={seed} mode={mode:?} step={step} op={op:?}");
        match *op {
            Op::Reserve { acct, amount } => {
                let exp = model.reserve(acct, amount);
                let act = accounts[acct].reserve_checked(amount);
                match (exp, act) {
                    (Ok(id), Ok(res)) => {
                        if res.amount() != amount {
                            return Err(fail_hit(
                                op_kind,
                                "reservation_amount_mismatch",
                                format!("{ctx}: actual={:?} expected={amount:?}", res.amount()),
                            ));
                        }
                        if !res.account().same(&accounts[acct]) {
                            return Err(fail_hit(
                                op_kind,
                                "reservation_owner_mismatch",
                                format!("{ctx}: reservation owner account mismatch"),
                            ));
                        }
                        reservations.push(LiveRes {
                            id,
                            owner: acct,
                            res,
                        });
                    }
                    (Err(e), Err(a)) => {
                        let mapped = map_runtime_error(a, op_kind, &ctx)?;
                        if mapped != e {
                            return Err(fail_hit(
                                op_kind,
                                "error_kind_mismatch",
                                format!("{ctx}: actual={mapped:?} expected={e:?}"),
                            ));
                        }
                    }
                    (e, a) => {
                        return Err(fail_hit(
                            op_kind,
                            "outcome_mismatch",
                            format!("{ctx}: reserve mismatch exp={e:?} act={:?}", a.err()),
                        ));
                    }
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
                        if res.amount() != amount {
                            return Err(fail_hit(
                                op_kind,
                                "reservation_amount_mismatch",
                                format!("{ctx}: actual={:?} expected={amount:?}", res.amount()),
                            ));
                        }
                        reservations.push(LiveRes {
                            id,
                            owner: acct,
                            res,
                        });
                    }
                    (Err(_), Err(_)) => {}
                    (e, a) => {
                        return Err(fail_hit(
                            op_kind,
                            "outcome_mismatch",
                            format!("{ctx}: reserve_bytes mismatch exp={e:?} act={:?}", a.err()),
                        ));
                    }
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
                        let actual = Dim4::from_resources(dst.res.amount());
                        let expected = model.tickets[&dst.id].amount;
                        if actual != expected {
                            return Err(fail_hit(
                                op_kind,
                                "merged_amount_mismatch",
                                format!("{ctx}: actual={actual:?} expected={expected:?}"),
                            ));
                        }
                    }
                }
            }
            Op::ResizeBytes {
                ticket_idx,
                target_bytes,
            } => {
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
                            let actual = reservations[idx].res.amount().bytes;
                            if actual != target_bytes {
                                return Err(fail_hit(
                                    op_kind,
                                    "resized_bytes_mismatch",
                                    format!("{ctx}: actual={actual} expected={target_bytes}"),
                                ));
                            }
                        }
                        (Err(_), Err(_)) => {
                            let actual = reservations[idx].res.amount();
                            if actual != before {
                                return Err(fail_hit(
                                    op_kind,
                                    "failed_resize_not_rolled_back",
                                    format!("{ctx}: actual={actual:?} before={before:?}"),
                                ));
                            }
                        }
                        (e, a) => {
                            return Err(fail_hit(
                                op_kind,
                                "outcome_mismatch",
                                format!("{ctx}: resize_bytes mismatch exp={e:?} act={a:?}"),
                            ));
                        }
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
                            if !reservations[idx].res.account().same(&accounts[target]) {
                                return Err(fail_hit(
                                    op_kind,
                                    "transfer_owner_mismatch",
                                    format!("{ctx}: transferred owner mismatch"),
                                ));
                            }
                            if reservations[idx].res.amount() != before_amount {
                                return Err(fail_hit(
                                    op_kind,
                                    "transfer_amount_changed",
                                    format!(
                                        "{ctx}: actual={:?} expected={before_amount:?}",
                                        reservations[idx].res.amount()
                                    ),
                                ));
                            }
                        }
                        (Err(e), Err(a)) => {
                            let mapped = map_runtime_error(a, op_kind, &ctx)?;
                            if mapped != e {
                                return Err(fail_hit(
                                    op_kind,
                                    "error_kind_mismatch",
                                    format!("{ctx}: actual={mapped:?} expected={e:?}"),
                                ));
                            }
                            if !reservations[idx]
                                .res
                                .account()
                                .same(&accounts[before_owner])
                            {
                                return Err(fail_hit(
                                    op_kind,
                                    "failed_transfer_owner_changed",
                                    format!("{ctx}: failed transfer changed owner"),
                                ));
                            }
                            if reservations[idx].res.amount() != before_amount {
                                return Err(fail_hit(
                                    op_kind,
                                    "failed_transfer_amount_changed",
                                    format!(
                                        "{ctx}: actual={:?} expected={before_amount:?}",
                                        reservations[idx].res.amount()
                                    ),
                                ));
                            }
                        }
                        (e, a) => {
                            return Err(fail_hit(
                                op_kind,
                                "outcome_mismatch",
                                format!("{ctx}: transfer mismatch exp={e:?} act={a:?}"),
                            ));
                        }
                    }
                }
            }
            Op::ReserveRequestEnvelope { acct, bytes } => {
                let exp = model.reserve_request_envelope_raw(acct, bytes);
                let act = accounts[acct].reserve_request_envelope_raw(bytes);
                match (exp, act) {
                    (Ok((env_id, req_id)), Ok((compact_bytes, req_res))) => {
                        if u64::from(compact_bytes) != bytes {
                            return Err(fail_hit(
                                op_kind,
                                "envelope_bytes_mismatch",
                                format!("{ctx}: actual={compact_bytes} expected={bytes}"),
                            ));
                        }
                        if req_res.amount().requests != 1 {
                            return Err(fail_hit(
                                op_kind,
                                "request_count_mismatch",
                                format!("{ctx}: actual={} expected=1", req_res.amount().requests),
                            ));
                        }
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
                    (Err(e), Err(a)) => {
                        let mapped = map_runtime_error(a, op_kind, &ctx)?;
                        if mapped != e {
                            return Err(fail_hit(
                                op_kind,
                                "error_kind_mismatch",
                                format!("{ctx}: actual={mapped:?} expected={e:?}"),
                            ));
                        }
                    }
                    (e, a) => {
                        return Err(fail_hit(
                            op_kind,
                            "outcome_mismatch",
                            format!("{ctx}: req_env mismatch exp={e:?} act={:?}", a.err()),
                        ));
                    }
                }
            }
            Op::ForwardRequest {
                req_idx,
                target,
                publish_ok,
            } => {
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
                    let act = reservations[idx]
                        .res
                        .forward_request(&accounts[target], || publish_ok.then_some(42usize));
                    if act.is_some() != exp_ok {
                        return Err(fail_hit(
                            op_kind,
                            "outcome_mismatch",
                            format!("{ctx}: actual_ok={} expected_ok={exp_ok}", act.is_some()),
                        ));
                    }
                    if exp_ok {
                        reservations[idx].owner = target;
                        if !reservations[idx].res.account().same(&accounts[target]) {
                            return Err(fail_hit(
                                op_kind,
                                "forward_owner_mismatch",
                                format!("{ctx}: forwarded owner mismatch"),
                            ));
                        }
                    } else if !reservations[idx]
                        .res
                        .account()
                        .same(&accounts[before_owner])
                    {
                        return Err(fail_hit(
                            op_kind,
                            "failed_forward_owner_changed",
                            format!("{ctx}: failed forward changed owner"),
                        ));
                    }
                }
            }
            Op::ConvertEnvelopeRoundtrip {
                env_idx,
                release_raw,
            } => {
                if !raw_envs.is_empty() {
                    let idx = env_idx % raw_envs.len();
                    let item = raw_envs.remove(idx);
                    let charge = EnvelopeCharge::from_raw(
                        &accounts[item.owner],
                        item.bytes,
                        item.has_msg,
                        item.gated,
                    );
                    check_reconciled(
                        &model,
                        &accounts,
                        mode,
                        op_kind,
                        &format!("{ctx} after from_raw"),
                    )?;
                    let res = charge.into_reservation();
                    check_reconciled(
                        &model,
                        &accounts,
                        mode,
                        op_kind,
                        &format!("{ctx} after into_res"),
                    )?;
                    let charge2 = EnvelopeCharge::from_reservation(res);
                    check_reconciled(
                        &model,
                        &accounts,
                        mode,
                        op_kind,
                        &format!("{ctx} after from_res"),
                    )?;
                    if release_raw {
                        let (b, hm, g) = charge2.into_raw();
                        check_reconciled(
                            &model,
                            &accounts,
                            mode,
                            op_kind,
                            &format!("{ctx} after into_raw"),
                        )?;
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
                        if raw_bytes != bytes {
                            return Err(fail_hit(
                                op_kind,
                                "actor_bytes_mismatch",
                                format!("{ctx}: actual={raw_bytes} expected={bytes}"),
                            ));
                        }
                        actors.push(LiveActor {
                            id,
                            owner: acct,
                            bytes: raw_bytes,
                        });
                    }
                    (Err(e), Err(a)) => {
                        let mapped = map_runtime_error(a, op_kind, &ctx)?;
                        if mapped != e {
                            return Err(fail_hit(
                                op_kind,
                                "error_kind_mismatch",
                                format!("{ctx}: actual={mapped:?} expected={e:?}"),
                            ));
                        }
                    }
                    (e, a) => {
                        return Err(fail_hit(
                            op_kind,
                            "outcome_mismatch",
                            format!("{ctx}: reserve_actor mismatch exp={e:?} act={:?}", a.err()),
                        ));
                    }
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
        check_reconciled(&model, &accounts, mode, op_kind, &ctx)?;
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

    check_reconciled(
        &model,
        &accounts,
        mode,
        "cleanup",
        &format!("seed={seed} after cleanup"),
    )?;
    check_final_drained(&model, &accounts, &format!("seed={seed} final drain"))?;
    for (idx, account) in accounts.iter().enumerate() {
        let actual = Dim4::from_resources(account.used());
        if actual != baseline[idx] {
            return Err(fail_hit(
                "baseline",
                "account_not_returned_to_baseline",
                format!(
                    "seed={seed}: account {idx} did not return to topology baseline: actual={actual:?} baseline={:?}",
                    baseline[idx]
                ),
            ));
        }
    }
    Ok(())
}
