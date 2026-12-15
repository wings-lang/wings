---
order: 5
---

# Wings Rooms 实时房间

[注册表](../../../examples/rooms/src/main.wings)将每个房间 ID 映射到独立的 [Room Actor](../../../examples/rooms/src/room.wings)。只有这个 Actor 维护该房间的成员表。客户端在原 HTTP 请求中直接收到房间的处理结果。

如需鉴权、查询访问日志和运行并发测试，请参阅[网关部署](../applications/gateway.md)。

## 从源码运行

在仓库根目录执行以下命令。已发布的 `0.0.4` 工具不支持[按 ID 路由](../applications/serve.md)。首次构建时输出目录不能已存在，重启服务时可复用原应用包。

```sh
cargo build --locked -p wings-compile -p wings-vm --bins
target/debug/wings-compile build-app examples/rooms -o target/rooms
target/debug/wings-vm serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

## 验证隔离

在另一个终端创建两个房间，让用户 7 只加入房间 1：

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post create '[1]'
post create '[2]'
post rooms/1/join '[7]'
post rooms/1/members '[]'
post rooms/2/members '[]'
post rooms/1/leave '[7]'
post rooms/1/members '[]'
```

三次查询的 `reply.int_list` 应依次为 `[7]`、`[]`、`[]`。不保证列表顺序。`create`、`join`、`leave` 的 `reply.string` 分别为 `created`、`joined`、`left`。重复操作分别返回 `exists`、`present`、`absent`，状态不变。找不到房间时返回 HTTP 404。

房间在自己的 Actor 内复用不可变成员列表，成功加入或退出后失效。每次查询仍会标记房间活跃，并单独序列化当前列表。注册表不缓存回复，房间之间也不共享成员数据。

## 重连与回收

在 `join` 后断开连接，再用新连接请求 `/rooms/1/members`。注册表按房间 ID 路由，与连接无关。断线不会移除成员，重复加入返回 `present`。

每个房间每 5 分钟检查一次。若整个窗口内没有正 ID 的 `join`、`leave` 或 `members` 查询，即使还有成员，房间也会通过 [`self.stop()`](../actors/monitor.md) 退出。通常在最后一次活动后 5 到 10 分钟回收。注册表收到 `down` 后移除匹配的 PID，此后查询返回 404，可用 `create` 复用该 ID 创建空房间。

房间也监控注册表。注册表退出时，所属房间会随之退出。服务或入口 Actor 重启会清空内存状态。参见[就绪检查与重启上限](../applications/serve.md)。

## 边界与测试

房间 ID 和用户 ID 均为正整数。JSON 请求体中的非正 ID 会得到 `invalid_id`。使用 VM 默认配置时，示例允许创建 128 个房间，每个房间最多 32 人，超出后返回 `full`。人数上限为 `[user_id, ..result]` 构建成员列表预留了堆空间。

构建好命令行工具后执行 `python3 scripts/verify_rooms.py`，即可在临时本地端口验证隔离、容量、HTTP 流水线、并发、重连、空闲回收、过载和入口重启。只有测试副本会缩短空闲窗口。

[开发者预览计划](../roadmap.md)
