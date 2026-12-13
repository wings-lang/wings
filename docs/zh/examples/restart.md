---
order: 4
---

# 故障监督与重启

启动 [HTTP 示例](../getting-started/http.md)，等待 `alive` 为真。以下两步使用同一个服务进程。

## 触发受管失败

```sh
url=http://127.0.0.1:8080
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"boom"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## 验证新 Worker

轮询 `status` 直到 `restarts` 为 1。Manager 在 `on down` 中创建新的 Worker。

```sh
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"again"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

完成后应看到 `s42#1:again`。Worker 重新计数，仍存活的 Manager 保留自己的计数。
