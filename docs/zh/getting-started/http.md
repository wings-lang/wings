---
order: 5
---

# 启动 HTTP 服务

在仓库根目录构建[会话示例](../examples/session-service.md)的应用包，然后启动监听。重复启动时可跳过构建。

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

## 在另一终端发送请求

```sh
url=http://127.0.0.1:8080
curl -s "$url/healthz"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/boot"
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"hello"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## 检查处理结果

`boot` 启动 Worker。`dispatch` 返回 `true` 表示请求已提交。再次查询 `status`，直到 `last_reply.string` 为 `s42#1:hello`。按 Ctrl+C 停止服务。

> `GET /healthz` 反映调度器是否正在排水，不检查入口 Actor 是否可用，也不会初始化业务。
