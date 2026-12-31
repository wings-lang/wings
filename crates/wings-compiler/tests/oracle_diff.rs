//! P2 differential oracle tests:
//! Compares the pure Safe Rust `wings-ir` reference interpreter on unoptimized
//! IR vs mid-end optimized IR (`wings_codegen::optimize_program`), with a
//! structured Wings program generator and automatic delta-debugging shrinker.

#[path = "oracle_diff/generator.rs"]
mod generator;

use generator::{GenProgram, Stmt, shrink_program};
use wings_codegen::CodegenOptions;
use wings_compiler::{check, lower};
use wings_ir::eval::{ActorInstance, EvalFault, EvalLimits, Value};

fn samples() -> usize {
    std::env::var("WINGS_RELIABILITY_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24)
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Ok(Value),
    Fault(Option<u32>, bool),
}

fn outcome_eq(a: &Outcome, b: &Outcome) -> bool {
    match (a, b) {
        (Outcome::Ok(va), Outcome::Ok(vb)) => va.semantically_eq(vb),
        (Outcome::Fault(sa, ea), Outcome::Fault(sb, eb)) => sa == sb && ea == eb,
        _ => false,
    }
}

fn to_outcome(res: Result<Value, EvalFault>) -> Outcome {
    match res {
        Ok(v) => Outcome::Ok(v),
        Err(fault) => Outcome::Fault(
            fault.abi_status(),
            matches!(fault, EvalFault::ExplicitFail(_)),
        ),
    }
}

fn diff_source(source: &str, calls: &[(&str, Vec<Value>)]) -> Result<(), String> {
    let analysis = check(source);
    if !analysis.diagnostics.is_empty() {
        return Err(format!(
            "generated program failed sema:\n{}",
            wings_compiler::render_diagnostics("gen.wings", source, &analysis)
        ));
    }
    let unopt_ir = lower(&analysis)?;
    let opt_ir = wings_codegen::optimize_program(&unopt_ir, CodegenOptions::full())?;

    let mut unopt = ActorInstance::new(unopt_ir, &[], EvalLimits::default())?;
    let mut opt = ActorInstance::new(opt_ir, &[], EvalLimits::default())?;
    if !unopt.state().semantically_eq(opt.state()) {
        return Err(format!(
            "initial state diverged:\n  unopt={:?}\n  opt={:?}",
            unopt.state(),
            opt.state()
        ));
    }

    for (step, (handler, args)) in calls.iter().enumerate() {
        let r_unopt = to_outcome(unopt.call_by_name(handler, args));
        let r_opt = to_outcome(opt.call_by_name(handler, args));
        if !outcome_eq(&r_unopt, &r_opt) {
            return Err(format!(
                "step {step} ({handler}({args:?})) diverged:\n  unopt={r_unopt:?}\n  opt={r_opt:?}"
            ));
        }
        if !unopt.state().semantically_eq(opt.state()) {
            return Err(format!(
                "post-step {step} state diverged:\n  unopt={:?}\n  opt={:?}",
                unopt.state(),
                opt.state()
            ));
        }
    }
    Ok(())
}

fn diff_generated(program: &GenProgram) -> Result<(), String> {
    let source = program.to_source();
    let mut calls = Vec::with_capacity(program.calls.len() * 2);
    for &(x, y) in &program.calls {
        calls.push(("run", vec![Value::Int(x), Value::Int(y)]));
        calls.push(("snapshot", vec![]));
    }
    diff_source(&source, &calls)
}

#[test]
fn reference_interpreter_matches_mid_end_optimizer_on_rich_curated_actor() {
    let source = r#"
const CONST_NAN: float = 0.0 / 0.0
const CONST_INF: float = 1.0 / 0.0

struct Pair {
  left: int,
  right: int,
}

enum Step {
  Add(int),
  Mul(int),
  Reset,
}

fn fact(n: int) -> int {
  if n <= 1 { return 1 }
  n * fact(n - 1)
}

fn is_even(n: int) -> bool {
  if n == 0 { return true }
  is_odd(n - 1)
}

fn is_odd(n: int) -> bool {
  if n == 0 { return false }
  is_even(n - 1)
}

fn apply_fn(f: fn(int) -> int, v: int) -> int {
  f(v)
}

actor Curated {
  state total: int = 0
  state items: [int] = []
  state table: map<str, int> = #{"seed": 1}

  pub on compute(x: int, y: int) -> str {
    let p = Pair { left: x, right: y }
    let base = p.left + 7
    let adder = |v: int| capture(base: int) -> int { base + v }
    var acc = apply_fn(adder, p.right * 3)
    var i = 0
    while i < 5 {
      i = i + 1
      if i == 2 { continue }
      acc = acc + i
      if i == 4 { break }
    }
    let step = if (x & 1) == 0 { Step::Add(y) } else { Step::Mul(2) }
    acc = match step {
      Step::Add(d) if d > 0 => acc + d,
      Step::Add(d) => acc - (-d),
      Step::Mul(k) => acc * k,
      Step::Reset => 0,
    }
    let parity = if is_even(6) && is_odd(7) { fact(5) } else { 0 }
    let checked = x.checked_add(y) ?? -999
    let out = acc + parity + checked
    total = total + out
    items = [out, ..items]
    table = table.set("last", out)
    let doc = json::parse("{\"a\":1,\"b\":[true,2.5]}") else { return "bad" }
    let rendered = doc.set("c", json::int(out)).render()
    f"out={out},tot={total},len={items.len()},j={rendered}"
  }

  pub on float_edge(z: float, one: float) -> str {
    let nan = z / z
    let inf = one / z
    let nz = -z
    let eq_nan = nan == nan
    let ne_nan = nan != nan
    let eq_c = CONST_NAN == CONST_NAN
    let ne_c = CONST_NAN != CONST_NAN
    let fin = one.is_finite() && !nan.is_finite() && !inf.is_finite() && !CONST_INF.is_finite()
    let tie = nz == z && !(nz != z)
    let min_i = (-9223372036854775808.0).to_int()
    f"{eq_nan}:{ne_nan}:{eq_c}:{ne_c}:{fin}:{tie}:{min_i}"
  }

  pub on trap(kind: int, a: int, b: int) -> int {
    total = total + 99999
    if kind == 0 { return a / b }
    if kind == 1 { return a << b }
    if kind == 2 { return a + b }
    fail("explicit")
  }

  pub on state_total -> int => total
}
"#;
    let calls = vec![
        ("compute", vec![Value::Int(4), Value::Int(9)]),
        ("compute", vec![Value::Int(-3), Value::Int(7)]),
        ("float_edge", vec![Value::Float(0.0), Value::Float(1.0)]),
        ("trap", vec![Value::Int(0), Value::Int(10), Value::Int(0)]),
        (
            "trap",
            vec![Value::Int(0), Value::Int(i64::MIN), Value::Int(-1)],
        ),
        ("trap", vec![Value::Int(1), Value::Int(1), Value::Int(64)]),
        (
            "trap",
            vec![Value::Int(2), Value::Int(i64::MAX), Value::Int(1)],
        ),
        ("trap", vec![Value::Int(3), Value::Int(0), Value::Int(0)]),
        ("state_total", vec![]),
    ];
    diff_source(source, &calls).unwrap();
}

#[test]
fn randomized_structured_programs_match_across_unopt_and_opt_ir_with_shrinking() {
    let count = samples();
    for seed in 1..=(count as u64) {
        let program = GenProgram::random(seed);
        if let Err(initial_err) = diff_generated(&program) {
            let shrunk = shrink_program(&program, |cand| diff_generated(cand).is_err());
            let shrunk_err = diff_generated(&shrunk).unwrap_err();
            panic!(
                "differential divergence on seed {seed}!\ninitial error: {initial_err}\nshrunk error: {shrunk_err}\nshrunk statements ({} -> {}):\n{}",
                program.stmts.len(),
                shrunk.stmts.len(),
                shrunk.to_source()
            );
        }
    }
}

#[test]
fn delta_shrinker_reduces_synthetic_failing_program_to_minimal_repro() {
    let program = GenProgram {
        init_total: 0,
        stmts: vec![
            Stmt::AddConst(1),
            Stmt::MulConst(2),
            Stmt::SubInput,
            Stmt::BitMix(7),
            Stmt::Branch {
                threshold: 0,
                then_body: vec![Stmt::AddConst(3), Stmt::DivGuard(2)],
                else_body: vec![Stmt::AddConst(4), Stmt::ShiftMix(2)],
            },
            Stmt::ClosureApply(5),
            Stmt::MapUpdate("k0".into(), 9),
            Stmt::AddConst(10),
        ],
        calls: vec![(1, 2), (3, 4), (5, 6)],
    };
    fn contains_div_guard(stmts: &[Stmt]) -> bool {
        stmts.iter().any(|s| match s {
            Stmt::DivGuard(2) => true,
            Stmt::Branch {
                then_body,
                else_body,
                ..
            } => contains_div_guard(then_body) || contains_div_guard(else_body),
            _ => false,
        })
    }
    let shrunk = shrink_program(&program, |cand| contains_div_guard(&cand.stmts));
    assert_eq!(shrunk.stmts.len(), 1);
    assert_eq!(shrunk.calls.len(), 1);
    assert!(matches!(shrunk.stmts[0], Stmt::DivGuard(2)));
}
