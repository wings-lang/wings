---
order: 1
---

# Architecture

The Wings compiler and language server share a frontend. Only the compiler lowers checked source to IR and uses LLVM to [generate native code](aot.md). Wings Runtime loads the resulting object, checks its ABI, and schedules actors. It does not interpret Wings IR or link LLVM.

```text
Wings source (.wings)
  → Shared frontend: parsing, types, message protocols
  → Wings Compiler (wings-compiler): IR, GC roots, safepoints, LLVM
  → Native object (program.o) and manifest
  → Wings Runtime (wings-runtime): W^X loader, scheduling, GC, quotas
```

## Workspace Crates & Dependency Isolation

The workspace is organized into 13 focused crates along a strict Directed Acyclic Graph (DAG), keeping internal subsystems like GC and scheduling cohesive inside `wings-runtime`:

| Crate | Kind | Responsibility | Isolation Constraint |
|---|---|---|---|
| `wings-source` | lib | Source file IDs, UTF-8 byte spans, UTF-16 line/column mapping, diagnostics | Zero heavy external dependencies |
| `wings-analysis` | lib | Dependency-free static analysis helpers (SCC-condensed call-chain cost accounting) shared across toolchain layers | No dependencies |
| `wings-stdlib` | lib | Built-in signatures, lowering strategies and pure algorithms on bounded input chunks | No dependencies or managed heap access |
| `wings-syntax` | lib | Lossless lexing, resilient recursive-descent parsing (with 64-level expression depth guard), AST definitions | Depends only on `wings-source` |
| `wings-sema` | lib | Symbol resolution, type inference & checking, actor/struct/message validation, read-only `ProjectView` contract | Pure frontend analysis; independent of package archives, IR, LLVM, and LSP wire types |
| `wings-project` | lib | Offline `wings.json` discovery, manifest validation, local/vendored/cached dependency graph, and bounded archive loading | Shared by `wings-compiler` and `wings-lsp`; must never depend on IR, LLVM, or runtime |
| `wings-lsp` | bin + lib | `stdio` JSON-RPC language server (diagnostics, hover, goto-def, references, document symbols, rename, completion, formatting, code actions, signature help, inlay hints, semantic tokens) | **Must never depend on** `wings-ir`, `wings-codegen`, or `wings-runtime` |
| `wings-abi` | lib | Managed C ABI layouts (`ScalarContext`, `EffectRequest`, `ShadowFrame`), status codes, type schemas | Pure contract definitions; no compiler or runtime logic |
| `wings-ir` | lib | Validated managed IR, frame/step accounting, backward CFG live-reference root analysis | Depends only on `wings-abi`, `wings-analysis` and `wings-stdlib` |
| `wings-artifact` | lib | Bounded serialization & validation for unified single- and multi-actor `manifest.json` | Depends only on `wings-abi` and `serde` |
| `wings-codegen` | lib | IR optimization, LLVM relocatable-object emission (function simplification in debug, O3 in release), exact PEI-final frame feedback, safepoints | Isolates LLVM and its C++ emitter shim; emits objects and encoded manifests without host linking |
| `wings-compiler` | bin + lib | The `wings` CLI: offline templates, remote package fetch, checking, HIR lowering (`lower`), native port/executable packaging, and `run` via a separate runtime process | Compiler toolchain entry point |
| `wings-runtime` | bin + lib | Native loader, coroutine execution, precise GC, M:N scheduler, 3-level ledger, `run` / `serve` / `inspect` CLI | **Must never depend on** frontend, IR, `wings-codegen`, or `wings-compiler` (including dev-deps) |

CI enforces workspace dependency isolation automatically so `wings-lsp` stays lightweight and `wings-runtime` never pulls in compiler crates or stack unwinding across the C ABI (`corosensei` explicitly disables `unwind` and `asm-unwind`).

## Built-in signatures

`wings-stdlib` declares value methods and static constructors with their parameter and result kinds, documentation and lowering strategy. The checker substitutes the receiving Map's key and value types. The editor shows the resolved signature on hover and groups overloads by name in completion. The compiler selects an IR operation or a bounded runtime call. Actor effects and closure syntax have separate checks.

## Platform Scope

First-class support targets **macOS AArch64 (Apple Silicon)** and **Linux x86-64 (GNU)**. Platform-specific primitives (`kqueue` vs. `epoll` + `eventfd` wakeups, `pthread` stack bounds inspection, Mach vs. `/proc` memory accounting, and Mach-O / ELF preflight checks) are encapsulated inside `wings-runtime`, keeping upper-layer IR and language semantics platform-neutral.
