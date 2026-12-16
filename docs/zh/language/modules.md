---
order: 11
---

# 模块与导入

顶层 `struct`、`enum`、`actor`、`supervisor`、`fn`、`const`、`type` 默认仅当前文件可见，标记 `pub` 后可被其他文件通过 `import "./path" { ItemA, ItemB }` 显式导入。编译器按拓扑顺序解析模块，拦截循环导入（`M003`）与私有/缺失导入（`M004`/`M005`）。`build-app` 和 `build-exe` 会将可达 Actor 统一打包。加载预算为导入深度 64、最多 1,024 个模块、源码总量 32 MiB；超限时在导入方文件与 span 报告 `M009`（入口自身超限则归因于入口文件）。

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## 本地依赖

`wings check` 接受目录、`wings.json` 或源文件。直接传源文件时，仍以该文件为入口，向上查找最近的清单来解析别名。每个包声明 `name`、`kind`（`app` 或 `lib`）、`wings`（精确匹配编译器版本）和 `entry`（相对 `.wings` 文件路径）。应用还需用 `start` 指定入口文件中声明的无参 Actor，库不写 `start`。

在使用方包根执行 `wings add math ../arithmetic` 会添加 `"dependencies": {"math": {"path": "../arithmetic"}}`，只能依赖库目录。`import "@math" { twice }` 从导入文件所属包的直接依赖中查找库入口。普通导入相对于导入方文件解析，可省略 `.wings`，不可跨包。编译器和编辑器加载模块前检查本地包图，最多 128 个包、512 条依赖边、深度 32，拒绝循环依赖。

旧文件别名需改为相对导入，或将文件移入独立库包。参与编译的各模块仍要求顶层声明全局不重名，包括私有声明（`M008`）。**TODO：** 模块级声明身份、转导出和远程依赖。

[创建多文件工程](../getting-started/project.md)

## 编辑器支持

`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断和重命名覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。
