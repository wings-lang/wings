---
order: 2
---

# 安装与环境配置

在 macOS AArch64 或 Linux x86-64 上构建。只有编译器需要 LLVM。

## 环境要求

准备 Rust 1.100 或以上版本、LLVM 23.1 开发文件和 C++17 编译器。若 `llvm-config` 不在 `PATH` 中，把 `LLVM_SYS_231_PREFIX` 设为 LLVM 安装前缀。可用 `CXX` 指定编译器。

- **macOS（Apple Silicon）**：运行 `brew install llvm`（将 Homebrew 的 LLVM `bin` 目录加入 `PATH`，或导出 `LLVM_SYS_231_PREFIX="$(brew --prefix llvm)"`）。
- **Linux（x86-64）**：通过 `apt.llvm.org`（或发行版软件源）安装 LLVM 23 开发包。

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

## 测试与打包发布版

`0.0.6` 的应用模板没有自带测试，请用已安装的工具运行同一标签下的测试示例，并从该标签构建运行时静态库。两次运行都返回 `{"reply":7}`。

```sh
wings init demo
printf '%s\n' '{"message":"inc","args":[7]}' | wings run demo
git clone --branch v0.0.6 https://github.com/wings-lang/wings.git
wings test wings/examples/stdlib-tests.wings
cargo build --manifest-path wings/Cargo.toml --locked -p wings-runtime --example wings_runtime
WINGS_RUNTIME_LIB="$PWD/wings/target/debug/examples/libwings_runtime.a" wings build-exe demo -o demo-service
printf '%s\n' '{"message":"inc","args":[7]}' | ./demo-service
```

## 构建源码版

要自己构建工具，可使用上一步克隆的源码。参与开发时请克隆默认分支。构建[单文件可执行程序](../applications/build.md)需要配套的运行时静态库，`cargo install` 不会安装这个文件。

```sh
cd wings
cargo build --locked -p wings-compiler -p wings-runtime -p wings-lsp
export PATH="$PWD/target/debug:$PATH"
wings --version
wings-runtime --help
```

## 安装当前源码版工具链

在当前开发分支根目录执行，目标目录必须尚不存在。脚本检查 LLVM，构建并安装同版本的 `wings`、`wings-runtime`、`wings-lsp` 和 `libwings_runtime.a`。仅编译本机调试版时可设置 `WINGS_PROFILE=debug`。

```sh
sh scripts/install_toolchain.sh "$HOME/.local/wings-dev/bin"
export PATH="$HOME/.local/wings-dev/bin:$PATH"
wings init demo
printf '%s\n' '{"message":"inc","args":[7]}' | wings run demo
wings test demo
wings build-exe demo -o demo-service
```

请新建工程目录并使用同一份源码的示例。发布标签 `v0.0.6` 和已发布的工具不包含新增测试选项和安装脚本。版本不匹配时，将整套工具重新安装到同一目录，并用 `command -v wings` 核对路径。找不到静态库时，核对诊断列出的路径，取消已失效的 `WINGS_RUNTIME_LIB` 设置。

## 早期发布版

发布版 `0.0.4` 使用不同的包名，尚无统一 CLI。原安装命令见[版本记录](../contributing/releases.md)。请勿将旧版工具与 `0.0.6` 混用。
