---
order: 2
---

# Installation

Build on macOS AArch64 or Linux x86-64. Only the compiler needs LLVM.

## Prerequisites

Install Rust 1.85 or later, LLVM 23.1 development files and a C++17 compiler. Set `LLVM_SYS_231_PREFIX` to the LLVM installation prefix if `llvm-config` is not on `PATH`. Use `CXX` to select a compiler.

```sh
rustc --version
llvm-config --version
```

## Build the source tree

The tutorials use examples and features from the source tree. Run the following commands in one terminal and keep the repository root as the working directory.

```sh
git clone https://github.com/wings-lang/wings.git
cd wings
cargo build --locked -p wings-compile -p wings-vm -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-vm --help
```

The `wings-compile` Cargo package builds the `wings` command. Keep `wings-vm` beside it for `wings run`. Use this source build for the [project templates](project.md); the release below predates the unified CLI.

## Install the published release instead

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
```

> The release does not include the example files or all features in the source tree. Keep the compiler and VM at the same revision. Rebuild artifacts after an upgrade.
