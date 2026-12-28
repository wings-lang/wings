import argparse
from contextlib import closing
import hashlib
from http.client import HTTPConnection
import json
import select
import time
from pathlib import Path
import subprocess
import tarfile
import tempfile

import aot_support as aot
import verify_http


def verify_scalar_gc(compiler, runtime, parent):
    source = parent / "scalar-gc.wings"
    source.write_text(
        "actor ScalarGc {\n"
        "  state count = 0\n"
        "  pub on tick -> int { gc(); count += 1; count }\n"
        "}\n"
    )
    artifact = parent / "scalar-gc"
    aot.command([compiler, "build", source, "-o", artifact])
    for mode in ("run", "serve"):
        args = [runtime, mode, "--trusted", artifact]
        if mode == "serve":
            args.extend(["--rpc", "tick"])
        result = aot.command(args, '{"message":"tick","args":[]}\n' * 2)
        if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": 1}, {"reply": 2}]:
            raise ValueError(f"scalar gc() replies differ in {mode}: {result.stdout}")


def verify_value_flow(compiler, runtime, parent):
    source = parent / "value-flow.wings"
    source.write_text('''
actor Flow {
    struct Pair { value: int, extra: int }
    state count = 0
    fn read(pair: Pair, width: int) -> int {
        var cursor = 0
        while cursor < width { cursor += 1 }
        if width == 1 { pair.value + cursor } else { pair.value + 9 }
    }
    fn first(data: bytes, offset: int) -> int {
        var cursor = 0
        while cursor < offset { cursor += 1 }
        data.at(offset) + cursor
    }
    pub on check(flag: bool, divisor: int) -> int {
        let pair = if flag { Pair(10, 1 / divisor) } else { Pair(20, 0) }
        let value = read(Pair(pair.value, 42), 1)
        let data = bytes::fill(16, 7)
        let original = first(data, 0)
        let next = data.set_i64(0, value)
        gc()
        data.at(0) + original + next.i64_at(0)
    }
    pub on frame(size: int) -> int {
        let data = bytes::fill(size, 1)
        if data.len() >= 9 { data.at(0) + data.i64_at(1) } else { -1 }
    }
    on wrong_buffer(size: int) -> int {
        let checked = bytes::fill(size, 1)
        let other = bytes::fill(8, 1)
        if checked.len() >= 9 { other.i64_at(1) } else { 0 }
    }
}
''')
    artifact = parent / "value-flow"
    aot.command([compiler, "build", source, "-o", artifact])
    messages = '{"message":"check","args":[true,1]}\n{"message":"check","args":[false,0]}\n'
    messages += '{"message":"frame","args":[8]}\n{"message":"frame","args":[9]}\n'
    for mode in ("run", "serve"):
        args = [runtime, mode, "--trusted", artifact]
        if mode == "serve":
            args.extend(["--rpc", "check,frame"])
        result = aot.command(args, messages)
        expected = [25, 35, -1, 1 + int.from_bytes(b'\x01' * 8, 'big')]
        if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": value} for value in expected]:
            raise ValueError(f"value flow replies differ in {mode}: {result.stdout}")
    failure = aot.command([runtime, "run", "--trusted", artifact], '{"message":"check","args":[true,0]}\n', 1)
    if failure.stdout or "division by zero" not in failure.stderr:
        raise ValueError(f"unused field evaluation changed: {failure}")
    failure = aot.command([runtime, "run", "--trusted", artifact], '{"message":"wrong_buffer","args":[9]}\n', 1)
    if failure.stdout or "invalid byte buffer" not in failure.stderr:
        raise ValueError(f"unrelated guard suppressed a bounds error: {failure}")
    source.write_text('''
actor Owned {
    state data = bytes::fill(4096, 0)
    fn read(input: bytes, offset: int) -> int {
        var cursor = 0
        while cursor < offset { cursor += 1 }
        input.at(offset) + cursor
    }
    on update -> int {
        let value = read(data, 0)
        data = data.set(0, value + 1)
        data.at(0)
    }
}
''')
    owned = parent / "owned"
    aot.command([compiler, "build", source, "-o", owned])
    result = aot.command([runtime, "run", "--trusted", owned, "--heap-records", "1"],
                         '{"message":"update","args":[]}\n' * 2)
    if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": 1}, {"reply": 2}]:
        raise ValueError(f"read-only call prevented state reuse: {result.stdout}")


def verify_list_cursor(compiler, runtime, parent):
    source = parent / "list-cursor.wings"
    source.write_text('''
actor ListCursor {
    pub on sum(items: [int]) -> int {
        let rest = match items { [] => items, [_, ..tail] => tail }
        var total = 0
        for value in [7, ..rest] {
            gc()
            if value == 0 { continue }
            if value < 0 { break }
            total += value
        }
        total
    }
}
''')
    artifact = parent / "list-cursor"
    aot.command([compiler, "build", source, "-o", artifact])
    cases = [([], 7), ([9, 2, 1], 10), ([9, 2, 0, 3, -1, 8], 12), (list(range(32)), 503)]
    requests = ''.join(json.dumps({"message": "sum", "args": [items]}) + '\n' for items, _ in cases)
    result = aot.command([runtime, "serve", "--trusted", artifact, "--rpc", "sum"], requests)
    if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": total} for _, total in cases]:
        raise ValueError(f"list iteration replies differ: {result.stdout}")


def verify_packed_values(compiler, runtime, parent):
    source = parent / "packed.wings"
    source.write_text(r'''
struct Point { x: int, y: int }
struct Cfg { counts: map<int, int> }
opaque type ConnId = int
opaque type Tag = str
protocol HasX { x: int }
enum Boxed<T> { Value(T), Empty }
fn get_x<T: HasX>(p: T) -> int => p.x
fn single<T>(item: T) -> [T] => [item]
fn pick<T>(value: T, fallback: T) -> T => value
fn checked(value: int) -> Result<int, str> {
    if value < 0 { Result::Err("bad") } else { Result::Ok(value) }
}
fn plus_one(value: int) -> Result<int, str> => Result::Ok(checked(value)? + 1)
fn pair(value: int) -> (Point, str) => (Point { x: value, y: 1 }, "ok")
actor Packed {
    state completed = 0
    on compute(value: int) -> int => value * 2
    on submit(delta: int) -> int {
        let pending = self.ask(compute(20), timeout: 5s, then: |id: req, delta: int, res: Reply<int>| {
            match res {
                Reply::Ok(value) => { completed = value + delta },
                _ => { completed = -1 }
            }
        })
        completed
    }
    on status -> int => completed
    pub on extend -> str {
        let item = json::str("城市")
        let nested = json { id: 1 }
        let base = json::array([json::int(7)])
        let extended = base.push(item).push(nested).push(item)
        gc()
        extended.render()
    }
    pub on join -> int {
        let part = b"ab"
        let data = part + part + b"cd" + part
        gc()
        data.len() + data.at(4)
    }
    pub on propagate(value: int) -> int => match plus_one(value) {
        Result::<int, str>::Ok(number) => number,
        Result::<int, str>::Err(error) => error.len()
    }
    pub on generic -> int {
        let point = Point { x: 40, y: 1 }
        let item = Boxed::Value(get_x(point))
        let nums = single(1)
        let names = single::<str>("a")
        gc()
        let [number, .._] = nums else { return 0 }
        let [name, .._] = names else { return 0 }
        match item {
            Boxed::Value(value) => value + number + name.len(),
            Boxed::Empty => 0
        }
    }
    pub on generic_named -> int => pick(fallback: 2, value: 42)
    pub on labeled -> int {
        let values = ["a", "bb", "ccc"]
        var total = 0
        'outer: for i in 0..3 {
            for j in 0..3 {
                if i == 1 && j == 2 { continue 'outer }
                if i == 2 && j == 1 { break 'outer }
                total += (values[j] ?? "").len()
            }
            total += 10
        }
        gc()
        total + (values[0] ?? "").len()
    }
    pub on closure -> int {
        var delta = 1
        let plus = |value: int| capture(delta: int) -> int { value + delta }
        delta = 50
        let values = [for value in [1, 2, 3] if value > 1 => plus(value)]
        let parsed = [for text in ["bad", "50", "70", "0", "90"] if let score = int::parse(text) && score >= 60 && 120 / score > 0 => score]
        gc()
        var total = 0
        for value in values { total = total * 10 + value }
        for score in parsed { total = total * 100 + score }
        total
    }
    pub on lookup(key: int) -> int {
        let data = #{ 1: 42 }
        data.get(key) ?? (84 / (key - 1))
    }
    fn next_key(n: int) -> int => n
    pub on map_init() -> int {
        var cfg = Cfg { counts: #{} }
        var key_evals = 0
        cfg.counts[next_key(7)] ??= 10
        let snap = cfg.counts
        cfg.counts[7] ??= fail("must short-circuit when key exists")
        cfg.counts[8] ??= 20
        cfg.counts[8] = 25
        key_evals += (snap[7] ?? 0) + (snap[8] ?? 0) + (cfg.counts[7] ?? 0) + (cfg.counts[8] ?? 0)
        key_evals
    }
    pub on opaque_ids() -> int {
        var table: map<ConnId, Tag> = #{}
        let c1 = ConnId(10)
        let c2 = ConnId(20)
        table[c1] = Tag("alpha")
        table[c2] ??= Tag("beta")
        let same = c1 == ConnId(10) && c1 != c2
        let s = table[c1]
        if same {
            if let tag = s {
                c1.raw() + c2.raw() + tag.raw().len()
            } else {
                0
            }
        } else {
            0
        }
    }
    pub on tuple -> int {
        let (point, label) = pair(39)
        gc()
        let Point { x, y: offset } = point
        x + offset + label.len()
    }
    pub on match_p1(x: int) -> int {
        let opt: int? = if x >= 0 { x } else { null }
        let cur = opt && cur < 200 else { return -99 }
        let p = (Point { x: cur, y: 2 }, cur)
        match p {
            (Point { x: ..10, y }, _) => y * 10 + cur
            (Point { x: 10..=50, .. }, 10..=50) => cur + 100
            (Point { x: 51.., .. }, _) => cur + 1000
            _ => -1
        }
    }
    pub on read(code: int) -> int {
        let packet = <<4:u8, code:i64be, b"abc">>
        let <<4:u8, id:i64be, data:bytes>> = packet else { return -1 }
        var total = id
        for byte in data {
            if byte == 98 { continue }
            total += byte
        }
        let doc = json { values: [1, 2, 3], key: total, empty: null }
        let values = doc.get("values") else { return -2 }
        for value in values { total += value.as_int() ?? 0 }
        gc()
        total + (doc.get("key")?.as_int() ?? -3)
    }
    pub on short -> int => match <<1:u8>> { <<1:u8, id:i64be>> => id, _ => 7 }
    pub on empty -> int => match <<1:u8>> { <<1:u8, tail:bytes>> => tail.len(), _ => 7 }
    pub on raw -> str => r#"{"hello":"world"}"#
    pub on absent -> int => json::parse("bad")?.get("key")?.as_int() ?? 42
    pub on unicode -> int {
        let doc = json { 城市: "杭州" }
        doc.render().len() + (doc.get("城市")?.as_str()?.len() ?? 0)
    }
}
''')
    artifact = parent / "packed"
    aot.command([compiler, "build", source, "-o", artifact])
    cases = [("lookup", [1], 42), ("lookup", [3], 42), ("map_init", [], 45), ("opaque_ids", [], 35),
             ("extend", [], {"string": '[7,"城市",{"id":1},"城市"]'}), ("join", [], 107),
             ("propagate", [41], 42), ("propagate", [-1], 3), ("generic", [], 42), ("generic_named", [], 42), ("labeled", [], 21), ("closure", [], 347090),
             ("tuple", [], 42), ("match_p1", [-1], -99), ("match_p1", [5], 25), ("match_p1", [25], 125), ("match_p1", [60], 1060), ("match_p1", [250], -99), ("read", [-2], 394), ("short", [], 7), ("empty", [], 0),
             ("raw", [], {"string": '{"hello":"world"}'}), ("absent", [], 42), ("unicode", [], 13)]
    requests = ''.join(json.dumps({"message": name, "args": args}) + '\n' for name, args, _ in cases)
    rpc_names = ",".join(dict.fromkeys(name for name, _, _ in cases))
    result = aot.command([runtime, "serve", "--trusted", artifact, "--rpc", rpc_names], requests)
    if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": value} for _, _, value in cases]:
        raise ValueError(f"packed values differ: {result.stdout}")


def verify_byte_frames(compiler, runtime, parent):
    source = parent / "byte-frames.wings"
    source.write_text('''
const HEADER_LEN = 4
const VERSION = 1

enum Opcode: u8 {
    Text = 1,
    Close = 8,
    Ping = 9,
}

enum Decode {
    TooLarge,
    Frame(int, bytes, bytes),
    NeedMore,
}

actor Frames {
    fn decode_one(buf: bytes) -> Decode {
        match buf {
            <<len:u32be, _:bytes>> if len > 4096 => Decode::TooLarge
            <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> => Decode::Frame(kind, body, rest)
            _ => Decode::NeedMore
        }
    }

    fn format_decode(dec: Decode) -> str {
        match dec {
            Decode::TooLarge => "too_large"
            Decode::NeedMore => "need_more"
            Decode::Frame(kind, body, rest) => f"ok:{kind}:{body.to_hex()}:{rest.to_hex()}"
        }
    }

    pub on encode_widths -> str {
        let frame = <<b"WG", 127:u8, 4660:u16be, 4660:u16le, 16909060:u32be, 16909060:u32le, -2:i64be, b"AB">>
        frame.to_hex()
    }

    pub on decode_widths(hex: str) -> str {
        let raw = bytes::from_hex(hex) else { return "bad_hex" }
        let <<b"WG", a:u8, b:u16be, c:u16le, d:u32be, e:u32le, f:i64be, tail:bytes>> = raw else { return "mismatch" }
        f"{a},{b},{c},{d},{e},{f},{tail.to_hex()}"
    }

    pub on prefix_route(raw: str) -> str {
        match raw.bytes() {
            <<b"GET /events ", rest:bytes>> => f"events:{rest.len()}"
            <<b"GET /health ", _:bytes>> => "health"
            <<b"WG">> => "exact_wg"
            _ => "not_found"
        }
    }

    pub on decode_match(hex: str) -> str {
        let buf = bytes::from_hex(hex) else { return "bad_hex" }
        format_decode(decode_one(buf))
    }

    pub on decode_if_let(hex: str) -> str {
        let buf = bytes::from_hex(hex) else { return "bad_hex" }
        if let <<len:u32be, _:bytes>> = buf && len > 4096 {
            "too_large"
        } else if let <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> = buf {
            f"ok:{kind}:{body.to_hex()}:{rest.to_hex()}"
        } else {
            "need_more"
        }
    }

    pub on decode_let_else(hex: str) -> str {
        let buf = bytes::from_hex(hex) else { return "bad_hex" }
        let <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> = buf else { return "need_more" }
        if len > 4096 { return "too_large" }
        f"ok:{kind}:{body.to_hex()}:{rest.to_hex()}"
    }

    pub on byte_by_byte(hex: str) -> str {
        let full = bytes::from_hex(hex) else { return "bad_hex" }
        var acc = b""
        var i = 0
        var seen_need_more = 0
        while i < full.len() {
            acc = acc + full[i..i + 1]
            match decode_one(acc) {
                Decode::NeedMore => { seen_need_more += 1 }
                Decode::TooLarge => { return "too_large" }
                Decode::Frame(kind, body, rest) => {
                    return f"after:{seen_need_more}:{kind}:{body.to_hex()}:{rest.to_hex()}"
                }
            }
            i += 1
        }
        f"incomplete:{seen_need_more}"
    }

    pub on signed_len(hex: str) -> str {
        let buf = bytes::from_hex(hex) else { return "bad_hex" }
        match buf {
            <<len:i64be, body:bytes(len), rest:bytes>> => f"ok:{body.to_hex()}:{rest.to_hex()}"
            _ => "no_match"
        }
    }

    pub on const_len(hex: str) -> str {
        let buf = bytes::from_hex(hex) else { return "bad_hex" }
        let <<hdr:bytes(HEADER_LEN), rest:bytes>> = buf else { return "no_match" }
        f"{hdr.to_hex()}:{rest.to_hex()}"
    }

    on dynamic_pack_oob(val: int, kind: int) -> bytes {
        if kind == 0 { <<val:u8>> }
        else if kind == 1 { <<val:u16be>> }
        else if kind == 2 { <<val:u16le>> }
        else if kind == 3 { <<val:u32be>> }
        else { <<val:u32le>> }
    }

    pub on encode_frame(kind: int, hex_body: str) -> str {
        let body = bytes::from_hex(hex_body) else { return "bad_hex" }
        let frame = <<body.len():u32be, kind:u8, body:bytes>>
        frame.to_hex()
    }

    pub on encode_proto(hex_body: str) -> str {
        let body = bytes::from_hex(hex_body) else { return "bad_hex" }
        let frame = <<b"WG", VERSION:u8, Opcode::Text:Opcode, body.len():u16be, body:bytes>>
        frame.to_hex()
    }

    pub on decode_proto(hex: str) -> str {
        let frame = bytes::from_hex(hex) else { return "bad_hex" }
        let <<b"WG", VERSION:u8, op:Opcode, len:u16be, _:bytes(len)>> = frame else { return "none" }
        match op {
            Opcode::Text => "text"
            Opcode::Close => "close"
            Opcode::Ping => "ping"
        }
    }
}
''')
    artifact = parent / "byte-frames"
    aot.command([compiler, "build", source, "-o", artifact])
    expected_wire = "57477f123434120102030404030201fffffffffffffffe4142"
    cases = [
        ("encode_widths", [], {"string": expected_wire}),
        ("decode_widths", [expected_wire], {"string": "127,4660,4660,16909060,16909060,-2,4142"}),
        ("decode_widths", ["5748"], {"string": "mismatch"}),
        ("prefix_route", ["GET /events HTTP/1.1"], {"string": "events:8"}),
        ("prefix_route", ["GET /events2 HTTP/1.1"], {"string": "not_found"}),
        ("prefix_route", ["GET /health HTTP/1.1"], {"string": "health"}),
        ("prefix_route", ["WG"], {"string": "exact_wg"}),
        ("prefix_route", ["WG!"], {"string": "not_found"}),
        ("encode_frame", [1, "4142"], {"string": "00000002014142"}),
        # P0 acceptance table:
        ("decode_match", ["00001001"], {"string": "too_large"}),
        ("decode_match", ["0000000002"], {"string": "ok:2::"}),
        ("decode_match", ["000000020141"], {"string": "need_more"}),
        ("decode_match", ["00000002014142"], {"string": "ok:1:4142:"}),
        ("decode_match", ["0000000101410000000002"], {"string": "ok:1:41:0000000002"}),
        ("decode_match", ["0000000101410000"], {"string": "ok:1:41:0000"}),
        # Same table through if let:
        ("decode_if_let", ["00001001"], {"string": "too_large"}),
        ("decode_if_let", ["0000000002"], {"string": "ok:2::"}),
        ("decode_if_let", ["000000020141"], {"string": "need_more"}),
        ("decode_if_let", ["0000000101410000000002"], {"string": "ok:1:41:0000000002"}),
        ("decode_if_let", ["0000000101410000"], {"string": "ok:1:41:0000"}),
        # Same table through let ... else:
        ("decode_let_else", ["0000000002"], {"string": "ok:2::"}),
        ("decode_let_else", ["000000020141"], {"string": "need_more"}),
        ("decode_let_else", ["0000000101410000000002"], {"string": "ok:1:41:0000000002"}),
        ("decode_let_else", ["0000000101410000"], {"string": "ok:1:41:0000"}),
        # Byte-by-byte fragmentation:
        ("byte_by_byte", ["00000002014142"], {"string": "after:6:1:4142:"}),
        ("byte_by_byte", ["000000020141"], {"string": "incomplete:6"}),
        # Signed i64be length edge cases: -1 and i64::MAX must not overflow or fault:
        ("signed_len", ["ffffffffffffffff4142"], {"string": "no_match"}),
        ("signed_len", ["7fffffffffffffff4142"], {"string": "no_match"}),
        ("signed_len", ["0000000000000002414243"], {"string": "ok:4142:43"}),
        # Top-level const length:
        ("const_len", ["0102030405"], {"string": "01020304:05"}),
        ("const_len", ["010203"], {"string": "no_match"}),
        # Protocol enum & const pattern:
        ("encode_proto", ["41"], {"string": "57470101000141"}),
        ("decode_proto", ["57470101000141"], {"string": "text"}),
        ("decode_proto", ["574701080000"], {"string": "close"}),
        ("decode_proto", ["574701090000"], {"string": "ping"}),
        # Bad version, unknown opcode, and length mismatch all take else without faulting:
        ("decode_proto", ["57470201000141"], {"string": "none"}),
        ("decode_proto", ["574701ff000141"], {"string": "none"}),
        ("decode_proto", ["57470101000241"], {"string": "none"}),
    ]
    requests = ''.join(json.dumps({"message": name, "args": args}) + '\n' for name, args, _ in cases)
    rpc_names = ",".join(dict.fromkeys(name for name, _, _ in cases))
    result = aot.command([runtime, "serve", "--trusted", artifact, "--rpc", rpc_names], requests)
    if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": value} for _, _, value in cases]:
        raise ValueError(f"byte frame replies differ: {result.stdout}")
    # Dynamic out-of-range pack values must trigger managed fault without truncation.
    for val, kind in [(-1, 0), (256, 0), (-1, 1), (65536, 1), (65536, 2), (-1, 3), (1 << 32, 3), (1 << 32, 4)]:
        failure = aot.command(
            [runtime, "run", "--trusted", artifact],
            json.dumps({"message": "dynamic_pack_oob", "args": [val, kind]}) + "\n",
            1,
        )
        if failure.stdout or "invalid byte buffer" not in failure.stderr:
            raise ValueError(f"dynamic pack oob ({val}, {kind}) did not fail cleanly: {failure}")


def verify_module_identities(compiler, runtime, parent):
    project = parent / "clients"
    aot.command([compiler, "init", project])
    for library, value in [("cache", 17), ("search", 25)]:
        directory = parent / library
        aot.command([compiler, "init", directory, "--lib"])
        (directory / "src/lib.wings").write_text('pub import "./client" { Client }\n')
        (directory / "src/client.wings").write_text('''
struct Helper { value: int }
fn read() -> int {
    let helper = Helper { value: VALUE }
    helper.value
}
pub actor Client {
    pub on get -> int => read()
    pub on notify { self.send_after(1ms, received) }
    on received {}
}
'''.replace("VALUE", str(value)))
        aot.command([compiler, "add", library, f"../{library}"], cwd=project)
    (project / "src/main.wings").write_text('''
pub import "@cache" { Client as CacheClient }
pub import "@search" { Client as SearchClient }
import "@cache" { Client as Hidden }
actor Main {
    state cache: pid<CacheClient>? = null
    state search: pid<SearchClient>? = null
    pub on start -> int {
        cache = spawn CacheClient()
        search = spawn SearchClient()
        1
    }
    pub on hidden_pub -> int => 99
    on private_only -> int => 100
    pub on caches(key: int) -> pid<CacheClient>? => cache
    pub on searches(key: int) -> pid<SearchClient>? => search
}
''')
    path = project / "wings.json"
    manifest = json.loads(path.read_text())
    manifest.pop("rpc", None)
    path.write_text(json.dumps(manifest))
    bundle = parent / "client-bundle"
    aot.command([compiler, "build-app", project, "-o", bundle])
    for lookup, name, expected in [("caches", "CacheClient", 17), ("searches", "SearchClient", 25)]:
        with verify_http.serve(runtime, bundle, 8, route=f"{lookup}:{name}:get", rpc="start") as address, \
                closing(HTTPConnection(address, timeout=3)) as client:
            verify_http.post(client, "/start", [])
            reply = verify_http.post(client, f"/{lookup}/1/get", [])
            if reply != expected:
                raise ValueError(f"{name} replied {reply!r}, expected {expected}")
    for name in ("Client", "Hidden", "SearchClient"):
        aot.command([runtime, "serve", "--trusted", bundle, "--http", "127.0.0.1:0",
                     "--http-route", f"caches:{name}:get"], expected=1)
    path = project / "wings.json"
    manifest = json.loads(path.read_text())
    manifest["http_route"] = "caches:CacheClient:get"
    manifest["rpc"] = ["start"]
    path.write_text(json.dumps(manifest))
    restricted = parent / "restricted-bundle"
    aot.command([compiler, "build-app", project, "-o", restricted])
    with verify_http.serve(runtime, restricted, 8) as address, closing(HTTPConnection(address, timeout=3)) as client:
        verify_http.post(client, "/start", [])
        verify_http.post(client, "/hidden_pub", [], 404)
        verify_http.post(client, "/private_only", [], 404)
        if verify_http.post(client, "/caches/1/get", []) != 17:
            raise ValueError("compiled route did not select CacheClient")
        verify_http.post(client, "/searches/1/get", [], 404)
    denied_rpc = aot.command([runtime, "serve", "--trusted", restricted, "--http", "127.0.0.1:0",
                              "--rpc", "hidden_pub"], expected=1)
    if "exceeds" not in denied_rpc.stderr:
        raise ValueError(denied_rpc.stderr)
    denied_private = aot.command([runtime, "serve", "--trusted", bundle, "--http", "127.0.0.1:0",
                                  "--rpc", "private_only"], expected=1)
    if "pub on" not in denied_private.stderr:
        raise ValueError(denied_private.stderr)
    denied = aot.command([runtime, "serve", "--trusted", restricted, "--http", "127.0.0.1:0",
                          "--http-route", "searches:SearchClient:get"], expected=1)
    if "exceeds" not in denied.stderr:
        raise ValueError(denied.stderr)


def verify_fault_call_stack(compiler, runtime, parent):
    source = parent / "fault-call-stack.wings"
    source.write_text(
        "actor FaultCallStack {\n"
        "  fn inner(d: int) -> int {\n"
        "    var x = d\n"
        "    while x < 0 { x += 1 }\n"
        "    1 / x\n"
        "  }\n"
        "  fn middle(d: int) -> int {\n"
        "    let value = inner(d)\n"
        "    value + 1\n"
        "  }\n"
        "  pub on boom(d: int) -> int => middle(d)\n"
        "}\n"
    )
    artifact = parent / "fault-call-stack"
    aot.command([compiler, "build", source, "-o", artifact])
    with verify_http.serve(runtime, artifact, 8, rpc="boom", admin=True) as (address, admin_addr), \
            closing(HTTPConnection(address, timeout=3)) as client, \
            closing(HTTPConnection(admin_addr, timeout=3)) as admin_client:
        verify_http.post(client, "/boom", [0], 500)
        faults = verify_http.get(admin_client, "/faults")
        if not faults:
            raise ValueError("fault report was not recorded")
        fault = faults[0]
        frames = [(frame["function"], frame.get("source_line")) for frame in fault.get("call_stack", [])]
        expected = [("inner", 2), ("middle", 7), ("boom", 11)]
        if fault.get("handler") != "boom" or fault.get("source_line") != 11 or frames != expected:
            raise ValueError(f"unexpected fault call stack: {fault}")


def verify_standard(compiler, runtime, parent):
    examples = aot.ROOT / "examples"
    aot.command([compiler, "check", "--deny-warnings", examples / "standard"])
    for source in sorted(examples.glob("*.wings")):
        aot.command([compiler, "check", "--deny-warnings", source])
    private = parent / "private-template"
    aot.command([compiler, "init", private, "--lib"])
    library = private / "src/lib.wings"
    library.write_text('''struct Secret { id: int }
pub enum Boxed<T> { Item(T) }
pub fn expose() -> Boxed<Secret> => Boxed::<Secret>::Item(Secret { id: 1 })
''')
    if "M012" not in aot.command([compiler, "check", private], expected=1).stderr:
        raise ValueError("private payload escaped through an exported template")
    library.write_text("pub " + library.read_text())
    aot.command([compiler, "check", "--deny-warnings", private])

    suite = examples / "stdlib-tests.wings"
    aot.command([compiler, "fmt", "--check", suite])
    if "8 passed; 0 failed" not in aot.command([compiler, "test", suite]).stdout:
        raise ValueError("standard library tests did not run")
    failures = parent / "assertions.wings"
    failures.write_text('test "bad"{\nfalse // retained\n}\ntest "good"{true}\n')
    aot.command([compiler, "fmt", failures, "--check"], expected=1)
    aot.command([compiler, "fmt", failures])
    aot.command([compiler, "fmt", failures, "--check"])
    result = aot.command([compiler, "test", failures], expected=1)
    if ("// retained" not in failures.read_text() or 'assertions.wings:2:3: test "bad"' not in result.stderr
            or "1 passed; 1 failed" not in result.stdout):
        raise ValueError(f"test diagnostic or formatting mismatch: {result}")
    package = parent / "test-discovery"
    aot.command([compiler, "init", package])
    other = package / "src/extra.wings"
    other.write_text('test "other"{\n  assert_eq(2 + 3, 7)\n}\n')
    for subtree in ("target", "vendor", "dependency"):
        directory = package / subtree
        directory.mkdir()
        (directory / "skip.wings").write_text('test "ignored"{false}')
    (package / "dependency/wings.json").write_text("{}")
    dirty = aot.command([compiler, "fmt", "--check", package], expected=1)
    assert "extra.wings" in dirty.stderr, dirty
    aot.command([compiler, "fmt", package])
    aot.command([compiler, "fmt", "--check", package / "wings.json"])
    assert (package / "dependency/skip.wings").read_text() == 'test "ignored"{false}'
    result = aot.command([compiler, "test", package], expected=1)
    assert "1 passed; 1 failed" in result.stdout and "extra.wings:2:3" in result.stderr and "expected 7, got 5" in result.stderr, result
    result = aot.command([compiler, "test", "--filter", "counter increments", package])
    assert "1 passed; 0 failed" in result.stdout, result
    aot.command([compiler, "test", package, "--filter", "absent"], expected=1)
    other.write_text('actor Invalid { pub on run -> str => "" }\ntest "reject wrong return" { run_actor(Invalid) }\n')
    invalid = aot.command([compiler, "test", other], expected=1)
    assert "pub on run -> bool" in invalid.stderr, invalid
    exported = aot.command([compiler, "api", examples / "standard"]).stdout
    assert "fn registry_lookup<K, V>" in exported and "ValueTaken" in exported and "new_sharded_registry" not in exported, exported
    reference = aot.command([compiler, "api"]).stdout
    signatures = (
        "bytes::from_base64(str) -> bytes?", "str.trim() -> str",
        "str.trim_start() -> str", "str.trim_end() -> str",
        "str.strip_prefix(str) -> str?", "str.strip_suffix(str) -> str?",
        "int.checked_add(int) -> int?", "int.checked_mul(int) -> int?",
        "int::parse_radix(str, int) -> int?",
    )
    if not all(signature in reference for signature in signatures):
        raise ValueError("missing built-in API signatures")

    def check(name, cases, source=None):
        artifact = parent / name
        aot.command([compiler, "build", source or examples / f"{name}.wings", "-o", artifact])
        requests = "".join(json.dumps({"message": msg, "args": args}) + "\n" for msg, args, _ in cases)
        rpc_names = ",".join(dict.fromkeys(msg for msg, _, _ in cases))
        result = aot.command([runtime, "serve", "--trusted", artifact, "--rpc", rpc_names, "--heap-records", "1024",
                              "--max-steps", "50000000"], requests)
        if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": value} for _, _, value in cases]:
            raise ValueError(f"{name}: {result.stdout}")

    check("stdlib", [("clean", ["\u3000Hello world\n"], {"string": "Hello world"}),
                     ("encode", ["a +"], {"string": "61202b:YSAr:a%20%2B"}),
                     ("decode", ["Ff", "AA==", "%2F+"], {"string": "ff002f2b"}),
                     ("decode", ["F", "", ""], {"string": "hex"}), ("decode", ["", "AB==", ""], {"string": "base64"}),
                     ("decode", ["", "", "%"], {"string": "url"}), ("size", [49152], 65536),
                     ("clean", ["\t\u00a0"], {"string": ""}), ("count", [" " * 255 + "界 b "], 3),
                     ("has", ["", ""], True), ("has", ["abc", "bC"], False),
                     ("fields", ["界ab界界c界", "界"], {"string": "[][ab][][c][]"}),
                     ("fields", ["", ","], {"string": "[]"}),
                     ("edit", ["aaaaa", "aa", "界"], {"string": "界界a"}),
                     ("lower", ["İßΣ"], {"string": "i\u0307ßσ"}),
                     ("lower", ["ΟΣ"], {"string": "οσ"}),
                     ("lower_literal", [], {"string": "οσ"}),
                     ("upper", ["ßé"], {"string": "SSÉ"}),
                     ("upper_literal", [], {"string": "SS"}),
                     ("min_dyn", [3], 3),
                     ("clamp_dyn", [1, 9], 5),
                     ("fclamp_dyn", [1.0, 9.0], {"string": "5.0"}),
                     ("fmin_zero", [0.0], {"string": "-0.0"}),
                     ("prefix_suffix", ["甲a乙", "甲", "乙"], True),
                     ("prefix_suffix", ["甲a乙", "", ""], True),
                     ("prefix_suffix", ["甲a乙", "a", "乙"], False),
                     ("str_pos", ["甲a", "a"], 1),
                     ("str_pos", ["甲a", ""], 0),
                     ("str_pos", ["甲a", "z"], -1),
                     ("bytes_pos", [{"bytes": list("甲a".encode("utf-8"))}, {"bytes": [ord("a")]}], 3),
                     ("bytes_pos", [{"bytes": list(b"abc")}, {"bytes": []}], 0),
                     ("bytes_pos", [{"bytes": list(b"abc")}, {"bytes": [ord("z")]}], -1),
                     ("byte_size", ["甲a"], 4),
                     ("try_utf8", [{"bytes": list("甲a".encode("utf-8"))}], {"string": "甲a"}),
                     ("try_utf8", [{"bytes": []}], {"string": ""}),
                     ("try_utf8", [{"bytes": [255, 254]}], {"string": "invalid"}),
                     ("finite_check", [1.0, 2.0], True),
                     ("finite_check", [0.0, 1.0], True),
                     ("finite_check", [1.0, 0.0], False),
                     ("finite_check", [0.0, 0.0], False),
                     ("join_words", [0, ","], {"string": ""}),
                     ("join_words", [1, ","], {"string": "only"}),
                     ("join_words", [2, ","], {"string": "a,,b"}),
                     ("join_words", [3, ""], {"string": "ab"}),
                     ("list_len", [[]], 0),
                     ("list_len", [[10, 20, 30]], 3),
                     ("map_ops", [True], 0),
                     ("map_ops", [False], 2),
                     ("integer", ["-9223372036854775808"], {"string": "-9223372036854775808"}),
                     ("integer", ["9223372036854775808"], {"string": "0"}),
                     ("decimal", ["+2.5e-1"], {"string": "0.25"}),
                     ("bounded", ["-12"], 10), ("limit", [0, 4, 4], 4),
                     ("ratio", ["NaN"], {"string": "0.2"}), ("ratio", ["-0.45"], {"string": "0.45"})])
    check("calendar", [("format", [-1], {"string": "1969-12-31T23:59:59.999Z"}),
                       ("format", [0], {"string": "1970-01-01T00:00:00.000Z"}),
                       ("date", [1900, 2, 29], {"string": "invalid"}),
                       ("date", [2000, 2, 29], {"string": "2000-02-29T00:00:00.000Z"}),
                       ("format", [253402300800000], {"string": "invalid"})])
    check("propagation", [("describe", ["-12"], {"string": "6"}),
                          ("describe", ["invalid"], {"string": "invalid number"}),
                          ("check", ["bad"], {"$tag": 1, "$p0": False, "$p1": {"string": "invalid number"}}),
                          ("count", [], 1), ("check", ["12"], {"$tag": 0, "$p0": True, "$p1": {"string": ""}}),
                          ("count", [], 12),
                          ("optional", ["invalid"], {"$present": False, "$value": 0}), ("count", [], 13),
                          ("optional", ["42"], {"$present": True, "$value": 5}), ("count", [], 24)])
    invalid = parent / "invalid-trim.wings"
    invalid.write_text('actor Invalid { on run -> str => "test".trim(1) }')
    if "T013" not in aot.command([compiler, "check", invalid], expected=1).stderr:
        raise ValueError("trim must reject unexpected arguments")
    invalid_join = parent / "invalid-join.wings"
    invalid_join.write_text('actor InvalidJoin { on run(nums: [int]) -> str => nums.join(",") }')
    if aot.command([compiler, "check", invalid_join], expected=1).returncode != 1:
        raise ValueError("[int].join must be rejected statically")
    stdlib_artifact = parent / "stdlib"
    for bad_msg in [
        '{"message":"clamp_dyn","args":[9,1]}\n',
        '{"message":"fclamp_dyn","args":[9.0,1.0]}\n',
    ]:
        fail_run = aot.command([runtime, "run", "--trusted", stdlib_artifact], bad_msg, 1)
        if fail_run.stdout:
            raise ValueError(f"reversed clamp bounds must fault: {fail_run}")
    check("subscripts", [("lookup", [7], {"string": "Ada"}), ("lookup", [8], {"string": "guest"}),
                         ("bump", [1], 1), ("bump", [1], 12), ("bump", [2], 1), ("ordered", [], 1297),
                         ("word", [1], {"string": "乙"}), ("word", [3], {"string": "missing"}),
                         ("number", [[1, 2, 3], -1], -1), ("number", [[], 0], -1),
                         ("number", [[1, 2, 3], 0], 1), ("number", [[1, 2, 3], 1], 2),
                         ("number", [list(range(64)), 63], 63), ("number", [[1], 2**63 - 1], -1),
                         ("lazy", [[10, 20, 30], 0], 1000), ("lazy", [[10, 20, 30], 2], 3000),
                         ("lazy", [[10, 20, 30], 3], -699), ("lazy", [[], 0], -699),
                         ("lazy", [[10, 20, 30], -1], -699), ("lazy", [[10, 20, 30], 2**63 - 1], -699),
                         ("once", [[5, 6], 1, True], 601), ("once", [[5, 6], 2, True], -99),
                         ("once", [[5, 6], -1, True], -99), ("once", [[5, 6], 1, False], 610),
                         ("once", [[], 0, False], -90),
                         ("maybe", [[10, 20], 1, {"$present": True, "$value": 9}], 20),
                         ("maybe", [[10, 20], 5, {"$present": True, "$value": 9}], 9),
                         ("maybe", [[10, 20], 5, {"$present": False, "$value": 0}], -5),
                         ("maybe", [[10, 20], -1, {"$present": True, "$value": 9}], 9),
                         ("maybe", [[], 0, {"$present": False, "$value": 0}], -5),
                         ("escape", [[4, 5], 1], 5), ("escape", [[4, 5], 7], -9),
                         ("escape", [[], 0], -9), ("escape", [[4, 5], -1], -9),
                         ("nested", [[10, 20, 30, 40, 50, 60, 70]], 10),
                         ("nested", [[5]], 5), ("nested", [[]], -1),
                         ("price", ['{"prices":[3,99]}', 1], 99), ("price", ['{"prices":[]}', 0], -1),
                         ("price", ['{}', 0], -2), ("price", ['!', 0], -3)])
    check("condition-chains", [("lookup", [1], 8), ("lookup", [2], -1), ("lookup", [3], -1),
                               ("lookup", [4], -1), ("collect", [[]], 0), ("collect", [[1, 0, 2, 99, 5]], 3),
                               ("collect", [[2, -1, 4]], 2), ("repeat", [[1, 2, 0, 1]], 2), ("repeat", [[1]], 1),
                               ("pick_if_let", [[10, 20], 1], 2001), ("pick_if_let", [[10, 20], -1], -9),
                               ("pick_if_let", [[10, 20], 2], -9), ("pick_if_let", [[], 0], -9),
                               ("pick_let_else", [[9, 4], 0, 1], 5), ("pick_let_else", [[4, 9], 0, 1], -1),
                               ("pick_let_else", [[9, 4], 0, 5], -1), ("pick_let_else", [[9, 4], -1, 1], -1)])
    check("collection-callbacks", [("pipeline", [[], 3], 0), ("pipeline", [[2, 3, -4], 5], 15),
                                   ("search", [[10, 4, 0]], 4), ("search", [[8, 9]], -1),
                                   ("empty", [[]], True), ("stats", [[]], 2100),
                                   ("stats", [[-4, 3, 2]], 261), ("decimal", [], 2.5),
                                   ("snapshot", [], {"string": "alpha13"}),
                                   ("paid", [], 5), ("fused", [[2, -1, 3]], 5), ("staged", [[2, -1, 3]], 5),
                                   ("sorted", [[]], {"int_list": []}), ("bounded", [256], 255),
                                   ("sorted", [[4, 1, 5, 2, 4, -8, 6]], {"int_list": [-8, 1, 2, 4, 4, 5, 6]}),
                                   ("stable", [], {"string": "-1.0,-0.0,0.0,0.0,1.0,"}),
                                   ("named", [], {"string": "271#7!"}),
                                   ("inline", [[], 3], 0), ("inline", [[2, 3, -4], 5], 15),
                                   ("captured", [], {"string": "!#1#2#3"}), ("weights", [], 50),
                                   ("direct", [[2, 3, -4], 5], 15), ("digits", [[1, 2, 3]], 123),
                                   ("entries", [], 50)])
    check("first-class-closures", [("pipeline", [5], 33), ("branch", [True, 5], 6),
                                   ("branch", [False, 5], 15), ("long_text", ["hello"], True),
                                   ("long_text", ["hi"], False), ("direct", [5], 25),
                                   ("callbacks", [[2, -1, 3], 10], 25),
                                   ("captured_value", [5, 10], 45),
                                   ("captured_value", [-5, 10], 15),
                                   ("choose_captured", [True, 5, 10], 15),
                                   ("choose_captured", [False, 5, 10], 50),
                                   ("last", [], 33)])
    check("packed-array", [("get", [99999], 0), ("add", [511, 2], 2), ("snapshot", [511, 3], 2),
                            ("add", [512, 4], 4), ("total", [], 7)])
    documents = ['{"profile":{"id":9223372036854775807,"label":null}}',
                 '{"profile":{"id":-9223372036854775808,"label":"ok"}}']
    checks = [(doc, doc) for doc in documents] + [
        ('null', '$: null'),
        ('[' * 32 + ']' * 32, '$: expected object'),
        ('[]', '$: expected object'),
        ('{}', '$.profile: missing'),
        ('{"profile":null}', '$.profile: null'),
        ('{"profile":[]}', '$.profile: expected object'),
        ('{"profile":{}}', '$.profile.id: missing'),
        ('{"profile":{"id":null}}', '$.profile.id: null'),
        ('{"profile":{"id":true,"label":false}}', '$.profile.id: expected int'),
        ('{"profile":{"id":1}}', '$.profile.label: missing'),
        ('{"profile":{"id":9223372036854775808}}', '$.profile.id: expected int'),
        ('{"profile":{"id":1,"label":1}}', '$.profile.label: expected str'),
        ('[' * 33 + ']' * 33, 'invalid JSON')]
    group = '{"users":[{"id":1,"label":null},{"id":2,"label":"ok"}],"active":true,"weight":1.5}'
    check("typed-codec", [(method, [doc], {"string": result})
                          for method in ("roundtrip", "automatic") for doc, result in checks] + [
        ("boundary", [], 7), ("scalar", ["null"], {"string": "null"}), ("scalar", ["42"], {"string": "42"}),
        ("arrays", ["[[1,2],[],[3]]"], {"string": "[[1,2],[],[3]]"}),
        ("arrays", ['[[1,2],[3,"bad"]]'], {"string": "$[1][1]: expected int"}),
        ("group", [group], {"string": group}),
        ("group", ['{"users":[{"id":1,"label":null},{"id":false}]}'],
         {"string": "$.users[1].id: expected int"})])
    document = '{"min":-9223372036854775808,"max":9223372036854775807,"none":null,"flag":false,"real":1.5}'
    check("json", [("store", [document], {"string": document}), ("number", ["missing"], -2),
                   ("number", ["none"], -1), ("number", ["real"], -1), ("number", ["min"], -(1 << 63)),
                   ("number", ["max"], (1 << 63) - 1), ("flag", ["flag"], False), ("flag", ["none"], True),
                   ("real", ["real"], 1.5), ("real", ["missing"], -2.0)])
    policy = parent / "window-policy.wings"
    (parent / "admission.wings").write_bytes((examples / "standard/admission.wings").read_bytes())
    policy.write_text('''import "./admission" { AskWindow, ask_window, try_admit, finish_ask }
actor WindowPolicy {
  state window: AskWindow = ask_window(2, 2)
  pub on issue(remaining: int, service: int) -> bool {
    let next = try_admit(window, remaining, service) else { return false }
    window = next
    true
  }
  pub on complete(success: bool) -> int {
    window = finish_ask(window, success)
    window.limit
  }
}
''')
    check("window-policy", [("issue", [10, 0], False), ("issue", [2, 2], True),
                            ("issue", [3, 2], False), ("issue", [4, 2], True), ("issue", [100, 1], False),
                            ("complete", [False], 1), ("issue", [100, 1], False), ("complete", [True], 2),
                            ("issue", [100, 1], True), ("complete", [True], 2)], policy)
    for name in ("request-scope", "ask-window"):
        bundle = parent / name
        aot.command([compiler, "build-app", examples / f"{name}.wings", "-o", bundle])
        verify_callbacks(runtime, bundle)


def verify_request_handles(compiler, runtime, parent):
    bundle = parent / "request-handles"
    aot.command([compiler, "build-app", aot.ROOT / "examples/request-handles.wings", "-o", bundle])
    with subprocess.Popen(
        [runtime, "serve", "--trusted", bundle, "--rpc", "start,cancel,status",
         "--workers", "1", "--max-steps", "50000000"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        start_new_session=True, preexec_fn=aot.limit_child,
    ) as child:
        try:
            deadline = time.monotonic() + 15

            def request(name, *args):
                print(json.dumps({"message": name, "args": args}), file=child.stdin, flush=True)
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([child.stdout], [], [], remaining)[0]:
                    raise TimeoutError("request-handles did not drain")
                return json.loads(child.stdout.readline())["reply"]

            def status():
                return request("status")["int_list"]

            def wait_phase(target):
                end = time.monotonic() + 5
                current = status()
                while time.monotonic() < end:
                    if current[0] == target:
                        return current
                    time.sleep(0.002)
                    current = status()
                raise ValueError(f"request-handles stayed in phase {current[0]}")

            if not request("start", 3, -1, 0):
                raise ValueError("request-handles success group was rejected")
            success = wait_phase(2)
            if success != [2, 0, 3, 3, 0, 0, 3, 0]:
                raise ValueError(f"request-handles success state: {success}")
            if not request("start", 3, 0, 0):
                raise ValueError("request-handles failure group was rejected")
            failure = wait_phase(3)
            if (failure[1:4] != [0, 3, 0] or not 0 <= failure[4] <= 2
                    or failure[5] != 1 or failure[6:8] != [0, 0]):
                raise ValueError(f"request-handles failure state: {failure}")
            if not request("start", 3, -1, 5000000):
                raise ValueError("request-handles held group was rejected")
            if not request("cancel"):
                raise ValueError("request-handles held group was not cancelled")
            cancelled = status()
            end = time.monotonic() + 5
            while time.monotonic() < end and (cancelled[0] != 4 or cancelled[4] != 3):
                time.sleep(0.002)
                cancelled = status()
            if cancelled != [4, 0, 3, 0, 3, 0, 0, 0]:
                raise ValueError(f"request-handles cancel state: {cancelled}")
            child.stdin.close()
            if child.wait(timeout=5):
                raise ValueError("request-handles failed to stop")
        finally:
            child.kill()
            child.wait()


def verify_keyed_requests(compiler, runtime, parent):
    example = aot.ROOT / "examples/request-all-keyed.wings"
    if "2 passed; 0 failed" not in aot.command([compiler, "test", example]).stdout:
        raise ValueError("keyed request tests did not run")
    bundle = parent / "request-all-keyed"
    aot.command([compiler, "build-app", example, "-o", bundle])
    with subprocess.Popen(
        [runtime, "serve", "--trusted", bundle,
         "--rpc", "configure,submit,cancel,status,value,collected,failed_key",
         "--workers", "1", "--max-steps", "1000000000"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        start_new_session=True, preexec_fn=aot.limit_child,
    ) as child:
        try:
            deadline = time.monotonic() + 20

            def request(name, *args):
                print(json.dumps({"message": name, "args": args}), file=child.stdin, flush=True)
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([child.stdout], [], [], remaining)[0]:
                    raise TimeoutError("request-all-keyed did not drain")
                return json.loads(child.stdout.readline())["reply"]

            def status():
                return request("status")["int_list"]

            def value(key):
                reply = request("value", key)
                return reply["$value"] if reply["$present"] else None

            def wait_status(predicate, label, timeout=5):
                end = time.monotonic() + timeout
                current = status()
                while time.monotonic() < end:
                    if predicate(current):
                        return current
                    time.sleep(0.002)
                    current = status()
                raise ValueError(f"request-all-keyed {label}: {current}")

            def wait_phase(target):
                return wait_status(lambda current: current[0] == target, f"stayed in phase {target}")

            if request("submit", [100, 200], -1, 100, 15000000) != 1:
                raise ValueError("request-all-keyed out-of-order group was rejected")
            mid = wait_status(lambda current: current[5] == 1, "did not complete key 200 first")
            if mid[0] != 1 or value(200) != 2001 or value(100) is not None:
                raise ValueError(f"request-all-keyed out-of-order state: {mid}")
            done = wait_phase(2)
            if done[10] != 0 or done[11] != 2 or request("collected")["int_list"] != [1001, 2001]:
                raise ValueError(f"request-all-keyed out-of-order completion: {done}")

            if request("submit", [3, 4, 5], 4, -1, 0) != 2:
                raise ValueError("request-all-keyed failure group was rejected")
            failed = wait_phase(3)
            failed_key = request("failed_key")
            if (not failed_key["$present"] or failed_key["$value"] != 4
                    or value(3) != 31 or value(4) is not None or failed[10] != 0):
                raise ValueError(f"request-all-keyed failure state: {failed}")

            if request("submit", [100, 200], -1, 100, 10000000) != 3:
                raise ValueError("request-all-keyed cancelled group was rejected")
            if not request("cancel"):
                raise ValueError("request-all-keyed cancelled group was not cancelled")
            if request("submit", [100, 200], -1, 100, 10000000) != 4:
                raise ValueError("request-all-keyed replacement group was rejected")
            stale = wait_status(
                lambda current: current[7] >= 1 and current[5] == 1,
                "did not observe stale replies beside the replacement group",
            )
            if stale[0] != 1 or value(100) is not None or value(200) != 2001:
                raise ValueError(f"request-all-keyed stale reply polluted group: {stale}")
            replaced = wait_phase(2)
            if (replaced[11] != 2 or replaced[10] != 0
                    or request("collected")["int_list"] != [1001, 2001]):
                raise ValueError(f"request-all-keyed replacement state: {replaced}")

            if not request("configure", 2, 4, 50):
                raise ValueError("request-all-keyed timeout limits were rejected")
            if request("submit", [1], -1, 1, 500000000) != 5:
                raise ValueError("request-all-keyed timeout group was rejected")
            expired = wait_phase(3)
            expired_key = request("failed_key")
            if (expired_key["$present"] or value(1) is not None
                    or expired[10] != 0 or expired[11] != 0):
                raise ValueError(f"request-all-keyed timeout state: {expired}")
            child.stdin.close()
            if child.wait(timeout=5):
                raise ValueError("request-all-keyed failed to stop")
        finally:
            child.kill()
            child.wait()


def verify_callbacks(runtime, bundle):
    rpc_names = "dispatch,pending,limit" if bundle.name == "ask-window" else "begin,probe,read,cancel"
    with subprocess.Popen([runtime, "serve", "--trusted", bundle, "--rpc", rpc_names, "--workers", "1"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True, start_new_session=True, preexec_fn=aot.limit_child) as child:
        try:
            deadline = time.monotonic() + 15

            def request(name, *args):
                print(json.dumps({"message": name, "args": args}), file=child.stdin, flush=True)
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([child.stdout], [], [], remaining)[0]:
                    raise TimeoutError(f"{bundle.name} did not drain")
                return json.loads(child.stdout.readline())["reply"]

            if bundle.name == "ask-window":
                if request("dispatch", False, 0, 1, 2):
                    raise ValueError("insufficient deadline admitted")
                for value in range(4):
                    if not request("dispatch", True, value, 5000, 1):
                        raise ValueError("in-window ask rejected")
                while request("pending"):
                    time.sleep(0.005)
                if request("limit", True) != 5 or request("limit", False) != 4:
                    raise ValueError("per-target ask windows not isolated")
            else:
                for reject, cancel, expected in [(False, False, 30), (False, True, -1), (True, False, -2), (False, False, 30)]:
                    if not request("begin", 5000, reject, cancel):
                        raise ValueError("previous scope still active")
                    while (result := request("read")) == -3:
                        time.sleep(0.005)
                    if result != expected or request("cancel"):
                        raise ValueError(f"request scope result: {result}")
                for reject, cancel, expected in [(False, False, 42), (False, True, -1), (True, False, -2)]:
                    if not request("probe", reject, cancel):
                        raise ValueError("reply match rejected")
                    while (result := request("read")) == -3:
                        time.sleep(0.005)
                    if result != expected:
                        raise ValueError(f"reply match result: {result}")
            child.stdin.close()
            if child.wait(timeout=5):
                raise ValueError(f"{bundle.name} failed to stop")
        finally:
            if child.returncode is None:
                aot.kill_group(child)


def verify_native(compiler, runtime, parent):
    source = aot.ROOT / "examples/native.wings"
    for action in ("build", "build-app", "build-exe"):
        output = parent / ("native-" + action)
        aot.command([compiler, action, source, "-o", output])
        command = [output] if action == "build-exe" else [runtime, "serve", "--trusted", output]
        aot.command(command, expected=1)
        with subprocess.Popen([*command, "--rpc", "start,status", "--native", "numbers", "--native", "strings"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                              start_new_session=True, preexec_fn=aot.limit_child) as child:
            try:
                deadline = time.monotonic() + 15
                for message in ("start", "status"):
                    while True:
                        print(json.dumps({"message": message, "args": []}), file=child.stdin, flush=True)
                        if not select.select([child.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                            raise TimeoutError(f"{action} native {message} timed out")
                        response = json.loads(child.stdout.readline())
                        if message == "start" or response == {"reply": 5}:
                            break
                        if response != {"reply": 0} or time.monotonic() >= deadline:
                            raise ValueError(f"{action} native call failed: {response}")
                        time.sleep(0.01)
                child.stdin.close()
                if child.wait(timeout=5):
                    raise ValueError(f"{action} failed to stop cleanly")
            finally:
                if child.returncode is None:
                    aot.kill_group(child)


def verify_packages(compiler, parent):
    project = parent / "frozen"
    library = parent / "math"
    aot.command([compiler, "init", project])
    aot.command([compiler, "init", library, "--lib"])
    archive = parent / "math.tar.gz"
    with tarfile.open(archive, "w:gz", format=tarfile.USTAR_FORMAT) as package:
        for name in ("wings.json", "src/lib.wings"):
            package.add(library / name, arcname=f"math/{name}")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    vendor = project / "vendor/sha256"
    vendor.mkdir(parents=True)
    archive.rename(vendor / f"{digest}.tar.gz")
    manifest = project / "wings.json"
    data = json.loads(manifest.read_text())
    data["dependencies"] = {"math": {"vendor": f"sha256:{digest}"}}
    data["rpc"] = ["get"]
    manifest.write_text(json.dumps(data))
    (project / data["entry"]).write_text('import "@math" { twice }\nactor Main { pub on get -> int => twice(21) }\n')
    result = aot.command([compiler, "run", project, "--frozen"], '{"message":"get","args":[]}\n')
    if json.loads(result.stdout) != {"reply": 42}:
        raise ValueError(f"unexpected frozen package reply: {result.stdout}")


def verify_executable(compiler, parent):
    project = parent / "sample api"
    template = parent / "local template"
    template.mkdir()
    (template / "main.wings").write_text("actor Main { pub on add(left: int, right: int) -> int => left + right }\n")
    (template / "README.md").write_text("Local template\n")
    aot.command([compiler, "init", project, "--template", template])
    result = aot.command([compiler, "run", project, "--", "--rpc", "add", "--workers", "1"], '{"message":"add","args":[20,22]}\n')
    if json.loads(result.stdout) != {"reply": 42}:
        raise ValueError(f"unexpected API template reply: {result.stdout}")

    build = parent / "standalone build"
    build.mkdir()
    source = build / "counter.wings"
    source.write_bytes((aot.ROOT / "examples/counter.wings").read_bytes())
    output = build / "counter"
    command = [compiler, "build-exe", source, "-o", output]
    aot.command(command)
    aot.command(command, expected=1)
    source.unlink()
    deployed = parent / "deployed"
    deployed.mkdir()
    binary = output.rename(deployed / "counter app")
    build.rmdir()
    help_text = aot.command([binary, "--help"], timeout=150).stdout
    if "--trusted" in help_text or "--http" not in help_text:
        raise ValueError(f"unexpected standalone help: {help_text}")
    aot.command([binary, "--trusted", parent], expected=2)
    aot.command([binary, "--workers", "0"], expected=2)
    for arguments in [["--tcp", "127.0.0.1:0"], ["--http", "127.0.0.1:0"],
                      ["--host-io", "io.tcp", "--tcp-allow", "127.0.0.1:9000"], ["--store-dir", parent]]:
        error = aot.command([binary, *arguments], expected=1)
        if "not linked" not in error.stderr:
            raise ValueError(f"unexpected driver error: {error.stderr}")
    result = aot.command([binary, "--rpc", "inc,get"], '{"message":"inc","args":[3]}\n{"message":"get","args":[]}\n')
    if [json.loads(line) for line in result.stdout.splitlines()] != [{"reply": 3}, {"reply": 3}]:
        raise ValueError(f"standalone counter replies differ: {result.stdout}")
    if list(deployed.iterdir()) != [binary]:
        raise ValueError("standalone executable left files next to the binary")

    store_project = parent / "store-trim"
    aot.command([compiler, "init", store_project])
    manifest_path = store_project / "wings.json"
    manifest = json.loads(manifest_path.read_text())
    manifest.pop("rpc", None)
    manifest_path.write_text(json.dumps(manifest))
    (store_project / "src/main.wings").write_text('''actor Unused {
  state pending: req? = null
  on start { pending = hostcall_async("io.store", b"", 1s, then: done) }
  on reply done(id: req, res: Reply<bytes>) {}
}
actor Main {
  pub on ping -> int => 1
}
''')
    store_binary = parent / "store-trim-exe"
    explained = aot.command([compiler, "build-exe", "--explain", store_project, "-o", store_binary])
    for expected in ("entry: Main", "actor Unused", "reason: not reachable",
                     "capabilities: async io.store", "linked drivers: none"):
        if expected not in explained.stdout:
            raise ValueError(f"missing build explanation {expected!r}: {explained.stdout}")
    store_error = aot.command([store_binary, "--store-dir", parent], expected=1)
    if "io.store not linked" not in store_error.stderr:
        raise ValueError(f"trimmed store driver was linked: {store_error.stderr}")

    server = parent / "probe-server"
    aot.command([compiler, "build-exe", verify_http.PROBE, "--listen", "http", "-o", server])
    aot.command([server, "--help"], timeout=150)
    aot.command([server, "--tcp", "127.0.0.1:0"], expected=1)
    aot.command([server, "--host-io", "io.tcp", "--tcp-allow", "127.0.0.1:9000"], expected=1)
    with verify_http.serve(server, None, 16, route="lookup:Probe:next,bump", rpc="occupy") as address, \
            closing(HTTPConnection(address, timeout=3)) as client:
        verify_http.post(client, "/lookup/1/next", [], 404)
        verify_http.post(client, "/occupy", [])
        if verify_http.post(client, "/lookup/1/bump", [7]) != 1 or verify_http.post(client, "/lookup/1/next", []) != 2:
            raise ValueError("standalone PID route lost actor state")
        verify_http.post(client, "/lookup/1/read", [], 404)


def main():
    parser = argparse.ArgumentParser(description="Run bounded artifact, bundle and standalone AOT smoke checks")
    parser.add_argument("--target-dir", type=Path, default=aot.ROOT / "target")
    parser.add_argument("--profile", default="debug")
    arguments = parser.parse_args()
    compiler = arguments.target_dir.resolve() / arguments.profile / "wings"
    runtime = compiler.with_name("wings-runtime")
    runner = compiler.parent / "examples" / "mvp_runtime"
    for executable in (compiler, runtime, runner):
        if not executable.is_file():
            raise ValueError(f"build the smoke binaries first: {executable}")
    with tempfile.TemporaryDirectory(prefix="wings-incremental-smoke-") as temporary:
        parent = Path(temporary)
        counter = parent / "counter"
        aot.command([compiler, "build", aot.ROOT / "examples/counter.wings", "-o", counter])
        result = aot.command([runtime, "run", "--trusted", counter], (aot.ROOT / "examples/counter.messages.jsonl").read_text())
        expected = [{"reply": 0}, {"reply": 3}, {"reply": 7}, {"accepted": True},
                    {"accepted": True}, {"reply": 12}, {"reply": None}]
        if [json.loads(line) for line in result.stdout.splitlines()] != expected:
            raise ValueError(f"counter smoke replies differ: {result.stdout}")
        verify_scalar_gc(compiler, runtime, parent)
        verify_value_flow(compiler, runtime, parent)
        verify_fault_call_stack(compiler, runtime, parent)
        verify_standard(compiler, runtime, parent)
        verify_request_handles(compiler, runtime, parent)
        verify_keyed_requests(compiler, runtime, parent)
        verify_list_cursor(compiler, runtime, parent)
        verify_packed_values(compiler, runtime, parent)
        verify_byte_frames(compiler, runtime, parent)
        verify_native(compiler, runtime, parent)
        verify_module_identities(compiler, runtime, parent)
        verify_packages(compiler, parent)
        schema_source = parent / "message-schema.wings"
        schema_source.write_text(
            "struct Pair { left: int; right: int }\n"
            "struct Reversed { right: int; left: int }\n"
            "actor PairReader {\n"
            "  pub on read(pair: Pair) -> int { pair.left * 10 + pair.right }\n"
            "}\n"
        )
        schema_artifact = parent / "message-schema"
        aot.command([compiler, "build", schema_source, "-o", schema_artifact])
        schema_reply = aot.command(
            [runtime, "serve", "--trusted", schema_artifact, "--rpc", "read"],
            '{"message":"read","args":[{"right":7,"left":2}]}\n',
        )
        if json.loads(schema_reply.stdout) != {"reply": 27}:
            raise ValueError(f"struct argument did not follow its declared schema: {schema_reply.stdout}")
        shrink_src = parent / "shrink.wings"
        shrink_src.write_text(
            "struct Pair { head: str; count: int }\n"
            "actor ShrinkWrap {\n"
            '  state memo = "seed"\n'
            "  state hits = 0\n"
            "  fn walk(acc: str, n: int) -> str {\n"
            '    if n <= 0 { acc } else { walk(f"{acc}.{n}", n - 1) }\n'
            "  }\n"
            "  on probe(fast: bool, rounds: int) -> Pair {\n"
            "    if fast {\n"
            "      hits += 1\n"
            "      Pair { head: memo, count: hits }\n"
            "    } else {\n"
            "      var cur = walk(memo, rounds)\n"
            "      var i = 0\n"
            '      while i < rounds { cur = f"{cur}!{i}"; i += 1 }\n'
            "      memo = cur\n"
            "      hits += rounds\n"
            "      Pair { head: cur, count: hits }\n"
            "    }\n"
            "  }\n"
            "}\n"
        )
        shrink_out = parent / "shrink"
        aot.command([compiler, "build", shrink_src, "-o", shrink_out])
        shrink_msgs = (
            '{"message":"probe","args":[true,0]}\n'
            '{"message":"probe","args":[false,6]}\n'
        )
        # Correctly pinned state strings copy once when mutated through the
        # record, so the tightest fitting capacity is 5 slots (state record,
        # pinned memo copy, in-place chain slot, Pair, and one envelope slot).
        shrink_res = aot.command([runtime, "run", "--trusted", shrink_out, "--heap-records", "5"], shrink_msgs)
        expected_shrink = [
            {"reply": {"head": {"string": "seed"}, "count": 1}},
            {"reply": {"head": {"string": "seed.6.5.4.3.2.1!0!1!2!3!4!5"}, "count": 7}},
        ]
        if [json.loads(line) for line in shrink_res.stdout.splitlines()] != expected_shrink:
            raise ValueError(f"shrink-wrap smoke replies differ: {shrink_res.stdout}")
        bundle = parent / "session"
        aot.command([compiler, "build-app", aot.ROOT / "examples/session-service.wings", "-o", bundle])
        # macOS intermittently parks a freshly linked binary inside its
        # first-exec verification (the process never reaches `main`; observed
        # 20-75s stalls on relinked example binaries), which a 30s timeout
        # cannot distinguish from a real deadlock. A generous bounded warm-up
        # exec absorbs the stall before the measured invocation; a real
        # scheduler deadlock still fails on the measured call.
        try:
            subprocess.run(
                [str(runner)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=150,
                check=False,
            )
        except (OSError, subprocess.SubprocessError):
            pass
        print(aot.command([runner, "--trusted", bundle, runtime]).stdout.strip())
        verify_http.check_reliability(compiler, runtime, parent)
        verify_executable(compiler, parent)
    print("AOT smoke passed; full AOT and performance acceptance were not run")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, AssertionError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from error
