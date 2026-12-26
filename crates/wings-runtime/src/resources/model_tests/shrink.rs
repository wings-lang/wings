//! Identity-locked delta-debugging shrinker for failing quota operation sequences.

use super::*;

/// Stable identity for a classified failure.
///
/// Seeds, step indices, dynamic values, and diagnostic text are intentionally
/// excluded so shrinking only compares the underlying bug class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct FailureId {
    pub(super) suite: &'static str,
    pub(super) op_kind: &'static str,
    pub(super) invariant: &'static str,
}

#[derive(Clone, Debug)]
pub(super) struct FailureHit {
    pub(super) id: FailureId,
    pub(super) detail: String,
}

#[derive(Clone, Debug)]
pub(super) enum ReplayOutcome {
    Passed,
    Classified(FailureHit),
    UnclassifiedPanic(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShrinkStatus {
    Finished,
    BudgetExhausted,
}

#[derive(Clone, Debug)]
pub(super) struct ShrinkResult {
    pub(super) ops: Vec<Op>,
    pub(super) lock: FailureId,
    pub(super) detail: String,
    pub(super) secondary: Vec<FailureId>,
    pub(super) replays_used: usize,
    pub(super) status: ShrinkStatus,
}

const DEFAULT_MAX_SHRINK_REPLAYS: usize = 512;

fn note_secondary(secondary: &mut Vec<FailureId>, id: FailureId) {
    if !secondary.contains(&id) {
        secondary.push(id);
    }
}

/// Removes chunks and then individual operations while the candidate still
/// reproduces `initial_hit.id`, bounded by `max_replays`.
///
/// Finishing the pass (`ShrinkStatus::Finished`) does not guarantee global
/// minimality; `ShrinkStatus::BudgetExhausted` indicates the replay limit was
/// reached before the pass completed.
pub(super) fn shrink_with_lock(
    ops: &[Op],
    initial_hit: FailureHit,
    max_replays: usize,
    mut eval: impl FnMut(&[Op]) -> ReplayOutcome,
) -> ShrinkResult {
    let lock = initial_hit.id;
    let mut current = ops.to_vec();
    let mut detail = initial_hit.detail;
    let mut secondary = Vec::new();
    let mut replays_used = 0usize;
    let mut status = ShrinkStatus::Finished;

    let mut chunk = current.len();
    while chunk > 0 {
        let mut index = 0usize;
        while index < current.len() {
            if replays_used >= max_replays {
                status = ShrinkStatus::BudgetExhausted;
                return ShrinkResult {
                    ops: current,
                    lock,
                    detail,
                    secondary,
                    replays_used,
                    status,
                };
            }
            let end = (index + chunk).min(current.len());
            let mut candidate = current.clone();
            candidate.drain(index..end);
            replays_used += 1;
            match eval(&candidate) {
                ReplayOutcome::Classified(hit) if hit.id == lock => {
                    current = candidate;
                    detail = hit.detail;
                }
                ReplayOutcome::Classified(hit) => {
                    note_secondary(&mut secondary, hit.id);
                    index += chunk;
                }
                ReplayOutcome::Passed | ReplayOutcome::UnclassifiedPanic(_) => {
                    index += chunk;
                }
            }
        }
        chunk /= 2;
    }

    ShrinkResult {
        ops: current,
        lock,
        detail,
        secondary,
        replays_used,
        status,
    }
}

fn extract_panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn evaluate_replay(ops: &[Op], mode: Mode, seed: u64) -> ReplayOutcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        replay::replay_sequence(ops, mode, seed)
    })) {
        Ok(Ok(())) => ReplayOutcome::Passed,
        Ok(Err(hit)) => ReplayOutcome::Classified(hit),
        Err(payload) => ReplayOutcome::UnclassifiedPanic(extract_panic_message(payload)),
    }
}

fn format_failure_report(
    seed: u64,
    mode: Mode,
    orig_len: usize,
    outcome: &ReplayOutcome,
    shrunk: Option<&ShrinkResult>,
    orig_ops: &[Op],
) -> String {
    match (outcome, shrunk) {
        (ReplayOutcome::Classified(_), Some(res)) => {
            format!(
                "seed={seed} mode={mode:?} failure_id={:?} status={:?} replays={} secondary={:?} detail={}\nshrunk {} -> {} ops: {:?}",
                res.lock,
                res.status,
                res.replays_used,
                res.secondary,
                res.detail,
                orig_len,
                res.ops.len(),
                res.ops
            )
        }
        (ReplayOutcome::UnclassifiedPanic(msg), _) => {
            format!(
                "seed={seed} mode={mode:?} unclassified_panic (original sequence preserved): {msg}\nops ({orig_len}): {orig_ops:?}"
            )
        }
        _ => unreachable!(),
    }
}

/// Runs one generated sequence, shrinking classified failures while locking the
/// original `FailureId`, and preserving unclassified panics as-is.
pub(super) fn check_sequence(ops: &[Op], mode: Mode, seed: u64) {
    let initial = evaluate_replay(ops, mode, seed);
    match initial {
        ReplayOutcome::Passed => {}
        ReplayOutcome::UnclassifiedPanic(_) => {
            panic!(
                "{}",
                format_failure_report(seed, mode, ops.len(), &initial, None, ops)
            );
        }
        ReplayOutcome::Classified(ref hit) => {
            let result =
                shrink_with_lock(ops, hit.clone(), DEFAULT_MAX_SHRINK_REPLAYS, |candidate| {
                    evaluate_replay(candidate, mode, seed)
                });
            panic!(
                "{}",
                format_failure_report(seed, mode, ops.len(), &initial, Some(&result), ops)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID_A: FailureId = FailureId {
        suite: "quota_differential",
        op_kind: "reserve_bytes",
        invariant: "invariant_a",
    };
    const ID_B: FailureId = FailureId {
        suite: "quota_differential",
        op_kind: "reserve_bytes",
        invariant: "invariant_b",
    };

    fn reserve_bytes(acct: usize, bytes: u64) -> Op {
        Op::ReserveBytes { acct, bytes }
    }

    #[test]
    fn shrink_locks_original_failure_id_and_records_secondary() {
        // Original sequence has bytes=64 (acct 1) + bytes=128 (acct 2) + bytes=64 (acct 3).
        // Rule: if bytes=128 is present and count(bytes=64) >= 1 -> ID_A.
        //       if bytes=128 is absent and count(bytes=64) >= 1 -> ID_B.
        let ops = vec![
            reserve_bytes(0, 8),
            reserve_bytes(1, 64),
            reserve_bytes(2, 128),
            reserve_bytes(3, 64),
        ];
        let eval = |candidate: &[Op]| {
            let has_128 = candidate
                .iter()
                .any(|op| matches!(op, Op::ReserveBytes { bytes: 128, .. }));
            let count_64 = candidate
                .iter()
                .filter(|op| matches!(op, Op::ReserveBytes { bytes: 64, .. }))
                .count();
            if has_128 && count_64 >= 1 {
                ReplayOutcome::Classified(FailureHit {
                    id: ID_A,
                    detail: format!("A with len={} count_64={count_64}", candidate.len()),
                })
            } else if !has_128 && count_64 >= 1 {
                ReplayOutcome::Classified(FailureHit {
                    id: ID_B,
                    detail: format!("B with len={}", candidate.len()),
                })
            } else {
                ReplayOutcome::Passed
            }
        };

        let initial = match eval(&ops) {
            ReplayOutcome::Classified(hit) => hit,
            other => panic!("expected initial failure A, got {other:?}"),
        };
        assert_eq!(initial.id, ID_A);

        let res = shrink_with_lock(&ops, initial, 64, eval);
        assert_eq!(res.status, ShrinkStatus::Finished);
        assert_eq!(res.lock, ID_A);
        assert_eq!(res.ops.len(), 2);
        // Replaying the shrunk sequence still reproduces ID_A.
        match eval(&res.ops) {
            ReplayOutcome::Classified(hit) => assert_eq!(hit.id, ID_A),
            other => panic!("shrunk sequence did not reproduce ID_A: {other:?}"),
        }
        // Deleting bytes=128 triggered ID_B, which was rejected and recorded in secondary.
        assert_eq!(res.secondary, vec![ID_B]);
    }

    #[test]
    fn shrink_accepts_same_failure_id_when_dynamic_values_change() {
        let ops = vec![
            reserve_bytes(0, 8),
            reserve_bytes(1, 64),
            reserve_bytes(2, 16),
            reserve_bytes(3, 64),
        ];
        let eval = |candidate: &[Op]| {
            let total: u64 = candidate
                .iter()
                .map(|op| match *op {
                    Op::ReserveBytes { bytes, .. } => bytes,
                    _ => 0,
                })
                .sum();
            let count_64 = candidate
                .iter()
                .filter(|op| matches!(op, Op::ReserveBytes { bytes: 64, .. }))
                .count();
            if count_64 >= 2 {
                // Dynamic total and step count change across candidates, but FailureId is identical.
                ReplayOutcome::Classified(FailureHit {
                    id: ID_A,
                    detail: format!("total_bytes={total} steps={}", candidate.len()),
                })
            } else {
                ReplayOutcome::Passed
            }
        };

        let initial = match eval(&ops) {
            ReplayOutcome::Classified(hit) => hit,
            other => panic!("expected ID_A, got {other:?}"),
        };
        let res = shrink_with_lock(&ops, initial, 64, eval);
        assert_eq!(res.status, ShrinkStatus::Finished);
        assert_eq!(res.ops.len(), 2);
        assert_eq!(res.detail, "total_bytes=128 steps=2");
        assert!(res.secondary.is_empty());
    }

    #[test]
    fn shrink_handles_empty_sequence() {
        let ops: Vec<Op> = Vec::new();
        let initial = FailureHit {
            id: ID_A,
            detail: "fails on empty".to_owned(),
        };
        let res = shrink_with_lock(&ops, initial, 16, |_| {
            ReplayOutcome::Classified(FailureHit {
                id: ID_A,
                detail: "fails on empty".to_owned(),
            })
        });
        assert!(res.ops.is_empty());
        assert_eq!(res.replays_used, 0);
        assert_eq!(res.status, ShrinkStatus::Finished);

        // Non-empty sequence that also fails on empty shrinks to empty.
        let non_empty = vec![reserve_bytes(1, 8), reserve_bytes(2, 16)];
        let initial2 = FailureHit {
            id: ID_A,
            detail: "always fails".to_owned(),
        };
        let res2 = shrink_with_lock(&non_empty, initial2, 16, |_| {
            ReplayOutcome::Classified(FailureHit {
                id: ID_A,
                detail: "always fails".to_owned(),
            })
        });
        assert!(res2.ops.is_empty());
        assert_eq!(res2.status, ShrinkStatus::Finished);
    }

    #[test]
    fn shrink_distinguishes_budget_exhaustion_from_finished() {
        let ops = vec![
            reserve_bytes(0, 8),
            reserve_bytes(1, 16),
            reserve_bytes(2, 32),
            reserve_bytes(3, 64),
        ];
        let eval = |candidate: &[Op]| {
            if candidate.len() == ops.len() {
                ReplayOutcome::Classified(FailureHit {
                    id: ID_A,
                    detail: "needs all ops".to_owned(),
                })
            } else {
                ReplayOutcome::Passed
            }
        };
        let initial = FailureHit {
            id: ID_A,
            detail: "needs all ops".to_owned(),
        };
        let res = shrink_with_lock(&ops, initial, 2, eval);
        assert_eq!(res.status, ShrinkStatus::BudgetExhausted);
        assert_eq!(res.replays_used, 2);
        assert_eq!(res.ops.len(), ops.len());
        assert!(matches!(eval(&res.ops), ReplayOutcome::Classified(hit) if hit.id == ID_A));
    }

    #[test]
    fn unclassified_panic_preserves_original_sequence_in_report() {
        let ops = vec![reserve_bytes(1, 8), reserve_bytes(2, 16)];
        let outcome = ReplayOutcome::UnclassifiedPanic("unexpected index panic".to_owned());
        let report = format_failure_report(7, Mode::StepDrain, ops.len(), &outcome, None, &ops);
        assert!(report.contains("unclassified_panic"));
        assert!(report.contains("ops (2)"));
        assert!(report.contains("unexpected index panic"));
    }
}
