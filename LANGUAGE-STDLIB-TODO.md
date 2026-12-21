# Wings 语言与标准库开发清单

> 临时工作稿，基于本地 `main`（`e0b733d`）。已勾选项随对应实现提交；未勾选项与目标代码不代表当前版本已支持。稳定用法同步写入中英文正式文档。

下一阶段优先让开发者更容易写出一个完整服务。先用 JSON 解码、集合计算和 Actor 状态更新验证设计，再扩展标准库。保留日常性能回归检查，暂不把扩大连接规模或重写网络 Reactor 作为主线。

## 1. 先解决哪些问题

| 现有代码 | 当前成本 | 目标 |
|---|---|---|
| [类型化 JSON](examples/typed-codec.wings) | 解码 3 个字段要写 3 次 `match` 传递错误 | 保留字段路径和错误原因，用 `?` 逐步读取；常规结构体可自动编解码 |
| [集合回调](examples/collection-callbacks.wings) | 一条计算链需要预先定义 3 个带类型的闭包，显式声明捕获 | 在调用处写表达式，按上下文推导类型；能证明安全时消除中间列表 |
| [SSE](examples/http-sse-server.wings) 与 [WebSocket](examples/ws-echo-server.wings) | 共 47 处 `m = m.set(...)` 或 `m = m.remove(...)` | 简化下标读写；删除操作单独设计，不用写入 `null` 暗示删除 |
| [会话服务](examples/session-service.wings) | 回调要显式接收请求 ID 和 `Reply<T>`，再匹配每种结果 | 可以就地匹配异步回复，保留超时、取消、退出和失败的区别 |

已有能力直接复用：`?.`、`??`、`let ... else`、记录更新、解构、管道、字符串插值、显式泛型、同型 `Result` 传播、局部闭包和内联 `then:`。重点在于让这些能力可以自然组合。

## 2. 实现边界

**建议新增一个 Rust crate `wings-stdlib`，先不按功能拆包。** 使用 Wings 的人只看到普通函数和方法。库内部可以用 Rust 写算法，由编译器生成循环，或直接生成机器指令。选择依据是类型、分配和执行成本。

| 位置 | 职责 | 典型例子 |
|---|---|---|
| `wings-syntax` | 解析语法，保留源码位置 | 下标、闭包、条件绑定链、回复模式 |
| `wings-stdlib` | 声明内置方法、参数与结果类型规则、执行策略；提供不接触受管堆的纯算法 | 字符串扫描、数值解析、编码转换 |
| `wings-sema`、`wings-lsp` | 使用同一份声明完成推导、诊断、补全和悬停 | 推导 `filter` 参数和 `map` 返回值 |
| `wings-compiler`、`wings-ir`、`wings-codegen` | 按具体类型生成受管循环、标量指令或 ABI 调用 | `find`、`fold`、`min`、结构体编解码 |
| `wings-abi`、`wings-runtime` | 维护调用契约、引用校验、分配、GC、配额和抢占 | 读取字符串、构造结果列表、更新持久化 Map |
| 独立 Wings 包 | 组合基础能力，表达协议和业务策略 | HTTP、WebSocket、路由、鉴权、重试、限流 |

`wings-stdlib` 不依赖编译器、LLVM 或运行时。用自身的小型类型描述表达签名，不把前端 AST、IR 或运行时堆指针传给库。编译器和运行时各自按需依赖它；LSP 继续通过语义层获取信息。标准库注册表只描述内置能力，不承担用户扩展方法的解析。

LLVM 可以生成函数调用。Wings 的[对象装载器](docs/zh/internals/aot.md)限制外部符号，因此运行时算法静态编入运行时，生成代码经[受管 ABI](docs/zh/internals/abi.md)调用。优先复用 `HeapCall`，不开放任意 Rust 符号，不要求额外动态库或进程。纯语法糖无需新增 ABI；契约变化时同步升级版本并重编产物。

## 3. P0：先跑通三条开发路径

### A. 标准库注册与基础函数

- [x] 建立 `wings-stdlib`，同步 workspace 依赖、隔离检查、增量验证范围和发布顺序。先用一个已有方法验证迁移，再用 `str.trim()` 验证新增流程。
- [x] 每个内置项声明名称、接收者、参数、类型约束、返回值、执行策略和文档摘要。检查重复签名、未实现分发以及编译器与 LSP 的签名差异。逐项迁移后删除重复定义。
- [x] 字符串：`trim`、`contains`、`split`、`replace`、`to_lowercase`。明确 Unicode、空分隔符、空子串和输出超限的行为。
- [x] 数值：`int::parse`、`float::parse`、数值转字符串、`abs`、`min`、`max`、`clamp`。确定非法输入、溢出、非有限值和反向边界的处理规则。

验收：新增一个普通方法不需要修改解析器；悬停、类型错误和执行结果一致。需要分配的操作先计算或限制输出大小，再由运行时准入，不能在 Rust 中提前构造无界临时结果。

### B. 错误传播、类型推导与 JSON

- [x] 将 `?` 从要求完全相同的 `Result` 扩展为 `Result<T, E>` 可在返回 `Result<U, E>` 的函数或请求处理器中传播。错误类型必须相同，不做隐式转换。
- [x] `T?` 的 `?` 只允许在返回可空值的上下文中提前返回 `null`。不混用 `Result`、可空值和 `Reply`，不把提前返回转换为 `fail`。
- [x] 从实参、预期类型和匹配对象推导函数、枚举构造及模式的泛型参数。歧义时提示显式 `::<T>`，保留现有实例化预算和 `protocol` 校验。
- [x] 将 [codec 示例库](examples/standard/codec.wings) 的 `Decoded<T>` 改为 `Result<T, str>`，用真实嵌套对象验证跨成功类型传播。先收敛错误语义，再生成自动编解码代码。

目标写法：

```wings
fn decode(doc: json) -> Result<Profile, str> {
  let profile = object_field(doc, "$", "profile")?
  let id = int_field(profile, "$.profile", "id")?
  let label = nullable_string(profile, "$.profile", "label")?
  Result::Ok(Profile { id, label })
}
```

验收：每个操作数只求值一次。错误仍区分缺字段、显式 JSON `null` 和类型不符，保留完整路径。`?` 是正常返回，会提交此前的 Actor 状态；`fail` 不提交状态。两者都不撤回已发出的消息。

### C. 集合、下标与轻量闭包

- [x] `map[key]` 返回 `V?`；`doc["key"]` 与 `doc[index]` 分别对应 JSON 的 `get` 和 `at`。列表下标建议返回 `T?`，明确链表访问为 O(n)，不生成隐式重复扫描。
- [x] 先支持 `var` 和 `state` 上的 Map 下标赋值，等价于绑定到新 Map。接收者、键、右值按顺序各求值一次，旧快照不变。首版继续显式调用 `remove`。
- [x] 支持同步内联闭包，推导参数、返回值和按值捕获。首版不允许闭包逃逸、存入状态或跨 Actor 传递；异步回复沿用独立捕获规则。
- [x] 保留 `map`、`filter`、`fold`，增加 `find`、`any`、`all`、`sum`、`min`、`max`、Map `values()`。约定短路顺序和空集合结果，Map 遍历不保证顺序。

```wings
counts[id] = (counts[id] ?? 0) + 1
let name = users[id]?.name ?? "guest"
let price = doc["price"]?.as_int() ?? 0
let total = orders.filter(|order| order.paid).map(|order| order.price).sum()
```

验收：用 SSE、WebSocket 和集合示例测试更新前后的快照、空输入、越界、短路和捕获时机。新增集合方法不要继续堆在[解析器的集合展开逻辑](crates/wings-syntax/src/parser/comprehension.rs)中；需要类型信息的处理应放在类型检查或后续降级阶段。

## 4. P1：在基础能力稳定后扩展

| 待办 | 前置条件与验收重点 |
|---|---|
| [x] 类型化 JSON：`json::decode::<User>(text)`、`json::encode(user)` | 依赖 B。先支持结构体、标量、可空字段和列表；生成静态读写代码，不引入运行时反射。与手写版对照错误路径、深度、大小、分配和往返结果 |
| [x] 集合融合及 `sort` | 依赖 C。能证明不改变可观察行为时，把 `filter → map → sum` 合为一次遍历，否则保留分阶段执行。排序返回新集合，明确稳定性、比较规则和临时内存上限 |
| [x] 条件绑定链、`while let` | `if let user = users[id] && user.active { ... }` 从左到右短路，绑定仅在匹配成功的作用域可见；循环保留抢占点 |
| [x] Actor 回复模式 | 将 `worker.ask(...) then { ... }` 编译为独立回复处理器。检查穷尽性，允许忽略请求 ID，区分提交失败、超时、取消、目标退出和执行失败 |
| [x] 默认参数、具名参数、扩展方法 | 明确默认值求值时机、参数重复及名称冲突规则；补齐跨模块跳转、重命名和诊断 |
| [x] 字节与编码 | 增加常用字节处理、Base64、Hex、URL 编解码；验证非法输入、膨胀后大小和取消响应 |
| [x] 日期时间与结构化日志 | 纯计算留在库中；读取时钟、输出日志通过有授权和资源上限的宿主能力，区分单调时间与墙钟时间 |
| [x] 测试与工具 | 设计 `test "..." { ... }`、`wings test` 和 `wings fmt`。测试失败定位到源码；格式化应幂等并保留注释；从注册表生成 API 参考 |

## 5. 建议的交付顺序

1. **首个 PR：注册表与 `trim`。** 跑通声明、类型检查、LSP、受管执行和测试，确认新增 crate 确实能消除重复维护。
2. **第二批：错误传播与基础函数。** A 的字符串、数值 API 和 B 的 `Result` 改造可以分别交付。先让 `typed-codec` 不再手动转发三次错误。
3. **第三批：下标与集合。** 先验证持久化更新，再补泛型推导、闭包与集合方法。保留手写循环作为性能对照，融合单独评审。
4. **后续：自动编解码、Actor 语法与工具。** 用 Rooms、Agent 的真实调用流程检验设计；根据实际重复代码安排其余 P1 项。

每个 PR 同步相关双语用法和 LSP 行为，按 `python3 scripts/verify_incremental.py --plan` 检查范围后执行增量验证，分支含已提交改动时加 `--base main`。涉及编译或运行时的改动应覆盖 AOT、GC 根、配额失败退账、取消和抢占，不允许 Rust panic 跨越受管 ABI。

性能对照记录相同输入下的耗时、分配和峰值内存，并核对结果和错误顺序。日常不跑完整发布或 BEAM 门禁。暂不做通用逃逸闭包、Actor `async/await`、任意原生符号装载和独立 Reactor 分片；待出现真实业务需求再评估。
