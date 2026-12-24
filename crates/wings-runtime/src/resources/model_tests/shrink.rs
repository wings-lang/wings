//! Delta-debugging shrinker for failing quota operation sequences.

use super::*;

/// Removes chunks and then individual operations while `fails` still holds,
/// returning a minimal failing subsequence (possibly empty).
fn shrink_ops(ops: &[Op], fails: impl Fn(&[Op]) -> bool) -> Vec<Op> {
    let mut current = ops.to_vec();
    let mut chunk = current.len().max(1);
    while chunk > 0 {
        let mut index = 0;
        while index < current.len() {
            let end = (index + chunk).min(current.len());
            let mut candidate = current.clone();
            candidate.drain(index..end);
            if fails(&candidate) {
                current = candidate;
            } else {
                index += chunk;
            }
        }
        chunk /= 2;
    }
    current
}

fn is_failure(ops: &[Op], mode: Mode, seed: u64) -> Option<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        replay_sequence(ops, mode, seed);
    }))
    .err()
    .map(|payload| {
        if let Some(text) = payload.downcast_ref::<&str>() {
            (*text).to_owned()
        } else if let Some(text) = payload.downcast_ref::<String>() {
            text.clone()
        } else {
            "non-string panic payload".to_owned()
        }
    })
}

/// Runs one generated sequence, shrinking it on failure so the panic reports a
/// small reproducing subsequence instead of all 80 generated operations.
pub(super) fn check_sequence(ops: &[Op], mode: Mode, seed: u64) {
    let Some(message) = is_failure(ops, mode, seed) else {
        return;
    };
    let shrunk = shrink_ops(ops, |candidate| is_failure(candidate, mode, seed).is_some());
    panic!(
        "seed={seed} mode={mode:?} failed: {message}\nshrunk {} -> {} ops: {shrunk:?}",
        ops.len(),
        shrunk.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reserve_bytes(acct: usize, bytes: u64) -> Op {
        Op::ReserveBytes { acct, bytes }
    }

    #[test]
    fn shrink_ops_keeps_only_the_minimal_failing_subsequence() {
        let ops = vec![
            reserve_bytes(1, 8),
            reserve_bytes(2, 64),
            reserve_bytes(0, 16),
            reserve_bytes(3, 64),
            reserve_bytes(1, 32),
        ];
        let fails = |candidate: &[Op]| {
            candidate
                .iter()
                .filter(|op| matches!(op, Op::ReserveBytes { bytes: 64, .. }))
                .count()
                >= 2
        };
        let shrunk = shrink_ops(&ops, fails);
        assert_eq!(shrunk.len(), 2);
        assert!(matches!(shrunk[0], Op::ReserveBytes { acct: 2, bytes: 64 }));
        assert!(matches!(shrunk[1], Op::ReserveBytes { acct: 3, bytes: 64 }));
    }

    #[test]
    fn shrink_ops_returns_empty_when_empty_sequence_fails() {
        let ops = vec![reserve_bytes(1, 8), reserve_bytes(2, 16)];
        assert!(shrink_ops(&ops, |_| true).is_empty());
    }

    #[test]
    fn shrink_ops_preserves_sequence_when_no_reduction_fails() {
        let ops = vec![reserve_bytes(1, 8), reserve_bytes(2, 16)];
        let fails = |candidate: &[Op]| candidate.len() == ops.len();
        assert_eq!(shrink_ops(&ops, fails).len(), ops.len());
    }
}
