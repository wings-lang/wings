---
order: 4
---

# Rust 宿主集成

Rust 进程加载可信原生产物，通过 `SchedulerHandle` 路由消息。宿主提供 I/O 与资源策略。

## 启动调度器

```rust
let limits = Resources {
    bytes: 128 << 20,
    processes: 64,
    messages: 256,
    requests: 64,
};
let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
{
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let (modules, _) =
        unsafe { ScalarModule::load_bundle_accounted(bundle_dir, &runtime) }.unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 32,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.register_modules(&modules).unwrap();
}
```

片段中的 `bundle_dir` 由调用方提供。[完整宿主示例](../../../crates/wings-runtime/examples/mvp_runtime.rs)还演示了创建入口 Actor、发送 `boot` 和校验回复。

## 投递与退出

向同一 PID 的同一个单向处理器发送消息时，`handle.send_batch(pid, &handler, &rows, max_steps)` 接收 1 至 8 行、每行最多 4 个标量参数（`&[[i64; N]]`）。`max_steps` 逐条生效。调用先校验整批并预留全部行的配额。`Ok(n)` 表示已按 FIFO 投递当前块能容纳的非空前缀，只需重试 `&rows[n..]`。返回错误表示本次未投递任何行。配额紧张时可减小批次。

单向调用用 `send_values`，需要回复时用 `request_values`，通过 `stop(pid)` 结束实例。宿主可用 `SchedulerSupervisor` 监督子节点。

`ResourceAccount::used()` 在清算每线程信用缓存后返回精确用量，并持有共享 gate；准入和断言应使用它。`ResourceAccount::used_approx()` 只供观测：不取 gate、不清算信用缓存，可能因每线程信用缓存高估用量（至多 2 MiB 字节、8,192 条消息、1,024 个请求）。

[宿主能力](hostcall.md)
