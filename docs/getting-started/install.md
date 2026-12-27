---
order: 2
---

# Installation

Build on macOS AArch64 or Linux x86-64. Only the compiler needs LLVM.

## Prerequisites

Install Rust 1.100 or later, LLVM 23.1 development files and a C++17 compiler. Set `LLVM_SYS_231_PREFIX` to the LLVM installation prefix if `llvm-config` is not on `PATH`. Use `CXX` to select a compiler.

- **macOS (Apple Silicon)**: `brew install llvm` (add Homebrew's LLVM `bin` directory to `PATH` or export `LLVM_SYS_231_PREFIX="$(brew --prefix llvm)"`).
- **Linux (x86-64)**: install LLVM 23 development packages from `apt.llvm.org` (or your distribution's LLVM 23 package).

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

## Test and package the release

The `0.0.6` app template has no tests. Use the installed tools with the tests and runtime archive from the matching tag. Both runs return `{"reply":7}`.

```sh
wings init demo
printf '%s\n' '{"message":"inc","args":[7]}' | wings run demo
git clone --branch v0.0.6 https://github.com/wings-lang/wings.git
wings test wings/examples/stdlib-tests.wings
cargo build --manifest-path wings/Cargo.toml --locked -p wings-runtime --example wings_runtime
WINGS_RUNTIME_LIB="$PWD/wings/target/debug/examples/libwings_runtime.a" wings build-exe demo -o demo-service
printf '%s\n' '{"message":"inc","args":[7]}' | ./demo-service
```

## Build from source

To build the tools yourself, use the checkout above or clone the default branch for development. `cargo install` does not install the runtime archive required for [standalone executables](../applications/build.md).

```sh
cd wings
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

## Install the development toolchain

From the development checkout, choose a new destination directory. The script checks LLVM, then builds and installs matching `wings`, `wings-runtime`, `wings-lsp` and `libwings_runtime.a` together. Set `WINGS_PROFILE=debug` for a local debug build.

```sh
sh scripts/install_toolchain.sh "$HOME/.local/wings-dev/bin"
export PATH="$HOME/.local/wings-dev/bin:$PATH"
wings init demo
printf '%s\n' '{"message":"inc","args":[7]}' | wings run demo
wings test demo
wings build-exe demo -o demo-service
```

Use a fresh project directory and examples from the same checkout. The published `v0.0.6` tools and tag do not include the new test flags or installer. On a version mismatch, reinstall all tools in one directory and check `command -v wings`. If the archive is missing, check the paths in the diagnostic and unset any stale `WINGS_RUNTIME_LIB` override.

## Earlier releases

Release `0.0.4` uses different package names and predates the unified CLI. See [release history](../contributing/releases.md) for the original install commands. Do not mix those binaries with `0.0.6`.
