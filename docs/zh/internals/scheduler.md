---
order: 4
---

# 调度器与抢占

`WorkerRunQueue` 使用侵入式就绪列表、按 worker 定向唤醒位图、亲和路由和批量窃取（最多取拥堵队列的一半，上限 16）。同 worker 唤醒可进入 LIFO 槽。外部请求唤醒空闲 Actor 时，若目标队列非空，可占用空着的 LIFO 槽；竞争失败则排入 FIFO。有 FIFO 任务时最多连续从该槽取 3 次，不改变同一邮箱的顺序。外部回复先发布再清理，等待线程在注册和唤醒时复查结果。

## 批处理大小

没有其他就绪 Actor 时，每批上限 64 条。有其他就绪 Actor 时，普通快速批次通常最多处理 5 条；处理单向消息后，若邮箱仍积压至少 512 条且本地至少有 8 个就绪 Actor，批次可延长至 8 条。存在挂起任务时，短消息和挂起任务仍按 1:1 交错。排队消息计数器按 32 个分片预留内存，在 Apple Silicon 上按 128 B 对齐，其他平台按 64 B 对齐。

## 安全点与定时器

- 编译代码在寄存器内维护有效步数预算，并在分支/循环/调用安全点通过单次 32 位读取轮询 `ScalarContext::control` 合并控制字（`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`），同时全调度器共享的单线程抢占计时器（`SharedDeadlineTimer`，每 worker 独立 64B 缓存行槽位）在时间片到期时原子镜像置位让出标志；`send_after` 定时器采用分片 64 槽位分层时间轮（`TimerHub`）并支持按 Actor 索引的 O(1) 退出清理，`monitor` 通过索引化 `MonitorArena` 实现 O(k) 退出通知，VM 内部 `ask` 请求、取消、回复完成与超时回收通过分片 `RequestHub` + `FastSlot` 快路径脱离全局调度锁执行——维护与到期处理只访问就绪位图和按分片截止时间索引的到期前缀，不再全表扫描在途请求，开销跟随到期工作量而非在途总数。
- 长计算或死循环 handler 到达安全点后自动挂起活栈并排回就绪队列尾部，同 worker 上的其他健康 Actor 继续获得推进机会。

空闲 worker 通过平台原生事件机制（macOS `kqueue`、Linux `epoll` + `eventfd`）阻塞等待新消息或最早到期时间（请求超时与 `send_after` 定时器），避免空转轮询。

## 协程栈池

- 每个槽位具备固定可用原生栈（256 KiB）与硬件保护页（guard page），按租户预留总容量并在借出执行时净转移至目标进程账户。
- 正常返回、受管错误或取消均正常回收协程帧供同 worker 后续调用直接复用，避免每次消息触发 `mmap`/`mprotect` 系统调用；超出缓存上限的空闲栈重映射为 `PROT_NONE` 归还物理页。

受管 handler 入口将前 3 个短参数直接通过 CPU 寄存器传递，小栈帧叶子 handler 内联省去外层包装调用，受管过程使用 `CallConv::Tail` 实现真尾调用优化。纯标量无环 DAG handler 导出零上下文 `DirectScalarEntry`（单次取消加载 + 最坏路径一次性步数扣减），短堆操作与轻量副作用（`self_pid`、标量 `send`）通过批处理复用的 `DirectBatchContext` 在 worker 线程直跑；需要跨检查点抢占或 Effect 挂起的调用运行在池化协程栈上，两者共享相同的步数预算、栈界检查与原子状态提交语义。
