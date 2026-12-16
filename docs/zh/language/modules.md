---
order: 11
---

# 模块与导入

顶层 `struct`、`enum`、`actor`、`supervisor`、`fn`、`const`、`type` 默认仅当前文件可见，标记 `pub` 后可被其他文件通过 `import "./path" { ItemA, ItemB }` 显式导入。编译器按拓扑顺序解析模块，拦截循环导入（`M003`）与私有/缺失导入（`M004`/`M005`）。`build-app` 和 `build-exe` 会将可达 Actor 统一打包。加载预算为导入深度 64、最多 1,024 个模块、源码总量 32 MiB；超限时在导入方文件与 span 报告 `M009`（入口自身超限则归因于入口文件）。

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## 名字与转导出

```wings
import "@cache" { Client as CacheClient }
import "@search" { Client as SearchClient }
pub import "./model" { Row as SearchRow }
```

每个文件有自己的顶层作用域。不同库可以各自声明私有的 `Helper` 或公开的 `Client`。同一文件内重复导入同名项（`M006`）、导入名与本地声明冲突（`M007`）都会报错。可用 `as` 给绑定改名，这条导入不会同时绑定原名。

普通导入仅在当前文件可见。`pub import` 还会导出本地绑定名，例如上面的 `SearchRow`。它不能公开另一个文件的私有声明。同一声明的多个别名指向同一类型；分别声明的两个类型即使字段相同也不能互换。

## 本地依赖

`wings check` 接受目录、`wings.json` 或源文件。直接传源文件时，仍以该文件为入口，向上查找最近的清单来解析别名。每个包声明 `name`、`kind`（`app` 或 `lib`）、`wings`（精确匹配编译器版本）和 `entry`（相对 `.wings` 文件路径）。应用还需用 `start` 指定入口文件中声明的无参 Actor，库不写 `start`。

在使用方包根执行 `wings add math ../arithmetic` 会添加 `"dependencies": {"math": {"path": "../arithmetic"}}`，只能依赖库目录。`import "@math" { twice }` 从导入文件所属包的直接依赖中查找库入口。普通导入相对于导入方文件解析，可省略 `.wings`，不可跨包。编译器和编辑器加载模块前检查本地包图，最多 128 个包、512 条依赖边、深度 32，拒绝循环依赖。

库入口必须导出公开函数签名、字段、枚举载荷、Actor 构造参数与公开消息中用到的具名类型（`M012`），转导出时可以改名。只用于 Actor 状态或局部变量的类型可以保持私有。

**TODO：** 远程依赖。

[创建多文件工程](../getting-started/project.md)

## 编辑器支持

`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断和重命名覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。
