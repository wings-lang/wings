---
order: 4
---

# 调度器与抢占

`WorkerRunQueue` 使用侵入式就绪列表、单字 `parked | summoned` 唤醒状态机（避免重复唤醒）、平台原生阻塞短锁（macOS `__ulock_wait(UL_UNFAIR_LOCK)`、Linux `futex`）、亲和路由和批量窃取（最多取拥堵队列的一半，上限 16）。同 worker 唤醒使用 LIFO 槽。请求唤醒空闲 Actor 时使用独立的请求槽，槽已占用则排入 FIFO。有 FIFO 任务等待时，worker 从两个优先槽合计最多连续取 3 次。同一邮箱内的消息顺序不变。外部回复先发布再清理，等待线程在注册和唤醒时复查结果。

## Worker 选择

普通单向消息优先选择上次执行该 Actor 的 worker，包括窃取后接手的 worker。首次分配或原队列积压时，先按槽位在前 4 个 worker（不足 4 个时为全部）中取模，必要时再分流。分流和普通任务窃取的阈值相同：不超过 2 个 worker 时为每队列 2 个就绪 Actor，3 至 4 个时为 20 个，更多时为 64 个。这里统计就绪 Actor 数量，不是单个邮箱内的消息条数。快速批次结束后若仍有消息，Actor 先在当前 worker 重新排队，其他 worker 可按规则窃取。

没有来源 worker 的外部请求优先选择已唤醒且空闲的 worker。其他正在执行任务的 worker 可在批次之间检查请求提示，只取走等待请求的 Actor，不受普通窃取阈值限制。提示不转移所有权，只有一个 worker 能取到槽中的 Actor。选择 worker 数量时，可对比[吞吐与心跳延迟](../benchmarks/profiling.md)。

超过 4 个 worker 时，若同一 worker 连续两次执行耗时采样都达到 4 µs，且当前有 4 至 63 个普通 Actor 等待，该 worker 可将一批任务交给空闲的休眠 worker。该判断复用每 64 个切片一次的采样。单次慢采样或单个邮箱积压不会单独触发。

## 批处理大小

没有其他就绪 Actor 时，每批上限 64 条。有其他就绪 Actor 时，普通快速批次通常最多处理 5 条；处理单向消息后，若邮箱仍积压至少 64 条、本地至少有 8 个就绪 Actor 且本地请求槽为空，批次可延长至 8 条。存在挂起任务时，短消息和挂起任务仍按 1:1 交错。排队消息计数器按 32 个分片预留内存，在 Apple Silicon 上按 128 B 对齐，其他平台按 64 B 对齐。

## 安全点与定时器

- 请求维护在同一个缓冲区内先收集已就绪的回复，再追加到期请求。分片锁内只有尚无结果的请求会到期，两组不会重复。`ask` 快路径遇到零超时会立即处理到期请求；对于小于 50 ms 的正超时，只有全局最早截止时间提前时才唤醒一个休眠 worker。
- 编译代码在寄存器内维护有效步数预算，并在分支/循环/调用安全点通过单次 32 位读取轮询 `ScalarContext::control` 合并控制字（`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`），同时全调度器共享的单线程抢占计时器（`SharedDeadlineTimer`，每 worker 独立 64B 缓存行槽位）在时间片到期时原子镜像置位让出标志；`send_after` 定时器采用分片 64 槽位分层时间轮（`TimerHub`），条目直接内联存储在 arena 空闲链表中并在空闲时缩容多余容量（消除逐条装箱分配），支持按 Actor 索引的 O(1) 退出清理，`monitor` 通过索引化 `MonitorArena` 实现 O(k) 退出通知，运行时内部 `ask` 请求、取消、回复完成与超时回收通过分片 `RequestHub` + `FastSlot` 快路径脱离全局调度锁执行——维护与到期处理只访问就绪位图和按分片截止时间索引的到期前缀，不再全表扫描在途请求，开销跟随到期工作量而非在途总数。
- 长计算或死循环 handler 到达安全点后自动挂起活栈并排回就绪队列尾部，同 worker 上的其他健康 Actor 继续获得推进机会。

空闲 worker 通过平台原生事件机制（macOS `kqueue`、Linux `epoll` + `eventfd`）阻塞等待新消息或最早到期时间（请求超时与 `send_after` 定时器），避免空转轮询。

## 协程栈池

- 每个槽位具备固定可用原生栈（256 KiB）与硬件保护页（guard page），按租户预留总容量并在借出执行时净转移至目标进程账户。
- 正常返回、受管错误或取消均正常回收协程帧供同 worker 后续调用直接复用，避免每次消息触发 `mmap`/`mprotect` 系统调用；超出缓存上限的空闲栈重映射为 `PROT_NONE`，空闲休眠时也会通过 `MADV_FREE_REUSABLE`（macOS）或 `MADV_DONTNEED`（Linux）将缓存栈页归还操作系统。

受管 handler 入口将前 3 个短参数直接通过 CPU 寄存器传递，小栈帧叶子 handler 内联省去外层包装调用，受管过程使用 `CallConv::Tail` 实现真尾调用优化。纯标量无环 DAG handler 导出零上下文 `DirectScalarEntry`（单次取消加载 + 最坏路径一次性步数扣减），短堆操作与轻量副作用（`self_pid`、标量 `send`）通过批处理复用的 `DirectBatchContext` 在 worker 线程直跑；需要跨检查点抢占或 Effect 挂起的调用运行在池化协程栈上，两者共享相同的步数预算、栈界检查与原子状态提交语义。
