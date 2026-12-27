# Wings 服务端渲染：从整页 HTML 到实时视图

[English](SSR.md) | **简体中文**

Wings 的服务端渲染（SSR）按页面选择交互方式。先用 Wings 函数渲染完整页面（B），再让同一组函数为 htmx 和服务端推送事件（SSE）生成局部 HTML（B+）。只有需要在服务端维护页面状态、频繁双向交互的页面，才引入 LiveView 式视图（C）。三种模式可以在同一个应用内共存。

**实现状态：** 本分支使用同级目录下的三个源码包或应用：`wings-web` 提供 HTTP、HTML、会话、SSE 和 WebSocket；`wings-live` 依赖 `wings-web`，提供视图协议、增量渲染与 TypeScript 客户端；`wings-examples/examples/rooms-ssr` 集成三种模式。原 [Wings Rooms](docs/zh/examples/rooms.md) 保留为 RPC 对照应用。独立仓库不需要独立服务。

## 现有能力与分工

| 需求 | 当前可用的能力 | 仍需实现 |
| --- | --- | --- |
| 外部框架渲染 HTML | 通过 [`--http` JSON-RPC](docs/zh/applications/serve.md) 调用已放行的 Actor 处理器 | 由外部应用负责页面和浏览器会话 |
| Wings 直接返回 HTML | 显式授予 [`--host-io io.tcp.listen`](docs/zh/applications/hostcall.md)，通过 `wings-web`（`@web/http`、`@web/html`、`@web/session`）提供有界 HTTP 解析、表单/Cookie、HTML 转义与页面渲染 | 前置代理负责 TLS 与静态资源缓存 |
| 持续推送 | `@web/sse` 合并快照，`@web/ws` 处理握手、分片帧与保活 Ping，`@live` 按版本批量更新组件、列表项、Streams、文本和表单属性，并支持事件 ACK/Loading、URL 与导航指令、Hooks 与 `w-ignore` | TODO：评估编译期自动推导模板依赖；当前由组件显式声明（可开启运行期 `verify_dependencies` 校验） |

已有 React 前端的应用可以继续使用分离架构（A）。原生 SSR 路线不要求在 Wings Runtime 中嵌入 JavaScript 引擎或启动 React 渲染子进程（D）。现有 `wings-http` 用于出站请求，`io.tcp` 不授予监听权限。

Wings Runtime 负责调度、隔离、连接生命周期、背压和[资源上限](docs/zh/applications/limits.md)。HTTP 编解码、路由、鉴权、HTML 组件和推送协议由 Wings 包或应用实现。前置代理负责 TLS 和静态资源。先按职责组织模块，有第二个使用方时再提取通用包。

## B：整页 SSR（已实现）

第一条可用路径是让用户不用 JavaScript 就能查看房间、加入和退出。

1. `GET /rooms/42` 查询房间 Actor，页面布局调用成员列表组件，返回 `text/html; charset=utf-8`。
2. `POST /rooms/42/join` 从会话确定用户，校验表单、权限和 CSRF 令牌，再请求房间 Actor 加入。容量和重复加入规则由房间 Actor 判断。
3. 成功后返回 `303 See Other`，重定向到房间页。刷新只会重新查询。写入超时时先核对成员状态，不能假定操作未执行。

HTTP 层要处理跨读块的请求，限制请求头、正文大小和读取时间，拒绝不支持的报文格式。组件只接收渲染所需的数据，不读连接，也不修改业务状态。将普通 `str` 与已转义的 `Html` 片段分开；文本和属性按上下文转义，链接单独校验 URL 协议。成员列表使用稳定的 `id="room-members"`，整页和局部响应都调用同一个渲染函数。

**验收：** 禁用 JavaScript 后仍能加入和退出。刷新不会重复提交，房间已满或不存在时有明确反馈。含 HTML 特殊字符的输入只能显示为文本；超限或超时请求不会无限占用连接。

## B+：局部 HTML 与 SSE（已实现）

保留 B 的表单和整页响应。Rooms 的 TypeScript 客户端用兼容 htmx 的 `HX-Request: true` 请求提交加入和退出表单，不需要加载 htmx。服务端只返回成员列表片段。其他浏览器通过 `GET /rooms/42/events` 订阅 SSE。表单和 SSE 都沿用当前页面的筛选条件和分页参数。普通表单和局部请求执行相同的鉴权与业务操作。

首次订阅和重连时，先登记订阅，再读取当前成员快照，覆盖首屏渲染到建立连接之间的变化。表单响应和 SSE 快照都携带同一房间实例内递增的版本号，浏览器只应用更新的快照。房间重建后重新同步，不能沿用旧实例的版本。慢连接只保留最新待发快照；超过缓冲上限就断开，重连后重新读取。

**验收：** 两个浏览器打开同一房间，一方加入，另一方无需刷新即可看到变化。延迟的表单响应不会覆盖较新的推送。断线期间发生的变化在重连后可见，慢客户端不阻塞其他订阅者。只需要单向推送的页面可以停在这一阶段。

## C：有状态实时视图（已实现）

首屏仍走 B 的 `GET`。浏览器建立 WebSocket 连接后，服务端校验来源、会话和房间访问权限，再为当前页面创建视图 Actor。登录会话、页面和网络连接的生命周期各自独立。

| 角色 | 拥有的状态 | 断开连接时 |
| --- | --- | --- |
| 房间 Actor | 成员、容量、业务版本 | 不因断线移除成员，沿用房间回收规则 |
| 会话层（可选 Actor） | 用户身份、会话有效期 | 按会话策略失效，不依赖某个标签页 |
| 视图 Actor | 单个页面的筛选、分页、渲染版本 | 取消订阅并回收；重连时从业务快照重建 |
| 连接所属 Actor | 连接句柄、协议解析、有界写队列 | 释放连接并通知视图；一个 Actor 可按分片管理多条连接 |

打开 `/rooms/1?mode=live` 时，客户端连接 `/rooms/1/live`。`w-click`、`w-submit`、`w-change`、`w-input`、`w-keydown`（`w-key`）、`w-focus`、`w-blur`（支持 `w-debounce`/`w-throttle` 与 `w-disable-with` 加载态）将操作转换为 `{event, params, ref}`。视图 Actor 按允许列表校验事件，通过 `event.ack_ref` 回传确认，并将业务变更交给房间 Actor。连接句柄留在所属 Actor，负责分片帧重组、心跳保活与有界 `Outbox` 交付；队列满或快照超限时关闭连接，避免跳过中间版本。

布局只在首次挂载、布局变化或重新同步时完整渲染。`region` 用显式输入跳过未变化的区域（可开启 `verify_dependencies` 快速发现漏报依赖），`region_with_fallback` 与单源 `section` / `render_sections` 支持局部结构替换而非整页重置。`render_with` 比较文本、表单属性、组件和带稳定 ID 的列表项，并支持无服务端缓存的 `stream_*` 操作以及 `push_patch`、`replace_patch`、`redirect`、`push_event` 指令。以下是精简的批次示例：

```json
{"version":12,"ops":[{"op":"text","target":"member-count","value":"Members (2/4)"},{"op":"attr","target":"room-members","name":"data-total","value":"2"}]}
```

`version` 是当前视图的更新序号，区别于房间的业务版本。客户端忽略过期更新；序号缺失或目标不存在时回滚未完成的批次，请求 `reset` 替换整个 `room-panel`。重连后先接收新快照，丢弃旧连接的迟到消息。成员变动复用未变化的节点，表单位于更新区域之外。

**验收：** 同一用户的两个标签页可以独立筛选，共享同一份房间成员数据。更新成员列表不打断列表外的表单输入。关闭一个标签页会释放对应订阅和视图，不影响另一个标签页；重连后显示当前业务状态。

## 本地验证

需要四个仓库的配套源码、Node.js 22.18+ 和 Chrome。从当前仓库根目录执行：

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins
export WINGS_BIN_DIR="$PWD/target/release"
(cd ../wings-live && npm ci && npm test)
python3 ../wings-examples/scripts/verify_rooms_ssr.py
python3 ../wings-examples/scripts/live_rooms.py --browser --views 8
```

运行 `python3 ../wings-examples/scripts/live_rooms.py --preview`，在两个标签页打开打印的本机地址。一页加入房间，另一页筛选成员。预览使用演示会话，仅监听回环地址，按 Ctrl+C 或一小时后退出。

Rooms 使用 [`--spawn-heap`](docs/zh/applications/limits.md) 按类型配置子 Actor。验收覆盖 32 人房间。采样脚本测量本机回环上多条连接和视图合计的进程 RSS 增量、批次开始到收到回复的时间以及紧凑 JSON 大小，不代表单个 Actor 的堆大小或生产容量。
