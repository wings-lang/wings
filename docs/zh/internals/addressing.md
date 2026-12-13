---
order: 3
---

# 微进程与能力寻址

`wings-vm` 负责原生模块装载、协程栈管理、进程内精确 GC、能力寻址、多 worker 调度、定时器与监控、三级资源准入及外部服务适配。

## 空闲 Actor

Actor 仅在执行 handler 或在异步 Effect 检查点短暂让出时借用原生协程栈；handler 返回后立即归还执行栈，空闲等待消息期间不占用独立原生栈。Actor 创建过程通过分片无锁 `SlotPool` 申领槽位并直接初始化状态，不触发临时 `StackPool` `mmap`、协程栈构建。`FastSlot` 分段也在全局锁外准备；检查调度器是否关闭、安装 Actor 与发布代次仍在锁内完成。调度器槽位 `Slot` 通过复用 `SharedMailboxInner` 中的 `module`/`account`/`capability` 与紧凑 `u32` 配额记账压入单条 64 字节缓存行（`<= 64 B`）。

## 槽位与代次

`WorkerPid` 与 `SchedulerPid` 均编码槽位下标与递增代次（`generation`）。进程终止释放槽位后代次递增，旧 `pid` 的投递、请求或监控校验自动以过期身份拒绝，避免 ABA 误投递与全表线性扫描。Actor 能力字携带 21 位槽位与 29 位代次，请求能力字携带 14 位槽位与 36 位代次；代次即将溢出字段宽度的槽位会被永久退役，不会回绕复用。

[分段表容量](../applications/limits.md)
