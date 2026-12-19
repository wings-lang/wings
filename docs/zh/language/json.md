---
order: 10
---

# JSON 文档

`json` 是不透明、不可变的文档类型。值以规范形式存储——无多余空白、最小化转义、重复对象键保留首次出现——因此两个 `json` 值的 `==` / `!=` 按规范文本逐字节比较（键的插入顺序与整数/浮点词法区别均参与比较），`.render()` 也能零成本地把规范文本导出为 `str`。

| 类型 | 说明 | 边界与语义 |
|---|---|---|
| `json` | 不可变规范 JSON 文档 | 单文档 `0..=64 KiB`，嵌套深度不超过 32；`i64` 范围内的整数保持整数形式，其余数值为 IEEE-754 浮点；非有限数值无法构造，解析时超出范围的数值被拒绝 |

## 解析与构造

```wings
if let config = json::parse(text) {
  if let port = config.get("port") {
    let number = port.as_int() ?? 8080
  }
}
let payload = json { name: "wings", tags: ["vm"], extra: null }
```

构造函数：`json::parse(text) -> json?`（非法输入返回 `null`）、`json::null()`、`json::bool(b)`、`json::int(i)`、`json::float(f)`（NaN 或无穷会触发故障）、`json::str(s)`、由 `[json]` 列表构造的 `json::array(items)`，以及 `json::object()`。

对象字面量最多支持 16 个互不重复的标识符键。值可以是 `json`、`str`、`bool`、`int`、`float`、`null` 或由这些值组成的数组字面量。动态键使用 `.set()`。`for item in doc` 按顺序遍历数组中的 `json` 元素，其他类型不执行循环体。遍历对象时使用 `doc.keys()`。

## 类型化字段

`examples/standard/codec.wings` 提供 `object_field`、`int_field`、`string_field`、`nullable_string` 和 `encode_string`。读取函数接收父文档、父路径和键，返回 `Decoded<T>`。例如 `int_field(profile, "$.profile", "id")` 分别报告 `$.profile.id: missing`、`$.profile.id: null` 或 `$.profile.id: expected int`。`nullable_string` 接受显式 `null`，但不接受缺字段。`examples/typed-codec.wings` 展示嵌套结构体往返，沿用文档大小和深度限制。

Apple M3 Pro 本机 release 微基准读取一个整数和一个字符串并重建对象，5 对交替批次，每批 2,000 次。校验版中位数 12.92 ms，手写成功路径 11.54 ms；开启 `transfer-probe` 时每次调用约 27.1 和 25.0 次原生分配，包含调用开销，不是 GC 对象数。

## 读取与更新

对至少 256 字节的对象，Actor 跟踪最近查询的两个大对象。累计扫描达到文档长度的一半后，下次查询尝试在配额内建立索引；无法建立时继续扫描。若可空 `int`、`float` 或 `bool` 只在本地读取存在标志和载荷，编译器可直接用寄存器保存，并将仅用于一次转换的 `get` 与转换合并。逃逸的结果保留原有表示。

`doc.get(key)` 与 `doc.at(index)` 返回 `json?`——键或下标不存在、或文档不是对应容器形状时返回 `null`。`doc.as_str()` / `.as_int()` / `.as_float()` / `.as_bool()` 返回可空标量（`as_int` 拒绝浮点词法数值，`as_float` 对整数做 widening）。`.len()` 统计对象或数组的条目数（其他类型为 0），`.kind()` 返回小整数标签（0 null、1 bool、2 int、3 float、4 string、5 array、6 object），`.keys()` 按插入顺序返回对象键的 `[str]` 列表（非对象返回空列表）。`doc.set(key, value)` 与 `doc.push(item)` 返回新文档——作用于不匹配的容器形状会触发故障。`.render()` 把规范文本导出为 `str`。

`json` 值与 `str` 一样可以跨越 actor 消息、回复与 `spawn` 边界。CLI JSON-RPC 边界不直接接受 `json` 参数：传入 `str` 并在 actor 内部解析。
