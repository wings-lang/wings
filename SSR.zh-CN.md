# Wings 服务端渲染：从整页 HTML 到实时视图

[English](SSR.md) | **简体中文**

Wings 的服务端渲染（SSR）按页面选择交互方式。先用 Wings 函数渲染完整页面（B），再让同一组函数为 htmx 和服务端推送事件（SSE）生成局部 HTML（B+）。只有需要在服务端维护页面状态、频繁双向交互的页面，才引入 LiveView 式视图（C）。三种模式可以在同一个应用内共存。

**实现状态：** B（整页 SSR）、B+（htmx + SSE）和 C（有状态实时视图）均已在 [`wings-web`](https://github.com/wings-lang/wings-web)（导出 `@web/http`、`@web/html`、`@web/session`、`@web/sse`、`@web/ws`、`@web/live` 与轻量客户端 `client/wings-live.js`）及 [`wings-examples/examples/rooms-ssr`](https://github.com/wings-lang/wings-examples/tree/main/examples/rooms-ssr) 中实现，并通过端到端验收脚本 `scripts/verify_rooms_ssr.py` 与 `client/wings-live.test.mjs` 验证。原 [Wings Rooms](docs/zh/examples/rooms.md) 保留为 RPC 对照应用。

## 现有能力与分工

| 需求 | 当前可用的能力 | 仍需实现 |
| --- | --- | --- |
| 外部框架渲染 HTML | 通过 [`--http` JSON-RPC](docs/zh/applications/serve.md) 调用已放行的 Actor 处理器 | 由外部应用负责页面和浏览器会话 |
| Wings 直接返回 HTML | 显式授予 [`--host-io io.tcp.listen`](docs/zh/applications/hostcall.md)，通过 `wings-web`（`@web/http`、`@web/html`、`@web/session`）提供有界 HTTP 解析、表单/Cookie、HTML 转义与页面渲染 | 前置代理负责 TLS 与静态资源缓存 |
| 持续推送 | `wings-web` 提供 `@web/sse`（最新快照合并与慢连接驱逐）、`@web/ws`（纯 Wings RFC 6455 SHA-1 握手与帧编解码）、`@web/live`（`replace`/`append`/`remove`/`reset` 补丁）与 `client/wings-live.js` | 如实测组件替换成为瓶颈，再按需评估细粒度 DOM Diff |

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

保留 B 的表单和整页响应。htmx 提交同一个表单时，服务端可以只返回成员列表片段。其他浏览器通过 `GET /rooms/42/events` 订阅 SSE，收到成员变化后更新同一区域。普通表单和局部请求执行相同的鉴权与业务操作。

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

浏览器发送已声明的事件和参数。视图 Actor 校验事件，请求房间 Actor 处理业务变更，再用 B 的组件生成局部 HTML。连接句柄留在所属 Actor，视图通过消息请求写入。第一版只需按稳定 ID 替换组件（`replace`）和重发完整视图（`reset`），例如：

```json
{"op":"replace","target":"room-members","version":12,"html":"<ul id=\"room-members\"><li>7</li></ul>"}
```

这里的 `version` 是当前视图的更新序号，区别于房间的业务版本。客户端忽略重复或过期更新，发现序号缺失或目标不存在时请求 `reset`。重连后先接收新视图的完整快照，丢弃旧连接的迟到消息。只有在实测表明组件替换开销过高时，再考虑更细粒度的 DOM 差异计算。

**验收：** 同一用户的两个标签页可以独立筛选，共享同一份房间成员数据。更新成员列表不打断列表外的表单输入。关闭一个标签页会释放对应订阅和视图，不影响另一个标签页；重连后显示当前业务状态。
