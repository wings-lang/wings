use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wings_sema::module::analyze_file_with;
use wings_sema::{ModuleAnalysis, analyze};

fn analyze_virtual(entry: &str, files: &[(&str, &str)]) -> ModuleAnalysis {
    let root = PathBuf::from("/virtual");
    let map: HashMap<PathBuf, String> = files
        .iter()
        .map(|(rel, content)| (root.join(rel), (*content).to_owned()))
        .collect();
    analyze_file_with(&root.join(entry), |path: &Path| {
        map.get(path)
            .cloned()
            .ok_or_else(|| format!("missing virtual file {}", path.display()))
    })
}

#[test]
fn opaque_types_isolate_ids_within_module_and_support_maps_equality_and_messages() {
    let valid = analyze(
        r#"
pub opaque type ConnId = int
pub opaque type SessionId = int
pub opaque type Label = str

struct Entry { conn: ConnId, label: Label }

actor Hub {
    state conns: map<ConnId, bytes> = #{}

    pub on connect(raw: int, text: str) -> ConnId {
        let id = ConnId(raw)
        let label = Label(text)
        let entry = Entry { conn: id, label }
        let same = entry.conn == id && entry.label != Label("other")
        if same {
            conns[id] = b"ok"
        }
        id
    }

    pub on disconnect(conn: ConnId) -> int {
        let had = conns.contains(conn)
        conns = conns.remove(conn)
        if had { conn.raw() } else { -1 }
    }
}
"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);

    for (source, expected) in [
        (
            "opaque type ConnId = int\nopaque type SessionId = int\nfn disconnect(c: ConnId) -> int => c.raw()\nfn bad(s: SessionId) -> int => disconnect(s)",
            "expected ConnId, found SessionId",
        ),
        (
            "opaque type ConnId = int\nfn disconnect(c: ConnId) -> int => c.raw()\nfn bad() -> int => disconnect(1)",
            "expected ConnId, found int",
        ),
        (
            "opaque type ConnId = int\nopaque type SessionId = int\nfn bad(m: map<ConnId, bytes>, s: SessionId) -> bytes? => m[s]",
            "expected ConnId, found SessionId",
        ),
        (
            "opaque type ConnId = int\nfn bad(a: ConnId, b: ConnId) -> ConnId => a + b",
            "expected int, found ConnId",
        ),
        (
            "opaque type Label = str\nfn bad(a: Label, b: Label) -> Label => a + b",
            "expected int, found Label",
        ),
        ("opaque type Bad = bool", "only supports 'int' or 'str'"),
        (
            "opaque type ConnId = int\nfn bad(t: str) -> Result<ConnId, str> => json::decode::<ConnId>(t)",
            "unsupported JSON shape",
        ),
        (
            "opaque type ConnId = int\nstruct Req { id: ConnId }\nfn bad(t: str) -> Result<Req, str> => json::decode::<Req>(t)",
            "unsupported JSON shape",
        ),
    ] {
        let analysis = analyze(source);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.message.contains(expected)),
            "expected {expected:?} for `{source}`, got {:?}",
            analysis.diagnostics
        );
    }
}

#[test]
fn opaque_type_boundaries_enforce_module_encapsulation_and_identity() {
    let ids = r#"
pub opaque type ConnId = int
pub fn make_conn(raw: int) -> ConnId => ConnId(raw)
pub fn conn_raw(id: ConnId) -> int => id.raw()
"#;
    let other = r#"
pub opaque type ConnId = int
pub fn make_other(raw: int) -> ConnId => ConnId(raw)
"#;

    let ok = analyze_virtual(
        "main.wings",
        &[
            ("ids.wings", ids),
            (
                "main.wings",
                r#"
import "./ids" { ConnId, ConnId as SameConn, make_conn, conn_raw }
fn roundtrip(n: int) -> int {
    let a: ConnId = make_conn(n)
    let b: SameConn = a
    if a == b { conn_raw(b) } else { 0 }
}
actor Main { on run -> int => roundtrip(7) }
"#,
            ),
        ],
    );
    assert!(ok.is_ok(), "{:?}", ok.diagnostics);

    let bad_ctor = analyze_virtual(
        "main.wings",
        &[
            ("ids.wings", ids),
            (
                "main.wings",
                r#"
import "./ids" { ConnId }
fn bad() -> ConnId => ConnId(1)
actor Main { on run -> int => 0 }
"#,
            ),
        ],
    );
    assert!(
        bad_ctor.diagnostics.iter().any(|d| d
            .diagnostic
            .message
            .contains("only be constructed inside its defining module")),
        "{:?}",
        bad_ctor.diagnostics
    );

    let bad_raw = analyze_virtual(
        "main.wings",
        &[
            ("ids.wings", ids),
            (
                "main.wings",
                r#"
import "./ids" { ConnId, make_conn }
fn bad() -> int => make_conn(1).raw()
actor Main { on run -> int => 0 }
"#,
            ),
        ],
    );
    assert!(
        bad_raw.diagnostics.iter().any(|d| d
            .diagnostic
            .message
            .contains("only be unwrapped with '.raw()' inside its defining module")),
        "{:?}",
        bad_raw.diagnostics
    );

    let bad_cross = analyze_virtual(
        "main.wings",
        &[
            ("ids.wings", ids),
            ("other.wings", other),
            (
                "main.wings",
                r#"
import "./ids" { ConnId, conn_raw }
import "./other" { ConnId as OtherConn, make_other }
fn bad() -> int {
    let o: OtherConn = make_other(1)
    conn_raw(o)
}
actor Main { on run -> int => 0 }
"#,
            ),
        ],
    );
    assert!(
        !bad_cross.is_ok(),
        "different modules' same-name opaque types must be distinct"
    );
}
