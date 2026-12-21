---
order: 2
---

# 测试与验证

## 日常增量验证

AOT 冒烟中的 [Rooms 和 Agent 网关测试](../applications/gateway.md)需要 Node.js 22 或更高版本，无需安装 npm 包。

`python3 scripts/verify_incremental.py` 根据暂存、未暂存、删除、重命名和未跟踪文件选择检查；`--base <ref>` 同时包含相对 merge-base 已提交的改动，基准引用无效时直接失败，不静默漏检。`--plan` 输出任务图，`--all` 选择全部增量检查，`--no-cache` 强制重新执行；这些选项均不会运行发布或性能验收。

- Rust 改动通过 Cargo metadata 选择所属 crate 及其 workspace 传递依赖方，执行格式、依赖隔离、全 target 定向 Clippy，以及沿用 CPU/墙钟/core 限制的库/二进制/集成测试 harness。改动的示例 target 也执行其 harness，其余示例仅编译检查，全 target 执行保留在发布验证；选中 harness 内不再过滤单个测试。
- 影响编译或执行的改动增加有界计数器/会话 AOT 冒烟，覆盖 TCP/HTTP 服务与故障恢复。共享构建步骤只执行一次，复用 Cargo 增量产物；完整标量 AOT 套件不进每个 PR 的检查，保留在发布验证中；因为曾有两个已合并的 PR 在无人察觉的情况下把它弄坏，现在还在 `.github/workflows/nightly.yml` 中每天对 `main` 跑一次（Linux 与 macOS，release 配置）。
- 脚本与 workflow 改动运行 Python 回归，文档与网站改动构建网站；未知路径保守扩大到全部增量检查。任务串行执行，本地文件锁防止调度器重叠运行。
- 本地成功证据按相关文件内容、删除、权限、依赖、执行脚本、锁文件、工具版本、平台、Cargo 配置和环境摘要生成指纹；失败/中断不缓存，执行中输入变化则本轮不可采信。缓存与报告放在已忽略的 `target/incremental-validation/`，仅供本地提速，不是可信发布凭证。
- 日常 PR 和 `main` 推送在 Linux 上以 `--no-cache` 运行同一调度器，`incremental` 检查替代日常全量 native/MSRV/site 任务，Pages 部署保持独立。发布前手动运行 `.github/workflows/release.yml` 的双平台、MSRV、doctest 与完整 AOT 检查，BEAM 配对另由 `benchmark.yml` 手动触发；增量通过不代表发布或性能验收通过。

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
