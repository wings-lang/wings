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

## 长窗口对照与验收

四组配对负载中，每个运行时每次预热 30 秒、采样 60 秒，Wings 与 BEAM 交替运行 5 对。根据要验证的问题选择环境：

| 环境 | 执行方式 | 结果用途 |
|---|---|---|
| 本机 Linux 或 macOS | 在仓库根目录运行 `python3 scripts/run_soak.py --output target/soak-local`，输出目录须不存在。 | 检查同机性能回归，记录后台负载与电源设置。 |
| 共享 Linux runner | 在 `benchmark.yml` 设置 `platform=linux`、`warmup_seconds=30`、`sample_seconds=60`、`repetitions=5`、`cpu_quota_us=20000`。 | 比较相同 CPU 预算下的表现。配额不保证独占物理核心，不能据此判断 [worker 扩展性](profiling.md)。 |
| 独占物理机 | 在隔离主机上执行本机命令，或在 `soak.yml` 指定对应的自托管 runner 标签。Linux 下设置 `cpu_quota_us`。 | 仅此类结果用于裸金属验收。`soak.yml` 默认的 `ubuntu-24.04` 是共享环境。 |

`run_soak.py` 构建 release 二进制与产物，依次运行四组对照、故障与恢复测试、锁诊断。四组对照都需要 Erlang/OTP。`--compare-beam` 让 BEAM 也参与故障与恢复测试，需要 OTP 29。Linux 工作流会配置 `cgroup v2` 配额；本机脚本的 `--cpu-quota-us` 只校验已有配额。

**脚本执行成功不代表性能达标。** `summary.json` 列出报告路径，不检查配对门禁。请逐一查看四份性能 `report.json` 中的 `mvp_dual_gate_passed`。常规配对运行时，`benchmark.yml` 会检查这些门禁，`soak.yml` 不会。锁诊断不能作为性能验收依据。

**TODO：** 在长稳汇总中记录主机类型，分别报告执行结果、正确性与配对性能。标明跳过或缺失的场景，避免将部分运行视为整套通过。

## 测量边界

- 项目仍处于 `0.0.x` 早期演进阶段，当前数字仅反映上述四组微基准在 3–5s 有界窗口下的实测结果，不作为正式发布版本承诺。
- 在 Linux 硬配额下，`hot-queue` 的毫秒级最大值主要是 CPU 配额节流。在 10 s 预热 + 30 s 采样、5 次重复的运行中，Wings 在约 4,140 个 cgroup 周期里有 28 到 47 个被节流（BEAM 为 1 到 3 个），最大值 1.3 到 2.8 ms，BEAM 为 0.4 到 1.4 ms。以 10 ms 间隔读取 cgroup 的节流计数后（报告中的 `cpu_throttle` 与 `slowest_vs_throttle`），Wings 最慢的 50 个回复中有 42 个（84%）落在有节流的 10 ms 区间内，而普通回复（每 50 个取 1 个）只有 1.4%（30,000 个中的 415 个）。执行切片（最大 1.4 到 28 µs）与 GC 暂停（为零）已被排除。该 cgroup 同时包含负载发生器与测量用的 Python 进程，读数区间只能说明配额在其中被用尽，不能说明是哪个线程被停住，所以这并不证明运行时自身被节流，只说明慢回复与配额被触发同时发生。`sparse-256` 与 `mixed-4k` 的最大值（150 到 390 µs）则不是：它们最慢的回复只有 2% 与 0% 落在被节流的区间，原因未知。`hot-queue` 中 Wings 在同一个 2 vCPU 配额内运行的线程数多于 BEAM，这是节流差异的一个合理解释，但没有被测量。
- 共享虚拟化 `macos-15` runner（3 vCPU）的宿主机调度抖动可能让两个运行时都出现毫秒级尾延迟毛刺。两套基准工作流均手动触发，日常 `ci.yml` 只执行增量正确性检查。
- `WingsAllocator` 与 `native_memory_ledger` 已覆盖全局 Rust 堆请求/可用/碎片字节及 OS PSS/physical footprint 对账，Rust 分配器之外的系统动态装载器（`dyld`/`ld.so`）内部元数据按整进程物理内存口径观测。
