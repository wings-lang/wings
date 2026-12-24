---
order: 4
---

# 函数与递归

支持顶层 `fn` / `pub fn` 与 Actor 内 `fn`，只访问参数、局部绑定与其他 `fn`（不直接读写 `state`），支持直接递归与互递归。每次调用前校验剩余原生栈空间与执行步数预算，并维护跨帧精确 GC 根链。

## 递归函数

```wings
fn sum(n: int) -> int {
  if n <= 0 { 0 } else { n + sum(n - 1) }
}

actor Totals { on result -> int => sum(5) }
```

`result` 返回 `15`。递归深度取决于外部输入时，请限制输入范围或改用[循环](control-flow.md)。

## 默认值、具名参数与扩展方法

```wings
fn label(this: str, prefix: str = "#", suffix: str = "!") -> str => prefix + this + suffix
fn display(name: str) -> str => name.label(suffix: "?")
```

函数的位置实参写在具名实参之前。具名实参可任意排列。先求值接收者，再按书写顺序求值显式实参，各一次。未传入的默认值随后按声明顺序在调用点求值，仅限数字、布尔、字符串、字节或 `null` 字面量（源码至多 256 字节）。重复传参、未知参数和遗漏必填参数均报错。

第一个形参名为 `this` 且必填时，可用方法语法调用可见函数，包括显式导入的函数和别名。`name.label()` 等价于 `label(name)`。不支持重载，扩展方法不能覆盖接收者类型的内置方法。编辑器可跨文件跳转到函数和形参声明，重命名时同步更新方法名和参数标签。泛型函数支持具名参数但不支持默认值，消息处理器和内置方法仍使用位置实参。

## 类型参数与字段约束

```wings
protocol HasId { id: int }
struct Job { id: int, label: str }
enum Boxed<T> { Value(T), Empty }
fn get_id<T: HasId>(item: T) -> int => item.id
fn wrap(job: Job) -> Boxed<int> => Boxed::Value(get_id(item: job))
fn read(item: Boxed<int>) -> int => match item { Boxed::Value(id) => id, Boxed::Empty => 0 }
```

在文件顶层声明模板。函数调用和枚举构造从实参及预期结果类型推导类型参数，模式从匹配对象推导。无载荷的分支可用 `let item: Boxed<int> = Boxed::Empty` 提供上下文，也可写成 `Boxed::<int>::Empty`。推导有歧义时用 `::<T>` 显式指定。用 `pub fn`、`pub enum` 或 `pub protocol` 导出，在调用方用 `import "./jobs" { get_id }` 导入。`protocol` 要求顶层结构体有同名同类型的字段，结构体可以定义在调用模块。

编译器按模板来源和具体类型复用实例，导入别名不会产生新实例。每个模板最多有 16 个类型参数，每个文件限 96 个实例和 65,536 个展开词法单元，整个导入图限 384 个实例和 262,144 个词法单元。类型与函数数量上限仍然适用。`wings-lsp` 使用未保存的缓冲区更新受影响的导入图；重命名函数时保留 `::<T>`。

## 返回错误

```wings
fn check(value: int) -> Result<int, str> {
  if value < 0 { Result::Err("negative") } else { Result::Ok(value) }
}
fn describe(value: int) -> Result<str, str> => Result::Ok((check(value)?).to_str())
fn parse_label(text: str) -> str? => "id=" + (int::parse(text)?).to_str()
```

在返回 `U?` 的函数或请求处理器中，`value?` 解包 `T?`，遇到空值则正常返回 `null`，提交已有状态更新，跳过剩余代码。`Result`、可空值和 `Reply` 不能互相传播。`(value?).method()` 先传播再调用方法，`value?.method()` 则是可空链式访问。

`?` 只对 `Result<T, E>` 求值一次。遇到 `Ok` 取出类型为 `T` 的值，遇到 `Err` 则从返回 `Result<U, E>` 的函数或请求处理器提前返回。成功类型可以不同，错误类型必须完全相同，不隐式包装成可空值。和 `fail` 不同，这是正常返回，会提交 Actor 状态。两种情况下，已发出的副作用都保留。静默丢弃 `Result` 表达式语句会触发编译器告警 `W002`（可用 `let _ = ...` 显式忽略；`wings check --deny-warnings` 可在 CI 中拦截，`wings explain W002` 输出规则说明），`wings-lsp` 提供插入 `let _ =` 的快速修复，悬停提示会区分 `?` 与 `fail()`。没有对应返回类型时，显式写 `Result::<int, str>::Ok(value)`。

## 局部闭包

```wings
fn increase(delta: int) -> int {
  let plus = |value: int| capture(delta: int) -> int { value + delta }
  plus(41)
}
```

`capture` 取绑定时的值，无需捕获时可以省略。非泛型函数或处理器中的局部闭包可以直接调用，也可传给同步[集合操作](collections.md)。异步[回复处理器](../actors/ask.md)单独捕获上下文。

### 函数值

局部闭包无论是否带 `capture(...)` 子句，都是一等值，类型写作 `fn(T1, T2) -> R`：

```wings
fn apply(f: fn(int) -> int, value: int) -> int => f(value)

fn compute(delta: int, value: int) -> int {
  let inc = |x: int| -> int { x + 1 }
  let add = |x: int| capture(delta: int) -> int { x + delta }
  let alias = add
  apply(inc, value) + apply(add, value) + alias(value)
}
```

函数值可以作为函数参数传递、绑定到局部变量或别名、通过 `if` 或 `match` 选择，也可以被另一个局部闭包捕获。捕获值在绑定闭包时取快照，与直接调用一致。经函数值发起的调用与直接调用使用相同的步数与栈记账。闭包不能捕获与自身签名相同的函数值，请改用函数参数传递。函数值不能返回，也不能存入 Actor 状态、结构体、枚举、列表、Map、可空类型或消息；函数类型也不能嵌套在另一个函数类型中。函数类型写法仅用于非泛型函数的参数与局部绑定。

## 待评估的设计问题

**TODO：以下问题尚未排期，先评估是否需要扩展语言。**

- 返回闭包或将其存入 Actor 状态会延长捕获值的生命周期。允许这两种用法前，需明确同一 Actor 内如何追踪捕获值并计入内存配额。
- 评估 `protocol` 方法约束时，先找出仅靠字段约束和显式函数参数无法表达的泛型操作。方法约束不一定需要动态分发。
- 对错误类型不同的 `Result`，比较为 `?` 提供显式转换与现有 `match` 写法。传播 `Err` 仍应正常返回，不能变成处理器失败。
