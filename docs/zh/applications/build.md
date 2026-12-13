---
order: 2
---

# 构建与应用打包

单 Actor 使用 `build`，包含多个可达 Actor 的工程使用 `build-app`。每次构建都指定尚不存在的输出目录。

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
