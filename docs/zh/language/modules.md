---
order: 10
---

# 模块与导入

顶层 `struct`、`enum`、`actor`、`supervisor`、`fn`、`const`、`type` 默认仅当前文件可见，标记 `pub` 后可被其他文件通过 `import "./path" { ItemA, ItemB }` 显式导入。`wings-compile check` / `build` / `build-app` 按拓扑顺序解析模块，拦截循环导入（`M003`）与私有/缺失导入（`M004`/`M005`），并将可达 Actor 统一打包。加载预算为导入深度 64、最多 1,024 个模块、源码总量 32 MiB；超限时在导入方文件与 span 报告 `M009`（入口自身超限则归因于入口文件）。

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## 本地依赖

在根目录执行 `wings-compile check .` 或 `wings-compile build-app . -o app`。`check`、`build`、`build-app` 都接受工程目录、`wings.json` 或源文件。直接传源文件时，仍以该文件为入口，向上查找最近的配置来解析别名。配置中的路径相对于配置文件，必须以 `.wings` 结尾。可选的 `dependencies` 仅将别名映射到本地文件。普通导入相对于导入方文件解析，可省略 `.wings`。不访问包仓库、不下载依赖、不解析版本。

[创建多文件工程](../getting-started/project.md)

## 编辑器支持

`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断和重命名覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。
