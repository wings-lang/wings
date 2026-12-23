use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, build_app, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempArtifactDir(PathBuf);

impl TempArtifactDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-spawn-lists-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for TempArtifactDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn compiles_parameterized_spawn_and_cross_actor_generic_lists() {
    let directory = TempArtifactDir::new();
    let source = r#"
    struct Item {
      name: str,
      weight: int,
    }

    enum Tag {
      Empty,
      Label(str),
    }

    actor Worker(owner: pid<Main>, prefix: str, initial_items: [Item], tags: [Tag]) {
      state parent = owner
      state label = prefix
      state items = initial_items
      state tag_list = tags

      pub on summarize(extra: [str], maybe_nums: [int?], nested: [[str]]) -> [str] {
        var out: [str] = []
        for s in extra {
          out = [f"{label}:{s}", ..out]
        }
        for n in maybe_nums {
          if let v = n {
            out = [f"n={v}", ..out]
          }
        }
        for group in nested {
          for g in group {
            out = [g, ..out]
          }
        }
        for it in items {
          out = [f"{it.name}={it.weight}", ..out]
        }
        for t in tag_list {
          match t {
            Tag::Empty => {}
            Tag::Label(s) => out = [s, ..out]
          }
        }
        out
      }

      pub on ping_owner {
        parent.tell(child_ready(label))
      }
    }

    actor Main {
      state child: pid<Worker>? = null
      state last_count = 0
      state ready_label = ""

      on boot {
        let items = [Item("a", 1), Item("b", 2)]
        let tags = [Tag::Empty, Tag::Label("ok")]
        let w = spawn Worker(self, "w1", items, tags)
        child = w
        w.tell(ping_owner())
        let _ = w.ask(
          summarize(["x", "y"], [1, null, 2], [["p"], ["q"]]),
          timeout: 1s,
          then: on_summary
        )
      }

      pub on child_ready(name: str) {
        ready_label = name
      }

      on reply on_summary(id: req, res: Reply<[str]>) {
        let _ = id
        match res {
          Reply::Ok(xs) => {
            var n = 0
            for _ in xs {
              n += 1
            }
            last_count = n
          }
          _ => last_count = -1
        }
      }

      on status -> int => last_count
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build_app(&analysis, &output).unwrap();
    let bundle_json = fs::read_to_string(output.join("bundle.json")).unwrap();
    assert!(
        bundle_json.contains("\"process\": \"Worker\"")
            || bundle_json.contains("\"process\":\"Worker\"")
    );
    assert!(bundle_json.contains("\"init_parameters\""));
    assert!(bundle_json.contains("\"list_schemas\""));
}

#[test]
fn constructor_params_are_scoped_to_state_initializers_only() {
    let leaked_to_handler = r#"
    actor Worker(seed: int) {
      state n = seed
      on get -> int => seed
    }
    "#;
    let analysis = check(leaked_to_handler);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|d| d.code == "T006" && d.message.contains("seed")),
        "expected T006 for constructor param used in handler, got {:?}",
        analysis.diagnostics
    );

    let bad_arity = r#"
    actor Worker(seed: int, tag: str) {
      state n = seed
      state t = tag
    }
    actor Main {
      on go {
        let _ = spawn Worker(1)
      }
    }
    "#;
    let analysis = check(bad_arity);
    assert!(
        analysis.diagnostics.iter().any(|d| d.code == "T013"),
        "expected T013 for spawn arity mismatch, got {:?}",
        analysis.diagnostics
    );

    let effect_in_init = r#"
    actor Worker(owner: pid<Worker>) {
      state _x = owner.tell(ping())
      on ping {}
    }
    "#;
    let analysis = check(effect_in_init);
    assert!(
        !analysis.diagnostics.is_empty(),
        "expected diagnostic for effect in state initializer"
    );
}

#[test]
fn compiles_single_actor_with_self_parameterized_spawn() {
    let directory = TempArtifactDir::new();
    let source = r#"
    actor Node(depth: int, label: str) {
      state d = depth
      state name = label
      on fork -> pid<Node> => spawn Node(d + 1, f"{name}.child")
      on get_depth -> int => d
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build(&analysis, &output).unwrap();
    let manifest_json = fs::read_to_string(output.join("manifest.json")).unwrap();
    assert!(manifest_json.contains("\"init_parameters\""));
    assert!(manifest_json.contains("\"depth\""));
    assert!(manifest_json.contains("\"label\""));
}

#[test]
fn compiles_cross_actor_float_messages_records_and_lists() {
    let directory = TempArtifactDir::new();
    let source = r#"
    struct Point { x: float, y: float }

    actor Sink {
      state total: float = 0.0
      pub on push(p: Point) { total = total + p.x + p.y }
      pub on weights(ws: [float]) {
        for w in ws { total = total + w }
      }
      pub on read -> float => total
    }

    actor Main {
      state out: float = 0.0
      on run -> int {
        let s: pid<Sink> = spawn Sink()
        s.tell(push(Point { x: 1.5, y: 2.25 }))
        s.tell(weights([0.5, 0.25]))
        s.ask(read, timeout: 1s, then: total)
        1
      }
      on reply total(id: req, res: Reply<float>) {
        match res {
          Reply::Ok(v) => { out = v }
          _ => {}
        }
      }
      on result -> float => out
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build_app(&analysis, &output).unwrap();
    let manifest_json = fs::read_to_string(output.join("bundle.json")).unwrap();
    assert!(manifest_json.contains("\"Float\""), "{manifest_json}");
}

#[test]
fn compiles_cross_actor_map_spawn_tell_and_ask_reply() {
    let directory = TempArtifactDir::new();
    let source = r#"
    struct Entry { score: int, tag: str }

    actor Worker(seed: map<str, Entry>) {
      state table: map<str, Entry> = seed

      pub on merge(extra: map<str, Entry>) {
        for (k, v) in extra {
          table = table.set(k, v)
        }
      }

      pub on snapshot -> map<str, Entry> => table
    }

    actor Main {
      state count = 0

      on run -> int {
        let init: map<str, Entry> = #{ "a": Entry { score: 10, tag: "x" } }
        let w: pid<Worker> = spawn Worker(init)
        w.tell(merge(#{ "b": Entry { score: 20, tag: "y" } }))
        let _ = w.ask(snapshot, timeout: 1s, then: got)
        1
      }

      on reply got(id: req, res: Reply<map<str, Entry>>) {
        let _ = id
        match res {
          Reply::Ok(m) => { count = m.len() }
          _ => { count = -1 }
        }
      }

      on total -> int => count
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build_app(&analysis, &output).unwrap();
    let bundle_json = fs::read_to_string(output.join("bundle.json")).unwrap();
    assert!(bundle_json.contains("\"map_schemas\""), "{bundle_json}");
    assert!(bundle_json.contains("\"MapRef\""), "{bundle_json}");
}
