---
order: 2
---

# LLVM AOT compilation

A Rust proc-macro cannot inspect or bound arbitrary loops, native stack growth, or hidden interior pointers inside opaque third-party Rust functions. A dedicated frontend lets the compiler place deterministic checks at every function entry, loop backedge, and allocation site.

## Code generation

`wings-compile` lowers checked programs to `wings-ir`. The backend inserts stack checks, safepoints and live-root tracking before emitting native relocatable objects. Only the compiler links LLVM.

## Artifact Verification & Loader Boundaries
- Single-actor builds emit `manifest.json` plus a host-native relocatable object (`program.o`); multi-actor bundles emit `bundle.json` with per-actor object subdirectories. No linker or `dlopen` step is involved. Codegen uses the LLVM `generic` CPU without host-specific feature flags; CPU feature portability therefore follows the recorded OS/architecture triple, subject separately to ABI and manifest compatibility checks.
- Before mapping, `wings-vm` enforces regular-file manifests (≤ 64 KiB) and objects (≤ 64 MiB), accepts only host-matching ELF64 / Mach-O64 relocatable files, validates section kinds, alignment, symbol spans, relocation widths and section bounds, and direct-metadata length, and resolves external references only to internal module symbols or bounded compiler builtins such as `memcpy` / `memset`. Duplicate exported symbol names are rejected. Code, read-only data and writable data are mapped into separate page-aligned ranges with W^X permissions, followed by instruction-cache synchronization.
