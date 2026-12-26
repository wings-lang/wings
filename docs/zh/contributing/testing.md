---
order: 2
---

# 测试与验证

## 日常增量验证

AOT 冒烟中的 [Rooms 和 Agent 网关测试](../applications/gateway.md)需要 Node.js 22 或更高版本，无需安装 npm 包。

`python3 scripts/verify_incremental.py` 根据暂存、未暂存、删除、重命名和未跟踪文件选择检查；`--base <ref>` 同时包含相对 merge-base 已提交的改动，基准引用无效时直接失败，不静默漏检。`--plan` 输出任务图，`--all` 选择全部增量检查，`--no-cache` 强制重新执行；这些选项均不会运行发布或性能验收。

- Rust 改动通过 Cargo metadata 选择所属 crate 及其 workspace 传递依赖方，执行格式、依赖隔离、全 target 定向 Clippy，以及沿用 CPU/墙钟/core 限制的库/二进制/集成测试 harness。改动的示例 target 也执行其 harness，其余示例仅编译检查，全 target 执行保留在发布验证；选中 harness 内不再过滤单个测试。
- 影响编译或执行的改动会运行有界冒烟测试，覆盖计数器、会话、TCP/HTTP 服务与故障恢复。冒烟检查会对 `examples/standard` 与全部 `examples/*.wings` 源文件运行 `wings check --deny-warnings`，使告警直接阻断 CI。`verify_scalar_aot.py --check-regressions` 还会在隔离子进程中检查列表消息根、堆容量边界上的活跃记录和分配失败恢复。
- 完整标量套件在发布前运行，`.github/workflows/nightly.yml` 也会每天对 `main` 运行一次（Linux 与 macOS，release 配置）。默认分支失败时会自动创建附有任务日志链接的 GitHub Issue，后续失败更新同一条，双平台通过后自动关闭。订阅仓库的 Issue 通知即可接收告警。
- 脚本与 workflow 改动运行 Python 回归，文档与网站改动构建网站；未知路径保守扩大到全部增量检查。任务串行执行，本地文件锁防止调度器重叠运行。
- 本地成功证据按相关文件内容、删除、权限、依赖、执行脚本、锁文件、工具版本、平台、Cargo 配置和环境摘要生成指纹；失败/中断不缓存，执行中输入变化则本轮不可采信。缓存与报告放在已忽略的 `target/incremental-validation/`，仅供本地提速，不是可信发布凭证。
- 日常 PR 和 `main` 推送在 Linux 上以 `--no-cache` 运行同一调度器，`incremental` 检查替代日常全量 native/MSRV/site 任务，Pages 部署保持独立。发布前手动运行 `.github/workflows/release.yml` 的双平台、MSRV、doctest 与完整 AOT 检查，BEAM 配对另由 `benchmark.yml` 手动触发；增量通过不代表发布或性能验收通过。

## 虚拟时间与确定性测试

`wings-runtime` 通过 `SchedulerConfig` 提供仅限测试模式的虚拟时钟与有界确定性轨迹记录：

- 启用 `SchedulerConfig { virtual_time: true, .. }` 后，`send_after` 定时器、`ask` / `hostcall_async` 超时、监督重启窗口以及 `clock.monotonic_ms` 均冻结在逻辑 `0ms`，只能通过 `SchedulerHandle::advance_time(delta)` 显式推进，并可用 `SchedulerHandle::wait_quiescent(timeout)` 等待就绪消息处理完毕。未开启 `virtual_time` 时调用 `advance_time` 会直接报错。
- 配置 `SchedulerConfig { trace_capacity: N, .. }`（上限 `MAX_TRACE_EVENTS`）可在有界缓冲区内记录调度选择、定时器触发、请求超时、宿主输入与虚拟时间推进；通过 `DeterministicTrace::verify_replay(&other)` 校验重放结果，轨迹截断或发生分歧时返回明确的 `TraceReplayError`。
- `wings test` 为每个用例启用虚拟时间：用例等待期间调度器空闲时，会把逻辑时钟推进到下一个待触发的定时器或请求截止时间（`SchedulerHandle::advance_to_next_deadline()`）。因此测试里的 `send_after` 定时器与 `.ask` 超时无需真实休眠即可完成。`wings-runtime serve --virtual-time 1` 在 stdio 协议上启用同一模式，配合 `--trace-out <路径>` 与 `--trace-capacity <1..=65536>` 可导出有界确定性轨迹供 `wings test --replay <文件>` 校验。

## 发布前验证命令

```sh
# 1. 静态检查与全工作区单元测试
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 2. OS 限额下的全测试目标运行器
python3 scripts/verify_workspace.py --output target/workspace-validation/debug

# 3. 有界冒烟与完整端到端原生 AOT 回归（覆盖 Debug / Release）
cargo build --locked -p wings-compiler -p wings-runtime --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target"
WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py

cargo build --release --locked -p wings-compiler -p wings-runtime --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target" --profile release
WINGS_PROFILE=release WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py
```
