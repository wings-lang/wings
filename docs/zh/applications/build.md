---
order: 2
---

# 构建与应用打包

只部署一个可执行文件时使用 `build-exe`。需要用独立的 `wings-runtime` 运行时，单 Actor 使用 `build`，应用包使用 `build-app`。输出文件或目录须不存在。

输入默认为当前目录。省略 `-o` 时，`build`、`build-app` 和 `build-exe` 分别写入当前目录下的 `target/actor`、`target/app` 和 `target/service`。开发中反复运行时，`wings run` 会构建临时应用包并启动 `wings` 同目录下的配套 `wings-runtime`，服务选项写在 `--` 后。仅运行可信源码。

## 单文件可执行程序

在仓库根目录构建一次编译器和配套运行时静态库。除了[源码构建环境](../getting-started/install.md)，还需宿主机的 C 编译器和链接器。

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example wings_runtime
target/release/wings build-exe examples/counter.wings -o target/counter
./target/counter < examples/counter.messages.jsonl
```

输入可以是 `.wings` 源文件、`wings.json` 或工程目录。包内构建仅接受清单指定的入口并使用 `start`。通过 `--frozen` 使用[项目依赖镜像](../language/modules.md)。显式选择的可信静态运行库可向 `wings_runtime::execute` 传入自己的异步驱动，`build-exe` 时用 `WINGS_RUNTIME_LIB` 指向该静态库。下载源码包不会编译原生代码。现有产物请重新构建为清单格式 9、应用包格式 10。例如，构建并启动多 Actor 会话示例：

```sh
target/release/wings build-exe examples/session-service.wings --listen http -o target/session-server
./target/session-server --http 127.0.0.1:8080
```

程序默认从标准输入读取 JSON Lines。构建时指定 `--listen http` 或 `--listen tcp`，启动时才可传入相应的[监听参数](serve.md)。未编入的监听模式不能在启动时开启。程序只运行内嵌的应用，不接受 `serve`、`--trusted` 或外部应用包路径。通用的 `wings-runtime serve` 仍支持两种监听模式。

链接器按应用和依赖中保留的 Actor 的实际调用选择出站 TCP（`io.tcp`）、入站 TCP（`io.tcp.listen`）、本地存储（`io.store`）、时钟、随机字节（`rand.bytes`）、只读配置（`config.get`）和进程端口。不可达 Actor 不会引入驱动。`--listen` 监听不需要也不授予 `io.tcp` 或 `io.tcp.listen`。链接不等于授权，启动时仍需显式授权，例如 `--host-io io.tcp,clock.now_ms,rand.bytes --tcp-allow public-only --store-dir DIR --config-env APP_MODE`。自定义静态库须实现配套的 `wings_start_linked` 和所选的 `wings_link_*` 入口。

部署时只需可执行文件。`build-exe` 在宿主链接阶段将编译出的原生目标文件（`program.o`）与只读入口表直接链接进可执行程序，启动时不解包到磁盘、不依赖 LLVM 或独立运行时，也不为 Wings 代码申请匿名可执行页（`RW -> RX`）。构建目标为宿主平台（macOS AArch64、使用 glibc 的 Linux x86-64 或 Linux AArch64），运行仍需兼容的系统库。不同平台需分别构建。

构建时可用 `CC` 指定 C 编译器可执行文件（默认 `cc`）。编译器先在 `wings` 同级目录查找 `libwings_runtime.a`，再查找该目录下的 `examples/`。静态库位于其他位置时，用 `WINGS_RUNTIME_LIB` 指定配套静态库的路径。

## 解释构建结果

`wings build-app --explain` 和 `wings build-exe --explain` 输出入口、导出的 Actor、保留与裁剪的 Actor 及保留路径、每个保留 Actor 的同步和异步能力、配置的 RPC 白名单与 HTTP 路由，以及（仅 `build-exe`）实际链接的驱动。解释复用与产物相同的可达性分析和驱动选择逻辑，因此缓存命中时输出一致，且不会重新执行 lowering。`--explain` 不改变产物。裁剪由入口和导出 Actor 的可达性决定，暂不提供手动 `--trim`。例如，异步 `io.tcp` 需求会选择出站驱动，但不开启 TCP 监听，也不授予运行时权限。

## 增量构建缓存

`build`、`build-app`、`build-exe`、`wings run` 和 `wings test` 在解析后的源码、构建动作与选项、编译器指纹以及（`build-exe` 时的）运行时静态库与上次构建一致时，会复用缓存产物。缓存位于 `$WINGS_CACHE_DIR/builds`（默认 `$XDG_CACHE_HOME/wings/builds` 或 `~/.cache/wings/builds`）。命中后会把产物复制到请求的输出位置，输出文件或目录仍须不存在；缓存读写失败会回退到常规构建。`--frozen` 不使用构建缓存。删除缓存目录即可回收空间或强制重新编译。

## 二进制体积与性能优化

Release 构建默认启用 thin LTO、单编译单元与符号裁剪（workspace 清单中的 `[profile.release]`）。`build-exe` 在最终宿主链接阶段直接链接运行时静态库与应用目标文件。Release 版编译器默认还会裁剪 macOS 的局部符号或 Linux 的普通符号表；如需使用 `perf` 或 `lldb` 剖析已链接符号，可在 `build-exe` 时设置 `WINGS_KEEP_SYMBOLS=1` 保留符号，完整原生调试请使用调试版编译器和运行时静态库。文件大小取决于应用，不代表常驻内存用量。

脚本 `scripts/build_pgo.py` 在单机上自动化完整的 PGO（按画像优化）流水线：先用 `-Cprofile-generate` 构建插桩二进制，用代表性运行时负载训练（消息传递、分配与 GC 搅动、定时器、ask/reply 流量、HTTP 接入、通过 `io.tcp` 发起的出站 TCP 请求），再用 rustup `llvm-tools` 的 `llvm-profdata` 合并画像并以 `-Cprofile-use` 重建。产物以 cargo target 目录结构落在 `target/pgo-dist/release`，并附带经 PGO 的 `libwings_runtime.a`——在旁边构建的单文件应用同样继承优化：

```sh
rustup component add llvm-tools
python3 scripts/build_pgo.py
target/pgo-dist/release/wings build-exe examples/session-service.wings --listen http -o target/session-server
```

PGO 只优化原生运行时（调度器、邮箱、GC、网络接入）；Actor 代码由 `build` 时 LLVM 按产物独立编译，不受影响。训练流量须代表生产形态——画像质量取决于覆盖率。

对二进制不离开构建机型的裸金属或自托管部署，`RUSTFLAGS="-Ctarget-cpu=native" cargo build --release ...` 可启用宿主机全部指令集，代价是失去可移植性。分发的二进制保持平台基线。

## 单 Actor

```sh
wings check examples/counter.wings
wings build examples/counter.wings -o target/counter-native
wings-runtime run --trusted target/counter-native < examples/counter.messages.jsonl
```

## 多 Actor 应用包

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

清单和目标文件需一同部署。更换编译器、运行时或目标平台后，请从源码重新构建。

[产物加载原理](../internals/aot.md)
