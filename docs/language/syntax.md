---
order: 1
---

# Basic syntax

Wings is statically typed. Actors own their state and exchange immutable values through asynchronous messages. Actors never share mutable memory, and handlers never block on selective `receive` or synchronous `await`.

> **Evolution Note**: During `0.0.x`, syntax and built-ins evolve directly toward clarity and conciseness without retaining legacy transitional forms.

## Expressions and statements

Newlines or `;` separate statements. A final expression without `;` supplies the block's value. End it with `;` to discard the result in a `()` block, including a one-way handler, a loop body, or a branch of `if` without a final `else`. Supports immutable `let` and mutable `var` bindings, nested struct field updates on `var` / `state`, `if / else if / else`, `while`, pipe expressions `x |> fn_call(arg)` (pass `x` as the first argument), and compound assignment (`+=`, `-=`, `*=`, `/=`, `%=`).

```wings
actor Greeter {
  on hello(name: str) -> str => f"Hello, {name}"
}
```

Raw strings keep backslashes and quotes literally. For example, `r#"{"line":"a\nb"}"#` contains a backslash followed by `n`. Add matching `#` characters on both sides if the text contains the closing delimiter.

## Operator precedence

From tightest to loosest: unary `!` / `-` > `* / %` > `+ -` > `<< >>` > `&` > `^` > `|` > non-chaining comparisons (`== != < <= > >=`) > `&&` > `||` > `??` > `|>`. Nested generic angle brackets such as `map<int, pid<Worker>>` and `Reply<pid<Worker>>` split `>>` automatically.

## Reserved Words and Names

- **Hard keywords**: `actor`, `struct`, `enum`, `const`, `type`, `pub`, `import`, `state`, `on`, `fn`, `let`, `var`, `if`, `else`, `while`, `for`, `in`, `match`, `return`, `break`, `continue`, `self`, `spawn`, `null`, `true`, `false`. They cannot be identifiers.
- **Contextual syntax**: `reply` and `down` are modifiers in `on reply <handler>` and `on down <handler>`, `service` (top-level declaration) and `impl` (actor header) declare and implement actor service contracts, and `supervisor` / `strategy` / `max_restarts` / `within` / `child` / `restart` are contextual in supervisor declarations, while remaining valid identifiers elsewhere. `timeout:` and `then:` are labels in `.ask`, not global keywords. `_` is a discard or wildcard, not a binding.
- **Built-in names**: `int`, `bool`, `str`, `bytes`, `pid`, `req`, `map`, `Reply`, and `ExitReason` are reserved as type names; `fail`, `gc`, `hostcall`, and `hostcall_async` are reserved as function names. Such names can still be value bindings: `let gc = 0` does not change what `gc()` calls. Methods like `.ask`, `.tell`, `.send_after`, `.monitor`, and `.cancel` are not global keywords.
