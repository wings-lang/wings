---
order: 2
---

# LLVM AOT compilation

A Rust proc-macro cannot inspect or bound arbitrary loops, native stack growth, or hidden interior pointers inside opaque third-party Rust functions. A dedicated frontend lets the compiler place deterministic checks at every function entry, loop backedge, and allocation site.

## Code generation

`wings-compile` lowers checked programs to `wings-ir`. The backend inserts stack checks, safepoints and live-root tracking before emitting native relocatable objects. Only the compiler links LLVM.

The compiler prepares each actor once, including bounded leaf inlining, constant folding, record analysis and GC root plans. Scalar leaves with inexpensive constants can exceed the usual 32-instruction limit, up to 64 instructions. The inliner checks the entire resulting caller against a 1,024-instruction cap and preserves the call-chain root budget. LLVM does not inline managed functions independently. Each frame-feedback pass builds a fresh module and measures final stack frames after prologue and epilogue insertion. Only the converged object is written, directly from the emitter's buffer.

Conditional branches with exactly one cold successor carry LLVM branch weights. In bodies without shadow roots, a loop header with 1–15 pure scalar condition instructions can charge its steps on entry and at each backedge, including `continue`. This removes a redundant poll while preserving the backedge check, the total step charge and the order of arithmetic faults.

## Artifact Verification & Loader Boundaries
- Single-actor builds emit `manifest.json` plus a host-native relocatable object (`program.o`); multi-actor bundles emit `bundle.json` and one `program.o` with actor-specific symbols. No linker or `dlopen` step is involved. Codegen uses the LLVM `generic` CPU without host-specific feature flags; CPU feature portability therefore follows the recorded OS/architecture triple, subject separately to ABI and manifest compatibility checks.
- Before mapping, `wings-vm` enforces regular-file manifests (≤ 64 KiB) and objects (≤ 64 MiB), accepts only host-matching ELF64 / Mach-O64 relocatable files, validates section kinds, alignment, symbol spans, relocation widths and section bounds, and direct-metadata length, and resolves external references only to internal module symbols or bounded compiler builtins such as `memcpy` / `memset`. Duplicate exported symbol names are rejected. Code, read-only data and writable data are mapped into separate page-aligned ranges with W^X permissions, followed by instruction-cache synchronization.
