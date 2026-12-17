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

库入口必须导出公开函数签名、字段、枚举载荷、Actor 构造参数与公开消息中用到的具名类型（`M012`），转导出时可以改名。只用于 Actor 状态或局部变量的类型可以保持私有。

## 固定依赖与离线镜像

库可以用 `"exports": {"protocol": "src/protocol.wings"}` 声明具名入口。导入 `@http/protocol` 可以单独加载该公开接口，无需导入 `@http`。其他子路径保持私有，每个选中的入口须导出其公开签名所用的类型。

应用指定 `start` 时，`build-app` 和 `build-exe` 从启动 Actor 和公开导出的 Actor 出发，递归保留类型化 PID 回复目标、派生目标、消息目标和受监督子项。类型与包能力检查先于裁剪执行，未使用的 Actor 不增加宿主需求。没有显式入口的散装源码保留全部 Actor。

只有 `wings fetch` 会下载依赖。将 `URL` 设为 `https://github.com/OWNER/REPO/archive/COMMIT.tar.gz`，其中 `COMMIT` 是完整的 40 位十六进制提交号。仓库根目录必须有库清单 `wings.json`。下载使用 `curl` 及其代理环境变量，直接访问对应的 `codeload.github.com` HTTPS 端点，不跟随重定向，不执行包内脚本。

```sh
wings fetch . --add math "$URL"
wings fetch .
wings fetch . --vendor
wings check . --frozen
wings build-exe . --frozen -o service
```

已有别名（包括 `path` 依赖）用 `wings fetch . --update math "$URL"` 替代 `--add`。这两个命令会显式接受新内容，提交 `wings.json` 前请检查输出的依赖和能力变化。每个依赖记录 `url` 和 `hash`（`sha256:` 加压缩文件字节的 64 位小写十六进制摘要）。首次下载不能证明来源可信。普通 `fetch` 只补齐缺失项，不修改摘要。远程库只能依赖固定摘要的归档。

默认先读 `vendor/sha256/<摘要>.tar.gz`，再读 `$WINGS_CACHE_DIR/packages/sha256`（`WINGS_CACHE_DIR` 默认为 `$XDG_CACHE_HOME/wings` 或 `~/.cache/wings`）。已有文件损坏时报错，不回退。离线 CI 需要一起提交根源码、清单和 `vendor/sha256`。`--vendor` 和 `--frozen` 均拒绝所有 `path` 依赖。检查、运行和三种构建命令加上 `--frozen` 后不读全局缓存。运行时不再使用包图。

未发布的库可在根清单中用 `{"vendor":"sha256:<摘要>"}` 代替 `url` 和 `hash`。提供只有一个顶层目录、其中包含 `wings.json` 的 tar.gz。这种依赖即使在 `fetch` 时也必须存在对应的项目归档，不下载、不读全局缓存。

## 本地库

[包示例](../../../examples/packages/src/main.wings) 从 `packages/` 导入本地 Wings 源码库。这些包不会自动导入，也未发布。在应用目录执行 `wings add web ../path/to/packages/wings-web`，然后使用 `import "@web" { arguments, permits, response }`。

- `wings-web` 将 JSON 字段映射为位置参数，检查已验证身份的权限。不能信任请求方自行提供的身份。`response` 构造业务响应，不改变 HTTP 头或传输层状态码。
- `wings-journal` 构造读取、条件追加请求并校验回放快照。调用方 Actor 持有 `io.journal` 授权，负责应用业务事件。
- `wings-url` 拆分不超过 2,048 字节的 ASCII 请求目标。查询参数按百分号解码为字节，保留字面 `+`，区分缺失、格式错误和重复参数。
- `wings-json` 提取必需字段，校验整数范围和 UTF-8 字节数。`wings-log` 过滤并格式化 JSON 行，不负责输出。`wings-time` 将传入的 Unix 毫秒转换为公元 1 至 9999 年的 UTC 日期时间，不读取时钟。

每个归档只允许一个顶层目录，仅接受普通文件和目录。单包上限为压缩 8 MiB、展开 32 MiB、4,096 个条目；按摘要去重后整张图上限为压缩 64 MiB、展开 128 MiB。加载器直接使用校验过的字节。LSP 返回只读的 `wings-pkg:` 位置，客户端可用 `wings/packageSource` 请求和 `{ "uri": "..." }` 参数获取文本。重命名导入时请使用显式本地别名。

[创建多文件工程](../getting-started/project.md)

## 编辑器支持

`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断和重命名覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。
