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
