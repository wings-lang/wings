---
order: 1
---

# Architecture

Wings uses a three-tier architecture combining a **single `wings-lang` frontend, a LLVM AOT backend, and a Rust managed microprocess runtime**:

```text
┌──────────────────────────────────────────────────────────────┐
│ wings-lang Source (actor / struct / state / on)              │
│   Static types, immutable values, non-blocking messaging     │
├──────────────────────────────────────────────────────────────┤
│ Compiler & Tooling Pipeline (wings-compile / wings-lsp)      │
│   Fault-tolerant CST/AST -> Semantic & protocol checking     │
│   -> Structured register IR + precise CFG live-root analysis │
│   -> LLVM 23 PIC object code -> W^X loader + manifest │
├──────────────────────────────────────────────────────────────┤
│ Managed Microprocess Runtime (wings-vm)                      │
│   3-level resource ledger, pooled coroutine stacks,          │
│   chunked non-moving precise GC, O(1) slot+gen addressing,   │
│   lock-free fast mailboxes, M:N preemptive scheduler,        │
│   timers, monitors, supervision & stdio/TCP/HTTP serving     │
└──────────────────────────────────────────────────────────────┘
```

## Workspace Crates & Dependency Isolation

The workspace is organized into 12 focused crates along a strict Directed Acyclic Graph (DAG), keeping internal subsystems like GC and scheduling cohesive inside `wings-vm`:

| Crate | Kind | Responsibility | Isolation Constraint |
|---|---|---|---|
| `wings-source` | lib | Source file IDs, UTF-8 byte spans, UTF-16 line/column mapping, diagnostics | Zero heavy external dependencies |
| `wings-analysis` | lib | Dependency-free static analysis helpers (SCC-condensed call-chain cost accounting) shared across toolchain layers | No dependencies |
| `wings-stdlib` | lib | Built-in signatures, lowering strategies and pure algorithms on bounded input chunks | No dependencies or managed heap access |
| `wings-syntax` | lib | Lossless lexing, resilient recursive-descent parsing (with 64-level expression depth guard), AST definitions | Depends only on `wings-source` |
| `wings-sema` | lib | Symbol resolution, type inference & checking, actor/struct/message validation | Independent of IR, LLVM, and LSP wire types |
| `wings-lsp` | bin + lib | `stdio` JSON-RPC language server (diagnostics, hover, goto-def, references, document symbols, rename, completion) | **Must never depend on** `wings-ir`, `wings-codegen`, or `wings-vm` |
| `wings-abi` | lib | Managed C ABI layouts (`ScalarContext`, `EffectRequest`, `ShadowFrame`), status codes, type schemas | Pure contract definitions; no compiler or runtime logic |
| `wings-ir` | lib | Validated managed IR, frame/step accounting, backward CFG live-reference root analysis | Depends only on `wings-abi`, `wings-analysis` and `wings-stdlib` |
| `wings-artifact` | lib | Bounded serialization & validation for `manifest.json` and multi-actor `bundle.json` | Depends only on `wings-abi` and `serde` |
| `wings-codegen` | lib | IR optimization, LLVM relocatable-object emission (function simplification in debug, O3 in release), exact PEI-final frame feedback, safepoints | Isolates LLVM and its C++ emitter shim |
| `wings-compile` | bin + lib | The `wings` CLI: offline templates, local and pinned GitHub packages, checking, HIR lowering (`lower`), builds and `run` via a separate VM process | Compiler toolchain entry point |
| `wings-vm` | bin + lib | Native loader, coroutine execution, precise GC, M:N scheduler, 3-level ledger, `run` / `serve` CLI | **Must never depend on** frontend, IR, `wings-codegen`, or `wings-compile` (including dev-deps) |

CI enforces workspace dependency isolation automatically so `wings-lsp` stays lightweight and `wings-vm` never pulls in compiler crates or stack unwinding across the C ABI (`corosensei` explicitly disables `unwind` and `asm-unwind`).

## Built-in signatures

`wings-stdlib` declares value methods and static constructors with their parameter and result kinds, documentation and lowering strategy. The checker substitutes the receiving Map's key and value types. The editor shows the resolved signature on hover and groups overloads by name in completion. The compiler selects an IR operation or a bounded runtime call. Actor effects and closure syntax have separate checks.

## Platform Scope

First-class support targets **macOS AArch64 (Apple Silicon)** and **Linux x86-64 (GNU)**. Platform-specific primitives (`kqueue` vs. `epoll` + `eventfd` wakeups, `pthread` stack bounds inspection, Mach vs. `/proc` memory accounting, and Mach-O / ELF preflight checks) are encapsulated inside `wings-vm`, keeping upper-layer IR and language semantics platform-neutral.
