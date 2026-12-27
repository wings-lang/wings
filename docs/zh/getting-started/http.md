---
order: 5
---

# 启动 HTTP 服务

在仓库根目录构建[会话示例](../examples/session-service.md)的应用包，然后启动监听。重复启动时可跳过构建。

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

| 参数 | 说明 |
|---|---|
| `--trusted` | 声明该原生应用包来自可信源码构建。 |
| `--workers 2` | 启动 2 个调度器 worker 线程执行 Actor。 |
| `--http 127.0.0.1:8080` | 在本机回环 `8080` 端口开启 HTTP JSON-RPC 监听。 |
| `--rpc boot,dispatch,status` | 显式放行允许外部调用的 `pub on` 入口处理器（默认全部关闭）。 |

## 在另一终端发送请求

每个放行的处理器通过 `POST /<处理器名>` 访问，请求体为按位置排列的 JSON 参数数组（无参传 `[]`，`struct` 参数传 JSON 对象）：

```sh
url=http://127.0.0.1:8080
curl -s "$url/healthz"
curl -s "$url/readyz"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/boot"
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"hello"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## 检查处理结果

`boot` 启动 Worker。`dispatch` 返回 `true` 表示请求已提交。再次查询 `status`，直到 `last_reply.string` 为 `s42#1:hello`。按 Ctrl+C 停止服务。

## 常见 HTTP 状态码

- `200 OK`：处理器正常完成并返回 JSON 回复（或 `/healthz`、`/readyz` 探针正常）。
- `400 Bad Request`：JSON 语法错误、缺少 `Content-Type: application/json` 或参数个数/类型不匹配。
- `404 Not Found`：处理器不在 `--rpc` 放行列表中，或按 ID 路由目标不存在。
- `500 Internal Server Error`：处理器触发了受管故障。
- `503 Service Unavailable`：服务正在排水、入口 Actor 暂不可用，或请求表/邮箱配额已满。

> `GET /healthz` 反映调度器是否正在排水；`GET /readyz` 检查所有入口实例是否存活且未进入排水状态。如需查看实时指标和故障记录，可在启动时附加 `--admin-http 127.0.0.1:9090` 并运行 `wings-runtime inspect 127.0.0.1:9090`（见[指标与故障诊断](../applications/observability.md)）。

## 下一步

- 在[HTTP 与 TCP 服务](../applications/serve.md)中了解按业务 ID 路由、分片与长连接配置。
- 在[构建与应用打包](../applications/build.md)中打包内置运行时的单文件可执行程序。
- 在[Wings Rooms 实时房间](../examples/rooms.md)中查看完整的多 Actor 应用实战。
