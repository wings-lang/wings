//! Compiler memory and phase-timing baseline probe (P1-09).
//!
//! Measures check (parse+sema), lowering, GC root analysis, and native codegen
//! wall time, live heap delta, peak heap, and IR allocation breakdown across
//! small, representative, and synthetic large-function programs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use wings_ir::{Function, Instruction, Operation, Program};

struct CountingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

fn update_peak(value: usize) {
    let mut cur = PEAK_BYTES.load(Ordering::Relaxed);
    while value > cur {
        match PEAK_BYTES.compare_exchange_weak(cur, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let size = layout.size();
            let next = LIVE_BYTES.fetch_add(size, Ordering::Relaxed) + size;
            update_peak(next);
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !next_ptr.is_null() {
            let old = layout.size();
            if new_size >= old {
                let delta = new_size - old;
                let next = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                update_peak(next);
                ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(old - new_size, Ordering::Relaxed);
            }
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        next_ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Clone, Copy, Debug)]
struct PhaseStats {
    elapsed_us: u64,
    live_delta: isize,
    peak_above_start: usize,
    allocs: usize,
    alloc_bytes: usize,
}

fn measure_phase<T>(f: impl FnOnce() -> T) -> (T, PhaseStats) {
    let start_live = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(start_live, Ordering::Relaxed);
    let start_allocs = ALLOC_COUNT.load(Ordering::Relaxed);
    let start_bytes = ALLOC_BYTES.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let out = f();
    let elapsed_us = t0.elapsed().as_micros() as u64;
    let end_live = LIVE_BYTES.load(Ordering::Relaxed);
    let peak = PEAK_BYTES.load(Ordering::Relaxed);
    let end_allocs = ALLOC_COUNT.load(Ordering::Relaxed);
    let end_bytes = ALLOC_BYTES.load(Ordering::Relaxed);
    (
        out,
        PhaseStats {
            elapsed_us,
            live_delta: end_live as isize - start_live as isize,
            peak_above_start: peak.saturating_sub(start_live),
            allocs: end_allocs.saturating_sub(start_allocs),
            alloc_bytes: end_bytes.saturating_sub(start_bytes),
        },
    )
}

fn op_tag(op: &Operation) -> &'static str {
    match op {
        Operation::Constant(_) => "Constant",
        Operation::StringLiteral(_) => "StringLiteral",
        Operation::FormatString { .. } => "FormatString",
        Operation::BytesLiteral(_) => "BytesLiteral",
        Operation::PackBytes { .. } => "PackBytes",
        Operation::PackObject(_) => "PackObject",
        Operation::JsonExtend(_) => "JsonExtend",
        Operation::RecordNew { .. } => "RecordNew",
        Operation::RecordField { .. } => "RecordField",
        Operation::State => "State",
        Operation::Argument(_) => "Argument",
        Operation::Binary(..) => "Binary",
        Operation::Compare(..) => "Compare",
        Operation::Call { .. } => "Call",
        Operation::If(_) => "If",
        Operation::Else(_) => "Else",
        Operation::EndIf(_) => "EndIf",
        Operation::Loop(_) => "Loop",
        Operation::While(..) => "While",
        Operation::EndLoop(_) => "EndLoop",
        Operation::Break { .. } => "Break",
        Operation::Continue { .. } => "Continue",
        Operation::Return { .. } => "Return",
        Operation::PhiValue(_) => "PhiValue",
        Operation::MapGet(..) | Operation::MapSet(_) | Operation::MapContains(..) => "MapOp",
        Operation::Stdlib { .. } => "Stdlib",
        Operation::Send { .. }
        | Operation::SendSelf { .. }
        | Operation::SendActor { .. }
        | Operation::Request { .. }
        | Operation::RequestActor { .. }
        | Operation::Hostcall { .. }
        | Operation::AsyncHostcall { .. } => "EffectOp",
        _ => "Other",
    }
}

fn op_side_allocs(op: &Operation) -> (usize, usize) {
    let reg_sz = std::mem::size_of::<usize>();
    match op {
        Operation::StringLiteral(s) => (usize::from(s.capacity() > 0), s.capacity()),
        Operation::FormatString {
            blob,
            pieces,
            arguments,
        } => (
            usize::from(blob.capacity() > 0)
                + usize::from(pieces.capacity() > 0)
                + usize::from(arguments.capacity() > 0),
            blob.capacity()
                + pieces.capacity() * std::mem::size_of::<wings_ir::FormatPiece>()
                + arguments.capacity() * reg_sz,
        ),
        Operation::BytesLiteral(b) => (usize::from(b.capacity() > 0), b.capacity()),
        Operation::PackBytes { widths, arguments } => (
            usize::from(widths.capacity() > 0) + usize::from(arguments.capacity() > 0),
            widths.capacity() * 8 + arguments.capacity() * reg_sz,
        ),
        Operation::PackObject(v)
        | Operation::JsonExtend(v)
        | Operation::Else(v)
        | Operation::EndIf(v)
        | Operation::Loop(v)
        | Operation::EndLoop(v)
        | Operation::While(_, v) => (usize::from(v.capacity() > 0), v.capacity() * reg_sz),
        Operation::RecordNew { arguments: v, .. }
        | Operation::Stdlib { arguments: v, .. }
        | Operation::SendSelf { arguments: v, .. }
        | Operation::SendAfterSelf { arguments: v, .. }
        | Operation::SpawnSelf { arguments: v, .. }
        | Operation::SpawnActor { arguments: v, .. }
        | Operation::Send { arguments: v, .. }
        | Operation::SendActor { arguments: v, .. }
        | Operation::SendAfter { arguments: v, .. }
        | Operation::SendAfterActor { arguments: v, .. }
        | Operation::Hostcall { arguments: v, .. }
        | Operation::SuperviseSpawn { arguments: v, .. }
        | Operation::Call { arguments: v, .. }
        | Operation::Break { values: v, .. }
        | Operation::Continue { values: v, .. } => {
            (usize::from(v.capacity() > 0), v.capacity() * reg_sz)
        }
        Operation::AsyncHostcall {
            arguments, context, ..
        }
        | Operation::Request {
            arguments, context, ..
        }
        | Operation::RequestActor {
            arguments, context, ..
        } => (
            usize::from(arguments.capacity() > 0) + usize::from(context.capacity() > 0),
            (arguments.capacity() + context.capacity()) * reg_sz,
        ),
        _ => (0, 0),
    }
}

fn collect_functions(program: &Program) -> Vec<&Function> {
    let mut out = vec![&program.initializer];
    out.extend(program.functions.iter().map(|p| &p.function));
    out.extend(program.handlers.iter().map(|h| &h.function));
    out
}

fn analyze_source(label: &str, source: &str) -> Result<(), String> {
    let (analysis, check_stats) = measure_phase(|| wings_compiler::check(source));
    if analysis.diagnostics.iter().any(|d| d.is_error()) {
        return Err(format!("{label}: analysis failed"));
    }
    let is_multi = analysis.parsed.program.actors.len() != 1
        || !analysis.parsed.program.supervisors.is_empty();
    let (programs, lower_stats) = measure_phase(|| -> Result<Vec<Program>, String> {
        if is_multi {
            wings_compiler::lower_app(&analysis)
        } else {
            Ok(vec![wings_compiler::lower(&analysis)?])
        }
    });
    let programs = programs?;

    let mut fn_count = 0usize;
    let mut inst_len = 0usize;
    let mut inst_cap = 0usize;
    let mut max_fn_insts = 0usize;
    let mut side_allocs = 0usize;
    let mut side_bytes = 0usize;
    let mut op_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for program in &programs {
        for func in collect_functions(program) {
            fn_count += 1;
            inst_len += func.instructions.len();
            inst_cap += func.instructions.capacity();
            max_fn_insts = max_fn_insts.max(func.instructions.len());
            for inst in &func.instructions {
                *op_counts.entry(op_tag(&inst.operation)).or_default() += 1;
                let (a, b) = op_side_allocs(&inst.operation);
                side_allocs += a;
                side_bytes += b;
            }
        }
    }

    let (root_plan_entries, root_stats) = measure_phase(|| {
        let mut total_entries = 0usize;
        for program in &programs {
            for func in collect_functions(program) {
                let plan = func.root_plan();
                total_entries += plan.at.iter().map(Vec::len).sum::<usize>();
            }
        }
        total_entries
    });

    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let out_dir = dir.path().join("out");
    let (build_res, codegen_stats) = measure_phase(|| -> Result<(), String> {
        if is_multi {
            wings_codegen::build_app(&programs, &out_dir, None)
        } else {
            wings_codegen::build(&programs[0], &out_dir)
        }
    });
    build_res?;

    let mut top_ops: Vec<(&str, usize)> = op_counts.into_iter().collect();
    top_ops.sort_by_key(|a| std::cmp::Reverse(a.1));
    top_ops.truncate(6);

    let inst_vec_bytes = inst_cap * std::mem::size_of::<Instruction>();
    println!(
        "{}",
        serde_json::json!({
            "case": label,
            "sizeof_instruction": std::mem::size_of::<Instruction>(),
            "sizeof_operation": std::mem::size_of::<Operation>(),
            "actors": programs.len(),
            "functions": fn_count,
            "inst_len": inst_len,
            "inst_cap": inst_cap,
            "max_fn_insts": max_fn_insts,
            "inst_vec_bytes": inst_vec_bytes,
            "side_alloc_count": side_allocs,
            "side_alloc_bytes": side_bytes,
            "root_plan_entries": root_plan_entries,
            "top_ops": top_ops,
            "check_us": check_stats.elapsed_us,
            "check_peak_bytes": check_stats.peak_above_start,
            "lower_us": lower_stats.elapsed_us,
            "lower_peak_bytes": lower_stats.peak_above_start,
            "lower_live_delta": lower_stats.live_delta,
            "lower_allocs": lower_stats.allocs,
            "lower_alloc_bytes": lower_stats.alloc_bytes,
            "root_plan_us": root_stats.elapsed_us,
            "root_plan_peak_bytes": root_stats.peak_above_start,
            "root_plan_allocs": root_stats.allocs,
            "root_plan_alloc_bytes": root_stats.alloc_bytes,
            "codegen_us": codegen_stats.elapsed_us,
            "codegen_peak_bytes": codegen_stats.peak_above_start,
            "codegen_allocs": codegen_stats.allocs,
            "codegen_alloc_bytes": codegen_stats.alloc_bytes,
        })
    );
    Ok(())
}

fn synthetic_large_function() -> String {
    let mut src = String::from(
        "actor LargeFn {\n  state total = 0\n  on run(x: int) -> int {\n    var acc = x\n",
    );
    for i in 0..240 {
        src.push_str(&format!(
            "    if acc % 3 == 0 {{ acc = acc + {i} }} else {{ acc = acc * 2 - {i} }}\n"
        ));
    }
    src.push_str("    total = acc\n    acc\n  }\n}\n");
    src
}

fn main() -> Result<(), String> {
    let cases = [
        ("small_counter", Path::new("examples/counter.wings")),
        (
            "app_transfer_probe",
            Path::new("examples/transfer-probe.wings"),
        ),
        ("app_ws_echo", Path::new("examples/ws-echo-server.wings")),
        ("app_http_sse", Path::new("examples/http-sse-server.wings")),
    ];
    for (label, path) in cases {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        analyze_source(label, &text)?;
    }
    let large = synthetic_large_function();
    analyze_source("synthetic_large_fn", &large)?;
    Ok(())
}
