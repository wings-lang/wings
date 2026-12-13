---
order: 7
---

# 资源配额

- **三级四维账本（`Resources`）与热路径无全局 RMW 分配器（`WingsAllocator`）**：围绕 `bytes`、`processes`、`messages`、`requests` 四个维度建立由紧凑 128 字节 `AccountNode` 构成的 `VM -> Tenant -> Process` 树形账户。容量预留在分配前原子扣减，任一层级超限立即回滚，跨层级转移只更新非共享祖先路径，句柄释放（`Drop`）自动退账。`WingsAllocator` 在热路径消除全局原子 RMW 竞争，并通过 `native_memory_ledger` 统计全局 Rust 堆请求字节、尺寸分级可用字节、分配器碎片、峰值占用、可选全局硬上限及内核物理占用（macOS `ri_phys_footprint`、Linux `/proc/self/smaps_rollup` `Pss`）。

## 子进程策略

语言级 `spawn` 优先读取通过 `SchedulerHandle::set_actor_policy` 注册的 `ActorSpawnPolicy`，未显式配置时按有界子 Actor 默认值推导，不再复制父 Actor 宽配额：模块从不触碰堆的 Actor 启动时不创建 `AotHeap`（编译器在 manifest 中静态输出 `uses_heap` 位）；有堆子 Actor 默认分配有界记录容量；字节/消息/请求上限同样收紧到有界默认值且进程账户以 `processes: 1` 创建（消息上限就是子 Actor 的邮箱上界，默认取父上限并钳制到 `16`，宽入口网关的扇入尺寸不会复制到每个叶子 Actor）。spawn 与退出时的 `{processes, bytes}` 准入拆分为两次独立的单维原子预留，不经 VM 级准入互斥锁。`uses_heap` 位是不限于 `spawn` 的全局不变量：标记用堆的模块永远不会在无堆状态下执行。库层实例化（`instantiate_in_pool` / `instantiate_detached`）在调用方未显式提供堆时自动按有界默认值 `DEFAULT_HEAP_RECORDS`（64 条记录槽）配置，并在无账户池上直接拒绝用堆模块，不再拖到执行中途才以空堆回调崩溃。CLI 遵循同一规则：`wings-vm run` 与 `wings-vm serve` 对纯标量模块不建堆，对用堆模块默认配置 256 条记录槽的堆，可用 `--heap-records` 调整。

[CLI 容量限制](../applications/limits.md)
