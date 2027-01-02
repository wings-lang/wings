---
order: 8
---

# List、Map 与 Bytes

更新操作返回新值。请保留结果，或把结果赋回 `var` 或 `state`。

## 列表与映射

`[for value in [1, 2, 3] if value > 1 => value * 2]` 生成 `[4, 6]`。过滤条件可省略，也支持条件绑定链（如 `[for user in users if let score = user.score && score >= 60 => score]`）。结果元素类型由结果表达式或外层绑定标注（`let result: [int] = ...`）推导。输入只求值一次，按顺序执行映射，先构造临时逆序列表再恢复输出顺序。

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `[T]` | 不可变持久化泛型链表 | 支持标量、`str`、`bytes`、`struct`、`enum`、`T?` 及嵌套 `[[T]]`，提供 `[a, b, ..tail]`、`.is_empty()`、`.len()`（O(n) 遍历）、`[str].join(sep)`（O(元素数 + 输出字节数)，本地上限 4 MiB）、递归列表模式解构（`[]`、`[a, b, ..rest]`）与精确 GC 扫描；列表可存储 Actor 本地的 `req` 句柄；支持跨 Actor 消息、回复与 `spawn` 参数递归传输（默认上限 1,024 节点、深度 16、64 KiB 字节，可通过 `--message-nodes` 最高调至 262,144、`--message-bytes` 最高调至 4 MiB；`[int]` 走最多 64 元素的内联标量快路径，4 项及以上自动提升共享切片） |
| `map<K, V>` | 不可变持久化映射 | 本地单值上限 65,536 项 / 8 MiB；键限 `int`、`str`、`pid`/`pid<A>`，值不可为可空类型（允许 Actor 本地的 `req` 句柄）；支持 `#{ k: v }`、`.len()`、`.is_empty()`、`.keys()`、`.values()`、`.contains(k)`、`.get(k) -> V?`、`.set(k, v)`、`.remove(k)` 与快照遍历 `for (k, v) in m`；支持跨 Actor 消息、回复与 `spawn` 参数递归传输（顶层 Map 占 `1 + 2 × 项数` 个类型化节点，默认 1,024 节点 / 64 KiB 预算最多传递 511 项，可调高至 262,144 节点 / 4 MiB，深度上限 16；纯标量 `map<int, int>` 与 `map<int, bool>` 在保留节点预算和接收方准入的前提下 O(1) 共享不可变 HAMT 根，修改时按路径写时复制）；不支持 `==`/`!=` |

含[请求句柄](../actors/cancellation.md)的列表或 Map 只能在所属 Actor 内使用，不能通过消息、回复或 `spawn` 参数传递给其他 Actor。

`[value, ..xs]` 创建一个新列表，首项是 `value`，尾部共享原列表 `xs`。若 `xs` 是 `[1, 2]`，执行 `let ys = [3, ..xs]` 后，`ys` 是 `[3, 1, 2]`，`xs` 仍是 `[1, 2]`。若用 `var` 声明了 `xs`，可以写 `xs = [3, ..xs]` 将它重新绑定到新列表。

```wings
actor Visits {
  state counts: map<int, int> = #{}
  on visit(id: int) -> int {
    let next = (counts[id] ?? 0) + 1
    counts[id] = next
    next
  }
}
```

`entries[key]` 等价于 `entries.get(key)`，返回 `V?`。JSON 的 `doc["key"]` 和 `doc[index]` 分别调用 `get` 和 `at`，缺失返回 `null`，显式 JSON null 仍是文档。已知元素类型的列表用 `items[index]` 读取，`int` 下标从 0 开始，负数或越界返回 `null`。可空元素不会再次包装。接收者和下标从左到右各求值一次。链表访问走到目标位置即停，最坏耗时 O(n)，遍历时请用 `for`，避免反复按下标扫描。

对 `var` 或 `state` 声明的 Map（或以其为根的结构体字段路径，如 `cfg.counts[id]`），`counts[id] = next` 将根绑定更新为新 Map，`cfg.counts[id] ??= 0` 仅在缺键时初始化并返回 `()`。两种写法都会先对接收者路径和键各求值一次；`??=` 仅在缺键时求值右侧并写回，已有键不写回，旧快照保持不变。`??=` 不适用于普通可空变量，递增计数仍用 `counts[id] = (counts[id] ?? 0) + 1`。删除键仍用 `counts = counts.remove(id)`，不支持写入 `null` 或对下标使用复合赋值。

## 导入列表辅助函数

从 [standard/lists](../../../examples/standard/lists.wings) 导入 `reverse`、`take`、`drop` 和 `concat`。这些泛型函数都保留原列表。

```wings
import "./standard/lists" { reverse, take, drop, concat }

fn rotate<T>(items: [T], count: int) -> [T] {
  concat(drop(items, count), take(items, count))
}
```

`reverse(items)` 在线性时间内反转顺序。`take(items, count)` 返回前缀，`drop(items, count)` 共享剩余的尾部。两者都将负数视为零，到列表末尾即停止。`concat(left, right)` 按原顺序拼接，复用右侧链表，耗时与左侧列表长度成正比。

## 同步回调

```wings
fn sum_positive(items: [int]) -> int {
  items.filter(|item| item > 0).fold(0, |acc, item| acc + item)
}
```

内联闭包 `|item| expression` 自动推导参数和返回值类型，在调用处按值捕获。闭包不能修改捕获值、存入状态、通过消息传递或从外层函数返回。异步回复有独立的捕获规则。显式标注类型的具名局部闭包无论是否捕获值，都可在同一 Actor 内作为[函数值](functions.md)传递。

`items.map(transform)` 和 `items.filter(predicate)` 按输入顺序生成列表。`fold(initial, step)` 依次传入累加值和元素，映射快照则传入累加值、键和值。空集合返回初值。输入和初值各求值一次，保留循环抢占点。

`find`、`any` 和 `all` 从左到右判断。`find` 返回首个匹配值，未命中返回 `null`，匹配到 `null` 也会停止。`any` 遇到首个真值就停止，`all` 遇到首个假值就停止。空列表分别返回 `null`、`false` 和 `true`。

对 `[int]` 和 `[float]`，`sum()` 从零开始按输入顺序累加，规则与普通 `+` 相同。`min()` 和 `max()` 在空列表上返回 `null`，拒绝非有限浮点数。`items.len()` 按 O(n) 遍历计数（判空仍用 `is_empty()`）。对 `[str]`，`parts.join(sep)` 按 O(元素数 + 输出字节数) 拼接字符串，最多申请一个输出缓冲区（空表返回 `""`，单项原样返回，保留空项与空分隔符，超过 4 MiB 失败）。`table.keys()` 和 `table.values()` 返回当前快照的键或值列表（`values()` 保留重复值）。Map 遍历以及 `keys()` / `values()` 均不保证顺序。

`items.sort()` 对最多 256 个整数或有限浮点数稳定升序排列，返回新列表。相等值保持原顺序，包括正负零。超过上限或遇到非有限值会失败。自底向上归并耗时 O(n log n)，临时列表的活跃空间为 O(n)。各段和结果都受 Actor 堆配额约束，原快照不变。配额较小时可能在达到元素上限前失败。

`orders.filter(|order| order.paid).map(|order| order.price).sum()` 只遍历一次。仅直接取值、字面量和不会报错的简单大小判断等可融合。涉及函数调用、带溢出检查的运算或单独绑定的中间结果时仍分阶段执行，保留失败顺序。

以 `examples/collection-callbacks.wings` 中 `fused`、`staged` 和手写循环的逻辑处理同一组 16 个正整数字面量，本机 release 开启 `transfer-probe`，交替测 5 轮，每批 2,000 次，均返回 136。三者中位耗时分别为 7.24、8.89 和 7.51 ms，每次原生分配 2.016、2.079 和 2.016 次，进程原生堆峰值 44,704、44,720 和 44,704 字节。统计包含调用开销，不是 GC 对象计数。

## 待评估的设计问题

- **TODO：高阶集合。** `sort_by`、`group_by`、`flat_map` 和 Map 合并先在 Wings 包里验证重复出现的用例。明确排序稳定性、中间分配、键约束和重复键处理规则，结果不能依赖 Map 遍历顺序。

- **TODO：Map 比较与遍历。** 评估值类型可比较时如何支持 `==` 和 `!=`，比较结果不应依赖遍历顺序。另行评估需要稳定输出的应用是否需要显式有序遍历。
- **TODO：重复索引。** 反复按下标访问列表或对[字符串切片](types.md)可能使线性遍历变成平方级开销。将可索引的持久化序列、Unicode 标量索引分别与顺序遍历对照，计入索引构建时间和常驻内存。

## 分页整数

`examples/standard` 是可导入的 Wings 库。`packed(length)` 创建逻辑上全零的 `PackedArray`，`read_int(array, index)` 读取，`write_int(array, index, value)` 返回新值。索引从零开始，越界失败。每页 512 个大端 `int`，首次写入申请 4 KiB。内部映射及其旧版本不可变，受堆槽、配额和 GC 限制。

`examples/packed-array.wings` 在一个 Actor 内维护 10 万个整数，不提供逐项隔离。相同机器上按步长 7,919 循环更新全部元素，预热后 5 批中位数为 94.37 ms，顺序求和 0.56 ms。独立进程单批峰值 RSS 约 5.28 MiB。每次更新一个共享页，按页长估算每批写出 390.6 MiB 的页数据，不等于驻留内存。批量运行需提高步数和堆槽上限，例如 `--max-steps 50000000 --heap-records 1024`。

## 字节缓冲区

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `bytes` | 不可变字节序列 | 本地单值 `0..=4 MiB`（`4,194,304` 字节；源码字面量上限 64 KiB；跨 Actor 消息默认 64 KiB、最高可调至 4 MiB；hostcall 仍限 64 KiB），支持 `b"..."`、`bytes::fill(len, byte)`、`.len()`、`.at(i)`、`.set(i, byte)`、左闭右开范围切片 `buf[start..end]` / `buf[..end]` / `buf[start..]`（要求 `0 <= start <= end <= len`）、`bytes + bytes`，以及大端 `.i64_at(offset)` / `.set_i64(offset, value)` |

`bytes::fill(8, 0).set_i64(0, 42).i64_at(0)` 的结果是 `42`。

`data.contains(part)`、`data.starts_with(part)`、`data.ends_with(part)` 和 `data.index_of(part)` 逐字节精确比较，空模式总是匹配（`index_of(b"")` 返回 `0`，未命中返回 `null`）。`data.try_to_str()` 解码 UTF-8 并返回 `str?`：非法 UTF-8 返回 `null`（内存、预算或取消失败仍使处理器失败），合法空输入返回 `""`。`data.to_hex()` 输出小写十六进制，`bytes::from_hex(text)` 接受大小写十六进制数字对。`data.to_base64()` 和 `bytes::from_base64(text)` 使用标准字母表，要求补齐 `=`、填充位为零，不接受空白。`data.to_base64url()` 和 `bytes::from_base64url(text)` 使用 RFC 4648 第 5 节无填充 URL 安全 Base64（`-` / `_`，拒绝 `=`、`+`、`/`、空白与非零尾位）。

密码学摘要与认证方面，`data.sha256()` 返回 32 字节 FIPS 180-4 SHA-256 摘要，`data.hmac_sha256(key)` 返回 32 字节 RFC 2104 HMAC-SHA-256 认证标签（支持任意长度密钥），`left.ct_eq(right)` 在等长缓冲区上执行常量时间比较（长度不等直接返回 `false`）。三者均按 256 字节分块推进，支持协作式抢占与取消检查点。

编码 URL 组件时，`data.url_encode()` 仅保留 ASCII 字母、数字和 `-._~`。`bytes::url_decode(text)` 解码 `%HH`，保留 `+`。三种解码器都返回 `bytes?`：格式错误返回 `null`，空输入得到空字节序列，结果无需满足 UTF-8。输出超过 4 MiB 时在分配前失败。参见[编解码示例](../../../examples/stdlib.wings)和[配置与容量限制](../applications/limits.md)。

`let frame = <<b"WG", 4:u8, id:i64be, payload.len():u16be, payload:bytes>>` 把最多 16 段数据写入一个缓冲区。固定字节字面量 `b"..."` 按原字节写入，不加 `:bytes`；整数段必须显式标注宽度（`u8`、`u16be`、`u16le`、`u32be`、`u32le` 或 `i64be`），字面量或常量越界在编译期报错，运行时动态值越界触发受管故障，均不截断；`bytes` 复制字节序列（构造端不支持 `:bytes(n)`）。整帧不能超过 4 MiB 本地缓冲区上限。用 `for byte in frame` 顺序读取整数，或用[帧模式](patterns.md)提取字段。
