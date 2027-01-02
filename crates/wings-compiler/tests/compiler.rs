use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, build_app, build_with_frame_limit, check, render_diagnostics};
use wings_source::{Diagnostic, Span};

const SOURCE: &str =
    "actor Counter { state count = 0; on inc(by: int) -> int { count += by; count } }";
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn source(&self, source: &str) -> PathBuf {
        let path = self.0.join("input source.wings");
        fs::write(&path, source).unwrap();
        path
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(arguments: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wings"))
        .args(arguments)
        .output()
        .unwrap()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_accepts_the_repository_counter_without_diagnostics() {
    let source = include_str!("../../../examples/counter.wings");
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert_eq!(analysis.parsed.program.actors[0].handlers.len(), 5);
    assert!(render_diagnostics("counter.wings", source, &analysis).is_empty());
}

#[test]
fn build_lowers_explicitly_discarded_requests_in_unit_blocks() {
    let directory = Directory::new();
    let analysis = check(
        r#"
        actor Requests {
            on start(ready: bool, retry: bool) {
                if ready {
                    self.ask(work, timeout: 10ms, then: done);
                } else if retry {
                    self.ask(work, timeout: 10ms, then: done);
                } else if !ready {
                    self.ask(work, timeout: 10ms, then: done);
                }
            }
            on directly { self.ask(work, timeout: 10ms, then: done); }
            on work -> int { 2 }
            on reply done(_: req, _: Reply<int>) {}
            on choose(ready: bool, retry: bool) -> int {
                if ready { 1 } else if retry { 2 } else { 3 }
            }
        }
        "#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
}

#[test]
fn rendered_diagnostics_include_one_based_utf16_positions_codes_and_paths() {
    let source = "// 😀é\nactor P { state count: int = false }";
    let mut analysis = check(source);
    analysis.diagnostics = vec![
        Diagnostic::error(
            "TEST",
            "after emoji",
            Span::new("// 😀".len(), "// 😀".len()),
        ),
        Diagnostic::error(
            "NEXT",
            "second line",
            Span::new(source.find("actor").unwrap(), source.find("actor").unwrap()),
        ),
    ];
    assert_eq!(
        render_diagnostics("dir/input.wings", source, &analysis),
        "dir/input.wings:1:6: error[TEST]: after emoji\ndir/input.wings:2:1: error[NEXT]: second line\n"
    );
}

#[test]
fn build_does_not_emit_files_when_frontend_reports_errors() {
    let directory = Directory::new();
    let states = (1..=33)
        .map(|index| format!("state s{index} = 0;"))
        .collect::<String>();
    let too_many_states = format!("actor P {{ {states} }}");
    let error = build(&check(&too_many_states), &directory.artifact()).unwrap_err();
    assert!(error.contains("diagnostic-free"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn public_build_reports_lowering_only_rejections() {
    let directory = Directory::new();
    for source in [
        "",
        "actor A { state count = 0 } actor B { state count = 0 }",
    ] {
        assert!(check(source).diagnostics.is_empty());
        assert!(
            build(&check(source), &directory.artifact())
                .unwrap_err()
                .contains("exactly one actor")
        );
        assert!(!directory.artifact().exists());
    }
}

#[test]
fn public_build_propagates_backend_frame_limit_rejections() {
    let directory = Directory::new();
    for limit in [0, wings_codegen::MAX_SCALAR_FRAME_BYTES + 1, u32::MAX] {
        assert!(
            build_with_frame_limit(&check(SOURCE), &directory.artifact(), limit)
                .unwrap_err()
                .contains("frame limit must be within")
        );
        assert!(!directory.artifact().exists());
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn sixteen_field_state_struct_and_tuple_build_cleanly() {
    let fields = (0..16)
        .map(|index| format!("f{index}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let states = (1..=16)
        .map(|index| format!("state s{index} = 0;"))
        .collect::<String>();
    let values = (1..=16)
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let bindings = (1..=16)
        .map(|index| format!("v{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sum = (1..=16)
        .map(|index| format!("v{index}"))
        .collect::<Vec<_>>()
        .join(" + ");
    let big_fields = (0..16)
        .map(|index| format!("f{index}: {}", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "actor Wide {{
          struct Big {{ {fields} }}
          {states}
          on measure(value: int) -> int {{
            let big = Big {{ {big_fields} }}
            let ({bindings}) = ({values})
            s1 += big.f0 + value
            s16 += big.f15
            s1 + s16 + {sum}
          }}
        }}"
    );
    let analysis = check(&source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let directory = Directory::new();
    build(&analysis, &directory.artifact()).unwrap();
    let manifest = fs::read_to_string(directory.artifact().join("manifest.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    let records = json["actors"][0]["schemas"]["records"].as_array().unwrap();
    assert!(records.iter().any(
        |record| record["name"] == "$State" && record["fields"].as_array().unwrap().len() == 16
    ));
    assert!(
        records
            .iter()
            .any(|record| record["name"] == "Big"
                && record["fields"].as_array().unwrap().len() == 16)
    );
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn v2_ergonomic_features_build_cleanly() {
    let directory = Directory::new();
    let showcase = r#"
    actor Showcase {
      struct Meta { tag: str, score: int }
      struct Card { meta: Meta, active: bool }

      state total = 0
      state label = "boot"
      state card = Card { meta: Meta { tag: "v2", score: 10 }, active: true }
      state history: [int] = []

      fn add_scaled(base: int, factor: int) -> int => base + factor * 2

      fn sum_list(xs: [int]) -> int {
        var acc = 0
        for item in xs {
          acc += item
        }
        acc
      }

      on run_all(limit: int) -> str {
        for i in 1..=limit {
          if i % 2 == 0 {
            total += i
          } else if i == 3 {
            history = [i, ..history]
          }
        }
        let piped = total |> add_scaled(5)
        card.meta.score += piped
        let updated = Card { active: !card.active, ..card }
        card = updated
        let head_bonus = match history {
          [] => 0,
          [h, ..rest] => h + sum_list(rest),
        }
        let raw = b"ok\x21"
        let ok = (false && (1 / 0 == 0)) || (true || (1 / 0 == 1))
        label = f"{card.meta.tag}:{card.meta.score + head_bonus}:{ok}:{raw.len()}"
        label
      }
    }
    "#;
    build(&check(showcase), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn multi_actor_bundle_and_recursive_functions_build_via_cli() {
    let directory = Directory::new();
    let app_source = include_str!("../../../examples/multi-actor-app.wings");
    let source = directory.source(app_source);
    let bundle = directory.artifact();
    let output = cli(&[
        OsStr::new("build-app"),
        source.as_os_str(),
        OsStr::new("-o"),
        bundle.as_os_str(),
    ]);
    assert_exit(&output, 0);
    assert!(bundle.join("manifest.json").is_file());
    assert!(bundle.join("program.o").is_file());
    assert!(!bundle.join("actors").exists());
    let manifest = fs::read_to_string(bundle.join("manifest.json")).unwrap();
    assert!(manifest.contains("\"Worker\"") && manifest.contains("\"Main\""));
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
// ---------------------------------------------------------------------------
// Frontend robustness and diagnostic surface tests.
// ---------------------------------------------------------------------------
#[test]
fn check_reports_diagnostics_for_invalid_programs_without_panicking() {
    for (source, code) in [
        ("actor P { state count: int = false }", "T005"),
        (
            "actor P { state n = 0 on t -> int { unknown_variable } }",
            "T006",
        ),
        ("actor P { state n = 0 on t -> int { 1 + true } }", "T005"),
        ("actor P { state n = 0 on t { let x: str = 1 } }", "T005"),
        ("actor P { state n = 0 on t { n = \"wrong\" } }", "T005"),
    ] {
        let analysis = check(source);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == code),
            "expected diagnostic {code} for {source:?}, got {:?}",
            analysis.diagnostics
        );
        let rendered = render_diagnostics("input.wings", source, &analysis);
        assert!(rendered.contains("error["), "{rendered}");
    }
}

#[test]
fn check_reports_syntax_errors_for_truncated_and_garbled_sources() {
    for source in [
        "actor P {",
        "not valid wings source at all",
        "actor",
        "actor P { state = 0 }",
        "actor P { on t( {",
        "actor P { state n = 0 on t -> int { (1 } }",
    ] {
        let analysis = check(source);
        assert!(
            !analysis.diagnostics.is_empty(),
            "expected diagnostics for {source:?}"
        );
        let rendered = render_diagnostics("input.wings", source, &analysis);
        assert!(rendered.contains("input.wings"), "{rendered}");
    }
}

#[test]
fn check_enforces_frontend_limits_without_crashing() {
    // Deep nesting beyond the 64-level parser limit produces diagnostics
    // instead of a stack overflow.
    let nested = format!("{}1{}", "(".repeat(500), ")".repeat(500));
    let source = format!("actor P {{ state n = 0 on t -> int {{ {nested} }} }}");
    let analysis = check(&source);
    assert!(!analysis.diagnostics.is_empty());

    // Long flat operator chains stay within frontend node limits and compile.
    let chain = std::iter::repeat_n("1", 64).collect::<Vec<_>>().join(" + ");
    let source = format!("actor P {{ state n = 0 on t -> int {{ {chain} }} }}");
    assert!(check(&source).diagnostics.is_empty());

    // Handlers beyond the 64-parameter limit are rejected.
    let wide = format!(
        "actor P {{ state n = 0 on wide({}) {{ }} }}",
        (0..65)
            .map(|index| format!("a{index}: int"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let analysis = check(&wide);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "T016"),
        "{:?}",
        analysis.diagnostics
    );

    // Exactly 64 parameters remain accepted.
    let wide = format!(
        "actor P {{ state n = 0 on wide({}) {{ n = a0 }} }}",
        (0..64)
            .map(|index| format!("a{index}: int"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(check(&wide).diagnostics.is_empty());
}

#[test]
fn check_accepts_every_language_feature_example() {
    for example in [
        "branches.wings",
        "loops.wings",
        "comparisons.wings",
        "functions.wings",
        "bytes.wings",
        "lists.wings",
        "string-values.wings",
        "records.wings",
        "scalar-completions.wings",
        "self-send.wings",
        "multi-actor-app.wings",
        "session-service.wings",
        "named-records.wings",
        "record-loops.wings",
        "string-slicing.wings",
        "showcase.wings",
        "string-equality.wings",
    ] {
        let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples")
            .join(example);
        let text = fs::read_to_string(&example_path)
            .unwrap_or_else(|error| panic!("missing example {}: {error}", example_path.display()));
        let analysis = check(&text);
        assert!(
            analysis.diagnostics.is_empty(),
            "{example}: {:?}",
            analysis.diagnostics
        );
    }
}

#[test]
fn build_app_reports_lowering_failures_without_invoking_codegen() {
    let directory = Directory::new();
    assert!(
        build_app(&check(""), &directory.artifact())
            .unwrap_err()
            .contains("1..=32 actors")
    );
    let actors: String = (0..33)
        .map(|index| format!("actor A{index} {{ on x {{ }} }}\n"))
        .collect();
    assert!(
        build_app(&check(&actors), &directory.artifact())
            .unwrap_err()
            .contains("1..=32 actors")
    );
    let dirty = check("actor P { state count: int = false }");
    assert!(
        dirty
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "T005")
    );
    assert!(
        build_app(&dirty, &directory.artifact())
            .unwrap_err()
            .contains("diagnostic-free")
    );
    assert!(!directory.artifact().exists());
}

#[test]
fn build_refuses_dirty_analyses_before_creating_output() {
    let directory = Directory::new();
    for source in [
        "actor P { state count: int = false }",
        "actor P { state n = 0 on t -> int { unknown_variable } }",
        "actor P { state n = 0 on t { n = \"wrong\" } }",
    ] {
        let error = build(&check(source), &directory.artifact()).unwrap_err();
        assert!(error.contains("diagnostic-free"), "{error}");
        assert!(!directory.artifact().exists());
    }
}

#[test]
fn check_accepts_nullable_pid_state_and_messaging_matrix() {
    let source = r#"
    actor Matrix {
      state count = 0
      state peer: pid<Matrix>? = null

      fn twice(v: int) -> int => v + v
      fn is_even(v: int) -> bool => if v == 0 { true } else { !is_even(v - 1) }

      pub on add(v: int) { count += v }
      on reply done(id: req, res: Reply<int>) {
        match res {
          Reply::Ok(value) => { count += value }
          _ => {}
        }
      }

      on boot -> int {
        let child = spawn Matrix()
        peer = child
        child.monitor(on_down)
        child.tell(add(1))
        child.send_after(100ms, add(2))
        let pending = child.ask(twice_it(21), timeout: 1s, then: done)
        pending.cancel()
        let matches = match count {
          0 => 1,
          _ => 2,
        }
        count += twice(matches)
        count
      }

      pub on twice_it(v: int) -> int { twice(v) }
      on down on_down(dead: pid, reason: ExitReason) {
        count = match reason {
          ExitReason::Normal => 0,
          _ => 1,
        }
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn cli_check_reports_specific_error_positions_for_multiline_sources() {
    let directory = Directory::new();
    let source =
        directory.source("actor P {\n  state n = 0\n  on t -> int {\n    n + \"x\"\n  }\n}\n");
    let output = cli(&[OsStr::new("check"), source.as_os_str()]);
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error[T005]"), "{stderr}");
    // The offending expression is on line 4.
    assert!(stderr.contains(":4:"), "{stderr}");
}

#[path = "compiler/cli_cases.rs"]
mod cli_cases;
#[path = "compiler/language.rs"]
mod language;
