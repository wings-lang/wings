---
order: 10
---

# JSON 文档

`json` 是不透明、不可变的文档类型。值以规范形式存储——无多余空白、最小化转义、重复对象键保留首次出现——因此两个 `json` 值的 `==` / `!=` 按规范文本逐字节比较（键的插入顺序与整数/浮点词法区别均参与比较），`.render()` 也能零成本地把规范文本导出为 `str`。

| 类型 | 说明 | 边界与语义 |
|---|---|---|
| `json` | 不可变规范 JSON 文档 | 本地单文档 `0..=4 MiB`（`4,194,304` 字节），嵌套深度不超过 32；`i64` 范围内的整数保持整数形式，其余数值为 IEEE-754 浮点；非有限数值无法构造，解析时超出范围的数值被拒绝 |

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

`json::decode::<T>(text)` 返回 `Result<T, str>`，`json::encode(value)` 返回 `json` 文档。编译器为 `int`、`float`、`bool`、`str`、结构体、可空值和列表生成读写代码（直接或嵌套包含不透明类型时会被拒绝，防止解码绕过模块边界），不依赖运行时反射。单个类型最多展开 64 个节点，列表最多嵌套七层。

```wings
struct User { id: int, label: str? }
fn canonical(text: str) -> Result<str, str> {
  let user = json::decode::<User>(text)?
  Result::Ok(json::encode(user).render())
}
```

结构体按声明顺序读写，每个字段都必须存在，忽略额外字段。只有可空值接受显式 `null`。首个错误带完整路径，如 `$.users[1].id: expected int`；缺字段以 `: missing` 结尾。非法输入或文档嵌套过深返回 `invalid JSON`。沿用 JSON 的大小、数值和深度限制。堆配额用尽或编码超过上限触发受管故障，不作为字段错误返回。

`examples/standard/codec.wings` 提供 `object_field`、`int_field`、`string_field`、`nullable_string` 和 `encode_string`。读取函数接收父文档、父路径和键，返回 `Result<T, str>`。例如 `int_field(profile, "$.profile", "id")` 分别报告 `$.profile.id: missing`、`$.profile.id: null` 或 `$.profile.id: expected int`。`nullable_string` 接受显式 `null`，但不接受缺字段。`examples/typed-codec.wings` 用 `?` 直接返回首个字段错误及其完整路径，并展示嵌套结构体往返，沿用文档大小和深度限制。

本机 release 对照 `examples/typed-codec.wings` 的两种写法，以字面量 `{"profile":{"id":42,"label":"wings"}}` 为输入做往返。开启 `transfer-probe`，交替测 5 对，每批 2,000 次，自动版中位数 14.72 ms，手写版 14.60 ms。每次调用原生分配约 51.2 和 45.5 次，累计申请约 1,262 和 1,435 字节。两个进程的原生堆峰值均为 222,272 字节。这些数据含调用开销，不是 GC 对象数。

## 读取与更新

从 [standard/codec](../../../examples/standard/codec.wings) 导入 `is_null`、`is_array` 和 `is_object`，即可判断 `json` 值的类型，无需比较数字标签。对于对象，`doc.get(key) == null` 表示缺少这个键。`if let value = doc.get(key)` 匹配成功后，用 `is_null(value)` 判断字段值是否为显式的 JSON `null`。

对至少 256 字节的对象，Actor 跟踪最近查询的两个大对象。累计扫描达到文档长度的一半后，下次查询尝试在配额内建立索引；无法建立时继续扫描。若可空 `int`、`float` 或 `bool` 只在本地读取存在标志和载荷，编译器可直接用寄存器保存，并将仅用于一次转换的 `get` 与转换合并。逃逸的结果保留原有表示。

`doc.get(key)` 与 `doc.at(index)` 返回 `json?`——键或下标不存在、或文档不是对应容器形状时返回 `null`。`doc.as_str()` / `.as_int()` / `.as_float()` / `.as_bool()` 返回可空标量（`as_int` 拒绝浮点词法数值，`as_float` 对整数做 widening）。`.len()` 统计对象或数组的条目数（其他类型为 0），`.kind()` 返回小整数标签（0 null、1 bool、2 int、3 float、4 string、5 array、6 object），`.keys()` 按插入顺序返回对象键的 `[str]` 列表（非对象返回空列表）。`doc.set(key, value)` 与 `doc.push(item)` 返回新文档——作用于不匹配的容器形状会触发故障。`.render()` 把规范文本导出为 `str`。

`json` 值与 `str` 一样可以跨越 actor 消息、回复与 `spawn` 边界，受跨 Actor 消息字节预算约束（默认 64 KiB，可通过 `--message-bytes` 最高调至 4 MiB；见[配置与容量限制](../applications/limits.md)）。CLI JSON-RPC 与 HTTP 入口仍固定上限为 64 KiB，且不直接接受 `json` 参数：传入 `str` 并在 actor 内部解析。
