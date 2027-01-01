---
order: 2
---

# 数据类型

Wings 在生成原生代码前检查消息签名和值类型。

## 标量与文本

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `int` | 64 位有符号整数（`i64`） | 加/减/乘/取负/除法溢出或除零均触发受管失败，不静默回绕；支持位运算 `&`、`\|`、`^`、`<<`、`>>`（移位量须在 `0..64`，右移保留符号位，越界触发受管失败） |
| `duration` | 静态毫秒时长（底层 `i64`） | 字面量 `10ms`、`2s`、`1m`、`1h` 在编译期检查溢出；支持同类型 `+`、`-`、`==`、`!=`、`<`、`<=`、`>`、`>=`；显式转换使用 `duration::from_ms(ms)`、`duration::from_secs(s)` 与 `d.as_ms()`；`ask(timeout:)`、`send_after`、`hostcall`、`hostcall_async` 与监督 `within:` 均要求 `duration` |
| `size` | 静态字节容量（底层 `i64`） | 字面量 `64KiB`（`65,536` 字节）、`16MiB`（`16,777,216` 字节）在编译期检查溢出；支持同类型 `+`、`-`、`==`、`!=`、`<`、`<=`、`>`、`>=`；显式转换使用 `size::from_bytes(n)` 与 `s.as_bytes()`；与 `duration` 或 `int` 混用直接报类型错误 |
| `float` | 64 位 IEEE-754 浮点数（`f64`） | `+`、`-`、`*`、`/` 与比较遵循 IEEE 语义（除零得到无穷大，`0.0 / 0.0` 得到 `NaN`，不触发受管失败；`NaN != NaN` 为 `true`，`NaN == NaN` 及含 `NaN` 的有序比较均为 `false`，且 `-0.0 == 0.0`）；不支持 `%` 与位运算，禁止作为 `map` 键；字面量形如 `1.5`、`2e3`（小数点后必须有数字，指数部分必须有数字）；与 `int` 混合运算是类型错误——用 `i.to_float()` / `f.to_int()` 显式转换（后者遇 NaN、无穷大或越界值触发受管失败）；`float` 字面量与 `UPPER_SNAKE_CASE` 浮点常量可作为 match 模式并按 IEEE 相等比较（仍需兜底分支） |
| `bool` | 布尔值 `true` / `false` | 支持 `!`、短路 `&&` / `\|\|`、`==` / `!=` |
| `()` | 单元值 `()` | 单向 handler 和单元表达式的结果类型 |
| `str` | 不可变 UTF-8 字符串 | 单值 `0..=64 KiB`，支持字面量转义、插值 `f"..."`、`+` 拼接、内容相等比较、按 Unicode 标量值 `.len()` / `.at(i)`、`.byte_len()`（无拷贝返回 UTF-8 字节数）与左闭右开范围切片 `s[start..end]` / `s[..end]` / `s[start..]`（要求 `0 <= start <= end <= len`，按标量值 O(n) 扫描） |
| `json` | 不可变规范 JSON 文档 | 见 [JSON 文档](json.md) |

`text.trim()` 去掉两端的 Unicode 空白。`trim_start()` 只去掉开头的空白，`trim_end()` 只去掉末尾的空白。三者都保留中间的空白，对空字符串和全空白输入均返回 `""`。例如，`"  A B\n".trim_start()` 返回 `"A B\n"`。

`text.strip_prefix(prefix)` 和 `text.strip_suffix(suffix)` 返回 `str?`，只移除一次精确匹配的前缀或后缀，不转换大小写，也不做 Unicode 规范化。`"abab".strip_prefix("ab")` 返回 `"ab"`。未命中返回 `null`，空模式返回原字符串，匹配整个字符串时返回 `""`。

`text.contains(part)`、`text.starts_with(prefix)`、`text.ends_with(suffix)` 和 `text.index_of(part)` 均区分大小写，不做 Unicode 规范化；空模式始终匹配（`starts_with("")` / `ends_with("")` / `contains("")` 返回 `true`，`index_of("")` 返回 `0`）。`text.index_of(part)` 返回首次命中的零基 Unicode 标量下标（可直接用于 `s[start..end]` 切片），未命中返回 `null`。`text.split(separator)` 和 `text.replace(part, replacement)` 从左到右按 UTF-8 精确匹配，不重叠，也不做 Unicode 规范化。拆分保留空字段：`",a,,".split(",")` 返回 `["", "a", "", ""]`。替换值为空表示删除匹配项。这两个方法的分隔符或查找串为空、拆分超过 1,024 项或字符串结果超过 65,536 字节时，处理器失败。`text.to_lowercase()` 和 `text.to_uppercase()` 逐个转换 Unicode 标量，不依赖地区或上下文，一个标量可能展开为多个（如 `ß → SS`、`İ → i` 加 `U+0307`、`ΟΣ → οσ`），展开超过 65,536 字节时处理器失败。参见[标准库示例](../../../examples/stdlib.wings)。

`int::parse(text)` 和 `float::parse(text)` 分别返回 `int?`、`float?`，接受带可选正负号的十进制文本，浮点数也允许小数和指数。空输入、包含空白或分隔符、超过 1,024 个 UTF-8 字节、溢出或非有限值都返回 `null`。浮点下溢可能舍入为零。需要忽略两端空白时先调用 `text.trim()`。`.to_str()` 将数值转成不带地区分隔符的字符串。

`value.abs()`、`value.min(other)`、`value.max(other)` 和 `value.clamp(low, high)` 要求操作数为相同数值类型。`clamp` 包含上下界，允许上下界相等。上下界反向、操作数非有限或对最小整数取绝对值会使处理器失败。`min`、`max` 遇到相等值时保留接收者，包括正负零。对 `float`，`value.is_finite()` 在有限值（含正负零）时返回 `true`，在 NaN 或正负无穷时返回 `false`；`value.floor()`、`value.ceil()` 与 `value.round()` 对有限浮点数取整（遇 NaN 或无穷大触发受管失败，`round` 对半值远离零舍入），`value.sqrt()` 返回 `float?`（负数或非有限输入返回 `null`）。

`int::parse_radix(text, base)` 支持 2 到 36 进制，可选的 `+` 或 `-` 后面必须有符合该进制的 ASCII 数字或字母，字母不区分大小写。`int::parse_radix("-2A", 16)` 返回 `-42`。进制越界、数字缺失或非法、十六进制数带 `0x` 前缀、包含空白或分隔符、输入超过 1,024 字节或超出 64 位有符号整数范围时，均返回 `null`。

如果需要自行处理整数溢出，可用 `value.checked_add(other)` 或 `value.checked_mul(other)`。两者返回 `int?`，成功时返回精确结果，溢出时返回 `null`。普通整数 `+` 和 `*` 溢出仍会使处理器失败。

## 常量、别名与不透明类型

顶层 `[pub] const NAME [: T] = expr` 支持静态求值 `int`、`duration`、`size`、`float` 与 `bool` 表达式（拒绝循环依赖、溢出、除零与越界移位）。顶层 `[pub] type Alias = Target` 定义透明别名，在可存储性、可传输性与 Map 键类型校验时递归展开。

顶层 `[pub] opaque type ConnId = int`（或 `= str`）定义零额外分配的名义不透明类型（`opaque` 为上下文关键字，仅在 `opaque type` 位置生效）。不透明类型在定义模块内外均不能与底层类型或其他不透明类型隐式互换；仅定义模块内可用 `ConnId(raw)` 构造或 `.raw()` 拆箱，模块外须通过导出函数操作。支持同类型 `==` / `!=`、作为 `map` 键、放入 `struct` / `enum` 及跨 Actor 传递，禁止直接做算术运算、字符串拼接，也不能通过 `json::decode` / `json::encode` 绕过模块边界。不同模块的同名不透明类型互不相同，`import ... as` 别名不创建新类型。

```wings
pub type Timeout = duration
pub opaque type ConnId = int
pub const TIMEOUT: duration = 500ms
pub const BUFFER_CAP: size = 64KiB
```

`10ms`、`2s`、`1m`、`1h` 的静态类型为 `duration`，`64KiB`、`16MiB` 的静态类型为 `size`。两者在运行时均直接用 64 位整数表示、无额外包装开销，同时在编译期阻止 `500ms + 64KiB`、把 `size` 或裸 `int` 传给超时参数等单位误用。

[集合与字节](collections.md)
