---
order: 6
---

# 常见报错与速查

本页汇总初次使用 Wings 时最常遇到的编译、运行与 HTTP 服务报错，以及常用 CLI 命令速查。

## 编译与语法常见报错

| 现象 | 原因 | 解决方法 |
|---|---|---|
| 单向 `on` 处理器或 `while` 循环体报类型不匹配 | 不带 `-> T` 的处理器返回 `()`，末尾不加 `;` 的表达式会被当成返回值。 | 在最后一条语句末尾补上 `;`（例如 `count = 0;`）。 |
| `wings build` / `build-app` / `build-exe` 提示输出路径已存在 | 原生构建命令默认拒绝覆盖已有目录或可执行文件。 | 更换输出路径，或先删除旧产物再重新构建。 |
| `map`、`req` 或闭包无法比较或跨 Actor 传递 | `map` 不支持 `==`/`!=`；`req` 句柄不能跨 Actor 传递或放进结构体；闭包不能存入 Actor `state` 或发送。 | 显式比较 Map 条目，将 `req` 留在本地状态/列表/Map 中，Actor 之间只传递数据值。 |
| 找不到 `llvm-config` 或 LLVM 版本不匹配 | `wings-compiler` 需要 LLVM 23.1 开发文件位于 `PATH` 或通过 `LLVM_SYS_231_PREFIX` 指定。 | macOS 导出 `LLVM_SYS_231_PREFIX="$(brew --prefix llvm)"`，Linux 安装 LLVM 23 开发包（见[安装与环境配置](install.md)）。 |

## 运行时与 HTTP 服务常见报错

| 现象 | 原因 | 解决方法 |
|---|---|---|
| 调用已声明 `pub on` 的处理器返回 HTTP `404` | 外部 RPC 处理器默认全部关闭，必须显式放行。 | 在 `wings-runtime serve` 中传入 `--rpc handler1,handler2`（或在 `wings.json` 声明 `"rpc"`）。 |
| 调用 HTTP 接口返回 `400 Bad Request` | 缺少 `Content-Type: application/json`、参数个数不匹配，或把结构体字段平铺在数组里。 | 加上 `-H 'Content-Type: application/json'`，按位置传 JSON 数组（无参传 `[]`，结构体传 `[{"field":1}]`）。 |
| 返回 HTTP `503 Service Unavailable` | 服务正在排水、入口 Actor 异常退出、请求表（`--requests`）已满或目标邮箱（`--messages`）超限。 | 检查 `GET /readyz`，并在 `--admin-http` 上运行 `wings-runtime inspect` 查看 `rejections` 细分原因（见[指标与故障诊断](../applications/observability.md)）。 |
| `HostcallRejected` 或启用 `io.tcp` 时启动失败 | 源码推导出的能力不会自动授权，且 `io.tcp` 必须显式配置目的地策略。 | 传入 `--host-io <能力名>`（`io.tcp` 须同时传 `--tcp-allow <规则>` 或 `--tcp-allow '*'`）；本地存储传 `--store-dir <目录>`。 |
| 业务端口访问 `GET /metrics` 或 `/faults` 返回 `404` | 诊断接口已与业务 `--http` 监听隔离。 | 启动 `serve` 时附加 `--admin-http 127.0.0.1:9090`（非回环地址须配 `--admin-token`），改从 `9090` 端口访问。 |

## 常用 CLI 命令速查

```sh
# 新建、检查、格式化与测试工程
wings init demo
wings check demo
wings fmt demo
wings test demo

# 通过 JSON Lines 直接运行单文件或工程
echo '{"message":"inc","args":[3]}' | wings run demo

# 打包多 Actor 应用包或单文件可执行程序
wings build-app examples/session-service.wings -o target/session-bundle
wings build-exe examples/counter.wings -o target/counter

# 启动 HTTP JSON-RPC 服务并开启独立管理诊断端口
wings-runtime serve --trusted target/session-bundle \
  --http 127.0.0.1:8080 --admin-http 127.0.0.1:9090 \
  --rpc boot,dispatch,status

# 只读查看实时指标与最近故障
wings-runtime inspect 127.0.0.1:9090
```

## 下一步

- 在[已知限制](../contributing/limitations.md)中查看完整语言与运行时边界。
- 在[指标与故障诊断](../applications/observability.md)中学习延迟与故障定位方法。
- 在[配置与容量限制](../applications/limits.md)中查看各项容量参数范围。
