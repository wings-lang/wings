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

`wings check` 接受目录、`wings.json` 或源文件。直接传源文件时，仍以该文件为入口，向上查找最近的清单来解析别名。每个包声明 `name`、`kind`（`app` 或 `lib`）、`wings`（精确匹配编译器版本）和 `entry`（相对 `.wings` 文件路径）。应用还需用 `start` 指定入口文件中声明的无参 Actor，库不写 `start`。可选的 `version` 是包自身的语义版本号，不参与依赖解析，也不替代提交号和内容摘要。

在使用方包根执行 `wings add math ../arithmetic` 会添加 `"dependencies": {"math": {"path": "../arithmetic"}}`，只能依赖库目录。`import "@math" { twice }` 从导入文件所属包的直接依赖中查找库入口。普通导入相对于导入方文件解析，可省略 `.wings`，不可跨包。编译器和编辑器加载模块前检查本地包图，最多 128 个包、512 条依赖边、深度 32，拒绝循环依赖。

库入口必须导出公开函数签名、字段、枚举载荷、Actor 构造参数与公开消息中用到的具名类型（`M012`），转导出时可以改名。只用于 Actor 状态或局部变量的类型可以保持私有。在库包上运行 `wings check --capabilities` 可在不构建应用的情况下列出各 Actor 推导出的宿主能力。

## 固定依赖与离线镜像

库可以用 `"exports": {"protocol": "src/protocol.wings"}` 声明具名入口。导入 `@http/protocol` 可以单独加载该公开接口，无需导入 `@http`。其他子路径保持私有，每个选中的入口须导出其公开签名所用的类型。

应用指定 `start` 时，`build-app` 和 `build-exe` 从启动 Actor 和公开导出的 Actor 出发，递归保留类型化 PID 回复目标、派生目标、消息目标和受监督子项。类型检查先于裁剪执行，未使用的 Actor 不增加宿主需求。没有显式入口的散装源码保留全部 Actor。

只有 `wings fetch` 会下载依赖。将 `URL` 设为 `https://github.com/OWNER/REPO/archive/COMMIT.tar.gz`，其中 `COMMIT` 是完整的 40 位十六进制提交号。仓库根目录必须有库清单 `wings.json`。下载使用 `curl` 及其代理环境变量，直接访问对应的 `codeload.github.com` HTTPS 端点，不跟随重定向，不执行包内脚本。

```sh
wings fetch . --add math "$URL"
wings fetch .
wings fetch . --vendor
wings check . --frozen
wings build-exe . --frozen -o service
```

已有别名（包括 `path` 依赖）用 `wings fetch . --update math "$URL"` 替代 `--add`。这两个命令会显式接受新内容。能力变化通过扫描新旧依赖包中的全部 `.wings` 源码（`hostcall`、`hostcall_async`、`native_async`）推导，并标明来自哪个包；旧版本不可用时会明确提示无法比较并列出当前需求。提交 `wings.json` 前请检查输出的依赖和能力变化。每个依赖记录 `url` 和 `hash`（`sha256:` 加压缩文件字节的 64 位小写十六进制摘要）。首次下载不能证明来源可信。普通 `fetch` 只补齐缺失项，不修改摘要。远程库只能依赖固定摘要的归档。

默认先读 `vendor/sha256/<摘要>.tar.gz`，再读 `$WINGS_CACHE_DIR/packages/sha256`（`WINGS_CACHE_DIR` 默认为 `$XDG_CACHE_HOME/wings` 或 `~/.cache/wings`）。已有文件损坏时报错，不回退。离线 CI 需要一起提交根源码、清单和 `vendor/sha256`。`--vendor` 和 `--frozen` 均拒绝所有 `path` 依赖。检查、运行和三种构建命令加上 `--frozen` 后不读全局缓存。运行时不再使用包图。

未发布的库可在根清单中用 `{"vendor":"sha256:<摘要>"}` 代替 `url` 和 `hash`。提供只有一个顶层目录、其中包含 `wings.json` 的 tar.gz。这种依赖即使在 `fetch` 时也必须存在对应的项目归档，不下载、不读全局缓存。

每个归档只允许一个顶层目录，仅接受普通文件和目录。单包上限为压缩 8 MiB、展开 32 MiB、4,096 个条目；按摘要去重后整张图上限为压缩 64 MiB、展开 128 MiB。加载器直接使用校验过的字节。LSP 返回只读的 `wings-pkg:` 位置，客户端可用 `wings/packageSource` 请求和 `{ "uri": "..." }` 参数获取文本。重命名导入时请使用显式本地别名。

## 使用注册表

在源码仓库旁边新建工程后，从工程根目录执行 `wings add standard ../wings/examples/standard`（按实际路径修改）。`wings api ../wings/examples/standard` 列出公开签名、转导出和宿主能力。注册表本身不需要宿主授权。

```wings
import "@standard" { Registry, new_registry, registry_len }

actor Main {
  state rooms: Registry<int, int> = new_registry::<int, int>(32)
  pub on count -> int => registry_len(rooms)
}
```

`registry_register` 将键和值一一关联。重复键返回 `Existing`，值已属于其他键时返回 `ValueTaken`，容量不足返回 `Full`；这些分支都保留原表。只在 `Inserted` 后提交新表。旧 PID 的 `down` 不会移除替代者。分片由入口路由，`shard_for_int` 只计算编号。参见[房间目录](../../../examples/typed-registry.wings)。已知 `Registry<K, V>` 时可省略查询调用的类型参数；无法唯一推断时在函数名后写 `::<K, V>`。本地路径用于开发；冻结构建要求使用上节的固定归档。

`registry_can_insert` 只检查目录容量，不预留调度器槽位。`spawn` 失败可能导致发起创建的 Actor 退出。如果目录必须继续服务，可向独立的工厂 Actor 请求创建，仅在收到成功回复后登记。[四槽示例](../../../examples/registry-spawn-failure.wings)使用 `serve --actors 4`：工厂创建失败后，目录核对双向索引，等占位 Actor 退出后再重试。

## 使用独立库

[指标快照示例](https://github.com/wings-lang/wings-examples/blob/main/examples/packages/src/main.wings)导入来自独立仓库的库。[项目清单](https://github.com/wings-lang/wings-examples/blob/main/examples/packages/wings.json)按提交和摘要固定每个归档。在 [wings-examples](https://github.com/wings-lang/wings-examples) 仓库根目录执行 `wings check examples/packages --frozen`，无需联网、全局缓存或同级仓库即可检查工程。

- [wings-url](https://github.com/wings-lang/wings-url) 拆分请求目标。[wings-web](https://github.com/wings-lang/wings-web) 构造 JSON 业务响应，不改变 HTTP 头或传输层状态码。
- [wings-metrics](https://github.com/wings-lang/wings-metrics) 汇总计数器。[wings-json](https://github.com/wings-lang/wings-json) 读取时间戳，[wings-time](https://github.com/wings-lang/wings-time) 将它转换为 UTC，[wings-log](https://github.com/wings-lang/wings-log) 格式化日志行。调用方提供快照并控制输出。
- [Agent 示例](../examples/agent.md)用 [wings-http](https://github.com/wings-lang/wings-http) 编解码 HTTP 报文，用 [wings-journal](https://github.com/wings-lang/wings-journal) 构造条件追加请求并校验回放记录。调用方 Actor 持有宿主授权。

[创建多文件工程](../getting-started/project.md)

## 编辑器支持

`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断、重命名、格式化、W002 快速修复、直接函数调用的签名帮助、推断局部变量的类型内联提示与语义高亮覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

与工程根目录的 `wings check` 对照诊断前，请保存所有改动。库中未保存的修改也会影响经转导出引用该库的调用方。Actor 本地句柄（`req`、`timer`、`mon`）不能作为消息参数，请检查接收方处理器中标出的参数类型。

`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。
