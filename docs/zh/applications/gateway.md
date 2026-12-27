---
order: 8
---

# 通过同一网关部署 Rooms 和 Agent

[示例网关](https://github.com/wings-lang/wings-examples/blob/main/examples/gateway/server.mjs)在回环地址为可信 HTTP 客户端提供服务，需要 Node.js 22 或更高版本，无需安装 npm 包。两个应用各用一个运行时进程，可独立运行。请求未启动的后端会得到 HTTP 502。

## 先运行测试

在 [wings-examples](https://github.com/wings-lang/wings-examples) 仓库根目录执行以下命令。请先[安装](../getting-started/install.md)配套的 `wings` 和 `wings-runtime`，并将它们加入每个终端的 `PATH`。

```sh
mkdir -p target
python3 scripts/verify_gateway.py --clients 4 --rounds 2
```

每次运行都重新构建应用包，使用临时端口、存储目录和日志文件，检查鉴权、重连、后端下线、重启及日志查询。Rooms 重启后房间清空。Agent 重新打开日志后返回原回执，不会再次向上游发送 POST。

每个并发客户端独占一个房间和一个会话。每轮依次验证加入、查成员、退出、再次查成员，以及笔记创建、重复提交、读取、更新和删除。两个参数的范围均为 `1..8`，八轮正好用完每个会话的 32 个业务请求 ID。JSON 摘要中的 HTTP 吞吐量包含初始化和轮询，p50/p95 是含等待时间的完整业务循环耗时，单位为毫秒。这是本地检查，不设性能门槛。`python3 scripts/verify_examples.py` 使用两个客户端跑一轮。

## 启动后端

手动部署时，首次构建所需的应用包，输出目录不能已存在。Agent 恢复日志放在构建目录之外，只允许一个运行时进程写入。

```sh
wings build-app examples/rooms -o target/rooms
wings build-app examples/agent --frozen -o target/agent
mkdir -p -m 700 "$HOME/.wings/agent-journal"
```

分别在独立终端运行各服务。最后一条命令启动仅供开发的内存笔记服务，退出即丢失笔记。重启 Agent 时请保持该服务运行，或改用持久化笔记服务。

```sh
wings-runtime serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8081 --http-route rooms:Room:join,leave,members
```

```sh
wings-runtime serve --trusted target/agent --workers 2 \
  --host-io io.tcp,clock.now_ms --tcp-allow 127.0.0.1:9000 --store-dir "$HOME/.wings/agent-store" --http 127.0.0.1:8082 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result
```

```sh
python3 scripts/verify_agent.py --notes-port 9000
```

## 启动网关并发送请求

在同一终端执行以下命令，等网关输出 `listening` 后再请求。可通过 `WINGS_GATEWAY_PORT`（8080）、`WINGS_ROOMS_PORT`（8081）、`WINGS_AGENT_PORT`（8082）和 `WINGS_NOTES_PORT`（9000）调整端口，确保与各服务的监听端口一致。

```sh
export WINGS_GATEWAY_TOKEN="$(openssl rand -hex 32)"
export WINGS_ACCESS_LOG="$PWD/target/access.jsonl"
node examples/gateway/server.mjs &
gateway_pid=$!
```

```sh
api() { curl -si -H "Authorization: Bearer $WINGS_GATEWAY_TOKEN" "http://127.0.0.1:8080/$1" "${@:2}"; }
post() { api "$1" -H 'Content-Type: application/json' -d "$2"; }
api rooms/readyz
post rooms/create '[1, 32]'
post rooms/1/join '[7]'
post rooms/1/members '[]'
api agent/readyz
post agent/open '[1]'
post agent/1/recovery '[]'
```

等 `recovery` 返回 `ready` 后再提交，轮询 `result` 直到结果不再是 `pending`：

```sh
post agent/1/create '[101,"first note"]'
post agent/1/result '[101]'
```

[房间操作](../examples/rooms.md)使用 `POST /rooms/<id>/<handler>`，[会话操作](../examples/agent.md)使用 `POST /agent/<id>/<handler>`。只有 `/agent/open` 的参数发生变化：只传会话 ID，网关填入回环笔记服务地址和 2500 毫秒超时。两个前缀均支持 `GET healthz` 和 `GET readyz`，不开放运行时指标和故障记录。网关透传运行时状态码，不重试写操作。等待 31 秒后返回 504 也不会撤销已提交的操作。

网关为每个后端复用最多 128 条连接，保留最多 32 条空闲连接。收到完整响应后再转发。上游重定向、响应截断或正文超过 1 MiB 时返回 HTTP 502。

## 按请求 ID 查日志

收到完整后端回复时，`upstream_ms` 记录开始转发到读完整个响应的耗时，包含等待连接池的时间。`duration_ms` 从网关收到请求算到响应或客户端连接关闭，在写访问日志前截止。两者都不是后端 CPU 时间。设置 `WINGS_GATEWAY_TIMING=1`，网关正常关闭时会输出同步写日志的累计耗时和次数。

网关为每次 HTTP 调用生成新的 `X-Request-ID`，从响应头取值即可查询单次调用。通过会话 ID 和业务请求 ID 还能一起查到 Agent 的提交、重试和结果轮询：

```sh
node examples/gateway/lookup.mjs "$WINGS_ACCESS_LOG" '<X-Request-ID>'
node examples/gateway/lookup.mjs "$WINGS_ACCESS_LOG" 1 101
kill "$gateway_pid"
```

查询命令逐行读取 JSON Lines，没有匹配记录时退出码为 1。日志包含时间、请求 ID、方法、HTTP 状态码、耗时及命中的路由标识，不记录凭证、原始 URL 或正文。HTTP 200 不表示业务结果已落盘。网关访问日志与 Agent 恢复日志相互独立。

网关接收带 `Content-Length`、不超过 4096 字节的 JSON 数组，拒绝带 `Origin` 的请求，使用共享 Bearer 令牌，不提供用户隔离或 TLS。直连运行时和测试服务会绕过鉴权，端口必须保持私有。对外部署还需配置 TLS、用户级授权、限流和日志轮转。停机时先停网关，再停运行时。
