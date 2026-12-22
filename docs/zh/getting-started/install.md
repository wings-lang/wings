---
order: 2
---

# 安装与环境配置

在 macOS AArch64 或 Linux x86-64 上构建。只有编译器需要 LLVM。

## 环境要求

准备 Rust 1.100 或以上版本、LLVM 23.1 开发文件和 C++17 编译器。若 `llvm-config` 不在 `PATH` 中，把 `LLVM_SYS_231_PREFIX` 设为 LLVM 安装前缀。可用 `CXX` 指定编译器。

```sh
rustc --version
llvm-config --version
```

## 从 crates.io 安装

```sh
cargo install --locked --version 0.0.6 wings-compiler wings-runtime wings-lsp
wings --version
wings-runtime --help
```

`wings-compiler` 安装 `wings` 命令。`wings run` 和 `wings test` 都会启动同目录下的 `wings-runtime`。请保持两者版本一致，升级后重新编译原生模块。不需要编辑器支持时可以省略 `wings-lsp`。`wings` 已内置[工程模板](project.md)。

## 构建源码版

要运行仓库中的示例，可克隆对应版本的源码。参与开发时可省略 `--branch v0.0.6`，使用当前开发版。构建[单文件可执行程序](../applications/build.md)的命令 `wings build-exe` 还需要配套的运行时静态库，`cargo install` 不会安装这个文件。

```sh
git clone --branch v0.0.6 https://github.com/wings-lang/wings.git
cd wings
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

## 早期发布版

发布版 `0.0.4` 使用不同的包名，尚无统一 CLI。原安装命令见[版本记录](../contributing/releases.md)。请勿将旧版工具与 `0.0.6` 混用。
