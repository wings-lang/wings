//! P0.3 independent verification of SRA-rewritten GC root plans.

use std::collections::BTreeSet;

use wings_abi::{MAX_SHADOW_ROOTS, ValueType};
use wings_ir::{Function, Instruction, Operation, Operator, Register, RootPlan};

use super::RecordAnalysis;
use crate::sra::alias::resolve;

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn ref_record(schema: u16, arguments: Vec<Register>) -> Operation {
    Operation::RecordNew { schema, arguments }
}

fn read_field(value: Register, field: usize) -> Operation {
    Operation::RecordField { value, field }
}

/// Independent reachability oracle: collects all concrete (non-elided,
/// forwarded-resolved) reference registers that must stay reachable for `reg`
/// to remain valid across GC.
fn expected_reachable_leaves(
    function: &Function,
    analysis: &RecordAnalysis,
    reg: Register,
    out: &mut BTreeSet<Register>,
) {
    let resolved = resolve(&analysis.forwarded, reg);
    if !function.instructions[resolved].ty.is_reference() {
        return;
    }
    if analysis.elided[resolved] {
        match &function.instructions[resolved].operation {
            Operation::RecordNew { arguments, .. } => {
                for &arg in arguments {
                    expected_reachable_leaves(function, analysis, arg, out);
                }
            }
            Operation::PrependInt(_, tail) => {
                expected_reachable_leaves(function, analysis, *tail, out);
            }
            Operation::PrependRef(head, tail) => {
                expected_reachable_leaves(function, analysis, *head, out);
                expected_reachable_leaves(function, analysis, *tail, out);
            }
            other => panic!("unexpected elided op at reg {resolved}: {other:?}"),
        }
    } else {
        out.insert(resolved);
    }
}

fn verify_rewritten_plan(
    function: &Function,
    analysis: &RecordAnalysis,
    original: &RootPlan,
    rewritten: &RootPlan,
    max_budget: usize,
    label: &str,
) {
    assert_eq!(
        rewritten.at.len(),
        original.at.len(),
        "{label}: checkpoint count mismatch"
    );
    let mut max_seen = 0usize;
    for (point, (orig_live, new_live)) in original.at.iter().zip(&rewritten.at).enumerate() {
        let mut seen = BTreeSet::new();
        for &reg in new_live {
            assert!(
                seen.insert(reg),
                "{label}: duplicate root {reg} at checkpoint {point}: {new_live:?}"
            );
            assert!(
                function.instructions[reg].ty.is_reference(),
                "{label}: non-reference root {reg} at checkpoint {point}"
            );
            assert!(
                !analysis.elided[reg],
                "{label}: elided register {reg} published at checkpoint {point}"
            );
            assert!(
                analysis.forwarded[reg].is_none(),
                "{label}: forwarded register {reg} published at checkpoint {point}"
            );
        }
        let mut expected = BTreeSet::new();
        for &orig_reg in orig_live {
            expected_reachable_leaves(function, analysis, orig_reg, &mut expected);
        }
        let missing: Vec<Register> = expected.difference(&seen).copied().collect();
        assert!(
            missing.is_empty(),
            "{label}: dropped reachable roots {missing:?} at checkpoint {point} (expected={expected:?}, actual={seen:?})"
        );
        assert_eq!(
            seen, expected,
            "{label}: rewritten roots diverged at checkpoint {point}"
        );
        max_seen = max_seen.max(new_live.len());
    }
    assert_eq!(
        rewritten.capacity, max_seen,
        "{label}: capacity does not match max checkpoint width"
    );
    assert!(
        rewritten.capacity <= max_budget,
        "{label}: capacity {} exceeded budget {max_budget}",
        rewritten.capacity
    );
}

#[test]
fn shared_and_distinct_ref_fields_across_gc_deduplicate_roots() {
    // r = RecordNew(a, a, b); Collect; read all three fields after GC.
    // `a` is referenced by two fields and `b` by one: after eliding `r`,
    // `Collect` must root `[a, b]` without duplicating `a`.
    let function = Function {
        instructions: vec![
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("alpha".into()),
            ), // 0: a
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("beta".into()),
            ), // 1: b
            inst(ValueType::RecordRef(0), ref_record(0, vec![0, 0, 1])), // 2: r(a, a, b)
            inst(ValueType::Unit, Operation::Collect),                   // 3: GC
            inst(ValueType::StringRef, read_field(2, 0)),                // 4 -> a
            inst(ValueType::StringRef, read_field(2, 1)),                // 5 -> a
            inst(ValueType::StringRef, read_field(2, 2)),                // 6 -> b
            inst(ValueType::StringRef, Operation::ConcatStrings(4, 5)),  // 7
            inst(ValueType::StringRef, Operation::ConcatStrings(7, 6)),  // 8
        ],
        state: 8,
        reply: 8,
    };
    let original = function.root_plan();
    let mut analysis = RecordAnalysis::analyze(&function);
    assert!(analysis.elided[2]);
    assert_eq!(analysis.forwarded[4], Some(0));
    assert_eq!(analysis.forwarded[5], Some(0));
    assert_eq!(analysis.forwarded[6], Some(1));

    let mut rewritten = function.root_plan();
    analysis.rewrite_root_plan(&function, &mut rewritten);
    verify_rewritten_plan(
        &function,
        &analysis,
        &original,
        &rewritten,
        MAX_SHADOW_ROOTS,
        "shared_and_distinct_flat",
    );
    assert_eq!(rewritten.at[3], vec![0, 1]);
    assert_eq!(rewritten.capacity, 2);

    // Nested elided records sharing `a`: inner = (a, a), outer = (inner, b).
    let nested = Function {
        instructions: vec![
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("alpha".into()),
            ), // 0: a
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("beta".into()),
            ), // 1: b
            inst(ValueType::RecordRef(0), ref_record(0, vec![0, 0])), // 2: inner(a, a)
            inst(ValueType::RecordRef(1), ref_record(1, vec![2, 1])), // 3: outer(inner, b)
            inst(ValueType::Unit, Operation::Collect),                // 4: GC
            inst(ValueType::RecordRef(0), read_field(3, 0)),          // 5 -> inner
            inst(ValueType::StringRef, read_field(5, 0)),             // 6 -> a
            inst(ValueType::StringRef, read_field(5, 1)),             // 7 -> a
            inst(ValueType::StringRef, read_field(3, 1)),             // 8 -> b
            inst(ValueType::StringRef, Operation::ConcatStrings(6, 7)), // 9
            inst(ValueType::StringRef, Operation::ConcatStrings(9, 8)), // 10
        ],
        state: 10,
        reply: 10,
    };
    let orig_nested = nested.root_plan();
    let mut nested_analysis = RecordAnalysis::analyze(&nested);
    assert!(nested_analysis.elided[2]);
    assert!(nested_analysis.elided[3]);
    let mut rewritten_nested = nested.root_plan();
    nested_analysis.rewrite_root_plan(&nested, &mut rewritten_nested);
    verify_rewritten_plan(
        &nested,
        &nested_analysis,
        &orig_nested,
        &rewritten_nested,
        MAX_SHADOW_ROOTS,
        "shared_and_distinct_nested",
    );
    assert_eq!(rewritten_nested.at[4], vec![0, 1]);
    assert_eq!(rewritten_nested.capacity, 2);
}

fn build_budget_expansion_case(extra_live: usize, with_call: bool) -> (Function, Register) {
    // Creates 4 distinct reference fields `a, b, c, d`, packs them into an elidable
    // record `rec = RecordNew(a, b, c, d)`, then allocates `extra_live` other live
    // references. Reading and immediately taking `StringLen` of each field keeps
    // pre-SRA peak live roots at `2 + extra_live` (at `StringLen(f_i)` where `rec`
    // and `f_i` are live), while post-SRA expansion at `Collect` needs `4 + extra_live`.
    let mut instructions = vec![
        inst(ValueType::StringRef, Operation::StringLiteral("a".into())), // 0
        inst(ValueType::StringRef, Operation::StringLiteral("b".into())), // 1
        inst(ValueType::StringRef, Operation::StringLiteral("c".into())), // 2
        inst(ValueType::StringRef, Operation::StringLiteral("d".into())), // 3
        inst(ValueType::RecordRef(0), ref_record(0, vec![0, 1, 2, 3])),   // 4: rec
    ];
    let rec_reg = 4;
    let mut extras = Vec::with_capacity(extra_live);
    for _ in 0..extra_live {
        let r = instructions.len();
        instructions.push(inst(ValueType::ListRef(0), Operation::EmptyInts));
        extras.push(r);
    }
    if with_call {
        let zero = instructions.len();
        instructions.push(inst(ValueType::Int, Operation::Constant(0)));
        instructions.push(inst(
            ValueType::Int,
            Operation::Call {
                function: 0,
                arguments: vec![zero],
            },
        ));
    }
    instructions.push(inst(ValueType::Unit, Operation::Collect));
    let mut acc = instructions.len();
    instructions.push(inst(ValueType::Int, Operation::Constant(0)));
    for field in 0..4 {
        let f = instructions.len();
        instructions.push(inst(ValueType::StringRef, read_field(rec_reg, field)));
        let len = instructions.len();
        instructions.push(inst(ValueType::Int, Operation::StringLen(f)));
        let next = instructions.len();
        instructions.push(inst(
            ValueType::Int,
            Operation::Binary(Operator::Add, acc, len),
        ));
        acc = next;
    }
    for &ex in &extras {
        let flag = instructions.len();
        instructions.push(inst(ValueType::Bool, Operation::IsEmptyInts(ex)));
        let next = instructions.len();
        instructions.push(inst(
            ValueType::Int,
            Operation::Binary(Operator::Add, acc, flag),
        ));
        acc = next;
    }
    (
        Function {
            instructions,
            state: acc,
            reply: acc,
        },
        rec_reg,
    )
}

#[test]
fn exact_budget_keeps_elision_and_over_by_one_retracts_without_dropping_roots() {
    // extra_live = 60 => pre-SRA = 62, expanded = 64 (exact MAX_SHADOW_ROOTS).
    let (exact_fn, exact_rec) = build_budget_expansion_case(60, false);
    let exact_orig = exact_fn.root_plan();
    assert_eq!(exact_orig.capacity, 62);
    let mut exact_analysis = RecordAnalysis::analyze(&exact_fn);
    assert!(exact_analysis.elided[exact_rec]);
    let exact_rewritten = exact_analysis.plan_for_body(&exact_fn, false);
    assert!(
        exact_analysis.elided[exact_rec],
        "exact 64-root expansion should stay elided"
    );
    assert_eq!(exact_rewritten.capacity, MAX_SHADOW_ROOTS);
    verify_rewritten_plan(
        &exact_fn,
        &exact_analysis,
        &exact_orig,
        &exact_rewritten,
        MAX_SHADOW_ROOTS,
        "exact_64_budget",
    );

    // extra_live = 61 => pre-SRA = 63, expanded = 65 (MAX_SHADOW_ROOTS + 1).
    // Must retract elision of `rec` so capacity stays 63 <= 64 and no root is dropped.
    let (over_fn, over_rec) = build_budget_expansion_case(61, false);
    let over_orig = over_fn.root_plan();
    assert_eq!(over_orig.capacity, 63);
    let mut over_analysis = RecordAnalysis::analyze(&over_fn);
    assert!(over_analysis.elided[over_rec]);
    let over_rewritten = over_analysis.plan_for_body(&over_fn, false);
    assert!(
        !over_analysis.elided[over_rec],
        "65-root expansion must retract elision"
    );
    assert_eq!(over_rewritten.capacity, 63);
    verify_rewritten_plan(
        &over_fn,
        &over_analysis,
        &over_orig,
        &over_rewritten,
        MAX_SHADOW_ROOTS,
        "over_by_one_65_budget",
    );
}

#[test]
fn procedures_and_call_containing_bodies_never_exceed_pre_sra_capacity() {
    // extra_live = 4 => pre-SRA capacity = 6, expanded = 8 (4 + 4).
    // For both a procedure (`is_procedure = true`) and a handler with `Call`,
    // `plan_for_body` must cap capacity at pre-SRA capacity (6) by retracting `rec`.
    for (is_procedure, with_call, label) in [
        (true, false, "procedure_without_call"),
        (false, true, "handler_with_call"),
        (true, true, "procedure_with_call"),
    ] {
        let (function, rec_reg) = build_budget_expansion_case(4, with_call);
        let original = function.root_plan();
        assert_eq!(original.capacity, 6, "{label}");
        let mut analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[rec_reg], "{label}");
        let rewritten = analysis.plan_for_body(&function, is_procedure);
        assert!(
            !analysis.elided[rec_reg],
            "{label}: elision should be retracted to preserve call-chain root budget"
        );
        assert_eq!(rewritten.capacity, original.capacity, "{label}");
        verify_rewritten_plan(
            &function,
            &analysis,
            &original,
            &rewritten,
            original.capacity,
            label,
        );
    }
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

fn sample_count(default: u64) -> u64 {
    std::env::var("WINGS_RELIABILITY_SAMPLES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[test]
fn differential_sra_rewrites_preserve_reachability_and_budgets() {
    let samples = sample_count(120);
    for seed in 1u64..=samples {
        let mut rng = Rng::new(seed);
        let mut instructions = Vec::new();
        let mut strs = Vec::new();
        let mut recs: Vec<(Register, Vec<ValueType>)> = Vec::new();
        let mut ints = Vec::new();

        let base_int = instructions.len();
        instructions.push(inst(ValueType::Int, Operation::Constant(7)));
        ints.push(base_int);

        let leaf_count = 2 + rng.range(5);
        for i in 0..leaf_count {
            let r = instructions.len();
            instructions.push(inst(
                ValueType::StringRef,
                Operation::StringLiteral(format!("s{i}")),
            ));
            strs.push(r);
        }

        let rec_count = 2 + rng.range(5);
        for _ in 0..rec_count {
            let arity = 2 + rng.range(2);
            let mut args = Vec::with_capacity(arity);
            let mut field_tys = Vec::with_capacity(arity);
            for _ in 0..arity {
                if !recs.is_empty() && rng.range(3) == 0 {
                    let (rr, _) = recs[rng.range(recs.len())];
                    args.push(rr);
                    field_tys.push(instructions[rr].ty);
                } else {
                    let sr = strs[rng.range(strs.len())];
                    args.push(sr);
                    field_tys.push(ValueType::StringRef);
                }
            }
            let schema = recs.len() as u16;
            let r = instructions.len();
            instructions.push(inst(ValueType::RecordRef(schema), ref_record(schema, args)));
            recs.push((r, field_tys));
        }

        let with_call = rng.range(3) == 0;
        if with_call {
            instructions.push(inst(
                ValueType::Int,
                Operation::Call {
                    function: 0,
                    arguments: vec![base_int],
                },
            ));
        }
        instructions.push(inst(ValueType::Unit, Operation::Collect));

        // Read fields from generated records so non-escaping ones become SRA candidates.
        let mut acc = base_int;
        for &(rec_reg, ref field_tys) in &recs {
            for (field_idx, &fty) in field_tys.iter().enumerate() {
                if rng.range(2) == 0 {
                    continue;
                }
                let loaded = instructions.len();
                instructions.push(inst(fty, read_field(rec_reg, field_idx)));
                if fty == ValueType::StringRef {
                    let len = instructions.len();
                    instructions.push(inst(ValueType::Int, Operation::StringLen(loaded)));
                    let next = instructions.len();
                    instructions.push(inst(
                        ValueType::Int,
                        Operation::Binary(Operator::Add, acc, len),
                    ));
                    acc = next;
                }
            }
        }
        // Optionally let one record escape as state.
        let state = if rng.range(3) == 0 {
            recs[rng.range(recs.len())].0
        } else {
            acc
        };
        let function = Function {
            instructions,
            state,
            reply: acc,
        };
        let original = function.root_plan();
        let is_procedure = rng.range(2) == 0;
        let mut analysis = RecordAnalysis::analyze(&function);
        let rewritten = analysis.plan_for_body(&function, is_procedure);
        let budget = if is_procedure || with_call {
            original.capacity
        } else {
            MAX_SHADOW_ROOTS
        };
        verify_rewritten_plan(
            &function,
            &analysis,
            &original,
            &rewritten,
            budget,
            &format!("seed={seed} proc={is_procedure} call={with_call}"),
        );
    }
}
