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
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

Cargo 包 `wings-compiler` 生成 `wings` 命令。`wings run` 和 `wings test` 都会启动同目录下的 `wings-runtime`。请一起构建这两个工具，升级后重新编译原生模块。使用[工程模板](project.md)请构建源码版。

## 早期发布版

发布版 `0.0.4` 使用不同的包名，尚无统一 CLI。原安装命令见[版本记录](../contributing/releases.md)。请勿混用发布版和源码版工具。
