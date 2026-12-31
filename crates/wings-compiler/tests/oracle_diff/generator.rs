//! Deterministic structured Wings program generator ("mini WingsSmith")
//! and automatic delta-debugging shrinker for differential testing.

#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    pub fn small_int(&mut self) -> i64 {
        const POOL: [i64; 14] = [0, 1, -1, 2, -2, 3, 5, 7, -8, 15, 31, 63, 127, -16];
        POOL[self.range(POOL.len())]
    }
}

#[derive(Clone, Debug)]
pub enum Stmt {
    AddConst(i64),
    MulConst(i64),
    SubInput,
    BitMix(i64),
    ShiftMix(u8),
    DivGuard(i64),
    Branch {
        threshold: i64,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
    },
    WhileLoop {
        iters: i64,
        break_at: Option<i64>,
        skip_at: Option<i64>,
        step_delta: i64,
    },
    MatchStep(i64),
    ClosureApply(i64),
    CallRec(i64),
    ListPushSum(i64),
    MapUpdate(String, i64),
    BytesRoundtrip(i64),
    JsonRoundtrip(String, i64),
    CheckedAdd(i64),
    MaybeFail(i64),
}

#[derive(Clone, Debug)]
pub struct GenProgram {
    pub init_total: i64,
    pub stmts: Vec<Stmt>,
    pub calls: Vec<(i64, i64)>,
}

impl GenProgram {
    pub fn random(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let stmt_count = 4 + rng.range(10);
        let stmts = (0..stmt_count).map(|_| gen_stmt(&mut rng, 0)).collect();
        let call_count = 2 + rng.range(4);
        let calls = (0..call_count)
            .map(|_| (rng.small_int(), rng.small_int()))
            .collect();
        Self {
            init_total: rng.small_int(),
            stmts,
            calls,
        }
    }

    pub fn to_source(&self) -> String {
        let mut out = String::new();
        out.push_str(
            r#"struct Boxed {
  left: int,
  right: int,
}

struct StateAcc {
  total: int,
  items: [int],
  lookup: map<str, int>,
  tag: str,
}

enum Op {
  Inc(int),
  Scale(int),
  Keep,
}

fn clamp_acc(v: int) -> int {
  if v > 100000 { return v % 100000 }
  if v < -100000 { return v % 100000 }
  v
}

fn tri(n: int) -> int {
  if n <= 0 { return 0 }
  n + tri(n - 1)
}

fn apply_fn(f: fn(int) -> int, v: int) -> int {
  f(v)
}

fn sum_list(xs: [int]) -> int {
  match xs {
    [] => 0,
    [h, ..t] => clamp_acc(h + sum_list(t)),
  }
}

actor GenActor {
  state acc: StateAcc = StateAcc {
    total: "#,
        );
        out.push_str(&self.init_total.to_string());
        out.push_str(
            r#",
    items: [],
    lookup: #{"seed": 1},
    tag: "init",
  }

  pub on run(x: int, y: int) -> str {
    var v = clamp_acc(acc.total + x + y)
    var items = acc.items
    var lookup = acc.lookup
    var tag = acc.tag
"#,
        );
        let mut id = 0usize;
        for stmt in &self.stmts {
            emit_stmt(stmt, "    ", &mut id, &mut out);
        }
        out.push_str(
            r#"    acc = StateAcc {
      total: v,
      items: items,
      lookup: lookup,
      tag: tag,
    }
    let last = lookup.get("k0") ?? -1
    f"v={v},len={items.len()},k0={last},tag={tag}"
  }

  pub on snapshot -> str {
    let seed = acc.lookup.get("seed") ?? -1
    f"total={acc.total},len={acc.items.len()},seed={seed},tag={acc.tag}"
  }
}
"#,
        );
        out
    }
}

fn gen_stmt(rng: &mut Rng, depth: usize) -> Stmt {
    let max_kind = if depth >= 1 { 15 } else { 17 };
    match rng.range(max_kind) {
        0 => Stmt::AddConst(rng.small_int()),
        1 => Stmt::MulConst((rng.range(7) as i64) - 3),
        2 => Stmt::SubInput,
        3 => Stmt::BitMix(rng.small_int()),
        4 => Stmt::ShiftMix((rng.range(6) + 1) as u8),
        5 => Stmt::DivGuard((rng.range(7) as i64) - 3),
        6 => Stmt::MatchStep(rng.small_int()),
        7 => Stmt::ClosureApply(rng.small_int()),
        8 => Stmt::CallRec((rng.range(6) + 1) as i64),
        9 => Stmt::ListPushSum(rng.small_int()),
        10 => Stmt::MapUpdate(format!("k{}", rng.range(3)), rng.small_int()),
        11 => Stmt::BytesRoundtrip(rng.small_int()),
        12 => Stmt::JsonRoundtrip(format!("j{}", rng.range(3)), rng.small_int()),
        13 => Stmt::CheckedAdd(rng.small_int()),
        14 => Stmt::MaybeFail(rng.small_int()),
        15 => {
            let then_len = 1 + rng.range(3);
            let else_len = 1 + rng.range(3);
            Stmt::Branch {
                threshold: rng.small_int(),
                then_body: (0..then_len).map(|_| gen_stmt(rng, depth + 1)).collect(),
                else_body: (0..else_len).map(|_| gen_stmt(rng, depth + 1)).collect(),
            }
        }
        _ => {
            let iters = 2 + (rng.range(5) as i64);
            let break_at = (rng.range(2) == 0).then(|| 1 + (rng.range(iters as usize) as i64));
            let skip_at = (rng.range(2) == 0).then(|| 1 + (rng.range(iters as usize) as i64));
            Stmt::WhileLoop {
                iters,
                break_at,
                skip_at,
                step_delta: rng.small_int(),
            }
        }
    }
}

fn emit_stmt(stmt: &Stmt, indent: &str, id: &mut usize, out: &mut String) {
    let n = *id;
    *id += 1;
    match stmt {
        Stmt::AddConst(c) => {
            out.push_str(&format!("{indent}v = clamp_acc(v + ({c}))\n"));
        }
        Stmt::MulConst(c) => {
            out.push_str(&format!("{indent}v = clamp_acc(v * ({c}))\n"));
        }
        Stmt::SubInput => {
            out.push_str(&format!("{indent}v = clamp_acc(v - x + y)\n"));
        }
        Stmt::BitMix(mask) => {
            out.push_str(&format!(
                "{indent}v = clamp_acc(((v & 255) | (x & 15)) ^ ({mask}))\n"
            ));
        }
        Stmt::ShiftMix(s) => {
            out.push_str(&format!(
                "{indent}v = clamp_acc(((v & 1023) << {s}) >> 1)\n"
            ));
        }
        Stmt::DivGuard(d) => {
            out.push_str(&format!(
                "{indent}let d{n} = ({d}) + (y & 3)\n{indent}if d{n} != 0 {{ v = clamp_acc((v / d{n}) + (v % d{n})) }}\n"
            ));
        }
        Stmt::Branch {
            threshold,
            then_body,
            else_body,
        } => {
            out.push_str(&format!("{indent}if v > ({threshold}) {{\n"));
            let inner = format!("{indent}  ");
            for s in then_body {
                emit_stmt(s, &inner, id, out);
            }
            out.push_str(&format!("{indent}}} else {{\n"));
            for s in else_body {
                emit_stmt(s, &inner, id, out);
            }
            out.push_str(&format!("{indent}}}\n"));
        }
        Stmt::WhileLoop {
            iters,
            break_at,
            skip_at,
            step_delta,
        } => {
            out.push_str(&format!(
                "{indent}var i{n} = 0\n{indent}while i{n} < {iters} {{\n"
            ));
            out.push_str(&format!("{indent}  i{n} = i{n} + 1\n"));
            if let Some(s) = skip_at {
                out.push_str(&format!("{indent}  if i{n} == {s} {{ continue }}\n"));
            }
            out.push_str(&format!(
                "{indent}  v = clamp_acc(v + i{n} + ({step_delta}))\n"
            ));
            if let Some(b) = break_at {
                out.push_str(&format!("{indent}  if i{n} == {b} {{ break }}\n"));
            }
            out.push_str(&format!("{indent}}}\n"));
        }
        Stmt::MatchStep(k) => {
            out.push_str(&format!(
                "{indent}let op{n} = if (v & 1) == 0 {{ Op::Inc({k}) }} else {{ Op::Scale(2) }}\n"
            ));
            out.push_str(&format!(
                "{indent}v = match op{n} {{\n{indent}  Op::Inc(d) if d > 0 => clamp_acc(v + d),\n{indent}  Op::Inc(d) => clamp_acc(v - d),\n{indent}  Op::Scale(m) => clamp_acc(v * m),\n{indent}  Op::Keep => v,\n{indent}}}\n"
            ));
        }
        Stmt::ClosureApply(bias) => {
            out.push_str(&format!(
                "{indent}let b{n} = Boxed {{ left: v, right: ({bias}) }}\n"
            ));
            out.push_str(&format!(
                "{indent}let base{n} = b{n}.right\n{indent}let cl{n} = |u: int| capture(base{n}: int) -> int {{ clamp_acc(u + base{n}) }}\n{indent}v = apply_fn(cl{n}, b{n}.left)\n"
            ));
        }
        Stmt::CallRec(limit) => {
            out.push_str(&format!("{indent}v = clamp_acc(v + tri({limit}))\n"));
        }
        Stmt::ListPushSum(val) => {
            out.push_str(&format!(
                "{indent}let tmp{n} = [({val}), v]\n{indent}items = [sum_list(tmp{n}), ..items]\n{indent}v = clamp_acc(v + items.len())\n"
            ));
        }
        Stmt::MapUpdate(key, delta) => {
            out.push_str(&format!(
                "{indent}let prev{n} = lookup.get(\"{key}\") ?? 0\n{indent}lookup = lookup.set(\"{key}\", clamp_acc(prev{n} + v + ({delta})))\n{indent}v = clamp_acc(v + lookup.len())\n"
            ));
        }
        Stmt::BytesRoundtrip(val) => {
            out.push_str(&format!(
                "{indent}let raw{n} = bytes::fill(10, 0).set_i64(1, v + ({val})).set(0, 65)\n{indent}let sl{n} = raw{n}[0..9]\n{indent}v = clamp_acc(sl{n}.i64_at(1) + sl{n}.at(0))\n"
            ));
        }
        Stmt::JsonRoundtrip(key, val) => {
            out.push_str(&format!(
                "{indent}let doc{n} = json::object().set(\"{key}\", json::int(v + ({val})))\n{indent}let got{n} = match doc{n}.get(\"{key}\") {{ null => 0, j => j.as_int() ?? 0 }}\n{indent}tag = doc{n}.render()\n{indent}v = clamp_acc(got{n})\n"
            ));
        }
        Stmt::CheckedAdd(delta) => {
            out.push_str(&format!(
                "{indent}v = clamp_acc(v.checked_add({delta}) ?? -1)\n"
            ));
        }
        Stmt::MaybeFail(trigger) => {
            out.push_str(&format!(
                "{indent}if v == ({trigger}) && x == ({trigger}) {{ fail(\"gen_trap\") }}\n"
            ));
        }
    }
}

/// Greedy delta-debugger shrinking a failing `GenProgram` while preserving `fails`.
pub fn shrink_program(initial: &GenProgram, fails: impl Fn(&GenProgram) -> bool) -> GenProgram {
    let mut best = initial.clone();
    assert!(fails(&best), "shrink_program requires a failing seed");

    let mut improved = true;
    while improved {
        improved = false;
        // 1. Try removing whole statements.
        for i in (0..best.stmts.len()).rev() {
            let mut candidate = best.clone();
            candidate.stmts.remove(i);
            if fails(&candidate) {
                best = candidate;
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        // 2. Try flattening branches to either arm.
        for i in 0..best.stmts.len() {
            if let Stmt::Branch {
                then_body,
                else_body,
                ..
            } = &best.stmts[i]
            {
                for arm in [then_body.clone(), else_body.clone()] {
                    let mut candidate = best.clone();
                    candidate.stmts.splice(i..=i, arm);
                    if fails(&candidate) {
                        best = candidate;
                        improved = true;
                        break;
                    }
                }
                if improved {
                    break;
                }
            }
        }
        if improved {
            continue;
        }
        // 3. Try shortening the call sequence.
        if best.calls.len() > 1 {
            for i in (0..best.calls.len()).rev() {
                let mut candidate = best.clone();
                candidate.calls.remove(i);
                if fails(&candidate) {
                    best = candidate;
                    improved = true;
                    break;
                }
            }
        }
    }
    best
}
