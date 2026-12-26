---
order: 6
measured: '2026-12-26'
---

# 多运行时对比

在同一台共享 Apple M3 Pro（macOS 26.6.2）上分别测量 HTTP 计数器和 10 万个空闲计数器。每轮轮换运行顺序，每项启动独立进程，各列取 5 轮中位数。没有统一 CPU 配额，结果只代表这些本机实现。Wings 与 BEAM 的配对门禁另见[评测方法](method.md)、[Linux 结果](linux.md)和 [macOS 结果](macos.md)。

## HTTP/1.1 有状态计数器

`oha 1.6.0` 通过 16 条回环长连接发送 `POST /inc`，请求体为 `[1]`。各服务累加同一个计数器，返回 `{"reply":N}`。每轮预热 1 秒、采样 3 秒，等待在途请求完成。全部请求返回 HTTP 200，最终计数与预热及采样的请求总数一致。

| 运行时 | RPS | p50 (ms) | p99 (ms) | 空载 RSS (MiB) | 峰值 RSS (MiB) |
|---|---:|---:|---:|---:|---:|
| Wings | 236,182 | 0.063 | 0.126 | 3.44 | 3.81 |
| Bun | 154,266 | 0.085 | 0.207 | 16.33 | 42.66 |
| Go | 150,204 | 0.092 | 0.335 | 10.36 | 22.78 |
| BEAM | 130,578 | 0.116 | 0.220 | 59.56 | 66.78 |
| Node.js | 84,146 | 0.167 | 0.353 | 54.75 | 82.89 |

延迟由客户端测量，包含 HTTP 往返。空载 RSS 在服务开始监听后读取，峰值为采样期间每约 10 ms 读取一次的服务进程 RSS 最大值，不含压测客户端。

- **Wings**：release 构建，`examples/counter.wings`，`wings-runtime serve --http-mode local --workers 1`。
- **Bun 1.4.5**：`Bun.serve`、`request.json()` 和 `Response.json()`。
- **Go 1.27.2**：`net/http`、`encoding/json` 和 `sync.Mutex`。
- **BEAM（Erlang/OTP 29）**：`gen_tcp`、`http_bin` 和 `json`，每条连接一个进程，另一个进程维护计数。
- **Node.js 24.5.0**：`node:http`、`JSON.parse` 和 `JSON.stringify`。

## 10 万个空闲计数器

各进程创建 100,000 个计数器后、处理消息前读取整进程 RSS。数值包含运行时、索引和状态，不是每个计数器的边际成本。Wings 的[堆增量和唤醒延迟](memory.md)单独测量。

| 运行时 | 计数器模型 | 内存隔离 | RSS |
|---|---|---|---:|
| Wings | Actor | 独立堆 | 28.19 MiB |
| Bun | JS 对象 | 共享堆 | 25.70 MiB |
| Go | goroutine + channel | 共享堆 | 286.27 MiB |
| BEAM | Erlang 进程 | 独立堆 | 344.34 MiB |
| Node.js | JS 对象 | 共享堆 | 56.52 MiB |

Wings 的 Actor 和 BEAM 的进程各自有邮箱，能独立调度和回收内存。Wings 的空闲标量 Actor 不常驻调用栈，按需借用栈池。Go 的 goroutine 各有栈，通过 channel 接收请求，共享垃圾回收堆。Bun 和 Node.js 仅保留普通对象，没有为每个对象创建 Worker，不能按隔离执行单元比较。

## 复现

两项测试均使用 Wings [95865550](https://github.com/wings-lang/wings/tree/95865550ee118e202e03054b443141c19bed3caf)、Rust 1.100.1 和 Python `psutil 5.9.0`。安装上述运行时和 `oha` 后，在仓库根目录运行。脚本仅监听 `127.0.0.1` 的临时端口，依次输出各轮数据和中位数。

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example scheduler_sparse
python3 scripts/measure_runtimes.py
```
