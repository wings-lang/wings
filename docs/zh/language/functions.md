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

## 类型参数与字段约束

```wings
protocol HasId { id: int }
struct Job { id: int, label: str }
enum Boxed<T> { Value(T), Empty }
fn get_id<T: HasId>(item: T) -> int => item.id
fn wrap(job: Job) -> Boxed<int> => Boxed::<int>::Value(get_id::<Job>(job))
```

在文件顶层声明模板，调用函数、构造枚举和匹配模式时用 `::<T>` 指定类型。编译器在使用时检查具体实例。`protocol` 要求同文件的顶层结构体有同名同类型的字段。每个模板最多有 8 个类型参数，每个文件最多生成 96 个实例、展开 65,536 个词法单元，同时受已有的类型和函数数量限制。跨模块使用时导出具体类型的包装函数。

## 返回错误

```wings
fn check(value: int) -> Result<int, str> {
  if value < 0 { Result::Err("negative") } else { Result::Ok(value) }
}
fn increment(value: int) -> Result<int, str> => Result::Ok(check(value)? + 1)
```

`?` 只对操作数求值一次。遇到 `Ok` 取出值，遇到 `Err` 则从返回类型相同的函数或请求处理器提前返回。和 `fail` 不同，这是正常返回，会提交 Actor 状态。两种情况下，已发出的副作用都保留。没有对应返回类型时，显式写 `Result::<int, str>::Ok(value)`。

## 局部闭包

```wings
fn increase(delta: int) -> int {
  let plus = |value: int| capture(delta: int) -> int { value + delta }
  plus(41)
}
```

`capture` 取绑定时的值，无需捕获时可以省略。闭包仅能在非泛型函数或处理器中局部调用，不能返回、存储或作为值传递。异步[回复处理器](../actors/ask.md)单独捕获上下文。
