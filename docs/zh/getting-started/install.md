---
order: 2
---

# 安装与环境配置

在 macOS AArch64 或 Linux x86-64 上构建。只有编译器需要 LLVM。

## 环境要求

准备 Rust 1.85 或以上版本、LLVM 23.1 开发文件和 C++17 编译器。若 `llvm-config` 不在 `PATH` 中，把 `LLVM_SYS_231_PREFIX` 设为 LLVM 安装前缀。可用 `CXX` 指定编译器。

```sh
rustc --version
llvm-config --version
```

## 构建源码版

教程使用仓库中的示例和源码版功能。在同一终端执行以下命令，后续操作均以仓库根目录为工作目录。

```sh
git clone https://github.com/wings-lang/wings.git
cd wings
cargo build --locked -p wings-compile -p wings-vm -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-vm --help
```

Cargo 包 `wings-compile` 生成的命令为 `wings`。`wings run` 需要同目录下的 `wings-vm`。使用[工程模板](project.md)请构建源码版，以下发布版尚无统一 CLI。

## 改用已发布版本

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
```

> 发布版不包含仓库中的示例文件，也不一定支持源码版的全部特性。编译器与 VM 请使用同一版本，升级后重新构建产物。
