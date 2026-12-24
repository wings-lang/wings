---
order: 6
---

# AI agent 会话

[注册表](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/main.wings)把每个会话 ID 映射到独立的 [Session Actor](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/session.wings)。示例固定 `wings-http` 0.0.1 的提交和摘要，随附离线归档，通过协议函数和 [`io.tcp`](../applications/hostcall.md) 访问纯 HTTP 笔记服务。未使用的客户端 Actor 不进入应用包。每个会话有两条独立通道，各自复用连接，允许乱序完成。`clock.now_ms` 用于计算分段读取的剩余时间。

如需固定上游地址、查询访问日志和运行并发测试，请参阅[网关部署](../applications/gateway.md)。下方的直连接口只适合可信客户端，`open` 接受调用者提供的服务地址。

## 从源码运行

在 [wings-examples](https://github.com/wings-lang/wings-examples) 仓库根目录执行以下命令。请先[安装](../getting-started/install.md)配套的 `wings` 和 `wings-runtime`，并将它们加入每个终端的 `PATH`。在独立终端执行 `python3 scripts/verify_agent.py --notes-port 9000` 启动内存笔记服务。首次构建时产物目录必须不存在。

```sh
mkdir -p target
wings build-app examples/agent --frozen -o target/agent
mkdir -p target/agent-journal
wings-runtime serve --trusted target/agent --workers 2 \
  --host-io io.tcp,clock.now_ms --journal-dir target/agent-journal --http 127.0.0.1:8080 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result
```

打开一个指向该服务的会话，然后按 ID 驱动：

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post open '[1, "http://127.0.0.1:9000", 2500]'
post sessions/1/recovery '[]'
```

`opened` 表示注册表已创建会话。等 `recovery` 从 `recovering` 变成 `ready` 后再提交操作或读取计数器。未知会话返回 HTTP 404。

```sh
post sessions/1/create '[101, "first note"]'
post sessions/1/result '[101]'
post sessions/1/status '[]'
```

`create` 返回 `inflight` 只表示已接纳，不表示已落盘。轮询 `result` 可查该请求的结果、HTTP 状态码和笔记 ID。`status` 显示会话计数与最近一次结果。四个方法的首个参数都是正整数请求 ID：`create(id, title)`、`read(id, note_id)`、`update(id, note_id, title)` 和 `delete(id, note_id)`。

## 重启与重试

停止运行时，用原日志目录重新执行 `serve`，再用相同的会话 ID 和笔记服务执行 `open`。就绪后再次提交 `create`，参数为 `[101, "first note"]`。若原结果已落盘，接口返回 `completed`，`result` 仍能查到原笔记 ID，不会再次发送 POST。复用同一 ID 但改变操作或参数会返回 `conflict`。不同会话的请求 ID 互不影响。

会话先把请求意图写入 [`io.journal`](../applications/hostcall.md)，再发送 HTTP；结果落盘后才对外可见。[wings-journal](https://github.com/wings-lang/wings-journal) 负责编码条件写入请求和校验回放记录。每积累四个事件，下一次追加时同时写入此前状态的快照。[恢复逻辑](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/history.wings)通过 [wings-json](https://github.com/wings-lang/wings-json) 按类型读取字段，只回放快照之后的事件，不重发 HTTP，不恢复 PID、请求句柄或在途通道。[项目清单](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/wings.json)固定了三个库的提交和 SHA-256，随附归档可离线构建。

- `pending` 表示请求仍占用通道。`missing` 表示会话没有该请求的记录。
- `uncertain` 表示恢复时只找到意图，没有结果。上游可能已经执行，应先核对再决定是否使用新 ID。超时、取消和失败也不能撤销外部副作用。重试这些 ID 会返回 `timed_out`、`cancelled` 或 `failed`，不会重发。
- 日志出错时会话进入 `unavailable`，拒绝提交。请检查目录，修复损坏的数据后再重启。实际部署时请将目录放在临时构建产物之外，删除目录会丢失去重记录。

## 按请求 ID 关联响应

两个 `req?` 状态槽用于关联进程内的 HTTP 回调，客户端请求 ID 则可跨重启使用。HTTP 请求可以乱序完成（`order` 可显示 `beta|slow:alpha|`），日志写入按顺序执行。第三个并发操作返回 `busy`。`cancel_inflight` 也会取消仍在等待意图落盘的请求。结果落盘后会话才释放通道。未匹配的回调只增加进程内的 `stale` 计数。

## 限制与测试

注册表接纳 64 个会话，ID 范围为 `1..=65535`。每个会话保留 32 个不同请求，之后返回 `full`，不淘汰去重记录。编码后的请求意图不得超过 384 字节（`too_large`）；`order` 忽略编码成 JSON 字符串后超过 384 字节的响应标题。`open` 设置 HTTP 超时毫秒数。纯 HTTP 上游服务应放在回环地址或 TLS 终止代理之后。

构建二进制后运行 `python3 scripts/verify_agent.py`。脚本在回环地址检查 CRUD、乱序回复、超时和取消，在上游写入后强制终止运行时，重开会话并统计重试时的上游调用次数，最后确认损坏的日志只影响对应会话。

运行 `python3 scripts/soak_agent.py --seconds 10 --output target/agent-soak.json`，在多个会话中混合执行增删改查。脚本覆盖去重、冲突、超时、取消和注入的上游失败，然后再次检查进程终止后的恢复与损坏日志隔离。

脚本会拒绝超过 2,048 次操作的负载（64 个会话 × 每个会话 32 个请求 ID）。默认 `--rate 20` 时，`--seconds 100` 在容量内，`--seconds 120` 则超限。可降低速率来延长采样时间。

**TODO：通过轮换会话支持[数小时长稳测试](../benchmarks/memory.md)。** 在途操作排空后再结束会话，回收槽位并新建会话，期间不重启运行时。验证恢复后重试旧请求时，原会话的去重记录仍然有效。

[预览路线图](../roadmap.md)
