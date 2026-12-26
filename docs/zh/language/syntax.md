---
order: 1
---

# 基本语法

Wings 是静态类型语言。每个 Actor 独立管理状态，通过异步消息传递不可变的业务值。Actor 之间不共享可变内存，消息处理器也没有阻塞式 `receive` 或同步 `await`。

> **演进说明**：项目处于早期阶段，语法与内置库直接围绕清晰简洁的现代写法演进，不承诺保留早期过渡语法兼容。

## 表达式与语句

换行或 `;` 分隔语句；不带 `;` 的末尾表达式提供块的结果。单向 handler、循环体和没有最终 `else` 的 `if` 分支都要求结果为 `()`；要丢弃末尾表达式的值，在末尾写 `;`。支持不可变 `let` 与可变 `var` 绑定、对 `var` / `state` 的结构体字段路径更新、`if / else if / else`、`while`、管道 `x |> fn_call(arg)`（将 `x` 作为第一个参数）与复合赋值（`+=`、`-=`、`*=`、`/=`、`%=`）。

```wings
actor Greeter {
  on hello(name: str) -> str => f"Hello, {name}"
}
```

原始字符串保留反斜杠和引号。例如 `r#"{"line":"a\nb"}"#` 中的 `\n` 是反斜杠和字母 `n` 两个字符。若正文包含结束标记，在两端加上相同数量的 `#` 即可。

## 运算符优先级

从高到低为：一元 `!` / `-` > `* / %` > `+ -` > `<< >>` > `&` > `^` > `|` > 非链式比较（`== != < <= > >=`）> `&&` > `||` > `??` > `|>`。嵌套泛型闭合 `>>`（如 `map<int, pid<Worker>>`、`Reply<pid<Worker>>`）自动拆分解析。

## 保留字与内置名称

- **全局保留字**：`actor`、`struct`、`enum`、`const`、`type`、`pub`、`import`、`state`、`on`、`fn`、`let`、`var`、`if`、`else`、`while`、`for`、`in`、`match`、`return`、`break`、`continue`、`self`、`spawn`、`null`、`true`、`false`。这些词不能用作标识符。
- **上下文语法**：`reply` 与 `down` 仅在 `on reply <handler>`、`on down <handler>` 中作为修饰词，`service`（顶层声明）与 `impl`（Actor 声明头）用于声明与实现服务契约，`supervisor` / `strategy` / `max_restarts` / `within` / `child` / `restart` 仅在声明式监督语法位置生效，其他位置仍可作为标识符。`timeout:` 和 `then:` 是 `.ask` 的参数标签，不是全局保留字。`_` 用于丢弃值或匹配任意值，不创建绑定。
- **内置名称**：`int`、`bool`、`str`、`bytes`、`pid`、`req`、`map`、`Reply`、`ExitReason` 只在类型命名空间保留；`fail`、`gc`、`hostcall`、`hostcall_async` 是保留的函数名。这些词仍可作为值名称，例如 `let gc = 0` 不改变 `gc()` 调用的含义。`.ask`、`.tell`、`.send_after`、`.monitor`、`.cancel` 等方法名不全局保留。
