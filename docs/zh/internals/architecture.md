---
order: 1
---

# 整体架构

Wings 采用 **`wings-lang` 单前端 + LLVM AOT 编译后端 + Rust 受管微进程运行时** 的三层架构：

```text
┌──────────────────────────────────────────────────────────┐
│ wings-lang 源码（actor / struct / state / on）            │
│   静态类型、不可变业务值、无阻塞 receive、编译期消息校验    │
├──────────────────────────────────────────────────────────┤
│ 编译与分析工具链（wings-compile / wings-lsp）             │
│   容错语法树 -> 类型化分析 -> 结构化寄存器 IR + CFG 精确根 │
│   -> LLVM 23 PIC 目标码 -> W^X 对象加载 + 清单     │
├──────────────────────────────────────────────────────────┤
│ 受管微进程运行时（wings-vm）                              │
│   三级资源准入、可复用协程栈池、精确非移动分块 GC         │
│   O(1) slot+generation 寻址、无锁快路径邮箱、M:N 调度器   │
│   定时器、进程监控、有界监督恢复与 stdio/TCP/HTTP 适配器  │
└──────────────────────────────────────────────────────────┘
```

## Workspace Crate 拆分与依赖隔离

Workspace 拆分为 12 个包，按依赖方向严格单向组织，不把 GC、调度器等运行时内部模块拆成碎包：

| Crate | 形态 | 职责边界 | 隔离约束 |
|---|---|---|---|
| `wings-source` | lib | 源文件标识、UTF-8 字节跨度、UTF-16 行列转换、诊断结构 | 零外部重依赖 |
| `wings-analysis` | lib | 跨工具链层共享的零依赖静态分析辅助（基于 SCC 缩点的调用链成本核算） | 无依赖 |
| `wings-stdlib` | lib | 内置方法签名、降级策略与处理有界输入块的纯算法 | 无依赖，不访问受管堆 |
| `wings-syntax` | lib | 无损词法分析、容错递归下降解析（含 64 层表达式嵌套深度防护）、AST 定义 | 仅依赖 `wings-source` |
| `wings-sema` | lib | 符号解析、类型推导与检查、Actor/Struct/消息协议校验 | 不依赖 IR、LLVM 或 LSP 协议 |
| `wings-lsp` | bin + lib | 基于 stdio 的 JSON-RPC 语言服务器（诊断、悬停、跳转、引用查找、文档符号、重命名、补全） | **严禁依赖** `wings-ir`、`wings-codegen`、`wings-vm` |
| `wings-abi` | lib | 受管 C ABI 布局（`ScalarContext`、`EffectRequest`、`ShadowFrame`）、状态码与类型元数据 | 仅共享契约，不含编译器或运行时逻辑 |
| `wings-ir` | lib | 结构化受管 IR、栈帧/步数校验、基于内部 CFG 的反向活跃引用根计算 | 仅依赖 `wings-abi`、`wings-analysis` 与 `wings-stdlib` |
| `wings-artifact` | lib | 单模块 `manifest.json` 与多模块应用包 `bundle.json` 的有界读写与校验 | 仅依赖 `wings-abi`、`serde` |
| `wings-codegen` | lib | IR 优化、LLVM 可重定位目标码生成（调试版简化函数、发布版 O3）、PEI 最终帧大小反馈与 safepoint/shadow stack 插桩 | 隔离 LLVM 及其 C++ 目标码发射垫片 |
| `wings-compile` | bin + lib | `wings` 命令：离线模板、本地和固定摘要的 GitHub 依赖、静态检查、HIR 降级（`lower`）、构建及通过独立 VM 进程执行 `run` | 编译期工具链入口 |
| `wings-vm` | bin + lib | 模块装载、协程执行、精确 GC、M:N 调度、三级账本与 `run` / `serve` 命令 | **严禁依赖** 前端、IR、`wings-codegen` 或 `wings-compile`（含测试依赖） |

CI 自动校验依赖树隔离，确保 `wings-lsp` 保持轻量响应，且 `wings-vm` 不引入任何编译器依赖或跨 C ABI 的栈展开（`corosensei` 显式关闭 `unwind` / `asm-unwind`）。

## 内置方法签名

`wings-stdlib` 声明值方法和静态构造函数的参数类型、返回类型、说明和降级策略。类型检查时按实际 Map 代入键和值的类型。编辑器悬停显示已解析的签名，补全按名称合并重载。编译器选择对应的 IR 指令或有界运行时调用。Actor 副作用和闭包语法单独检查。

## 目标平台范围

首要支持并同步验证 **macOS AArch64（Apple Silicon）** 与 **Linux x86-64（GNU）**。平台相关实现收敛在 `wings-vm` 内部（kqueue / epoll+eventfd 唤醒、pthread 可用栈边界核对、Mach-O / ELF 可重定位对象校验与内存观测），上层 IR 与语言语义保持平台无关。
