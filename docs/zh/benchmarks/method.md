---
order: 1
---

# 评测方法

Wings 的核心目标是**在相同业务负载下同时取得高于 BEAM 的持续吞吐与低于 BEAM 的整机内存占用**。功能正确不等于性能达标；所有基准结论必须附负载条件、平台环境与尾延迟边界。

## 对照负载与正确性基线

仓库在 `scripts/` 与 `crates/wings-runtime/examples/` 中维护与 Erlang/OTP 同语义的可执行对照负载：

1. **状态与消息等价验证**：覆盖单 Actor / 多 Actor 计数器、双发送者合法交错、64 KiB `bytes` TCP 分片/流水线服务（`verify_tcp_bytes.py`），以及并发请求取消、除零故障与独立子进程监督重启等价性（`verify_recovery_soak.py`、`verify_failure_soak.py`）。
2. **计划开环吞吐与服务延迟（`measure_open_loop.py`）**：
   - 采用固定计划时刻发生器（避免闭环客户端掩盖排队延迟），同时报告端到端延迟（`observed - planned`）、真实服务延迟（`observed - sent`）与发生器迟发分布，记录 `mailbox_full` 拒绝、超时及进程树内存采样。
   - 代表场景包含 `mixed`（稀疏活跃会话）与 `hot-queue`（热点收件人高争用队列），每组执行 30s 预热 + 60s 采样 × 5 对独立交替重复。
3. **抢占公平性与心跳尾延迟（`measure_fairness.py`）**：在重度计算 Actor 持续施压的同时注入突发轻量心跳请求，验证受管抢占下的心跳 p99 / p999 尾延迟、零超时与资源完整回收。
4. **受限故障注入**：在 `RLIMIT_CPU` / 墙钟 / 禁 core dump 约束的独立子进程中执行真实系统分配器 `null` 注入（`verify_allocation_failures.py`）与无限循环原子让出进展回归（`verify_atomic_progress.py`）。

## 配对 CI 负载

手动工作流 `.github/workflows/benchmark.yml` 对比 Wings 与 BEAM 的四组负载：`hot-queue`、`sparse-256`（10,000 个 Actor）、`mixed-4k`（1,000 个 Actor）和 `fairness`（101 个 Actor）。

- Linux x86-64：`ubuntu-24.04`，`cgroup v2` 硬 CPU 配额 `cpu.max = 20000 10000`、`cpu.max.burst = 0`，Erlang/OTP 28。
- macOS AArch64：`macos-15`，Erlang/OTP 29。

每组默认交替重复 3 对，每次预热 3 秒、采样 5 秒。下方两次 CI 记录各使用 **5 对**。

[Linux 结果](linux.md) · [macOS 结果](macos.md) · [Actor 密度](memory.md)

## 测量边界

- 项目仍处于 `0.0.x` 早期演进阶段，当前数字仅反映上述四组微基准在 3–5s 有界窗口下的实测结果，不作为正式发布版本承诺。
- 在 Linux 硬配额下，`hot-queue` 的毫秒级最大值主要是 CPU 配额节流。在 10 s 预热 + 30 s 采样、5 次重复的运行中，Wings 在约 4,140 个 cgroup 周期里有 28 到 47 个被节流（BEAM 为 1 到 3 个），最大值 1.3 到 2.8 ms，BEAM 为 0.4 到 1.4 ms。以 10 ms 间隔读取 cgroup 的节流计数后（报告中的 `cpu_throttle` 与 `slowest_vs_throttle`），Wings 最慢的 50 个回复中有 42 个（84%）落在有节流的 10 ms 区间内，而普通回复（每 50 个取 1 个）只有 1.4%（30,000 个中的 415 个）。执行切片（最大 1.4 到 28 µs）与 GC 暂停（为零）已被排除。该 cgroup 同时包含负载发生器与测量用的 Python 进程，读数区间只能说明配额在其中被用尽，不能说明是哪个线程被停住，所以这并不证明运行时自身被节流，只说明慢回复与配额被触发同时发生。`sparse-256` 与 `mixed-4k` 的最大值（150 到 390 µs）则不是：它们最慢的回复只有 2% 与 0% 落在被节流的区间，原因未知。`hot-queue` 中 Wings 在同一个 2 vCPU 配额内运行的线程数多于 BEAM，这是节流差异的一个合理解释，但没有被测量。
- 手动基准 CI 采用有界 3–5s 窗口（`WINGS_BENCH_WINDOW`）适配云端共享 runner；共享虚拟化 `macos-15` runner（3 vCPU）仍可能受宿主机调度抖动影响，对 Wings 与 BEAM 同时引入毫秒级尾延迟毛刺，因此独占物理机 30s 预热 + 60s 采样 × 5 对脚本仍是权威长稳验收口径。日常 `ci.yml` 仅执行增量正确性检查，`.github/workflows/benchmark.yml` 仅手动触发。
- `scripts/run_soak.py` 自动化执行独占物理机 30s 预热 + 60s 采样 × 5 对长稳套件：构建 release 二进制与产物后依次运行开环场景、公平性、故障/恢复长稳与锁诊断。`.github/workflows/soak.yml` 是手动工作流入口；权威验收需指定自托管裸金属 runner 标签。设置 `cpu_quota_us` 时，工作流会为 Linux 启用 `cgroup v2` 配额。
- `WingsAllocator` 与 `native_memory_ledger` 已覆盖全局 Rust 堆请求/可用/碎片字节及 OS PSS/physical footprint 对账，Rust 分配器之外的系统动态装载器（`dyld`/`ld.so`）内部元数据按整进程物理内存口径观测。
