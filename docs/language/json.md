---
order: 10
---

# JSON documents

`json` is an opaque immutable document type. Values are stored in canonical form — whitespace-free, minimally escaped, duplicate object keys dropped after their first occurrence — so `==` / `!=` on two `json` values compares their canonical text exactly (key insertion order and the int/float lexeme distinction are significant), and `.render()` exposes the canonical text as a `str` at no conversion cost.

| Type | Description | Bounds & Semantics |
|---|---|---|
| `json` | Immutable canonical JSON document | `0..=4 MiB` (`4,194,304` bytes) per local document, nesting depth up to 32; integers in `i64` range keep integer form, all other numbers are IEEE-754 floats; non-finite numbers cannot be constructed and out-of-range input numbers are rejected at parse |

## Parse and build

```wings
if let config = json::parse(text) {
  if let port = config.get("port") {
    let number = port.as_int() ?? 8080
  }
}
let payload = json { name: "wings", tags: ["vm"], extra: null }
```

Constructors: `json::parse(text) -> json?` (returns `null` for invalid input), `json::null()`, `json::bool(b)`, `json::int(i)`, `json::float(f)` (faults for NaN or infinities), `json::str(s)`, `json::array(items)` from a `[json]` list, and `json::object()`.

An object literal accepts up to 16 distinct identifier keys. Values may be `json`, `str`, `bool`, `int`, `float`, `null` or array literals of these values. Use `.set()` for dynamic keys. `for item in doc` yields each `json` element of an array in order and makes zero iterations for other shapes. Iterate `doc.keys()` for objects.

## Typed fields

`json::decode::<T>(text)` returns `Result<T, str>`. `json::encode(value)` returns a `json` document. The compiler generates the reads and writes for `int`, `float`, `bool`, `str`, structs, nullable values and lists (opaque types are rejected directly and inside nested structs so decoding cannot bypass module boundaries). Each type may expand to 64 nodes, with up to seven nested lists. No runtime type registry is needed.

```wings
struct User { id: int, label: str? }
fn canonical(text: str) -> Result<str, str> {
  let user = json::decode::<User>(text)?
  Result::Ok(json::encode(user).render())
}
```

Struct fields are required, read and written in declaration order. Unknown fields are ignored. Only nullable values accept explicit `null`. The first error includes the full path, for example `$.users[1].id: expected int`; a missing key ends in `: missing`. Invalid input or excess document depth returns `invalid JSON`. The normal JSON size, numeric and depth limits apply. Exhausting a heap quota or exceeding an encoding limit is a managed fault, not a field error.

`examples/standard/codec.wings` provides `object_field`, `int_field`, `string_field`, `nullable_string` and `encode_string`. Readers take the parent document, parent path and key, returning `Result<T, str>`. For example, `int_field(profile, "$.profile", "id")` distinguishes `$.profile.id: missing`, `$.profile.id: null` and `$.profile.id: expected int`. `nullable_string` accepts explicit `null`, not a missing field. `examples/typed-codec.wings` uses `?` to return the first field error with its full path and round-trips a nested record under the same size and depth limits.

In a local release comparison of the two paths in `examples/typed-codec.wings`, both round-tripped `{"profile":{"id":42,"label":"wings"}}` from a literal. Across five alternating pairs of 2,000 calls with `transfer-probe`, median time was 14.72 ms generated and 14.60 ms manual. Native allocations averaged 51.2 and 45.5 per call, requesting 1,262 and 1,435 bytes respectively. Peak native heap was 222,272 bytes for both processes. These figures include invocation overhead and are not GC object counts.

## Access and update

Import `is_null`, `is_array` and `is_object` from [standard/codec](../../examples/standard/codec.wings) to test a `json` value without comparing numeric tags. For an object, `doc.get(key) == null` means the key is absent. If `if let value = doc.get(key)` succeeds, `is_null(value)` tests for an explicit JSON `null`.

For objects of at least 256 bytes the actor tracks the two most recently queried large objects. Once scans have covered half a document in total, the next lookup tries to build a quota-backed index; if unavailable it keeps scanning. When only the presence and payload of a nullable `int`, `float` or `bool` are read locally, the compiler can keep them in registers and fuse a single-use `get` with the conversion. Escaping results retain their normal representation.

`doc.get(key)` and `doc.at(index)` return `json?` — `null` when the key or index is absent or the document is the wrong container shape. `doc.as_str()` / `.as_int()` / `.as_float()` / `.as_bool()` return nullable primitives (`as_int` rejects float-lexeme numbers, `as_float` widens integers). `.len()` counts object or array entries (0 otherwise), `.kind()` reports a small integer tag (0 null, 1 bool, 2 int, 3 float, 4 string, 5 array, 6 object), and `.keys()` lists object keys in insertion order as `[str]` (empty for non-objects). `doc.set(key, value)` and `doc.push(item)` return new documents — either faults when applied to the wrong container shape. `.render()` yields the canonical text as `str`.

`json` values cross actor message, reply, and `spawn` boundaries like `str`, subject to the cross-actor message byte budget (default 64 KiB, configurable up to 4 MiB via `--message-bytes`; see [configuration and limits](../applications/limits.md)). The CLI JSON-RPC / HTTP ingress boundary stays capped at 64 KiB and does not accept `json` arguments directly: pass `str` and parse inside the actor.
