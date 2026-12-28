---
order: 2
---

# Native compilation with LLVM

Wings compiles ahead of time (AOT): LLVM produces machine code for the target platform during the build. The compiler also records where execution can pause and which references must stay live. Wings Runtime uses that information to schedule actors and collect garbage while the CPU executes the native code.

A Rust proc-macro cannot inspect or bound arbitrary loops, native stack growth, or hidden interior pointers inside opaque third-party Rust functions. A dedicated frontend lets the compiler place deterministic checks at every function entry, loop backedge, and allocation site.

## Code generation

`wings-compiler` lowers checked programs to `wings-ir`. The backend inserts stack checks, safepoints and live-root tracking before emitting native relocatable objects. Only the compiler links LLVM.

The compiler prepares each actor once, including bounded leaf inlining, constant folding, record analysis and GC root plans. Scalar leaves with inexpensive constants can exceed the usual 32-instruction limit, up to 64 instructions. The inliner checks the entire resulting caller against a 1,024-instruction cap and preserves the call-chain root budget. LLVM does not inline managed functions independently. Each frame-feedback pass builds a fresh module and measures final stack frames after prologue and epilogue insertion. Only the converged object is written, directly from the emitter's buffer.

Each managed handler, initializer and non-inlined procedure pushes its manifest frame id on entry and pops it on normal return or tail call. Fault exits leave the ring buffer in `ScalarContext::fault_stack`; the runtime maps frame ids through the manifest to produce the innermost-first fault `call_stack`. Inlined leaf calls share the enclosing frame.

When compiled from source files, every lowered instruction carries its 1-based source file and line, and the emitter writes DWARF line tables (line-tables-only) into the relocatable object, including imported modules. Programs built without source paths omit the debug sections. The runtime fault stack still maps manifest frame ids; DWARF line tables serve external debuggers and profilers.

Conditional branches with exactly one cold successor carry LLVM branch weights. In bodies without shadow roots, a loop header with 1–15 pure scalar condition instructions can charge its steps on entry and at each backedge, including `continue`. This removes a redundant poll while preserving the backedge check, the total step charge and the order of arithmetic faults.

## Value flow across calls and branches

After inlining, calls with constant arguments in initializers and handlers can be evaluated at compile time. Arguments and results may be `int`, `bool`, `float`, `str`, or `bytes`, and straight-line scalar, literal and pure standard-library operations qualify. Limits are eight frames, 256 instructions per function and 4,096 steps per entry. Recursion, unsupported operations, overflow, division by zero, out-of-range literal access, invalid UTF-8, size limits or exhausted budgets leave the call at runtime. Even unused operations must succeed.

After inlining, the compiler checks all remaining calls to each private procedure, including calls from the initializer. If every caller supplies the same scalar constant, the compiler folds it into the procedure. If every caller constructs a record and the procedure reads only one scalar field, the call can pass that field directly. The same projection applies when both arms of a conditional construct records and only one scalar field is read after the merge. Other uses keep the original record alive. Evaluating a discarded field can still fail.

The compiler visits callees before callers to summarize possible allocation, collection, suspension, failure and external effects. It reuses this order to compute direct-call costs on each stack-frame pass, using `max(then, else)` for conditional worst-case bounds and covering bounded literals (`<= 4096 B`), scalar casts, `MapLen`/`MapEmpty`, and scalar-key `MapContains`/`MapGet`. Recursive components and unknown calls retain conservative defaults. These summaries describe the body; every managed call still checks its execution budget, cancellation, preemption and stack bounds.

During emission, a block-local `CheckedSlotCache` reuses validated inline heap-slot checks (bounds, generation, occupancy, and layout) for records and lists, invalidating automatically at safepoints, allocations, writes, managed calls, and control-flow edges to eliminate redundant checks across consecutive field reads.

Non-tail calls can borrow `bytes` and `str` for length or byte reads, including through proven helpers. Branch and loop aliases must all be read-only. Record and list reads also require proof that the callee cannot reuse the slot. Returning or storing the input prevents borrowing. The runtime still checks ownership before an in-place update.

A non-tail call and its preceding poll share one publication of the same live roots. Slow safepoints reuse the unchanged prefix of already published GC roots; control-flow joins invalidate this information.

Constant folding covers integer and float arithmetic and comparisons (preserving IEEE NaN behavior and runtime overflow faults), scalar-to-string conversions, string and bytes literal operations, and pure standard-library helpers only when bounds, UTF-8 and size limits hold. In particular, string literal length, equality, slicing, concatenation, and in-bounds character reads fold at compile time. In the true arm of a length check such as `if data.len() >= 9`, `data.i64_at(1)` needs no second range check. This requires the same buffer, a constant nonnegative offset or dominating non-negative and upper-bound guards for a variable offset, and a proof covering the entire read. A read following a checked write can reuse its input when the buffer version, offset and width match. The write still validates its arguments.

## Artifact Verification & Loader Boundaries
- `build` emits `manifest.json` plus a host-native relocatable object (`program.o`); `build-app` emits `bundle.json` and one `program.o` with actor-specific symbols. Neither directory build needs a linker or `dlopen`. Codegen uses the LLVM `generic` CPU without host-specific feature flags; CPU feature portability therefore follows the recorded OS/architecture triple, subject separately to ABI and manifest compatibility checks.
- [Standalone builds](../applications/build.md) link the runtime archive with a read-only copy of the bundle manifest and object. At startup the runtime reads these bytes directly and uses the same resource reservations, ABI checks and managed object loader as directory builds.
- Manifests are limited to 64 KiB for a single artifact and 512 KiB for a bundle. Objects are limited to 64 MiB. Directory inputs must be regular files. Before mapping, `wings-runtime` accepts only host-matching ELF64 / Mach-O64 relocatable files, validates section kinds, alignment, symbol spans, relocation widths and section bounds, and direct-metadata length, and resolves external references only to internal module symbols or bounded compiler builtins such as `memcpy` / `memset`. Duplicate exported symbol names are rejected. Code, read-only data and writable data are mapped into separate page-aligned ranges with W^X permissions, followed by instruction-cache synchronization.
