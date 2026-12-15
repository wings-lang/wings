---
order: 6
---

# AI agent 会话

[注册表](../../../examples/agent/src/main.wings)把每个会话 ID 映射到独立的 [Session Actor](../../../examples/agent/src/session.wings)。每个会话通过异步 [`io.http` 能力](../applications/hostcall.md)驱动一个纯 HTTP 的笔记服务：CRUD 操作用 `json` 类型构造请求文档，`hostcall_async` 把提交送入驱动池，响应乱序抵达同一个完成处理器。

## 从源码运行

在仓库根目录执行以下命令。服务端需提供一个小型 CRUD API（`POST/GET/PUT/DELETE /notes`）；`scripts/verify_agent.py` 会在回环地址启动一个合适的内存实现。首次构建时产物目录必须不存在。

```sh
cargo build --locked -p wings-compile -p wings-vm --bins
target/debug/wings-compile build-app examples/agent -o target/agent
target/debug/wings-vm serve --trusted target/agent --workers 2 \
  --host-io io.http --http 127.0.0.1:8080 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order
```

打开一个指向该服务的会话，然后按 ID 驱动：

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post open '[1, "http://127.0.0.1:9000", 2500]'
post sessions/1/create '["first note"]'
post sessions/1/status '[]'
```

`create` 立即返回 `inflight`；HTTP 响应到达后结果落在 `status`（`last_status`、`last_note` 与计数器）中。未知会话返回 HTTP 404。

## 按请求 ID 关联响应

异步完成不携带上下文参数，因此会话保留两个在途泳道（`req?` 状态槽），用 `==` 将每个完成的 `id` 与之匹配。只有匹配的 `Ok` 才推进结果状态；不匹配的完成只增加 `stale` 计数而不污染状态。第三个并发操作返回 `busy` 而不会出错。超时与 `cancel_inflight` 以 `Reply::Timeout`/`Reply::Cancelled` 完成泳道并立即释放，会话可以接受新工作，驱动迟到的响应在内部被丢弃。慢响应可以反超快响应：`order` 处理器暴露完成顺序（`beta|slow:alpha|`），作为乱序关联的直接证据。

## 限制与测试

每个会话最多接纳两个在途操作，超时预算由 `open` 按会话传入。`io.http` 只支持纯 HTTP：上游服务应放在回环地址或 TLS 终止代理之后。注册表默认接受 64 个会话。

构建二进制后运行 `python3 scripts/verify_agent.py`，在临时回环端口上检查乱序关联、CRUD 往返、超时、取消与兄弟会话的推进。验证服务会拖延标题以 `slow:` 开头的请求，使调度时序确定。

[预览路线图](../roadmap.md)
