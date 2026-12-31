#!/usr/bin/env python3
"""P0 reliability regression suite:
1. Optimization differential testing (`WINGS_OPT=none` vs `WINGS_OPT=full`).
2. GC torture & heap consistency audit (`WINGS_GC_TORTURE=1`) across O0 and O3.
3. Zero-UB language boundary semantics (compile-time rejections + runtime traps).
"""

import json
import os
from pathlib import Path
import sys
import tempfile

from aot_support import COMPILER, ROOT, RUNTIME, command, invoke, message


DIFF_SINGLE_SOURCE = r'''
const CONST_NAN: float = 0.0 / 0.0
const CONST_POS_INF: float = 1.0 / 0.0
const CONST_NEG_INF: float = -1.0 / 0.0

struct Pair {
  left: int,
  right: int,
}

struct Acc {
  total: int,
  tag: str,
  items: [int],
  lookup: map<str, int>,
}

enum Step {
  Add(int),
  Mul(int),
  Reset,
}

fn leaf_add(a: int, b: int) -> int => a + b
fn mid_mix(p: Pair) -> int => leaf_add(p.left * 3, p.right)
fn project_left(p: Pair) -> int => p.left + 7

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

fn apply_step(cur: int, step: Step) -> int {
  match step {
    Step::Add(d) if d > 0 => cur + d,
    Step::Add(d) => cur - (-d),
    Step::Mul(k) => cur * k,
    Step::Reset => 0,
  }
}

fn sum_list(xs: [int]) -> int {
  match xs {
    [] => 0,
    [h, ..t] => h + sum_list(t),
  }
}

fn apply_fn(f: fn(int) -> int, v: int) -> int {
  f(v)
}

fn recurse_unbounded(n: int) -> int {
  if n == 0 { return 0 }
  1 + recurse_unbounded(n - 1)
}

actor DiffProbe {
  state acc: Acc = Acc {
    total: 0,
    tag: "init",
    items: [],
    lookup: #{"seed": 1},
  }

  pub on compute(x: int, y: int) -> int {
    let p = Pair { left: x, right: y }
    let projected = project_left(p)
    let mixed = mid_mix(Pair { left: x + 1, right: y + 2 })
    let add_base = |v: int| capture(projected: int) -> int { projected + v }
    var running = apply_fn(add_base, mixed)
    var i = 0
    while i < 5 {
      i = i + 1
      if i == 2 { continue }
      running = apply_step(running, Step::Add(i))
      if i == 4 { break }
    }
    running = apply_step(running, Step::Mul(2))
    let bits = ((x & 255) | (y << 2)) ^ ((-16) >> 2)
    let shifted_edge = ((1 << 63) >> 63) + (1 << 0)
    let checked = x.checked_add(y) ?? -999
    let list_sum = sum_list([1, 2, 3, 4])
    let parity = if is_even(6) && is_odd(7) { fact(5) } else { 0 }
    let result = running + bits + shifted_edge + checked + list_sum + parity
    let next_items = [result, ..acc.items]
    let next_map = acc.lookup.set("last", result)
    acc = Acc {
      total: acc.total + result,
      tag: f"v:{result}",
      items: next_items,
      lookup: next_map,
    }
    result
  }

  pub on state_summary -> str {
    let last = acc.lookup.get("last") ?? -1
    let seed = acc.lookup.get("seed") ?? -1
    f"total={acc.total},tag={acc.tag},len={acc.items.len()},last={last},seed={seed}"
  }

  pub on bytes_str_json(seed: int, text: str) -> str {
    let raw = bytes::fill(10, 0).set_i64(1, seed)
    let guarded = if raw.len() >= 9 { raw.i64_at(1) } else { -1 }
    let mutated = raw.set(0, 65)
    let sliced = mutated[0..4]
    let combined = sliced + b"!"
    let sub = text[1..3]
    let doc = json::parse("{\"k\":42,\"f\":2.5,\"b\":true}") else { return "bad" }
    let k = match doc.get("k") {
      null => -1,
      v => v.as_int() ?? -2,
    }
    let f_ok = match doc.get("f") {
      null => false,
      v => (v.as_float() ?? 0.0) == 2.5,
    }
    let b_ok = match doc.get("b") {
      null => false,
      v => v.as_bool() ?? false,
    }
    let rebuilt = doc.set("added", json::int(k + 1)).render()
    f"g={guarded},blen={combined.len()},b0={combined.at(0)},sub={sub},k={k},f={f_ok},b={b_ok},j={rebuilt}"
  }

  pub on float_boundaries(zero: float, one: float) -> str {
    let dyn_nan = zero / zero
    let dyn_pos_inf = one / zero
    let dyn_neg_inf = (-one) / zero
    let neg_zero = -zero
    let const_nan_eq = CONST_NAN == CONST_NAN
    let const_nan_ne = CONST_NAN != CONST_NAN
    let const_nan_ne_one = CONST_NAN != one
    let dyn_nan_eq = dyn_nan == dyn_nan
    let dyn_nan_ne = dyn_nan != dyn_nan
    let dyn_nan_ne_one = dyn_nan != one
    let dyn_nan_lt = dyn_nan < one
    let dyn_nan_le = dyn_nan <= one
    let dyn_nan_gt = dyn_nan > one
    let dyn_nan_ge = dyn_nan >= one
    let signed_zero_eq = neg_zero == zero && !(neg_zero != zero)
    let match_nan = match dyn_nan {
      CONST_NAN => 1,
      0.0 => 2,
      _ => 3,
    }
    let match_neg_zero = match neg_zero {
      0.0 => 10,
      _ => 20,
    }
    let fin = one.is_finite() && neg_zero.is_finite() && !dyn_nan.is_finite() && !dyn_pos_inf.is_finite() && !CONST_POS_INF.is_finite() && !CONST_NEG_INF.is_finite() && !dyn_neg_inf.is_finite()
    let min_i64 = (-9223372036854775808.0).to_int()
    let tie = neg_zero.min(zero).to_str() + "/" + zero.max(neg_zero).to_str()
    f"cn={const_nan_eq}:{const_nan_ne}:{const_nan_ne_one}|dn={dyn_nan_eq}:{dyn_nan_ne}:{dyn_nan_ne_one}:{dyn_nan_lt}:{dyn_nan_le}:{dyn_nan_gt}:{dyn_nan_ge}|z={signed_zero_eq}|m={match_nan}:{match_neg_zero}|fin={fin}|min={min_i64}|tie={tie}"
  }

  pub on checked_ops -> str {
    let c1 = (9223372036854775807).checked_add(1) == null
    let c2 = (-9223372036854775808).checked_mul(-1) == null
    let c3 = ((-9223372036854775808).checked_mul(0) ?? -1) == 0
    let s1 = (1 << 63) == -9223372036854775808
    let s2 = (-9223372036854775808 >> 63) == -1
    let s3 = (-8 >> 1) == -4
    f"{c1}:{c2}:{c3}:{s1}:{s2}:{s3}"
  }

  pub on trap_case(kind: int, a: int, b: int) -> int {
    // Mutate state before triggering a trap so we also verify rollback.
    acc = Acc {
      total: acc.total + 777777,
      tag: "dirty",
      items: acc.items,
      lookup: acc.lookup,
    }
    if kind == 1 { return a + b }
    if kind == 2 { return a - b }
    if kind == 3 { return a * b }
    if kind == 4 { return -a }
    if kind == 5 { return a.abs() }
    if kind == 6 { return a / b }
    if kind == 7 { return a % b }
    if kind == 8 { return a << b }
    if kind == 9 { return a >> b }
    if kind == 10 { return a.clamp(3, 1) }
    if kind == 11 {
      let z = a.to_float()
      let nan = z / z
      return nan.to_int()
    }
    if kind == 12 {
      let z = a.to_float()
      let inf = 1.0 / z
      return inf.to_int()
    }
    if kind == 13 { return (9223372036854775808.0).to_int() }
    if kind == 14 {
      let z = a.to_float()
      let nan = z / z
      return nan.abs().to_int()
    }
    if kind == 15 {
      let z = a.to_float()
      let nan = z / z
      return nan.min(1.0).to_int()
    }
    if kind == 16 {
      let z = a.to_float()
      let nan = z / z
      return nan.clamp(0.0, 1.0).to_int()
    }
    if kind == 17 {
      let z = a.to_float()
      let _ = json::float(z / z)
      return 1
    }
    if kind == 18 {
      let _ = json::float(1.0 / a.to_float())
      return 1
    }
    if kind == 19 { return recurse_unbounded(100000) }
    if kind == 20 {
      let data = b"abcd"
      let _ = data[a..b]
      return 1
    }
    if kind == 21 {
      let text = "a中b"
      let _ = text[a..b]
      return 1
    }
    if kind == 22 {
      let _ = bytes::fill(a, 0)
      return 1
    }
    if kind == 23 {
      let text = "a中b"
      return text.at(a)
    }
    0
  }
}
'''


DIFF_APP_SOURCE = r'''
actor Worker(initial_factor: int) {
  state factor: int = initial_factor
  state memo: map<str, int> = #{}

  pub on process(label: str, values: [int], payload: bytes) -> str {
    var total = 0
    for v in values {
      total = total + v * factor
    }
    let next_memo = memo.set(label, total)
    memo = next_memo
    let stored = memo.get(label) ?? -1
    f"{label}:{stored}:{payload.len()}"
  }
}

actor Main {
  state pending: ReplyTo<str>? = null
  state worker: pid<Worker>? = null
  state first: str = ""
  state done_count: int = 0

  pub on run -> str {
    let handle = defer_reply()
    pending = handle
    let w = spawn Worker(3)
    worker = w
    let _ = w.ask(process("alpha", [1, 2, 3, 4], b"hello"), timeout: 2s, then: got_one("k1"))
    let _ = w.ask(process("beta", [5, 6], b"world!"), timeout: 2s, then: got_one("k2"))
    handle
  }

  on reply got_one(_id: req, tag: str, result: Reply<str>) {
    let piece = match result {
      Reply::Ok(text) => f"{tag}={text}",
      _ => f"{tag}=err",
    }
    done_count = done_count + 1
    if done_count == 1 {
      first = piece
    } else {
      let handle = pending else { return }
      pending = null
      let _ = handle.reply(f"{first};{piece}")
    }
  }
}
'''


def _run_diff_single_sequence(artifact, *, env=None):
    requests = [
        message("compute", 10, 3),
        message("compute", -7, 12),
        message("state_summary"),
        message("bytes_str_json", 42, "a中b😀"),
        message("float_boundaries", 0.0, 1.0),
        message("checked_ops"),
    ]
    text = "".join(json.dumps(req) + "\n" for req in requests)
    res = command(
        [
            RUNTIME,
            "serve",
            "--trusted",
            artifact,
            "--workers",
            "1",
            "--rpc",
            "compute,state_summary,bytes_str_json,float_boundaries,checked_ops",
        ],
        text,
        env=env,
    )
    return [json.loads(line) for line in res.stdout.splitlines()]


def _run_trap_case(artifact, kind, a, b, *, env=None):
    res = invoke(artifact, [message("trap_case", kind, a, b)], expected=1, env=env)
    assert not res.stdout, f"trap_case({kind}, {a}, {b}) unexpectedly printed stdout: {res.stdout}"
    assert "panicked" not in res.stderr.lower(), f"runtime panicked: {res.stderr}"
    return res.stderr.strip()


def _verify_compile_time_boundary_rejections(directory):
    bad_programs = [
        (
            "float_map_key",
            """actor BadMap {
  state m: map<float, int> = #{}
  pub on len -> int => m.len()
}""",
            "T002",
        ),
        (
            "const_add_overflow",
            """const X: int = 9223372036854775807 + 1
actor BadConst { state n = X; pub on get -> int => n }""",
            "T023",
        ),
        (
            "const_div_zero",
            """const X: int = 1 / 0
actor BadConst { state n = X; pub on get -> int => n }""",
            "T023",
        ),
        (
            "const_min_div_neg1",
            """const X: int = (-9223372036854775808) / -1
actor BadConst { state n = X; pub on get -> int => n }""",
            "T023",
        ),
        (
            "const_shift_hi",
            """const X: int = 1 << 64
actor BadConst { state n = X; pub on get -> int => n }""",
            "T023",
        ),
        (
            "const_shift_neg",
            """const X: int = 1 >> -1
actor BadConst { state n = X; pub on get -> int => n }""",
            "T023",
        ),
    ]
    for name, src, code in bad_programs:
        path = directory / f"{name}.wings"
        path.write_text(src)
        res = command([COMPILER, "check", path], expected=1)
        assert code in res.stderr, f"{name}: expected {code}, got:\n{res.stderr}"
        assert "panicked" not in res.stderr.lower(), f"{name}: compiler panicked:\n{res.stderr}"


def verify_reliability_p0(directory):
    work = Path(directory) / "reliability-p0"
    work.mkdir(exist_ok=True)

    # 1. Compile-time boundary rejections (NaN/float map key, const overflow/div0/shift).
    _verify_compile_time_boundary_rejections(work)

    # 2. Build single-actor probe at O0 (WINGS_OPT=none) and O3 (WINGS_OPT=full).
    single_src = work / "opt_diff.wings"
    single_src.write_text(DIFF_SINGLE_SOURCE)
    art_o0 = work / "opt_diff_o0"
    art_o3 = work / "opt_diff_o3"
    command([COMPILER, "build", single_src, "-o", art_o0], env={"WINGS_OPT": "none"})
    command([COMPILER, "build", single_src, "-o", art_o3], env={"WINGS_OPT": "full"})

    # Differential comparison: O0 vs O3 replies & committed state must match bit-for-bit.
    replies_o0 = _run_diff_single_sequence(art_o0)
    replies_o3 = _run_diff_single_sequence(art_o3)
    assert replies_o0 == replies_o3, f"O0 vs O3 mismatch:\nO0={replies_o0}\nO3={replies_o3}"

    # Verify exact IEEE-754 NaN / signed-zero / checked-ops invariants on the replies.
    float_reply = replies_o3[4]["reply"]["string"]
    assert float_reply == (
        "cn=false:true:true|dn=false:true:true:false:false:false:false"
        "|z=true|m=3:10|fin=true|min=-9223372036854775808|tie=-0.0/0.0"
    ), f"unexpected float boundary semantics: {float_reply}"
    checked_reply = replies_o3[5]["reply"]["string"]
    assert checked_reply == "true:true:true:true:true:true", checked_reply

    # 3. Runtime zero-UB boundary trap matrix: O0 vs O3 must trap identically.
    i64_max = (1 << 63) - 1
    i64_min = -(1 << 63)
    trap_cases = [
        (1, i64_max, 1, "overflow"),            # MAX + 1
        (2, i64_min, 1, "overflow"),            # MIN - 1
        (3, i64_min, -1, "overflow"),           # MIN * -1
        (4, i64_min, 0, "overflow"),            # -MIN
        (5, i64_min, 0, "overflow"),            # MIN.abs()
        (6, 1, 0, "division by zero"),          # 1 / 0
        (7, 1, 0, "division by zero"),          # 1 % 0
        (6, i64_min, -1, "overflow"),           # MIN / -1
        (7, i64_min, -1, "overflow"),           # MIN % -1
        (8, 1, -1, "overflow"),                 # 1 << -1
        (8, 1, 64, "overflow"),                 # 1 << 64
        (9, 1, -1, "overflow"),                 # 1 >> -1
        (9, 1, 64, "overflow"),                 # 1 >> 64
        (10, 5, 0, "overflow"),                 # clamp(5, 3, 1) reversed bounds
        (11, 0, 0, "overflow"),                 # NaN.to_int()
        (12, 0, 0, "overflow"),                 # +inf.to_int()
        (13, 0, 0, "overflow"),                 # 2^63.to_int()
        (14, 0, 0, "overflow"),                 # NaN.abs()
        (15, 0, 0, "overflow"),                 # NaN.min(1.0)
        (16, 0, 0, "overflow"),                 # NaN.clamp(0.0, 1.0)
        (17, 0, 0, "invalid"),                  # json::float(NaN)
        (18, 0, 0, "invalid"),                  # json::float(+inf)
        (19, 0, 0, "stack"),                    # unbounded recursion -> stack limit
        (20, -1, 2, "byte"),                    # bytes negative start
        (20, 3, 1, "byte"),                     # bytes reversed start > end
        (20, 0, 5, "byte"),                     # bytes end > len
        (20, 0, i64_max, "byte"),               # bytes huge end
        (20, i64_min, 1, "byte"),               # bytes i64::MIN start
        (21, -1, 1, "string"),                  # str negative start
        (21, 2, 1, "string"),                   # str reversed start > end
        (21, 0, 4, "string"),                   # str end > char_len (multi-byte)
        (21, 0, i64_max, "string"),             # str huge end
        (22, -1, 0, "byte"),                    # bytes::fill negative len
        (22, 5_000_000, 0, "byte"),             # bytes::fill > 4 MiB limit
        (23, 3, 0, "string"),                   # str.at OOB on multi-byte str
        (23, -1, 0, "string"),                  # str.at negative index
    ]
    for kind, a, b, expected_substr in trap_cases:
        err_o0 = _run_trap_case(art_o0, kind, a, b)
        err_o3 = _run_trap_case(art_o3, kind, a, b)
        assert err_o0 == err_o3, f"trap_case({kind}, {a}, {b}) O0 vs O3 stderr diverged:\nO0={err_o0}\nO3={err_o3}"
        assert expected_substr in err_o3.lower(), (
            f"trap_case({kind}, {a}, {b}): expected '{expected_substr}' in '{err_o3}'"
        )

    # Verify handler fault isolation produces identical O0/O3 serve outcomes:
    # request 1 succeeds, request 2 faults cleanly, and request 3 observes the
    # terminated actor without leaking uncommitted mutations or panicking.
    rollback_in = "".join(
        json.dumps(m) + "\n"
        for m in [
            message("compute", 10, 3),
            message("trap_case", 6, 1, 0),
            message("state_summary"),
        ]
    )
    serve_outcomes = {}
    for label, art in (("O0", art_o0), ("O3", art_o3)):
        rb = command(
            [RUNTIME, "serve", "--trusted", art, "--workers", "1", "--rpc", "compute,trap_case,state_summary"],
            rollback_in,
        )
        lines = [json.loads(line) for line in rb.stdout.splitlines()]
        assert len(lines) == 3, (label, lines)
        assert "reply" in lines[0] and "error" in lines[1] and "error" in lines[2], (label, lines)
        assert "dirty" not in json.dumps(lines), (label, lines)
        serve_outcomes[label] = lines
    assert serve_outcomes["O0"] == serve_outcomes["O3"], serve_outcomes

    # 4. GC Torture (`WINGS_GC_TORTURE=1`) against BOTH O0 and O3 single-actor artifacts.
    torture_env = {"WINGS_GC_TORTURE": "1"}
    torture_o0 = _run_diff_single_sequence(art_o0, env=torture_env)
    torture_o3 = _run_diff_single_sequence(art_o3, env=torture_env)
    assert torture_o0 == replies_o3, f"GC torture O0 mismatch: {torture_o0}"
    assert torture_o3 == replies_o3, f"GC torture O3 mismatch: {torture_o3}"

    # 5. Multi-actor bundle: O0 vs O3 differential + GC torture on both.
    app_src = work / "opt_diff_app.wings"
    app_src.write_text(DIFF_APP_SOURCE)
    app_o0 = work / "opt_diff_app_o0"
    app_o3 = work / "opt_diff_app_o3"
    command([COMPILER, "build-app", app_src, "-o", app_o0], env={"WINGS_OPT": "none"})
    command([COMPILER, "build-app", app_src, "-o", app_o3], env={"WINGS_OPT": "full"})
    app_input = json.dumps(message("run")) + "\n"
    expected_app = {"reply": {"string": "k1=alpha:30:5;k2=beta:33:6"}}
    for art, env in (
        (app_o0, None),
        (app_o3, None),
        (app_o0, torture_env),
        (app_o3, torture_env),
    ):
        res = command(
            [RUNTIME, "serve", "--trusted", art, "--workers", "1", "--virtual-time", "1", "--rpc", "run"],
            app_input,
            env=env,
        )
        got = json.loads(res.stdout.strip())
        assert got == expected_app, (art, env, got)

    # 6. Real example test suites under GC Torture (`WINGS_GC_TORTURE=1`) across O0 and O3.
    for opt in ("none", "full"):
        env = {"WINGS_OPT": opt, "WINGS_GC_TORTURE": "1"}
        command([COMPILER, "test", ROOT / "examples/stdlib-tests.wings"], env=env)
        command([COMPILER, "test", ROOT / "examples/deferred-lifetime.wings"], env=env)

    print("P0 reliability verified: O0 vs O3 differential, GC torture + heap audit, and zero-UB boundary semantics")


def main():
    if not COMPILER.is_file() or not RUNTIME.is_file():
        raise SystemExit("Build wings and wings-runtime for the selected WINGS_PROFILE first")
    with tempfile.TemporaryDirectory(prefix="wings-p0-reliability-") as temporary:
        verify_reliability_p0(Path(temporary))


if __name__ == "__main__":
    main()
