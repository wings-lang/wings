---
order: 8
---

# 受管 C ABI

- 生成代码接收固定 C 布局的 `*mut ScalarContext`（含统一的原子安全点控制字 `CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`、总步数剩余、时间片步数剩余、原生栈下界指针、按需收缩链接的 `ShadowFrame` 链头、慢路径回调、堆操作回调与异步 Effect 回调）。
- 任何算术溢出、除零、越界、步数/栈耗尽或取消均通过显式状态码逐层返回，**绝对禁止 panic/unwind 跨越 ABI 边界**。

## 产物兼容性

受管 ABI `46` 通过 `HeapCall` 的 `0x100 + Runtime` 操作号调用标准库，三个暂存字存放接收者和至多两个参数。VM 校验输入并负责结果分配。请配套重建应用产物和运行时。

`PackBytes` 和 `PackObject` 使用固定暂存区：首项为数量，后面最多 16 对 64 位字。每对分别存放段标记与值，或键与 JSON 值。`JsonExtend` 在数量后存放最多 16 个引用，含原数组。编译器在调用期间保留引用操作数的 GC 根。

> **早期演进约定**：项目处于 `0.0.x` 阶段，受管 ABI、IR 指令集、产物清单 schema 与各 Crate 接口均不保留历史兼容层；修改协议时直接升级当前实现并重编译产物。当前的 `SCALAR_ABI_VERSION` 仅用于编译产物与 `wings-vm` 之间的二进制布局防误加载校验；受管 C ABI 的正式收口与版本号归零至 `v1` 将统一在 `0.1.0` 阶段处理。

[编译与加载](aot.md)
