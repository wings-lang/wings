---
order: 2
---

# 构建与应用打包

只部署一个可执行文件时使用 `build-exe`。需要用独立的 `wings-vm` 运行时，单 Actor 使用 `build`，应用包使用 `build-app`。输出文件或目录须不存在。

## 单文件可执行程序

在仓库根目录构建一次编译器和配套运行时静态库。除了[源码构建环境](../getting-started/install.md)，还需宿主机的 C 编译器和链接器。

```sh
cargo build --release --locked -p wings-compile -p wings-vm --bins --example wings_runtime
target/release/wings-compile build-exe examples/counter.wings -o target/counter
./target/counter < examples/counter.messages.jsonl
```

输入可以是 `.wings` 源文件、`wings.json` 或工程目录。入口规则与 `build-app` 一致：优先选择 `Main`，否则使用应用包中的最后一个 Actor。例如，构建并启动多 Actor 的 Rooms 工程：

```sh
target/release/wings-compile build-exe examples/rooms -o target/rooms-server
./target/rooms-server --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

程序默认从标准输入读取 JSON Lines。可直接传入 `--workers`、`--tcp`、`--http` 等[服务参数](serve.md)。程序只运行内嵌的应用，不接受 `serve`、`--trusted` 或外部应用包路径。请只构建和运行可信代码。

部署时只需可执行文件。程序在内存中装载内嵌的应用包，不解包到磁盘，不依赖 LLVM 或独立 VM。构建目标为宿主平台（macOS AArch64 或使用 glibc 的 Linux x86-64），运行仍需兼容的系统库。不同平台需分别构建。

构建时可用 `CC` 指定 C 编译器可执行文件（默认 `cc`）。编译器先在 `wings-compile` 同级目录查找 `libwings_runtime.a`，再查找该目录下的 `examples/`。静态库位于其他位置时，用 `WINGS_RUNTIME_LIB` 指定配套静态库的路径。

## 单 Actor

```sh
wings-compile check examples/counter.wings
wings-compile build examples/counter.wings -o target/counter-aot
wings-vm run --trusted target/counter-aot < examples/counter.messages.jsonl
```

## 多 Actor 应用包

```sh
wings-compile build-app examples/session-service.wings -o target/session-bundle
wings-vm serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080
```

清单和目标文件需一同部署。更换编译器、运行时或目标平台后，请从源码重新构建。

[产物加载原理](../internals/aot.md)
