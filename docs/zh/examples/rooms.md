---
order: 5
---

# Wings Rooms 实时房间

[注册表](https://github.com/wings-lang/wings-examples/blob/main/examples/rooms/src/main.wings)将每个房间 ID 映射到独立的 [Room Actor](https://github.com/wings-lang/wings-examples/blob/main/examples/rooms/src/room.wings)。只有这个 Actor 维护该房间的成员表。客户端在原 HTTP 请求中直接收到房间的处理结果。

如需鉴权、查询访问日志和运行并发测试，请参阅[网关部署](../applications/gateway.md)。

## 从源码运行

在 [wings-examples](https://github.com/wings-lang/wings-examples) 仓库根目录执行以下命令。请先[安装](../getting-started/install.md)配套的 `wings` 和 `wings-runtime`，并将它们加入每个终端的 `PATH`。`0.0.6` 支持[按 ID 路由](../applications/serve.md)。首次构建时输出目录不能已存在，重启服务时可复用原应用包。

```sh
mkdir -p target
wings build-app examples/rooms -o target/rooms
wings-runtime serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

## 验证隔离

在另一个终端创建两个房间，让用户 7 只加入房间 1：

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post create '[1, 2]'
post create '[2, 32]'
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

`verify_rooms.py` 用定时器占住最后一个消息槽。路由请求返回 HTTP 503 且 `stage: "target"` 时，其他房间仍可访问；`stage: "entry"` 表示这个目录下的房间都要等额度释放，另一个分片不受影响。分别统计这两类拒绝、共享配额不足、HTTP 504 超时与 HTTP 200 的业务回复 `full`。超时的写入可能已经执行。

`create(room_id, capacity)` 接受正整数房间号和 1 到 32 人的容量。容量越界返回 `invalid_capacity`，不分配房间。用不同的合法容量重复创建同一房间会返回 `exists`，原上限不变。JSON 请求体中的非正房间号或用户 ID 返回 `invalid_id`。

每个目录最多容纳 128 个房间。`create` 返回 `full` 表示目录已满，`join` 返回 `full` 表示房间已满。房间先检查成员身份，老成员重试仍返回 `present`。`leave` 成功后释放名额，多人争抢最后一个名额时只有一位新成员能加入。32 人的上限为 `[user_id, ..result]` 构建成员列表预留了堆空间。

要按房间号拆分目录，可启动两个入口和两个 local worker：

```sh
wings-runtime serve --trusted target/rooms --http 127.0.0.1:8080 --http-mode local --workers 2 \
  --entry-instances 2 --http-partition first-int --actors 512 \
  --http-route rooms:Room:join,leave,members --route-messages 128
```

偶数房间号由 0 号目录管理，奇数由 1 号目录管理。每个目录最多容纳 128 个房间，独立重启。`--actors` 要同时容纳目录和房间。键分布不均时，一个分片可能已满而另一个仍为空。单个热门房间仍只有一个邮箱。

构建好命令行工具后执行 `python3 scripts/verify_rooms.py`。脚本在两种 HTTP 模式下分别使用单入口和双入口，让 8 个客户端并发创建同一房间，再争抢最后一个名额，核对存活 Actor 数、返回值和最终成员表。脚本还覆盖隔离、HTTP 流水线、重连和空闲回收。只有测试副本会缩短空闲窗口。

运行 `python3 scripts/soak_rooms.py --seconds 10 --output target/rooms-soak.json`，将混合成员操作的结果与参考模型核对。脚本还会注入入口 Actor 崩溃、直接终止并重启运行时进程，并在并发操作期间验证空闲房间回收。

客户端用固定容量直方图估算 P50、P95、P99，单独记录实测最大值。每 200 毫秒采样一次运行时分配器字节数，只保留首值和峰值，与 Python 进程的峰值 RSS 分开报告。仅凭这些数据还不能判断[数小时运行是否稳定](../benchmarks/memory.md)。

## 对比 HTTP 路径

`vm.gauges` 对比预热结束和恢复探针结束时的在用堆字节数、请求槽和排队消息数。这是两个时点的采样，不代表累计分配次数或 RSS 峰值。

使用 [Release 编译器和运行时静态库](../applications/build.md)。单阶段对照把同一个 Room Actor 编译为入口。需要支持成功响应分组统计的 `oha` 和 Python `psutil`，Node 对照和[网关](../applications/gateway.md)需要 Node.js 22 或更高版本。

```sh
wings build-exe examples/rooms --listen http -o target/rooms-server
cp examples/rooms/src/room.wings target/room.wings
wings build-exe target/room.wings --listen http -o target/room-entry
python3 scripts/benchmark_rooms.py --concurrency 1 8 14 --repeat 3
python3 scripts/benchmark_rooms.py --mode entry --concurrency 14
python3 scripts/benchmark_rooms.py --mode node --concurrency 14
python3 scripts/benchmark_rooms.py --mode gateway --concurrency 14
python3 scripts/benchmark_rooms.py --members 32 --concurrency 14 --workers 1
python3 scripts/benchmark_rooms.py --http-mode split --workers 1 --concurrency 14 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --http-mode local --concurrency 14 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --http-mode local --workers 2 --partitions 2 --rooms 8 --concurrency 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --workers 2 --reactors 1 --concurrency 14 --qps 50000 --repeat 3
python3 scripts/benchmark_rooms.py --workers 2 --reactors 2 --concurrency 14 --qps 50000 --repeat 3
python3 scripts/benchmark_rooms.py --concurrency 64 --route-messages 128
python3 scripts/benchmark_rooms.py --concurrency 64 --rooms 8
python3 scripts/benchmark_rooms.py --concurrency 14 --qps 5000 --spin-us 8 --seconds 30
```

每档启动新进程，预热 0.5 秒，默认测 3 秒（可选 1 到 60 秒）。HTTP/1.1 长连接向 `/rooms/1/members` 提交 `[]`。`entry` 直接请求 `/members`，不经过注册表，也不启动监控和空闲回收。Node 对照只查询预置的房间。两种实现都复用成员列表并逐次序列化回复。8 房间模式随机选择房间 ID。`--qps` 指定总目标到达率并启用延迟校正，还要核对实际达到的吞吐。

在相同并发、人数和错误率下比较多轮中位数。`ok_qps` 只统计 200，需同时报告成功 P99、各状态码和传输错误。压测前后校验成员列表，不逐个检查压测响应。`recovery_probe_ms` 从压测器等完在途请求后开始测一次新查询，包含遇到 503 时的重试，不重试写操作。扩大队列可能减少拒绝，但会延长等待。

`cpu_us_per_ok` 包含所有服务端线程，网关模式也计入网关进程。峰值 RSS 约每 50 毫秒采样一次，跨进程求和可能重复计算共享页。运行时指标差值包含恢复探测。处理器和 GC 的计时是经过时间，不是 CPU 时间。网关计时覆盖包含预热的整个进程周期。Linux 上的 `--cpu-quota-us 20000 --cpu-period-us 10000` 检查预先设置的独占 cgroup v2 配额，范围包括压测器在内的整个任务。相同 worker 数不等于相同 CPU 配额。本地读请求的结果不适用于 TLS、其他代理和 Agent 恢复。

[开发者预览计划](../roadmap.md)
