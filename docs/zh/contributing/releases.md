---
order: 4
---

# 版本记录

## `0.0.4`（2026-12-06）

全量升级发布全部 11 个包，涵盖多 Actor 应用包合并为单一共享库（bundle v2）、ABI v26/v27 内联堆分配快路径与 `bytes` 内联读取、时长字面量（`ms`/`s`/`m`/`h`）与 `fail()` 内建函数、LSP `prepareRename`/`rename`/`documentSymbol`/`references`、调度器快速锁竞争归因、全量审计系列的内存安全/并发/配额/编译器/前端修复，以及 `wings-analysis` 包的首次发布。安装命令：
  `cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked`
## `0.0.3`（2026-11-22）

全量升级发布全部 10 个包，涵盖现代 `wings-lang` v2 语法、精确 CFG 引用根与有界递归、O(1) `slot + generation` 寻址、无锁快速邮箱、M:N 抢占式 `Scheduler`、`send_after` / `monitor`、多 Actor `build-app` 与 `wings-vm serve`（`stdio` / `--tcp` / `--http`）。安装命令：
  `cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked`
## `0.0.2`（2026-11-12）

首次全量发布上述全部 10 个包（对应提交 `58dc907`，[GitHub Release v0.0.2](https://github.com/wings-lang/wings/releases/tag/v0.0.2)），覆盖早期前端、`wings-lsp` 与单 Actor 标量 AOT 原型。
## `0.0.1`（2026-11-12）

首次发布前端与语言服务器 5 个包（`wings-source`、`wings-syntax`、`wings-sema`、`wings-compile`、`wings-lsp`，对应提交 `247cf72`，[GitHub Release v0.0.1](https://github.com/wings-lang/wings/releases/tag/v0.0.1)）。
