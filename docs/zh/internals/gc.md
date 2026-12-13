---
order: 6
---

# 垃圾回收

## 精确 CFG 引用根与分块 GC
- `wings-ir` 构建与后端同构的控制流图（CFG），通过反向活跃性分析精确计算每个检查点与调用点需要保活的引用槽位，仅在实际发布活跃引用的路径上按需懒链接至显式 `ShadowFrame` 链表，不做保守寄存器/原生栈猜测。
- `wings-vm` 采用进程内非移动 mark-sweep GC，从已提交 `state`、当前 `ShadowFrame` 链、入口参数与候选回复根出发标记，并按 16 节点/根分块检查执行预算与让出请求；字节缓冲支持池化复用。

## RecordHeap

非移动精确位图 mark-sweep（`FreeBits` 内联 `u64` 位图快路径）每处理 16 个根或堆节点轮询步数预算与统一安全点控制字。`RecordHeap` 将记录、列表、Actor 内持久化 16 路 HAMT `map<K, V>`（`MapStorage`，单 Map 上限 1,024 项 / 64 KiB，支持分块 GC 追踪与基于 `Arc` 引用计数归零退账）与字节元数据存放在 32 字节内联槽与扁平化的 `OverflowPool` / `BufferStorage` 中（单缓冲 Actor 走 `BufferStorage::One` 内联快路径，彻底消除 `Box<BufferPool>` 与 `Vec` 两层堆包装），按需懒分配 GC 工作队列、按需收缩链接的 `ShadowFrame` 与 `ByteUndo` 回滚日志，结合内联 ABI 分配/读取快路径、基于线性所有权的 FBIP `Bytes` 原地覆写与 Perceus 唯一槽 `FormatString` 原地追加、4 槽空闲缓冲池复用，以及多字段 `bytes`/`str` 载荷（`>= 1 KiB`）的零拷贝 `Arc<[u8]>` 共享与 UTF-8 `char_len` 元数据透传。受管堆初始仅分配 `min(capacity, 2)` 个记录槽，`ShadowRoots` 槽位扩容与入参缓存（`incoming`）均按实际使用增量扣费；弹性堆在三级准入下按需翻倍扩容至声明上限，空闲分离时顺手清扫已失效的叶子临时对象；突发扩容后的 Actor 在邮箱排空转入空闲时自动触发冷休眠（亦支持显式调用 `SchedulerHandle::hibernate(pid)`），收缩回 `min_capacity` 并释放空闲缓存退还多余配额。

## 共享存储与读取

单个状态根内联存储，休眠收缩到单根时无需重新分配。年轻代和全量 GC 只读取记录中的引用字段。GC 按子树大小跳过已访问的 Map 前缀，每批最多追踪 16 项。标量键查询直接借用 Map；字符串键比较可能经过检查点，因此保留快照。

`bytes` 切片或与空串拼接的结果至少为 256 B、覆盖底层存储至少一半且源上没有待回滚写入时，可共享底层存储。每个视图按完整底层长度计费，条件不符或视图预留失败时走复制路径。AOT 可直接使用填充或切片的长度参数，以及同一 SSA 键刚写入的同类型标量值，仍执行构造时的校验与配额检查。
