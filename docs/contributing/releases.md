---
order: 4
---

# Release history

## `0.0.7` (2026-12-29)

[Wings 0.0.7](https://github.com/wings-lang/wings/releases/tag/v0.0.7) ships 13 crates, adding `wings-project` for offline manifest and archive loading shared by `wings-compiler` and `wings-lsp` while keeping `wings-sema` free of archive/JSON dependencies. It also decouples runtime scheduler drivers from CLI listeners, moves executable and native-port packaging to `wings-compiler`, expands `wings-stdlib` checked arithmetic/text/collections and `wings-live` SSR support, adds `wings-runtime inspect`, admin diagnostics, outbound TCP allowlists, sharded `io.store`, and lands P0–P2 runtime/codegen optimizations. Recompile your sources for managed ABI 53 (manifest format 13).

```sh
cargo install --locked --version 0.0.7 wings-compiler wings-runtime wings-lsp
```

## `0.0.6` (2026-12-21)

[Wings 0.0.6](https://github.com/wings-lang/wings/releases/tag/v0.0.6) ships 12 crates. `wings-compiler` replaces `wings-compile` and installs the unified `wings` command. `wings-runtime` replaces `wings-vm`. The new `wings-stdlib` crate provides built-in signatures and bounded algorithms. Recompile your sources for managed ABI 48.

```sh
cargo install --locked --version 0.0.6 wings-compiler wings-runtime wings-lsp
```

Use `wings init`, `check`, `test`, `fmt` and `run` to [develop a project](../getting-started/project.md). For a [standalone executable](../applications/build.md), build the matching runtime archive from source.

## `0.0.4` (2026-12-06)

Full workspace upgrade across all 11 crates featuring multi-actor bundles compiled into a single shared library (bundle v2), ABI v26/v27 inline heap allocation fast paths and inline `bytes` reads, duration literals (`ms`/`s`/`m`/`h`) & the `fail()` builtin, LSP `prepareRename`/`rename`/`documentSymbol`/`references`, scheduler fast-lock contention attribution, extensive memory-safety, concurrency, quota, codegen, and frontend fixes from the full-audit series, and the first publication of the `wings-analysis` crate. Install via:

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
```

## `0.0.3` (2026-11-22)

Full workspace upgrade across all 10 crates featuring modern `wings-lang` v2 syntax, precise CFG reference roots & bounded recursion, O(1) `slot + generation` addressing, lock-free fast mailboxes, M:N preemptive `Scheduler`, `send_after` / `monitor`, multi-actor `build-app`, and `wings-vm serve` (`stdio` / `--tcp` / `--http`). Install via:

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked
```

## `0.0.2` (2026-11-12)

First full publication of all 10 workspace crates (commit `58dc907`, [GitHub Release v0.0.2](https://github.com/wings-lang/wings/releases/tag/v0.0.2)), covering the initial frontend, `wings-lsp`, and single-actor scalar AOT prototype.

## `0.0.1` (2026-11-12)

Initial publication of the 5 frontend and language-server crates (`wings-source`, `wings-syntax`, `wings-sema`, `wings-compile`, `wings-lsp`, commit `247cf72`, [GitHub Release v0.0.1](https://github.com/wings-lang/wings/releases/tag/v0.0.1)).
