---
order: 5
---

# Wings Rooms 实时房间

[注册表](../../../examples/rooms/src/main.wings)将每个房间 ID 映射到独立的 [Room Actor](../../../examples/rooms/src/room.wings)。只有这个 Actor 维护该房间的成员表。客户端在原 HTTP 请求中直接收到房间的处理结果。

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

## 边界与测试

房间 ID 和用户 ID 均为正整数。JSON 请求体中的非正 ID 会得到 `invalid_id`。使用 VM 默认配置时，示例允许创建 128 个房间，每个房间最多 32 人，超出后返回 `full`。人数上限为 `[user_id, ..result]` 构建成员列表预留了堆空间。

所有状态仅保存在内存中。空房间仍保留在注册表中，服务重启后数据清空。空闲回收和故障重启属于 `0.0.6`。构建好命令行工具后执行 `python3 scripts/verify_rooms.py`，即可在临时本地端口验证隔离、容量、HTTP 流水线和并发访问。

[开发者预览计划](../roadmap.md)
