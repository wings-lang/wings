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
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

The `wings-compiler` package builds the `wings` command. Both `wings run` and `wings test` launch `wings-runtime` from the same directory. Build them together and rebuild native modules after upgrading. Use this source build for the [project templates](project.md).

## Earlier releases

Release `0.0.4` uses different package names and predates the unified CLI. See [release history](../contributing/releases.md) for the original install commands. Do not mix those binaries with the source build.
