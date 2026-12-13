# 语言设计（`wings-lang`）

[English](../language.md) | **简体中文** · [返回概览](../../README.zh-CN.md) · [架构设计](architecture.md) · [运行时](runtime.md)

`wings-lang` 是面向有状态微进程的静态类型语言：业务值全部不可变，进程之间仅通过异步消息交互，无共享可变内存，也无阻塞式 `receive` 或同步 `await`。

> **演进说明**：项目处于早期阶段，语法与内置库直接围绕清晰简洁的现代写法演进，不承诺保留早期过渡语法兼容。

## 完整示例：多 Actor 会话服务

以下示例（源自 [`examples/session-service.wings`](../../examples/session-service.wings)）展示了共享 `struct`、可空 `pid<Actor>` 状态、`spawn`、`monitor`、`send_after` 与异步 `.ask` 回调：

```wings
struct SessionCommand {
  session_id: int,
  prompt: str,
}

struct SessionStatus {
  alive: bool,
  turns: int,
  restarts: int,
  ticks: int,
  last_reply: str,
}

actor SessionWorker {
  state turns = 0
  state parent: pid? = null

  on attach(owner: pid) -> pid {
    parent = owner
    self
  }

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      fail("boom")
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }

  on ping_parent {
    if parent != null {
      self.send_after(5ms, noop)
    }
  }

  on noop {}
}

actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state bound_ok = false
  state turns = 0
  state restarts = 0
  state ticks = 0
  state last_reply = "idle"

  on boot -> bool {
    if worker == null {
      let w = spawn SessionWorker()
      worker = w
      w.monitor(on_worker_down)
      w.ask(attach(self), timeout: 500ms, then: on_attached);
      self.send_after(10ms, heartbeat)
    }
    true
  }

  on heartbeat {
    ticks += 1
  }

  on reply on_attached(id: req, res: Reply<pid>) {
    if let w = worker {
      match res {
        Reply::Ok(who) => {
          if who == w {
            bound_ok = true
            w.tell(ping_parent)
          }
        }
        _ => {}
      }
    }
  }

  on down on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    if let w = worker {
      if dead == w {
        match reason {
          ExitReason::Normal => {}
          _ => {
            restarts += 1
            let next = spawn SessionWorker()
            worker = next
            next.monitor(on_worker_down)
            next.ask(attach(self), timeout: 500ms, then: on_attached);
          }
        }
      }
    }
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if let w = worker {
      w.ask(step(cmd), timeout: 500ms, then: on_step_done);
      true
    } else {
      false
    }
  }

  on reply on_step_done(id: req, res: Reply<str>) {
    match res {
      Reply::Ok(text) => {
        turns += 1
        last_reply = text
      }
      Reply::Timeout => { last_reply = "err:timeout" }
      Reply::Cancelled => { last_reply = "err:cancelled" }
      Reply::Dead => { last_reply = "err:dead" }
      Reply::Failed(_) => { last_reply = "err:failed" }
    }
  }

  on status -> SessionStatus => SessionStatus {
    alive: worker != null && bound_ok,
    turns,
    restarts,
    ticks,
    last_reply,
  }
}
```

## 类型系统

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `int` | 64 位有符号整数（`i64`） | 加/减/乘/取负/除法溢出或除零均触发受管失败，不静默回绕；支持位运算 `&`、`\|`、`^`、`<<`、`>>`（移位量须在 `0..64`，右移保留符号位，越界触发受管失败） |
| `bool` | 布尔值 `true` / `false` | 支持 `!`、短路 `&&` / `\|\|`、`==` / `!=` |
| `()` | 单元值 `()` | 单向 handler 和单元表达式的结果类型 |
| `str` | 不可变 UTF-8 字符串 | 单值 `0..=64 KiB`，支持字面量转义、插值 `f"..."`、`+` 拼接、内容相等比较、按 Unicode 标量值 `.len()` / `.at(i)` / `.slice(start, len)` |
| `bytes` | 不可变字节序列 | 单值 `0..=64 KiB`，支持 `b"..."`、`bytes::fill(len, byte)`、`.len()`、`.at(i)`、`.set(i, byte)`、`.slice(start, len)`、`bytes + bytes`，以及大端 `.i64_at(offset)` / `.set_i64(offset, value)` |
| `[T]` | 不可变持久化泛型链表 | 支持标量、`str`、`bytes`、`struct`、`enum`、`T?` 及嵌套 `[[T]]`，提供 `[a, b, ..tail]`、`.is_empty()`、`.push(v)`、递归列表模式解构（`[]`、`[a, b, ..rest]`）与精确 GC 扫描；支持跨 Actor 消息、回复与 `spawn` 参数递归传输（单值上限 1,024 节点、深度 16、64 KiB 字节；`[int]` 走最多 64 元素的标量快路径） |
| `map<K, V>` | Actor 内不可变持久化映射 | 单值上限 1,024 项 / 64 KiB；键限 `int`、`str`、`pid`/`pid<A>`，值不可为可空类型或含 `req`；支持 `#{ k: v }`、`.len()`、`.contains(k)`、`.get(k) -> V?`、`.set(k, v)`、`.remove(k)` 与快照遍历 `for (k, v) in m`；首版仅限 Actor 内（不可跨 Actor 传输，不支持 `==`/`!=`） |
| `struct` | 顶层共享或 Actor 内具名不可变记录 | 名义类型等价；每 Actor 最多 32 种 schema、每种最多 8 个字段；支持具名构造与 `Struct { field: v, ..base }` 更新 |
| `enum` | 代数数据类型（单元、元组、具名变体） | 名义标签联合体，支持精确 GC 根追踪；通过 `Enum::Variant(...)` 构造并用 `match` 穷尽解构 |
| `T?` | 通用可空类型 | 可包装任意值类型（含 `pid<Actor>?`、`int?`、`str?`、结构体、枚举）；接受 `null`，支持 `if let x = opt`、`match` 与短路 `opt ?? fallback` |
| `pid` / `pid<Actor>` | 非空无类型 / 静态类型化进程引用 | 默认非空（可空句柄显式写 `pid<Actor>?`）；支持 `==` / `!=`；裸 `pid` 可存储、比较与监控，但不可作为消息目标 |
| `req` / `req?` | 请求能力句柄 | 由 `.ask` 返回，也作为 `on reply` 回调参数，支持幂等 `.cancel()`。允许直接状态字段 `state inflight: req? = null` 用于单在途请求关联；不可跨 Actor 发送，也不能存入结构体、枚举、列表或 Map |
| `Reply<T>` / `ExitReason` | 内置请求回复与监控退出枚举 | `on reply` 接收 `Reply::Ok(T) \| Timeout \| Dead \| Failed \| Cancelled`；`on down` 回调接收 `ExitReason::Normal \| Failed \| Cancelled \| Killed` |

## 保留字与内置名称

- **全局保留字**：`actor`、`struct`、`enum`、`const`、`type`、`pub`、`import`、`state`、`on`、`fn`、`let`、`var`、`if`、`else`、`while`、`for`、`in`、`match`、`return`、`break`、`continue`、`self`、`spawn`、`null`、`true`、`false`。这些词不能用作标识符。
- **上下文语法**：`reply` 与 `down` 仅在 `on reply <handler>`、`on down <handler>` 中作为修饰词，`supervisor` / `strategy` / `max_restarts` / `within` / `child` / `restart` 仅在声明式监督语法位置生效，其他位置仍可作为标识符。`timeout:` 和 `then:` 是 `.ask` 的参数标签，不是全局保留字。`_` 用于丢弃值或匹配任意值，不创建绑定。
- **内置名称**：`int`、`bool`、`str`、`bytes`、`pid`、`req`、`map`、`Reply`、`ExitReason` 只在类型命名空间保留；`fail`、`gc`、`hostcall` 是保留的函数名。这些词仍可作为值名称，例如 `let gc = 0` 不改变 `gc()` 调用的含义。`.ask`、`.tell`、`.send_after`、`.monitor`、`.cancel` 等方法名不全局保留。

## 状态、函数与控制流

- **多 `state` 声明**：每个 `actor` 最多声明 8 个状态字段（支持从初始表达式推导类型）。handler 执行期间对状态变量的赋值只更新候选状态；**只有 handler 正常返回时才原子提交状态与回复**，算术错误、配额耗尽或预算超时均保留旧状态。
- **表达式与语句**：换行或 `;` 分隔语句；不带 `;` 的末尾表达式提供块的结果。单向 handler、循环体和没有最终 `else` 的 `if` 分支都要求结果为 `()`；要丢弃末尾表达式的值，在末尾写 `;`。支持不可变 `let` 与可变 `var` 绑定、对 `var` / `state` 的结构体字段路径更新、`if / else if / else`、`while`、管道 `x |> fn_call(arg)`（将 `x` 作为第一个参数）与复合赋值（`+=`、`-=`、`*=`、`/=`、`%=`）。
- **受管函数与有界递归**：支持顶层 `fn` / `pub fn` 与 Actor 内 `fn`，只访问参数、局部绑定与其他 `fn`（不直接读写 `state`），支持直接递归与互递归。每次调用前校验剩余原生栈空间与执行步数预算，并维护跨帧精确 GC 根链。
- **同名字段简写**：`Point { x, y, ..base }` 读取当前作用域的 `x`、`y` 绑定，其余字段沿用 `base`。
- **时间字面量**：`10ms`、`2s`、`1m` 和 `1h` 在编译期转换为带溢出检查的毫秒 `int` 常量，可用于定时器、请求超时及其他接受 `int` 的位置。
- **编译期常量与透明类型别名**：顶层 `[pub] const NAME [: T] = expr` 支持静态求值 `int`、`bool` 与时间字面量表达式（拒绝循环依赖、溢出、除零与越界移位）。顶层 `[pub] type Alias = Target` 定义透明别名，在可存储性、可传输性与 Map 键类型校验时递归展开；两者均遵守 `pub` / `import` 可见性规则。
- **运算符优先级**：从高到低为：一元 `!` / `-` > `* / %` > `+ -` > `<< >>` > `&` > `^` > `|` > 非链式比较（`== != < <= > >=`）> `&&` > `||` > `??` > `|>`。嵌套泛型闭合 `>>`（如 `map<int, pid<Worker>>`、`Reply<pid<Worker>>`）自动拆分解析。
- **遍历**：`for item in items { ... }` 遍历不可变泛型列表 `[T]` 且不分配迭代器，`for (k, v) in entries { ... }` 遍历进入循环时的 `map<K, V>` 快照（不保证顺序），`start..end` / `start..=end` 遍历左闭右开与闭区间整数范围；均保留循环 safepoint。
- **模式匹配与可空收窄**：`match value { pattern => expr, ... }` 支持整数、布尔、字符串字面量、嵌套 `enum` 变体解构（`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`）、可空 `T?`（`null` 与绑定）、递归列表模式（`[]`、`[a, b, ..rest]`、`[a]`）、或模式（`A(x) | B(x)`）、纯布尔守卫（`pat if cond => ...`），以及兜底模式 `_`。匹配必须在不依赖带守卫分支的前提下覆盖所有输入；`bool`、`enum`（含按变体聚合的嵌套模式）、`T?` 与列表均可在无 `_` 时实现穷尽，不可达分支会报错。`if let <pattern> = expr { ... }` 支持任意模式（包括 `T?`、枚举、列表与或模式），`opt ?? fallback` 提供短路空值合并。
- **提前退出与守卫绑定**：`return expr` 通过正常提交路径退出当前 `fn` 或 handler（裸 `return` 后换行表示返回 `()`，跨行返回值写成 `return ( ... )`）。循环内支持 `break` 跳出最内层循环、`continue` 进入下一轮（区间与列表游标均安全推进并经过 safepoint）。`let <pattern> = expr else { ... }` 将匹配成功后的绑定引入后续作用域，且 `else` 块必须在所有路径上发散（`return`、`break`、`continue` 或 `fail`）。
- **受管失败**：`fail()` 和 `fail("消息")` 具有发散 never 类型（`!`），可用于任意产生值的分支（如 `if`/`match` 分支或 `??` 右侧），触发受管错误并保留已提交状态与已发出副作用。
- **跨文件模块**：顶层 `struct`、`enum`、`actor`、`supervisor`、`fn`、`const`、`type` 默认仅当前文件可见，标记 `pub` 后可被其他文件通过 `import "./path" { ItemA, ItemB }` 显式导入。`wings-compile check` / `build` / `build-app` 按拓扑顺序解析模块，拦截循环导入（`M003`）与私有/缺失导入（`M004`/`M005`），并将可达 Actor 统一打包。加载预算为导入深度 64、最多 1,024 个模块、源码总量 32 MiB；超限时在导入方文件与 span 报告 `M009`（入口自身超限则归因于入口文件）。
- **编辑器重命名**：`wings-lsp` 在重命名前后检查受影响的模块图；如果图中有错误，或修改会使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。

## 消息、定时器与监控语义

- **单向消息与请求入口**：
  - `on msg(args...) { ... }`（无 `->`）仅接收单向投递；
  - `on msg(args...) -> ReplyType { ... }`（含 `-> ()`）接收请求并返回回复，也可通过 `on msg -> T => expr` 简写。
- **跨 Actor 交互**：
  - `spawn TargetActor(args...)` 使用 `actor TargetActor(params...)` 声明的不可变构造参数创建子进程并返回 `pid<TargetActor>`。构造参数仅在 `state` 初始表达式作用域内可见；运行时在发布子 PID 前校验参数并预留配额，初始化失败则不发布 PID 且完整退账。自派生同样写当前 Actor 类型名（`spawn SelfActor(args...)`），`self` 指向当前进程，两者均为 `pid<SelfActor>` 类型化引用，可直接收发消息。
  - `target.tell(msg(args...))` 发送异步单向消息。消息目标必须是静态类型化的 `pid<Actor>`：裸 `pid` 不携带 Actor 证据，对其直接使用 `.tell`、`.ask` 或 `.send_after` 会在编译期拒绝，而非隐式按当前 Actor 的 handler 表解析。类型化 pid 可隐式放宽存入裸 `pid` 绑定，但裸 `pid` 不可反向收窄为 `pid<Actor>`。
  - `target.ask(msg(args...), timeout: ms, then: on_done)`（或 `then: on_done(ctx_args...)`）提交非阻塞请求。请求受理后的结果投递给 `on reply on_done(id: req, res: Reply<ReplyType>, ctx_params...)`。上下文参数在调用点求值并随请求生命周期携带，在所有终态（`Ok`、`Timeout`、`Dead`、`Failed`、`Cancelled`）下均原样传给回调。提交被拒绝（例如目标消息配额已用尽）时，调用点触发受管失败，不会投递完成回调。
  - pid 的 `==` / `!=` 判等对称：两个操作数类型须在任一方向上兼容（类型相同、`null` 对任意 `pid?`、类型化 pid 对裸 `pid`）；分属不同 Actor 的 pid 不可比较。
- **延时消息、监控与 Hostcall**：
  - `target.send_after(delay_ms, msg(args...))` 调度延时单向消息；给自己发延时消息显式写 `self.send_after(delay_ms, msg(args...))`。
  - `target.monitor(on_down_handler)` 返回 `()`，监控目标 Actor 生命周期；若目标已退出或后续异常/正常终止，向当前 Actor 投递一次 `on down on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` 通知。`on reply` 与 `on down` 均属系统回调，不能作为 `.tell`、`.ask`、`.send_after` 或宿主投递的目标。
  - `hostcall(capability, payload, timeout_ms) -> bytes` 在 Actor worker 上直接调用显式授权的宿主回调。回调自身必须有界且不阻塞；超时依赖协作式检查，不能强制打断原生代码。
- **副作用边界**：`spawn`、`.tell`、`.ask`、`.send_after`、`.monitor` 与 `hostcall` 在调用点立即生效并扣费；后续若当前 handler 发生受管失败，已发出的消息或创建的子进程不会撤回（不承诺跨进程事务）。

---

## 下一阶段语法演进设计（`0.1` 规划）

> **状态说明**：上方章节描述 `0.0.x` 当前行为；下方列出尚未完成的工作和计划扩展。

### 设计原则与反设计边界

1. **守住运行时不变量**：所有业务值继续保持不可变、微进程之间无共享可变内存；每个新增值类型都必须支持 O(1) 或有界步长的精确 GC 扫描与跨消息边界校验。
2. **坚持非阻塞事件模型（反设计）**：**不引入**阻塞式 `receive` 或同步 `await`。在等待远端回复期间不保留原生协程栈，确保空闲微进程 100% 归还栈池，维持低常驻内存基线。
3. **保持语言面克制（反设计）**：**不引入** trait/继承体系、宏系统、隐式类型转换或复杂生命周期标注；优先提供面向有状态 Actor 业务的高频、可静态验证语法。
4. **零历史兼容包袱**：`0.1` 特性落地后直接移除早期过渡写法（例如 `on reply` 裸 `status: int`、隐式可空 `pid<Actor> = null`、手工 `1 / 0` 触发失败等），不保留双轨语法。

### 分阶段特性规范

#### Phase 1：表达力底座（前端 / IR / LSP）

已完成：同名字段简写、时间字面量、列表 `for`，以及 `fail()` / `fail("消息")` 的发散 never 类型（`!`），可出现在产生值的分支中。

#### Phase 2：类型安全跃升（ADT、穷尽匹配与去魔数）

目标是用静态类型系统彻底消除状态机中的布尔标志位拼凑与 `status == 0` / `reason != 0` 魔数判断：

1. **代数数据类型 `enum`**：
   - 支持无负载变体与具名/位置负载变体，例如：
     ```wings
     enum WorkerState {
       Idle,
       Busy(started_at: int),
       Crashed(reason: ExitReason),
     }
     ```
   - 边界约束与 `struct` 对齐（schema 数量与单变体字段数有界）；受管堆上采用带 `tag` 的定长记录布局，GC 按 `tag` 精确追踪活跃引用字段。`req` 仍是不能存储的能力句柄；需要跨 handler 关联请求时，应另设计不授予取消权限的数据标识。
2. **穷尽 `match` 表达式**：
   - 扩展现有 `match`，支持解构 `enum` 和 `T?`，并在编译期检查穷尽性与可达性。枚举变体用 `::`，`.` 留给实例成员：
     ```wings
     match res {
       Reply::Ok(text) => { turns += 1; last_reply = text }
       Reply::Timeout => { last_reply = "timeout" }
       Reply::Cancelled => { last_reply = "cancelled" }
       Reply::Dead => { last_reply = "dead" }
       Reply::Failed(_) => { last_reply = "failed" }
     }
     ```
3. **通用可空类型 `T?` 与空值合并 `??`**：
   - 先让 `pid<Actor>` 表示非空句柄，用 `pid<Actor>?` 表示可空句柄，并由 `if let x = opt` 或 `match` 收窄。句柄非空不代表 Actor 仍存活。PID 收窄贯通后，再扩展到 `str?`、`int?` 等其他值类型和短路空值合并 `opt ?? fallback`。
4. **类型化 `Reply<T>` 与 `ExitReason`**：
   - 异步回复回调签名统一收口为 `on reply on_done(id: req, res: Reply<T>)`，内置标准枚举：
     ```wings
     enum Reply<T> {
       Ok(T),
       Timeout,
       Dead,
       Failed(ExitReason),
       Cancelled,
     }

     enum ExitReason {
       Normal,
       Fault(str),
       OutOfMemory,
       BudgetExceeded,
       Killed,
     }
     ```
   - `Reply<T>` 只描述已受理请求的结果。消息配额耗尽等提交失败仍在调用点触发受管失败，不是完成结果。受理后，取消与完成、超时可能竞争；在开放类型化 API 前确定胜出规则并验证。
   - `monitor` 回调同步升级为 `on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason)`，直接承载类型化退出原因。

#### Phase 3：工程化 — 跨文件模块系统（对应路线图 M1）

目标是将单文件脚本升级为可拆分、可复用的多文件工程，与 `build-app` 和多文件 `wings-lsp` 联动：

- **默认私有 + `pub` 导出**：顶层 `const`、`type`、`struct`、`enum`、`actor`、`supervisor`、`fn` 默认仅当前文件可见，加 `pub` 后对外导出。
- **静态显式 `import`**：
  ```wings
  import "./types.wings" { SessionCommand, SessionStatus }
  import "./worker.wings" { SessionWorker }
  ```
- **模块图约束**：禁止循环导入；编译期按依赖图拓扑排序解析符号，模块边界不引入运行时动态加载开销。
- **可选工程配置（源码版）**：假设 `lib/math.wings` 中有 `pub fn square(x: int) -> int => x * x`，在工程根目录放置 `wings.json`：
  ```json
  { "entry": "src/main.wings", "dependencies": { "math": "lib/math.wings" } }
  ```
  `src/main.wings` 中可以这样写：
  ```wings
  import "@math" { square }
  actor Main { on run -> int => square(4) }
  ```
  在根目录执行 `wings-compile check .` 或 `wings-compile build-app . -o app`。`check`、`build`、`build-app` 都接受工程目录、`wings.json` 或源文件。直接传源文件时，仍以该文件为入口，向上查找最近的配置来解析别名。配置中的路径相对于配置文件，必须以 `.wings` 结尾。可选的 `dependencies` 仅将别名映射到本地文件。普通导入相对于导入方文件解析，可省略 `.wings`。不访问包仓库、不下载依赖、不解析版本。
- **编辑器范围**：`wings-lsp` 从配置入口和图外已打开文件沿导入关系分析。无配置时以已打开文件为入口。打开的文本优先于磁盘内容，关闭后恢复读盘。保存或收到客户端的文件变更通知时刷新磁盘依赖。悬停、跳转、引用查找、诊断和重命名覆盖这些模块图，包括显式导入位置。补全遵循可见性，文档符号只列本文件声明。服务不会扫描无关文件来查找调用方。

#### Phase 4：可靠性 — 参数化启动、声明式监督与泛型列表（对应路线图 M2）

目标是消除“先 `spawn` 再发 `boot/attach`”的半初始化窗口以及手写 `monitor` 重启样板，并补齐集合类型通用性：

1. **参数化 `spawn`（已落地）**：
   - Actor 支持在声明头部定义不可变构造参数（`actor SessionWorker(owner: pid<SessionManager>)`）并仅在 `state` 初始表达式中使用；调用侧写 `spawn SessionWorker(self)`，先校验构造参数、预留配额并完成初始化再发布子 PID，初始化失败则不发布 PID 并退还配额。
2. **声明式 `supervisor` 树（已落地）**：
   - 以语言级 `supervisor` 声明替代手写 `monitor` 和重启计数，编译为 `bundle.json` 监督元数据并由 `wings-vm` 有界重启引擎执行：
     ```wings
     supervisor SessionSupervisor {
       strategy: one_for_one
       max_restarts: 5
       within: 30s

       child worker: SessionWorker(self) restart: transient
     }
     ```
   - 支持 `one_for_one` / `one_for_all` 策略与 `permanent` / `transient` / `temporary` 子进程重启策略、启动失败原子回滚、通过请求查询当前子 PID（`sup.ask(worker(), ...)` 返回 `pid<Child>?`）、重启后旧 PID 失效，以及滚动时间窗内超限时向 `on down` 监控方或上级监督者传播终止。
3. **泛型不可变列表 `[T]`（已落地）**：
   - Actor 内与跨 Actor 的泛型不可变列表 `[T]`（含 `[str]`、`[Struct]`、`[Enum]`、`[T?]`、`[[T]]`）均已落地，支持精确 GC 扫描与有界跨进程序列化。

### 单在途请求会话示例（`examples/session-single-inflight.wings`）

以下可执行示例（源自 [`examples/session-single-inflight.wings`](../../examples/session-single-inflight.wings)）组合了 `pub const`、参数化 `spawn`、`req?` 状态、`let ... else`、回调上下文 `then: step_done(cmd.session_id)`、幂等 `.cancel()` 与 `on down`：

```wings
pub const STEP_TIMEOUT = 500ms

pub struct SessionCommand {
  session_id: int,
  prompt: str,
}

pub actor SessionWorker(owner: pid<SessionManager>) {
  state parent = owner
  state turns = 0

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" { fail("boom requested") }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }
}

pub actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state inflight: req? = null
  state last_reply = "idle"

  on boot -> bool {
    if worker != null { return false }
    let child = spawn SessionWorker(self)
    child.monitor(worker_down)
    worker = child
    true
  }

  on dispatch(cmd: SessionCommand) -> bool {
    let target = worker else { return false }
    if inflight != null { return false }
    inflight = target.ask(
      step(cmd),
      timeout: STEP_TIMEOUT,
      then: step_done(cmd.session_id)
    )
    true
  }

  on cancel_inflight {
    let pending = inflight else { return }
    pending.cancel()
    inflight = null
    last_reply = "cancel_requested"
  }

  on reply step_done(id: req, session_id: int, res: Reply<str>) {
    let current = inflight else { return }
    if id != current { return }
    inflight = null
    last_reply = match res {
      Reply::Ok(text) => f"[{session_id}] {text}"
      Reply::Timeout => "err:timeout"
      Reply::Cancelled => "err:cancelled"
      Reply::Dead => "err:dead"
      Reply::Failed(_) => "err:failed"
    }
  }

  on down worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    let current = worker else { return }
    if dead != current { return }
    worker = null
    inflight = null
    if let ExitReason::Normal = reason { return }
    last_reply = "err:worker_down"
  }

  on status -> str => last_reply
}
```

### 分阶段实施矩阵与依赖边界

各阶段严格维持仓库无环依赖约束（`wings-lsp` 不依赖 IR/LLVM/VM；`wings-vm` 不依赖前端/Sema/IR/LLVM/`wings-compile`）：

| 阶段 | 对应里程碑 | 主要涉及 Crate | 当前状态与验收标准 |
|---|---|---|---|
| Phase 1 | `0.1-alpha` | 前端、编译器与运行时 | **已完成** — `fail` 发散 never 类型（`!`）可用于产生值的分支，并保留状态回滚与已发副作用 |
| Phase 2 | `0.1-beta` | 全编译链 + `wings-abi`、`wings-vm` | **已完成** — `enum` 精确 GC 根扫描、`match` 穷尽性检查（递归列表、或模式、守卫）、非空 `pid<Actor>` / 可空 `T?`（`if let`/`??`/`let ... else`）、`return`/`break`/`continue`、`req?` 与回调上下文，以及 `Reply<T>` / `ExitReason` |
| Phase 3 | M1 | `wings-source`、`wings-syntax`、`wings-sema`、`wings-compile`、`wings-lsp` | **已完成** — 多文件 `import` / `pub` 拓扑编译（含 `pub const`、`pub type`）、循环依赖与可见性检查，以及 `build-app` 多文件打包 |
| Phase 4 | M2 | 全编译链 + `wings-abi`、`wings-vm` | **已完成** — 参数化 `spawn` 边界记账、声明式 `supervisor` 树有界重启、跨 Actor `[T]`、Actor 内持久 `map<K, V>`、`bytes.slice`/`+` 与有界 `int` 位运算 |
