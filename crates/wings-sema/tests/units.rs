use wings_sema::analyze;

fn checked(source: &str) -> wings_sema::Analysis {
    let analysis = analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn rejected(source: &str, code: &str, needle: &str) {
    let analysis = analyze(source);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|d| d.code == code && d.message.contains(needle)),
        "expected {code} containing {needle:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn duration_and_size_propagate_through_consts_params_messages_and_state() {
    let source = r#"
const BASE_TIMEOUT = 500ms
const EXTRA_TIMEOUT: duration = BASE_TIMEOUT + 1s
const CHUNK_CAP = 64KiB
const TOTAL_CAP: size = CHUNK_CAP + 16MiB

struct Config {
  timeout: duration,
  limit: size,
}

actor Peer {
  pub on work(cfg: Config) -> int {
    cfg.timeout.as_ms() + cfg.limit.as_bytes()
  }
}

actor Caller {
  state timeout: duration = EXTRA_TIMEOUT
  state limit: size = TOTAL_CAP
  state last = 0

  fn extend(t: duration) -> duration => t + 500ms
  fn grow(s: size) -> size => s + 64KiB

  pub on go(peer: pid<Peer>, raw_ms: int, raw_bytes: int) -> bool {
    let dyn_timeout = duration::from_ms(raw_ms) + duration::from_secs(1)
    let dyn_size = size::from_bytes(raw_bytes)
    let same = (500ms + 1s) == 1500ms
    let bigger = grow(limit) > dyn_size
    let _ = peer.ask(work(Config { timeout: extend(timeout), limit: limit }), timeout: dyn_timeout, then: done)
    self.send_after(BASE_TIMEOUT, tick)
    let _ = hostcall("clock.monotonic_ms", b"", 1s)
    let _ = hostcall_async("io.echo", b"hi", extend(BASE_TIMEOUT), then: io_done)
    same && bigger
  }

  on tick {}
  on reply done(id: req, res: Reply<int>) {
    if let Reply::Ok(v) = res { last = v }
  }
  on reply io_done(id: req, res: Reply<bytes>) {}
}
"#;
    checked(source);
}

#[test]
fn mixed_units_and_bare_int_timeouts_are_rejected() {
    // 500ms + 64KiB
    rejected(
        "actor A { on go -> duration => 500ms + 64KiB }",
        "T005",
        "expected duration, found size",
    );
    // 500ms + 1
    rejected(
        "actor A { on go -> duration => 500ms + 1 }",
        "T005",
        "expected duration, found int",
    );
    // 64KiB + 1
    rejected(
        "actor A { on go -> size => 64KiB + 1 }",
        "T005",
        "expected size, found int",
    );
    // ask timeout: 64KiB
    rejected(
        r#"actor A {
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
          on go { let _ = self.ask(read, timeout: 64KiB, then: done) }
        }"#,
        "T005",
        "expected duration, found size",
    );
    // ask timeout: bare int
    rejected(
        r#"actor A {
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
          on go { let _ = self.ask(read, timeout: 500, then: done) }
        }"#,
        "T005",
        "expected duration, found int",
    );
    // send_after with size or bare int
    rejected(
        "actor A { on tick {} on go { self.send_after(64KiB, tick) } }",
        "T005",
        "expected duration, found size",
    );
    rejected(
        "actor A { on tick {} on go { self.send_after(500, tick) } }",
        "T005",
        "expected duration, found int",
    );
    // hostcall / hostcall_async with bare int or size
    rejected(
        r#"actor A { on go -> bytes => hostcall("clock.now_ms", b"", 500) }"#,
        "T005",
        "expected duration, found int",
    );
    rejected(
        r#"actor A { on reply done(id: req, res: Reply<bytes>) {} on go { let _ = hostcall_async("io.echo", b"", 64KiB, then: done) } }"#,
        "T005",
        "expected duration, found size",
    );
    // Misuse caught after passing through const / state / param
    rejected(
        r#"const CAP = 64KiB
        actor A {
          state limit = CAP
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
          on go { let _ = self.ask(read, timeout: limit, then: done) }
        }"#,
        "T005",
        "expected duration, found size",
    );
    // Literal overflow rejected at literal
    rejected(
        "actor A { on go -> size => 9999999999999MiB }",
        "S004",
        "size literal",
    );
    rejected(
        "actor A { on go -> duration => 9999999999999h }",
        "S004",
        "duration literal",
    );
}
