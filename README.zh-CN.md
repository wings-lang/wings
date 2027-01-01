# Wings

[English](README.md) | **简体中文** · [官网与文档](https://wings-lang.github.io/wings/zh/) · [版本记录](docs/zh/contributing/releases.md)

**Wings 是一门面向高并发有状态应用的原生编译型编程语言。**

每个 Actor 独立管理状态，通过消息与其他 Actor 协作。例如，一个聊天室可以用一个 Actor 保存成员列表，逐条处理加入和离开消息。

`wings` 编译器通过 LLVM 生成原生机器码。用 Rust 实现的 Wings Runtime 负责抢占式调度、每个 Actor 的垃圾回收、资源配额和监督重启。部署时可以使用内置运行时的[单文件可执行程序](docs/zh/applications/build.md)，也可以用 `wings-runtime` 加载原生模块或应用包。

- **性能目标**：在相同 CPU 配额和尾延迟要求下，取得更高的持续吞吐。
- **内存目标**：在相同业务状态、邮箱深度和活跃比例下，降低整机内存占用，提高单机进程密度。见[固定额度下的容量和唤醒延迟](docs/zh/benchmarks/memory.md)。
- **首要平台**：**macOS AArch64（Apple Silicon）**、**Linux x86-64** 与 **Linux AArch64（glibc）**。

> [!IMPORTANT]
> **早期开发声明（`0.0.x`）**：项目处于早期快速迭代阶段，**当前不考虑任何向后兼容**。语言语法、受管 ABI、编译产物清单（`manifest.json` / `bundle.json`）、CLI 选项与 Rust 内部/公开接口均可能直接发生破坏性演进，升级版本后请直接重新编译源码。

## 当前能力概览

### 语言与前端

- **Actor 与模块**：`actor`、参数化 `spawn`、多个 `state` 绑定、声明式 `supervisor`（`one_for_one` / `one_for_all` / `rest_for_one`）；顶层 `const` / `type` / `fn` / `pub fn`，跨文件 `pub` / `import`、`as` 别名与 `pub import` 转导出。
- **基础类型**：`int`（含 `& | ^ << >>` 位运算）、`float`、`bool`、`()`、`str`、`bytes`（`.slice`、`+`）、`pid<Actor>`。
- **复合类型**：不可变 `struct`、代数枚举 `enum`、泛型不可变列表 `[T]`、持久化 `map<K, V>`、规范化不透明 `json` 文档。列表与 Map 可跨 Actor 传递，但不能包含 [Actor 本地请求句柄](docs/zh/actors/cancellation.md)。
- **表达式与控制流**：`let` / `var`、`if / else`、穷尽嵌套 `match`（递归列表、或模式、守卫）、`let ... else`、`while` / `for`、`return` / `break` / `continue`。
- **可空与错误处理**：`T?` / `req?`、`== null`、`if let`、`??`、`Result<T, E>`、`Reply<T>`、`ExitReason`、`fail`、`?`。
- **函数与数据**：跨模块泛型、字段约束、局部闭包（含捕获型函数值）与集合回调、分页整数、元组与记录解构、字节帧构造与匹配、类型化 JSON 字段、原始字符串与 `?.`、内联回复处理；`text.trim().len()` 等[文本操作](docs/zh/language/types.md)见[标准库示例](examples/stdlib.wings)。
- **工具**：`wings-lsp` 提供诊断、悬停、跳转定义、引用查找、文档符号、重命名、补全、格式化、代码操作、签名帮助、内联提示与语义高亮。

### Actor 交互与容错

- 参数化 `spawn Actor(args...)`。
- 单向消息 `.tell(...)`。
- 异步请求 `.ask(..., timeout: ..., then: cb(ctx...))`，支持回调上下文、超时与幂等取消 `req.cancel()`。
- 延时消息 `send_after(...)`。
- 生命周期监听 `on down` 与 `.monitor(...)`。
- 声明式 `supervisor` 监督树（`one_for_one` / `one_for_all` / `rest_for_one`）。

### 编译与运行时

- 精确 CFG GC 根计算；分块位图非移动 mark-sweep GC 与单缓冲内联（`BufferStorage::One`）。
- O(1) `slot + generation` 能力寻址（`Slot <= 24 B`），分段进程表与 `SlotPool`。
- 按 64 槽分段增长的请求表。
- 可复用协程栈池与零栈直建。
- 无锁快速邮箱与空闲分块回收（96 B `SharedMailboxInner`、64 B `Envelope`）。
- 抢占式多 worker `Scheduler` 与零分配侵入式就绪链表。
- 三级资源准入 `Runtime -> Tenant -> Process`（64 B `AccountNode`）。
- 热路径无全局 RMW 分配器与 OS 物理内存对账（`WingsAllocator` / `native_memory_ledger`）。

### 应用打包与网络接入

- `wings build-app` 打包多 Actor 应用。
- `wings-runtime serve` 提供 `stdio`、`--tcp`（JSON Lines）与 `--http`（JSON-RPC + `GET /healthz`、`/readyz`）；诊断接口（`GET /metrics`、`/faults`、`/info`）隔离至独立的 `--admin-http`，并支持 `wings-runtime inspect` 只读排障。
- 事件驱动非阻塞 `Reactor`：原生 `kqueue`/`epoll`、固定槽位 Slab 连接索引、回复唤醒管道与 `Condvar` 优雅排水。
- 出站 HTTP 由 Wings 包 `wings-http` 基于 `--host-io io.tcp` 与显式 `--tcp-allow` 策略提供（见 [AI agent 会话](docs/zh/examples/agent.md)）。
- 可信包可用 Wings 声明[原生函数与外部进程端口](docs/zh/applications/hostcall.md)，每个 Actor 的每个别名独占一个子进程，通过 `--native` 或 `--port` 显式授权。

### 源码包

- 编译器与 `wings-lsp` 共用[离线包解析与模块作用域](docs/zh/language/modules.md)。
- `as` 别名与 `pub import` 转导出。
- `wings fetch` 用 SHA-256 固定 GitHub 源码归档；`--vendor` 为 `--frozen` 构建准备项目镜像。

### 配对基准与当前边界

- 手动工作流在 Linux x86-64（2 vCPU 硬配额）与 macOS Arm64 上运行 `hot-queue`、`sparse-256`（1 万 Actor）、`mixed-4k` 和 `fairness`。
- 本机与共享 CI 的长窗口对照方法见[评测方法](docs/zh/benchmarks/method.md)。独占裸金属长稳验收尚未完成。
- Rust 分配器之外的系统装载器元数据按进程计量，详见[已知限制](docs/zh/contributing/limitations.md)。

## 快速开始

环境要求：Rust `1.100+`、LLVM `23.1` 开发文件，以及用于编译目标码发射垫片的 C++17 编译器（支持 `CXX`）。`llvm-config` 需位于 `PATH`，或将 `LLVM_SYS_231_PREFIX` 指向 LLVM 安装前缀。macOS 可使用 `brew install llvm`；Linux 可通过 `apt.llvm.org` 安装 LLVM 23。仅编译器链接 LLVM。目录构建直接生成 `program.o`，单文件构建还需宿主机的 C 编译器和链接器。

从 crates.io [安装工具链](docs/zh/getting-started/install.md)。`wings-compiler` 包提供 `wings` 命令，请将它和同版本的 `wings-runtime` 放在同一目录。

```sh
cargo install --locked --version 0.0.7 wings-compiler wings-runtime wings-lsp
wings init demo
wings check demo
wings test demo
echo '{"message":"inc","args":[3]}' | wings run demo
```

预期回复为 `{"reply":3}`。应用和库（`--lib`）模板都能离线使用。如何接入本地依赖、运行测试、格式化代码或使用 [wings-web](https://github.com/wings-lang/wings-web) 的可选 HTTP 模板，见[创建工程](docs/zh/getting-started/project.md)。

配套的单文件运行时静态库构建方法见[安装指南](docs/zh/getting-started/install.md)。当前开发分支可用 `sh scripts/install_toolchain.sh <新目录>` 安装配套工具和静态库。用这套工具新建 `demo` 后，运行 `wings test demo` 测试本包，运行 `wings api examples/standard` 查看公开接口。

以下示例请在[源码仓库](docs/zh/getting-started/install.md)根目录执行。

### 1. 检查与单 Actor 运行

```sh
# 静态语法与类型检查
cargo run -p wings-compiler -- check examples/counter.wings

# 编译单 Actor 原生模块（输出目录须不存在）
cargo run -p wings-compiler -- build examples/counter.wings -o target/counter-native

# 通过 JSON Lines 执行消息序列（--trusted 仅用于运行可信本地构建产物）
cargo run -p wings-runtime -- run --trusted target/counter-native < examples/counter.messages.jsonl
```

### 2. 多 Actor 应用打包与服务化启动

在 [wings-examples](https://github.com/wings-lang/wings-examples) 中，可以按房间设置 [Wings Rooms](docs/zh/examples/rooms.md) 的人数上限，试用重连、空闲回收和 [HTTP 就绪检查](docs/zh/applications/serve.md)，或验证 [AI Agent 会话](docs/zh/examples/agent.md)的轮换、快照恢复与请求去重。也可以[通过同一网关部署两个应用](docs/zh/applications/gateway.md)，按请求 ID 查日志并运行并发负载测试。

```sh
# 编译多 Actor 应用包（含监督重启与定时心跳示例）
cargo run -p wings-compiler -- build-app examples/session-service.wings -o target/session-bundle

# 启动多 worker HTTP 服务（支持 POST /<handler> 与 GET /healthz）
cargo run -p wings-runtime -- serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status

# 或启动 TCP JSON Lines 服务
cargo run -p wings-runtime -- serve --trusted target/session-bundle --workers 2 --tcp 127.0.0.1:9000 --rpc boot,dispatch,status
```

HTTP 和 TCP 监听器默认使用 `--max-connections 65536 --idle-timeout-secs 300`。所有网络分片共用[连接上限](docs/zh/applications/limits.md)，与在途请求表分开计数。

`serve` 还支持 `--actors <1..=2097152>`（默认 `256`）、`--messages <1..=16384>` 与 `--requests <1..=16384>`，分别调整调度器 Actor 槽位表、入口 Actor 的消息配额（即其邮箱上界）与在途请求表容量。`--entry-instances` 创建的多个入口各自保存 `state`。默认按网络分片选择入口；要让不同连接按业务 ID 找到同一入口，可加 `--http-partition first-int`，示例见 [Rooms](docs/zh/examples/rooms.md)。

Wings 应用自行监听 TCP 时，需显式授予 `--host-io io.tcp.listen`。用 `--inbound-max-sockets` 单独限制监听器与已接入连接的总数（默认 1,024）。详见[网络限制](docs/zh/applications/limits.md)和[流式通信探针](docs/zh/benchmarks/profiling.md)。

[TCP I/O 线程数](docs/zh/applications/hostcall.md)可与 Actor worker 数分开配置。可用[按目标划分的 ask 窗口](docs/zh/actors/ask.md)限制在途请求，或在 Rust 宿主中[批量投递单向消息](docs/zh/applications/rust.md)。

### 3. 构建单文件可执行程序

先从源码构建一次编译器和配套运行时静态库。每次打包指定一个尚不存在的文件名。

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example wings_runtime
target/release/wings build-exe examples/counter.wings -o target/counter
./target/counter --rpc inc,get,add,reset < examples/counter.messages.jsonl
```

部署到兼容主机时只需 `target/counter`。程序已内置运行时，默认读取 JSON Lines，也支持 `--tcp` 和 `--http`。多 Actor 工程示例和平台要求见[单文件构建](docs/zh/applications/build.md)。

对于执行时间短的 HTTP 处理器，可试用 `target/counter --http 127.0.0.1:8080 --http-mode local --rpc inc,get`。每个 worker 同时轮询自己的套接字并调度 Actor，此模式默认启动一个 worker，可用 `--workers` 调整。默认仍采用[分离执行](docs/zh/applications/serve.md)。

### 4. 开发与验证命令

```sh
# 查看暂存、未暂存和未跟踪改动对应的验证计划
python3 scripts/verify_incremental.py --plan

# 执行选中的检查；输入未变时复用本地成功结果
python3 scripts/verify_incremental.py

# 同时检查当前分支相对 main 已提交的改动
python3 scripts/verify_incremental.py --base main
```

日常 CI 使用同一增量调度器；双平台、MSRV 与包含有界原生代码端到端冒烟测试的发布验证仅在发布前手动运行 `release.yml`，BEAM 配对基准保留独立手动入口。验证范围与缓存规则见[测试与验证](docs/zh/contributing/testing.md)。

## 文档导航

For English documentation, see **[README.md](README.md)** and `docs/`.

| 主题 | 阅读指南 |
|---|---|
| 入门指南 | [Wings 是什么](docs/zh/getting-started/introduction.md) · [安装与环境配置](docs/zh/getting-started/install.md) · [第一个 Actor](docs/zh/getting-started/first-actor.md) · [创建多文件工程](docs/zh/getting-started/project.md) · [启动 HTTP 服务](docs/zh/getting-started/http.md) · [常见报错与速查](docs/zh/getting-started/troubleshooting.md) |
| 语言基础 | [基本语法](docs/zh/language/syntax.md) · [数据类型](docs/zh/language/types.md) · [变量与状态](docs/zh/language/state.md) · [函数与递归](docs/zh/language/functions.md) · [条件与循环](docs/zh/language/control-flow.md) · [模式匹配](docs/zh/language/patterns.md) · [Struct 与 Enum](docs/zh/language/records.md) · [List、Map 与 Bytes](docs/zh/language/collections.md) · [可空类型](docs/zh/language/nullable.md) · [JSON 文档](docs/zh/language/json.md) · [模块与导入](docs/zh/language/modules.md) |
| Actor 编程 | [Actor 与 PID](docs/zh/actors/pid.md) · [创建 Actor](docs/zh/actors/spawn.md) · [单向消息 tell](docs/zh/actors/tell.md) · [请求与回复 ask](docs/zh/actors/ask.md) · [超时与取消](docs/zh/actors/cancellation.md) · [定时器](docs/zh/actors/timers.md) · [生命周期与 Monitor](docs/zh/actors/monitor.md) · [Supervisor 监督树](docs/zh/actors/supervisor.md) · [错误处理与副作用](docs/zh/actors/errors.md) |
| 应用开发 | [工程结构](docs/zh/applications/structure.md) · [构建与应用打包](docs/zh/applications/build.md) · [HTTP 与 TCP 服务](docs/zh/applications/serve.md) · [Rust 宿主集成](docs/zh/applications/rust.md) · [Hostcall 宿主能力](docs/zh/applications/hostcall.md) · [指标与故障诊断](docs/zh/applications/observability.md) · [配置与容量限制](docs/zh/applications/limits.md) · [网关部署与业务负载测试](docs/zh/applications/gateway.md) · [服务端渲染](docs/zh/applications/ssr.md) |
| 示例与实战 | [计数器](docs/zh/examples/counter.md) · [多 Actor 会话服务](docs/zh/examples/session-service.md) · [单在途请求与取消](docs/zh/examples/session-single-inflight.md) · [故障监督与重启](docs/zh/examples/restart.md) · [Wings Rooms 实时房间](docs/zh/examples/rooms.md) · [AI Agent 会话编排](docs/zh/examples/agent.md) |
| 运行时原理 | [整体架构](docs/zh/internals/architecture.md) · [LLVM 原生编译](docs/zh/internals/aot.md) · [Actor 与能力寻址](docs/zh/internals/addressing.md) · [调度器与抢占](docs/zh/internals/scheduler.md) · [邮箱与消息传递](docs/zh/internals/mailboxes.md) · [垃圾回收](docs/zh/internals/gc.md) · [资源配额](docs/zh/internals/quotas.md) · [受管 C ABI](docs/zh/internals/abi.md) |
| 性能与评测 | [评测方法](docs/zh/benchmarks/method.md) · [Linux 评测结果](docs/zh/benchmarks/linux.md) · [macOS 评测结果](docs/zh/benchmarks/macos.md) · [内存与 Actor 密度](docs/zh/benchmarks/memory.md) · [性能分析工具](docs/zh/benchmarks/profiling.md) · [多运行时对比](docs/zh/benchmarks/comparison.md) |
| 项目开发 | [开发环境](docs/zh/contributing/setup.md) · [测试与验证](docs/zh/contributing/testing.md) · [发布流程](docs/zh/contributing/publishing.md) · [版本记录](docs/zh/contributing/releases.md) · [已知限制](docs/zh/contributing/limitations.md) |

`0.0.10` [开发者预览](docs/zh/roadmap.md)包含两个可独立运行的应用：[Rooms 与 HTTP 负载对照](docs/zh/examples/rooms.md)和[支持重启恢复的 Agent](docs/zh/examples/agent.md)。这是源码里程碑，不代表已发布软件包。

[服务端渲染指南](docs/zh/applications/ssr.md)介绍 `wings-web` 的 HTML 和 SSE、`wings-live` 的按标签页增量渲染，以及 `wings-examples/examples/rooms-ssr` 的集成方式。

参与代码或文档贡献前请阅读 [协作约定](AGENTS.md)。
