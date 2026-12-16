---
order: 3
---

# macOS 评测结果

[Run #48801534350](https://github.com/wings-lang/wings/actions/runs/48801534350) · `45dbfa1` · 5 对重复，CI 有界采样窗口。

下表内存单位均为二进制兆字节（`MiB`，`1024²` 字节）。进程树内存（Linux 为 `PSS`，macOS 为 `physical footprint`）包含约 19 MiB 的 Python 驱动基线；单 VM 指标来自 `WingsAllocator` 峰值可用堆与 `native_memory_ledger` 的 OS 物理占用。

## macOS AArch64（`macos-15` 云端共享虚拟化 Runner，OTP 29）

| 场景 | 规模与负载 | 吞吐 / 计算完成率（Wings vs BEAM） | 延迟 p50 / p99（Wings vs BEAM） | 进程树峰值物理内存（Wings vs BEAM） | Wings 单 VM 堆 / OS | 门禁（洁净轮次） |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 个热点 Actor，10,000 RPS | `10,000.0/s` vs. `9,954.2/s` | `2.71 µs / 1,263.0 µs` vs. `2.67 µs / 5,642.1 µs` | `21.42 MiB` vs. `58.16 MiB` (`0.37×`) | `1.02 MiB` / `2.61 MiB` | 未通过（`4/5` vs. `0/5`）¹ |
| `sparse-256` | 10,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.21 µs / 1,391.4 µs` vs. `8.92 µs / 106.04 µs` | `38.50 MiB` vs. `91.72 MiB` (`0.42×`) | `21.24 MiB` / `5.95 MiB` | 通过（`5/5` vs. `4/5`） |
| `mixed-4k` | 1,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.88 µs / 1,100.3 µs` vs. `9.38 µs / 69.17 µs` | `24.20 MiB` vs. `60.77 MiB` (`0.40×`) | `6.09 MiB` / `7.38 MiB` | 通过（`5/5` vs. `5/5`） |
| `fairness` | 101 个 Actor，CPU 饱和 + 心跳 | `1,646.0/s` vs. `45.6/s` (`36.1×`) | `230.21 µs / 6,309.8 µs` vs. `458.71 µs / 9,953.0 µs` | `21.14 MiB` vs. `54.47 MiB` (`0.39×`) | `0.57 MiB` / `1.97 MiB` | 通过（`3/5` vs. `5/5`） |

¹ “通过 / 未通过”按门禁的干净运行数判定（每个运行时 5 次中至少 3 次）。在云端共享 3-vCPU 虚拟化 `macos-15` runner 上，宿主机调度抖动主导了 p99 一列：Wings 的 p50 在每个场景都不高于 BEAM，但 `sparse-256` 与 `mixed-4k` 中 Wings 的 p99 约 1.1 到 1.4 ms，而 BEAM 只有 69 到 106 µs；`hot-queue` 中 BEAM 被拒绝 1,243 次、没有一次干净运行，Wings 被拒绝 7 次（`fairness` 中 Wings 被拒绝 392 次，3 次干净运行）。macOS 的 p99 与拒绝数反映的是 runner，而不是任一运行时。

## 本机 Apple Silicon

- 同口径（3s 预热 / 5s 采样 × 3 对）四组配对套件均以 3/3 零拒绝、零超时通过：`hot-queue`（服务 p99 约 `5.4 µs` vs `14.5 µs`）、`sparse-256`（服务 p99 约 `7.9 µs` vs `19.0 µs`）、`mixed-4k`（服务 p99 约 `11.8 µs` vs `20.6 µs`）与 `fairness`（计算完成率约 `1,079.6/s` vs `68.2/s`，心跳 p99 约 `218 µs` vs `445 µs`）。本机单 VM 实测 `sparse-256`（10,000 Actor）峰值可用堆约 `20.1 MB`（OS 物理占用约 `6.0 MB`），`mixed-4k` 峰值可用堆约 `5.9 MB`。
