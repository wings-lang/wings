---
order: 2
---

# Installation

Build on macOS AArch64 or Linux x86-64. Only the compiler needs LLVM.

## Prerequisites

Install Rust 1.100 or later, LLVM 23.1 development files and a C++17 compiler. Set `LLVM_SYS_231_PREFIX` to the LLVM installation prefix if `llvm-config` is not on `PATH`. Use `CXX` to select a compiler.

```sh
rustc --version
llvm-config --version
```

## Install from crates.io

```sh
cargo install --locked --version 0.0.6 wings-compiler wings-runtime wings-lsp
wings --version
wings-runtime --help
```

`wings-compiler` installs `wings`. Both `wings run` and `wings test` launch `wings-runtime` from the same directory. Keep the versions in sync and recompile native modules after upgrading. You can omit `wings-lsp` if you do not need editor support. The [project templates](project.md) are built into `wings`.

## Build from source

Clone the release tag for the repository examples. To work on the current development version, omit `--branch v0.0.6`. The [standalone executable](../applications/build.md) command `wings build-exe` also needs the matching runtime archive, which `cargo install` does not install.

```sh
git clone --branch v0.0.6 https://github.com/wings-lang/wings.git
cd wings
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

## Earlier releases

Release `0.0.4` uses different package names and predates the unified CLI. See [release history](../contributing/releases.md) for the original install commands. Do not mix those binaries with `0.0.6`.
