---
order: 6
---

# AI agent 会话

[注册表](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/main.wings)把每个会话 ID 映射到独立的 [Session Actor](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/session.wings)，通过 [`io.tcp`](../applications/hostcall.md) 访问 HTTP 或 HTTPS 服务。每个会话有两条独立通道，各自复用连接，允许乱序完成。`clock.now_ms` 用于计算分段读取的剩余时间。

如需固定上游地址、查询访问日志和运行并发测试，请参阅[网关部署](../applications/gateway.md)。下方的直连接口只适合可信客户端，`open` 接受调用者提供的服务地址。

## 从源码运行

在 [wings-examples](https://github.com/wings-lang/wings-examples) 仓库根目录执行以下命令。请先[安装](../getting-started/install.md)配套的 `wings` 和 `wings-runtime`，并将它们加入每个终端的 `PATH`。在独立终端执行 `python3 scripts/verify_agent.py --notes-port 9000` 启动内存笔记服务。首次构建时产物目录必须不存在。

```sh
mkdir -p target
wings build-app examples/agent --frozen -o target/agent
mkdir -p target/agent-journal
wings-runtime serve --trusted target/agent --workers 2 \
  --host-io io.tcp,clock.now_ms --tcp-allow 127.0.0.1:9000 --store-dir target/agent-store --http 127.0.0.1:8080 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result,close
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

会话先通过 [`io.store`](../applications/hostcall.md) 持久化请求意图，再发送 HTTP；结果落盘后才对外可见。[wings-journal](https://github.com/wings-lang/wings-journal) 基于条件版本替换构建事件日志与快照编码，并校验回放记录。每积累四个事件，下一次追加时同时写入此前状态的快照。[恢复逻辑](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/history.wings)通过 [wings-json](https://github.com/wings-lang/wings-json) 按类型读取字段，只回放快照之后的事件，不重发 HTTP，不恢复 PID、请求句柄或在途通道。

[项目清单](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/wings.json)固定了日志和 JSON 库的离线归档。`verify_agent.py` 校验随附的 `wings-http` 归档摘要，逐字节核对 `protocol.wings` 和 `response.wings`。本地 `request.wings` 增加了 HTTPS，默认端口为 443。

先启动上游和日志服务，再开放网关。`/readyz` 检查入口，不检查每个会话的日志。直连 `POST /sessions/1/wait_ready`，请求体为 `[]`，恢复期间最多延迟一个回复：`1` 表示就绪，`0` 表示不可用，`-1` 表示已有等待者。恢复期间写入返回 `recovering`。升级时先在网关停止接单，限时排空两条通道并关闭空闲会话，随后停止运行时，最后停止上游。重启后按请求 ID 核对未完成的写入。

恢复时在内存中迁移无版本快照，下次压缩时写入 `schema: 1`。未知版本拒绝写入。测试覆盖升级后用旧格式读取，不保证任意旧版二进制都可回退。日志流存在期间，去重键永不过期。若恢复了旧备份或丢失日志流，先向上游核对缺失回执，再决定是否补写。

- `pending` 表示请求仍占用通道。`missing` 表示会话没有该请求的记录。
- `uncertain` 表示恢复时只找到意图，没有结果。上游可能已经执行，应先核对再决定是否使用新 ID。超时、取消和失败也不能撤销外部副作用。重试这些 ID 会返回 `timed_out`、`cancelled` 或 `failed`，不会重发。
- 日志出错时会话进入 `unavailable`，拒绝提交。请检查目录，修复损坏的数据后再重启。实际部署时请将目录放在临时构建产物之外，删除目录会丢失去重记录。

## 按请求 ID 关联响应

两个 `req?` 状态槽用于关联进程内的 HTTP 回调，客户端请求 ID 则可跨重启使用。HTTP 请求可以乱序完成（`order` 可显示 `beta|slow:alpha|`），日志写入按顺序执行。第三个并发操作返回 `busy`。`cancel_inflight` 也会取消仍在等待意图落盘的请求。结果落盘后会话才释放通道。未匹配的回调只增加进程内的 `stale` 计数。

## 限制与测试

注册表接纳 64 个会话，ID 范围为 `1..=65535`。每个会话保留 32 个不同请求，之后返回 `full`，不淘汰去重记录。编码后的请求意图不得超过 384 字节（`too_large`）；`order` 忽略编码成 JSON 字符串后超过 384 字节的响应标题。`open` 设置 HTTP 超时毫秒数。纯 HTTP 上游服务应放在回环地址或 TLS 终止代理之后。

构建二进制后运行 `python3 scripts/verify_agent.py`。脚本在回环地址检查 CRUD、乱序回复、超时和取消，在上游写入后强制终止运行时，重开会话并统计重试时的上游调用次数，最后确认损坏的日志只影响对应会话。

运行 `python3 scripts/soak_agent.py --seconds 10 --output target/agent-soak.json`，在多个会话中混合执行增删改查。脚本覆盖去重、冲突、超时、取消和注入的上游失败，然后再次检查进程终止后的恢复与损坏日志隔离。

## 关闭与重开会话

直连服务时执行 `post sessions/1/close '[]'`。任一通道仍被占用时返回 `busy`，包括回执正在落盘时。已就绪的空闲会话返回 `closing`，不再接受新操作。等 `sessions/1/recovery` 返回 HTTP 404 后再重开。网关不开放 `close`。重开后会恢复日志，原有的 32 个去重键仍占用名额。要继续提交新操作，请换用新的会话 ID。

可执行 `python3 scripts/soak_agent.py --sessions 4 --clients 4 --seconds 30 --rate 20`。当每个会话都用满 32 个 ID 且还有操作待提交时，脚本排空并关闭整批会话，重开其中一个，检查重试和冲突不会增加上游调用，再在同一运行时中用新 ID 开下一批。模拟上游按批清理记录。日志目录会随流数量增长，脚本拒绝需要超过 65,535 个流编号的计划。查看报告的 `business` 部分，对比目标 `requested_operations` 和实际 `operations.operations`，核对轮换次数 `rotations`。短测不能代替[数小时长稳测试](../benchmarks/memory.md)。

[预览路线图](../roadmap.md)
