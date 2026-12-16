---
order: 2
---

# Linux 评测结果

[Run #48770397166](https://github.com/wings-lang/wings/actions/runs/48770397166) · `a4888a7` · 5 对重复，CI 有界采样窗口。

下表内存单位均为二进制兆字节（`MiB`，`1024²` 字节）。进程树内存（Linux 为 `PSS`，macOS 为 `physical footprint`）包含约 19 MiB 的 Python 驱动基线；单 VM 指标来自 `WingsAllocator` 峰值可用堆与 `native_memory_ledger` 的 OS 物理占用。

## Linux x86-64（`ubuntu-24.04`，`cgroup v2` 2.0-vCPU 硬配额，OTP 28）

| 场景 | 规模与负载 | 吞吐 / 计算完成率（Wings vs BEAM） | 延迟 p50 / p99（Wings vs BEAM） | 进程树峰值 PSS（Wings vs BEAM） | Wings 单 VM 堆 / OS | 门禁（洁净轮次） |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 个热点 Actor，10,000 RPS | `10,000.0/s` vs. `10,000.0/s` | `2.12 µs / 4.39 µs` vs. `1.70 µs / 9.73 µs` | `16.82 MiB` vs. `59.14 MiB` (`0.28×`) | `0.89 MiB` / `2.42 MiB` | 通过（`5/5` vs. `5/5`） |
| `sparse-256` | 10,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `2.79 µs / 6.34 µs` vs. `3.30 µs / 9.50 µs` | `41.11 MiB` vs. `96.68 MiB` (`0.43×`) | `21.39 MiB` / `23.27 MiB` | 通过（`5/5` vs. `5/5`） |
| `mixed-4k` | 1,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `3.20 µs / 6.40 µs` vs. `3.48 µs / 10.27 µs` | `24.50 MiB` vs. `66.50 MiB` (`0.37×`) | `6.03 MiB` / `4.31 MiB` | 通过（`5/5` vs. `5/5`） |
| `fairness` | 101 个 Actor，CPU 饱和 + 心跳 | `2,206.6/s` vs. `61.2/s` (`36.1×`) | `108.26 µs / 250.16 µs` vs. `253.90 µs / 640.38 µs` | `20.19 MiB` vs. `60.26 MiB` (`0.33×`) | `0.51 MiB` / `2.18 MiB` | 通过（`5/5` vs. `5/5`） |

[测量边界](method.md)
