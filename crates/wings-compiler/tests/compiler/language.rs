use super::*;

#[test]
fn build_compiles_wide_interpolated_string_and_loop_append() {
    let directory = Directory::new();
    let source = r#"
    actor Formatter {
      state saved = ""

      on wide(a: int, b: bool, c: str) -> str {
        var s = f"0:{a}|1:{b}|2:{c}|3:{a}|4:{b}|5:{c}|6:{a}|7:{b}|8:{c}|9:{a}"
        var i = 0
        while i < 8 {
          s = f"{s}+{i}"
          i += 1
        }
        saved = s
        s
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[test]
fn build_compiles_capturing_closures_as_function_values() {
    let directory = Directory::new();
    let source = r#"
    actor CapturingClosureDemo {
      state total = 0
      fn apply(f: fn(int) -> int, value: int) -> int { f(value) }
      on run(delta: int, value: int) -> int {
        let add = |x: int| capture(delta: int) -> int { x + delta };
        let alias = add;
        let chosen = if delta > 0 { add } else { alias };
        total = apply(add, value) + apply(alias, value) + chosen(value);
        total
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[test]
fn build_manifest_records_function_names_and_source_lines() {
    let directory = Directory::new();
    let source = "actor F {\n  fn inner(d: int) -> int {\n    var x = d\n    while x < 0 { x += 1 }\n    1 / x\n  }\n  fn outer(d: int) -> int => inner(d)\n  pub on boom(d: int) -> int => outer(d)\n}\n";
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(artifact.join("manifest.json")).unwrap()).unwrap();
    let actor = &manifest["actors"][0];
    assert_eq!(actor["handlers"][0]["source_line"], 8);
    assert_eq!(actor["functions"][0]["name"], "inner");
    assert_eq!(actor["functions"][0]["source_line"], 2);
    assert_eq!(actor["functions"][1]["name"], "outer");
    assert_eq!(actor["functions"][1]["source_line"], 7);
}

#[test]
fn build_compiles_shrink_wrapped_shadow_frames_across_fast_branches_loops_and_recursion() {
    let directory = Directory::new();
    let source = r#"
    struct Pair {
      head: str
      count: int
    }

    actor ShrinkWrap {
      state memo = "seed"
      state hits = 0

      fn walk(acc: str, n: int) -> str {
        if n <= 0 {
          acc
        } else {
          walk(f"{acc}.{n}", n - 1)
        }
      }

      on probe(fast: bool, rounds: int) -> Pair {
        if fast {
          hits += 1
          Pair { head: memo, count: hits }
        } else {
          var cur = walk(memo, rounds)
          var i = 0
          while i < rounds {
            cur = f"{cur}!{i}"
            i += 1
          }
          memo = cur
          hits += rounds
          Pair { head: cur, count: hits }
        }
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn fail_never_type_builds_in_value_branches_and_match() {
    let directory = Directory::new();
    let source = r#"
    actor FailDemo {
      state n = 0

      fn guard(x: int) -> str {
        if x < 0 {
          fail("negative")
        } else {
          f"ok:{x}"
        }
      }

      on step(x: int) -> str {
        let v = match x {
          0 => fail("zero"),
          1 => "one",
          _ => guard(x),
        }
        n += x
        v
      }

      on bare_fail -> int {
        fail()
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn enum_state_messages_and_exhaustive_match_build_cleanly() {
    let directory = Directory::new();
    let source = r#"
    enum WorkerState {
      Idle,
      Busy(started_at: int),
      Failed(reason: str),
    }

    actor EnumWorker {
      state status: WorkerState = WorkerState::Idle

      on start(ts: int) -> str {
        status = WorkerState::Busy(started_at: ts)
        match status {
          WorkerState::Idle => "idle",
          WorkerState::Busy(started_at: t) => f"busy:{t}",
          WorkerState::Failed(msg) => f"err:{msg}",
        }
      }

      on mark_failed(msg: str) -> WorkerState {
        status = WorkerState::Failed(msg)
        status
      }

      on reset {
        status = WorkerState::Idle
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn optional_types_if_let_and_coalesce_build_cleanly() {
    let directory = Directory::new();
    let source = r#"
    actor OptDemo {
      state peer: pid<OptDemo>? = null
      state memo: str? = null
      state count: int? = null

      pub on ping {}

      on run(flag: bool) -> str {
        let v: int? = if flag { 10 } else { null }
        let n = v ?? count ?? 1
        if let p = peer {
          p.tell(ping)
        }
        let s = memo ?? f"n={n}"
        match memo {
          null => s,
          prev => f"{prev}/{s}",
        }
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn optional_coercion_survives_field_assignment_and_positional_structs() {
    let directory = Directory::new();
    let source = r#"
    struct Inner { value: int? }
    struct Outer { inner: Inner, peer: pid<P>? }

    actor P {
      state inner: Inner = Inner(null)
      state outer: Outer = Outer(Inner(null), null)
      state count: int = 0

      pub on ping {}

      on set(v: int, peer: pid<P>) {
        inner.value = v
        outer.inner.value = v
        outer.peer = peer
        count += v
      }

      on replace(v: int) {
        inner = Inner(v)
      }

      on read -> int? { outer.inner.value }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]
#[test]
fn session_service_with_typed_reply_and_exit_reason_builds_bundle() {
    let directory = Directory::new();
    let app_source = include_str!("../../../../examples/session-service.wings");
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
}

#[test]
fn nested_enum_and_literal_match_patterns_compile_cleanly() {
    let directory = Directory::new();
    let source = r#"
    enum Inner {
      Val(int),
      None,
    }
    enum Outer {
      Wrap(Inner),
      Pair(code: int, inner: Inner),
      Empty,
    }
    actor Matcher {
      on eval(x: Outer) -> int {
        match x {
          Outer::Wrap(Inner::Val(0)) => 100,
          Outer::Wrap(Inner::Val(n)) => n + 1,
          Outer::Wrap(Inner::None) => -1,
          Outer::Pair(code: 42, inner: Inner::Val(v)) => v * 2,
          Outer::Pair(code: c, inner: _) => c,
          Outer::Empty => 0,
        }
      }
      on reply on_done(id: req, res: Reply<Inner>) {
        let _ = match res {
          Reply::Ok(Inner::Val(n)) => n,
          Reply::Ok(Inner::None) => 0,
          Reply::Failed(ExitReason::Fault(_)) => -2,
          _ => -1,
        }
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[test]
fn generic_immutable_lists_compile_for_scalars_refs_structs_enums_optionals_and_nested() {
    let directory = Directory::new();
    let source = r#"
    struct Item { id: int, label: str }
    enum Tag { Num(int), Text(str) }

    fn count_strs(xs: [str]) -> int {
      var n = 0
      for s in xs {
        n += s.len()
      }
      n
    }

    fn sum_matrix(rows: [[int]]) -> int {
      var total = 0
      for row in rows {
        for v in row {
          total += v
        }
      }
      total
    }

    actor GenericLists {
      state words: [str] = []
      state items: [Item] = []
      state tags: [Tag] = []
      state flags: [bool] = [true, false]
      state matrix: [[int]] = [[1, 2], [3, 4]]
      state opts: [int?] = [null, 10, 20]

      on add_word(w: str) -> int {
        words = [w, ..words]
        gc()
        match words {
          [] => 0,
          [h, ..t] => h.len() + count_strs(t),
        }
      }

      on add_item(id: int, label: str) -> str {
        items = [Item { id, label }, ..items]
        tags = [Tag::Text(label), ..tags]
        gc()
        match items { [h, .._] => h.label, [] => "" }
      }

      on eval_all -> int {
        var f_count = 0
        for b in flags {
          if b { f_count += 1 }
        }
        var opt_sum = 0
        for o in opts {
          opt_sum += o ?? 0
        }
        var tag_sum = 0
        for t in tags {
          tag_sum += match t {
            Tag::Num(n) => n,
            Tag::Text(s) => s.len(),
          }
        }
        gc()
        f_count + opt_sum + tag_sum + sum_matrix(matrix)
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[test]
fn build_compiles_first_class_non_capturing_closures() {
    let directory = Directory::new();
    let source = r#"
    actor ClosureDemo {
      state total = 0
      fn apply(f: fn(int) -> int, value: int) -> int { f(value) }
      on run(value: int) -> int {
        let inc = |x: int| -> int { x + 1 };
        let alias = inc;
        total = apply(inc, value) + alias(value);
        total
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}
