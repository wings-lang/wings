---
order: 10
---

# JSON documents

`json` is an opaque immutable document type. Values are stored in canonical form — whitespace-free, minimally escaped, duplicate object keys dropped after their first occurrence — so `==` / `!=` on two `json` values compares their canonical text exactly (key insertion order and the int/float lexeme distinction are significant), and `.render()` exposes the canonical text as a `str` at no conversion cost.

| Type | Description | Bounds & Semantics |
|---|---|---|
| `json` | Immutable canonical JSON document | `0..=64 KiB` per document, nesting depth up to 32; integers in `i64` range keep integer form, all other numbers are IEEE-754 floats; non-finite numbers cannot be constructed and out-of-range input numbers are rejected at parse |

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

`examples/standard/codec.wings` provides `object_field`, `int_field`, `string_field`, `nullable_string` and `encode_string`. Readers take the parent document, parent path and key, returning `Decoded<T>`. For example, `int_field(profile, "$.profile", "id")` distinguishes `$.profile.id: missing`, `$.profile.id: null` and `$.profile.id: expected int`. `nullable_string` accepts explicit `null`, not a missing field. `examples/typed-codec.wings` round-trips a nested record under the same size and depth limits.

On an Apple M3 Pro, a local release microbenchmark read an integer and a string and rebuilt the object. Across five alternating pairs of 2,000 calls, median time was 12.92 ms with validation versus 11.54 ms for a hand-written success path. With `transfer-probe`, native allocations averaged about 27.1 and 25.0 per call, including invocation overhead. These are not GC object counts.

## Access and update

For objects of at least 256 bytes the actor tracks the two most recently queried large objects. Once scans have covered half a document in total, the next lookup tries to build a quota-backed index; if unavailable it keeps scanning. When only the presence and payload of a nullable `int`, `float` or `bool` are read locally, the compiler can keep them in registers and fuse a single-use `get` with the conversion. Escaping results retain their normal representation.

`doc.get(key)` and `doc.at(index)` return `json?` — `null` when the key or index is absent or the document is the wrong container shape. `doc.as_str()` / `.as_int()` / `.as_float()` / `.as_bool()` return nullable primitives (`as_int` rejects float-lexeme numbers, `as_float` widens integers). `.len()` counts object or array entries (0 otherwise), `.kind()` reports a small integer tag (0 null, 1 bool, 2 int, 3 float, 4 string, 5 array, 6 object), and `.keys()` lists object keys in insertion order as `[str]` (empty for non-objects). `doc.set(key, value)` and `doc.push(item)` return new documents — either faults when applied to the wrong container shape. `.render()` yields the canonical text as `str`.

`json` values cross actor message, reply, and `spawn` boundaries like `str`. The CLI JSON-RPC boundary does not accept `json` arguments directly: pass `str` and parse inside the actor.
