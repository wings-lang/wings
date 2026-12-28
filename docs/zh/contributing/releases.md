---
order: 4
---

# 版本记录

## `0.0.7`（2026-12-29）

[Wings 0.0.7](https://github.com/wings-lang/wings/releases/tag/v0.0.7) 共发布 13 个包，新增 `wings-project` 供 `wings-compiler` 与 `wings-lsp` 共用离线清单和有界归档加载，使 `wings-sema` 脱离归档与 JSON 依赖；同时解耦运行时调度器驱动与 CLI 监听器、将独立程序与原生端口打包收拢至 `wings-compiler`，扩展 `wings-stdlib` 溢出检查/文本/集合接口与 `wings-live` SSR 支持，新增 `wings-runtime inspect`、管理面诊断、出站 TCP 白名单与分片 `io.store`，并合入 P0–P2 运行时与代码生成优化。受管 ABI 已升至 53（清单格式 13），请重新编译源码。

```sh
cargo install --locked --version 0.0.7 wings-compiler wings-runtime wings-lsp
```

## `0.0.6`（2026-12-21）

[Wings 0.0.6](https://github.com/wings-lang/wings/releases/tag/v0.0.6) 共发布 12 个包。`wings-compiler` 取代 `wings-compile`，提供统一的 `wings` 命令。`wings-runtime` 取代 `wings-vm`。新增的 `wings-stdlib` 提供内建函数签名和有界算法。受管 ABI 已升至 48，请重新编译源码。

```sh
cargo install --locked --version 0.0.6 wings-compiler wings-runtime wings-lsp
```

使用 `wings init`、`check`、`test`、`fmt` 和 `run` [开发工程](../getting-started/project.md)。要构建[单文件可执行程序](../applications/build.md)，还需从源码构建配套的运行时静态库。

## `0.0.4`（2026-12-06）

全量升级发布全部 11 个包，涵盖多 Actor 应用包合并为单一共享库（bundle v2）、ABI v26/v27 内联堆分配快路径与 `bytes` 内联读取、时长字面量（`ms`/`s`/`m`/`h`）与 `fail()` 内建函数、LSP `prepareRename`/`rename`/`documentSymbol`/`references`、调度器快速锁竞争归因、全量审计系列的内存安全/并发/配额/编译器/前端修复，以及 `wings-analysis` 包的首次发布。安装命令：

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
```

## `0.0.3`（2026-11-22）

全量升级发布全部 10 个包，涵盖现代 `wings-lang` v2 语法、精确 CFG 引用根与有界递归、O(1) `slot + generation` 寻址、无锁快速邮箱、M:N 抢占式 `Scheduler`、`send_after` / `monitor`、多 Actor `build-app` 与 `wings-vm serve`（`stdio` / `--tcp` / `--http`）。安装命令：

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked
```

## `0.0.2`（2026-11-12）

首次全量发布上述全部 10 个包（对应提交 `58dc907`，[GitHub Release v0.0.2](https://github.com/wings-lang/wings/releases/tag/v0.0.2)），覆盖早期前端、`wings-lsp` 与单 Actor 标量 AOT 原型。

## `0.0.1`（2026-11-12）

首次发布前端与语言服务器 5 个包（`wings-source`、`wings-syntax`、`wings-sema`、`wings-compile`、`wings-lsp`，对应提交 `247cf72`，[GitHub Release v0.0.1](https://github.com/wings-lang/wings/releases/tag/v0.0.1)）。
