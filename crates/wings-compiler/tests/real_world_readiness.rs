use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn wings_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wings"))
}

fn runtime_bin() -> PathBuf {
    wings_bin().with_file_name("wings-runtime")
}

struct TempProject(PathBuf);

impl TempProject {
    fn new(name: &str, manifest: Value, source: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "wings-rwr-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("wings.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(dir.join("main.wings"), source).unwrap();
        Self(dir)
    }

    fn run_wings(&self, args: &[&str]) -> std::process::Output {
        Command::new(wings_bin())
            .current_dir(&self.0)
            .args(args)
            .env("WINGS_CACHE_DIR", self.0.join("cache"))
            .output()
            .unwrap()
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn http_request(addr: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to wings-runtime");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = if method == "GET" {
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, payload) = raw.split_once("\r\n\r\n").expect("http response split");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, payload.trim().to_owned())
}

fn http_post_json(addr: &str, path: &str, body: &str) -> (u16, Value) {
    let (status, payload) = http_request(addr, "POST", path, body);
    let parsed: Value = serde_json::from_str(&payload)
        .unwrap_or_else(|e| panic!("invalid JSON body ({status}): {e}: {payload}"));
    (status, parsed)
}

fn read_startup_json(stdout: impl Read) -> Value {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read startup json line");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid startup json '{line}': {e}"))
}

#[test]
fn crypto_float_math_uuid_and_32_field_record_end_to_end() {
    let uuid_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/standard/uuid.wings")
        .canonicalize()
        .expect("examples/standard/uuid.wings exists");
    let manifest = json!({
        "name": "rwr-stdlib",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main"
    });
    let src = r#"
import "./uuid" { uuid_v4 }

struct Wide32 {
  f01: int, f02: int, f03: int, f04: int,
  f05: int, f06: int, f07: int, f08: int,
  f09: int, f10: int, f11: int, f12: int,
  f13: int, f14: int, f15: int, f16: int,
  f17: int, f18: int, f19: int, f20: int,
  f21: int, f22: int, f23: int, f24: int,
  f25: int, f26: int, f27: int, f28: int,
  f29: int, f30: int, f31: int, f32: int,
}

actor Main {
  pub on run -> bool {
    // P0.1: SHA-256 (NIST vectors)
    let empty_ok = b"".sha256().to_hex() == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    let abc_ok = b"abc".sha256().to_hex() == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"

    // P0.1: HMAC-SHA256 (RFC 4231 test case 2 and test case 6 with 131-byte key > block size)
    let hmac2 = b"what do ya want for nothing?".hmac_sha256(b"Jefe").to_hex()
    let hmac2_ok = hmac2 == "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    let long_key = bytes::fill(131, 170)
    let hmac6 = b"Test Using Larger Than Block-Size Key - Hash Key First".hmac_sha256(long_key).to_hex()
    let hmac6_ok = hmac6 == "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"

    // P0.1: Constant-time equality
    let ct_eq_same = b"token-123".ct_eq(b"token-123")
    let ct_eq_diff = !b"token-123".ct_eq(b"token-124")
    let ct_eq_len = !b"token-123".ct_eq(b"token-12")
    let ct_ok = ct_eq_same && ct_eq_diff && ct_eq_len

    // P0.1: Unpadded Base64URL (RFC 4648 section 5)
    let raw = <<251:u8, 255:u8, 254:u8, 0:u8>>
    let b64u = raw.to_base64url()
    let b64u_roundtrip = match bytes::from_base64url(b64u) {
      null => false,
      decoded => decoded.ct_eq(raw),
    }
    let b64u_no_pad = bytes::from_base64url("-__-AA==") == null
    let b64u_no_plus = bytes::from_base64url("ab+c") == null
    let b64u_no_slash = bytes::from_base64url("ab/c") == null
    let b64u_ok = b64u == "-__-AA" && b64u_roundtrip && b64u_no_pad && b64u_no_plus && b64u_no_slash

    // P2.3.2: Float math (floor / ceil / round / sqrt)
    let m1 = (3.7).floor() == 3.0 && (-3.2).floor() == -4.0
    let m2 = (3.2).ceil() == 4.0 && (-3.7).ceil() == -3.0
    let m3 = (2.5).round() == 3.0 && (-2.5).round() == -3.0
    let m4 = ((9.0).sqrt() ?? -1.0) == 3.0 && ((0.0).sqrt() ?? -1.0) == 0.0
    let neg_sqrt_null = match (-1.0).sqrt() {
      null => true,
      _ => false,
    }
    let nan_sqrt_null = match (0.0 / 0.0).sqrt() {
      null => true,
      _ => false,
    }
    let math_ok = m1 && m2 && m3 && m4 && neg_sqrt_null && nan_sqrt_null

    // P2.3.1: 32-field struct construction, update, and field reads
    let w = Wide32 {
      f01: 1, f02: 2, f03: 3, f04: 4, f05: 5, f06: 6, f07: 7, f08: 8,
      f09: 9, f10: 10, f11: 11, f12: 12, f13: 13, f14: 14, f15: 15, f16: 16,
      f17: 17, f18: 18, f19: 19, f20: 20, f21: 21, f22: 22, f23: 23, f24: 24,
      f25: 25, f26: 26, f27: 27, f28: 28, f29: 29, f30: 30, f31: 31, f32: 32,
    }
    let w2 = Wide32 { f17: 170, f32: 320, ..w }
    let r1 = w.f01 + w.f16 + w.f17 + w.f32 == 66
    let r2 = w2.f01 == 1 && w2.f17 == 170 && w2.f31 == 31 && w2.f32 == 320
    let rec_ok = r1 && r2

    // P0.2 helper: pure Wings uuid_v4 formatter
    let sample16 = <<1:u8, 35:u8, 69:u8, 103:u8, 137:u8, 171:u8, 15:u8, 239:u8, 1:u8, 35:u8, 69:u8, 103:u8, 137:u8, 171:u8, 205:u8, 239:u8>>
    let short_uuid_null = match uuid_v4(b"short") {
      null => true,
      _ => false,
    }
    let uuid_ok = (uuid_v4(sample16) ?? "") == "01234567-89ab-4fef-8123-456789abcdef" && short_uuid_null

    empty_ok && abc_ok && hmac2_ok && hmac6_ok && ct_ok && b64u_ok && math_ok && rec_ok && uuid_ok
  }
}

test "crypto float math uuid and 32-field records work end-to-end" {
  run_actor(Main)
}
"#;
    let project = TempProject::new("stdlib-e2e", manifest, src);
    fs::copy(&uuid_src, project.0.join("uuid.wings")).unwrap();
    let out = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn rand_bytes_and_config_get_end_to_end_via_serve() {
    let manifest = json!({
        "name": "rwr-caps",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main",
        "rpc": ["rand_hex", "cfg"]
    });
    let src = r#"
actor Main {
  pub on rand_hex -> str {
    let raw = hostcall("rand.bytes", <<16:u16be>>, 1s)
    raw.to_hex()
  }

  pub on cfg(key: str) -> str {
    let raw = hostcall("config.get", key.bytes(), 1s)
    if raw.len() == 0 || raw.at(0) == 0 {
      return "miss"
    }
    let val = raw[1..].try_to_str() ?? "non-utf8"
    "hit:" + val
  }
}
"#;
    let project = TempProject::new("caps-e2e", manifest, src);
    let analyzed = wings_project::analyze_input(&project.0, false);
    let analysis = analyzed.analysis.expect("analysis should succeed");
    let explain_out =
        wings_compiler::explain_build(&analysis, "build-exe", Some(wings_compiler::Listener::Http))
            .expect("explain_build should succeed");
    assert!(
        explain_out.contains("linked drivers: config, http, random"),
        "unexpected explain plan:\n{explain_out}"
    );

    let bundle = project.0.join("bundle");
    let build = project.run_wings(&["build-app", ".", "-o", bundle.to_str().unwrap()]);
    assert!(
        build.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Without grants, serve must refuse startup.
    let denied = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--workers",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        !denied.status.success(),
        "expected startup refusal without rand.bytes/config.get grants"
    );

    // Prepare secrets dir with a trailing newline to confirm stripping.
    let secrets_dir = project.0.join("secrets");
    fs::create_dir(&secrets_dir).unwrap();
    fs::write(secrets_dir.join("db_pass"), "s3cr3t\n").unwrap();

    let mut child = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--host-io",
            "rand.bytes",
            "--config-env",
            "APP_MODE",
            "--secrets-dir",
            secrets_dir.to_str().unwrap(),
        ])
        .env("APP_MODE", "production")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let startup = read_startup_json(child.stdout.take().unwrap());
    let addr = startup["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://");

    let (s1, r1) = http_post_json(addr, "/rand_hex", "[]");
    let (s2, r2) = http_post_json(addr, "/rand_hex", "[]");
    assert_eq!(s1, 200);
    assert_eq!(s2, 200);
    let h1 = r1["reply"]["string"].as_str().unwrap();
    let h2 = r2["reply"]["string"].as_str().unwrap();
    assert_eq!(h1.len(), 32);
    assert_eq!(h2.len(), 32);
    assert_ne!(h1, h2, "CSPRNG should produce distinct 128-bit tokens");

    assert_eq!(
        http_post_json(addr, "/cfg", "[\"APP_MODE\"]"),
        (200, json!({"reply": {"string": "hit:production"}}))
    );
    assert_eq!(
        http_post_json(addr, "/cfg", "[\"db_pass\"]"),
        (200, json!({"reply": {"string": "hit:s3cr3t"}}))
    );
    assert_eq!(
        http_post_json(addr, "/cfg", "[\"MISSING\"]"),
        (200, json!({"reply": {"string": "miss"}}))
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn http_graceful_drain_timeout_and_readyz_end_to_end() {
    let manifest = json!({
        "name": "rwr-drain",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Slow",
        "rpc": ["slow"]
    });
    let src = r#"
actor Slow {
  state pending: ReplyTo<str>? = null

  pub on slow(delay_ms: int) -> str {
    let h = defer_reply()
    pending = h
    let _ = self.send_after(duration::from_ms(delay_ms), finish)
    h
  }

  on finish {
    let h = pending else { return }
    pending = null
    let _ = h.reply("done")
  }
}
"#;
    let project = TempProject::new("drain-e2e", manifest, src);
    let bundle = project.0.join("bundle");
    let build = project.run_wings(&["build-app", ".", "-o", bundle.to_str().unwrap()]);
    assert!(
        build.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Case 1: Sufficient --drain-timeout-secs (3s) allows 600ms in-flight request to finish cleanly.
    let report_ok = project.0.join("drain-ok.json");
    let mut child = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--admin-http",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--drain-timeout-secs",
            "3",
        ])
        .env("WINGS_DRAIN_REPORT_PATH", &report_ok)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let startup = read_startup_json(child.stdout.take().unwrap());
    let http_addr = startup["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://")
        .to_owned();
    let admin_addr = startup["admin"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://")
        .to_owned();

    assert_eq!(http_request(&admin_addr, "GET", "/readyz", "").0, 200);

    let req_addr = http_addr.clone();
    let inflight = thread::spawn(move || http_post_json(&req_addr, "/slow", "[600]"));
    thread::sleep(Duration::from_millis(150));

    let pid = child.id().to_string();
    let term = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(term.success());

    // Admin /readyz flips to 503 as soon as draining starts (or closes once exited).
    let mut saw_503 = false;
    for _ in 0..20 {
        if let Ok(mut s) = TcpStream::connect(&admin_addr) {
            let _ = s.write_all(
                format!("GET /readyz HTTP/1.1\r\nHost: {admin_addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
            let mut raw = String::new();
            if s.read_to_string(&mut raw).is_ok() && raw.contains(" 503 ") {
                saw_503 = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_503, "expected /readyz to return 503 while draining");

    let (status, body) = inflight.join().expect("inflight request thread");
    assert_eq!(status, 200);
    assert_eq!(body, json!({"reply": {"string": "done"}}));

    let exit = child.wait().unwrap();
    assert!(exit.success(), "expected clean exit 0 after drain: {exit}");
    let report: Value = serde_json::from_slice(&fs::read(&report_ok).unwrap()).unwrap();
    assert_eq!(report["drained"], json!(true), "report: {report}");

    // Case 2: Short --drain-timeout-secs (1s) with 3000ms timer exits around ~1s with drained=false.
    let report_short = project.0.join("drain-short.json");
    let mut child2 = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--drain-timeout-secs",
            "1",
        ])
        .env("WINGS_DRAIN_REPORT_PATH", &report_short)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let startup2 = read_startup_json(child2.stdout.take().unwrap());
    let http_addr2 = startup2["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://")
        .to_owned();

    let inflight2 = thread::spawn(move || {
        let mut s = TcpStream::connect(&http_addr2).unwrap();
        let req = format!(
            "POST /slow HTTP/1.1\r\nHost: {http_addr2}\r\nContent-Type: application/json\r\nContent-Length: 6\r\nConnection: close\r\n\r\n[3000]"
        );
        let _ = s.write_all(req.as_bytes());
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
    });
    thread::sleep(Duration::from_millis(150));

    let started = Instant::now();
    let pid2 = child2.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid2])
            .status()
            .unwrap()
            .success()
    );
    let exit2 = child2.wait().unwrap();
    let elapsed = started.elapsed();
    let _ = inflight2.join();
    assert!(exit2.success(), "drain timeout exit status: {exit2}");
    assert!(
        elapsed < Duration::from_millis(2400),
        "drain should stop near 1s timeout, took {elapsed:?}"
    );
    let report2: Value = serde_json::from_slice(&fs::read(&report_short).unwrap()).unwrap();
    assert_eq!(report2["drained"], json!(false), "report: {report2}");
}

#[test]
fn http_configurable_body_and_response_limits_end_to_end() {
    let manifest = json!({
        "name": "rwr-http-limits",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Echo",
        "rpc": ["measure", "make_bytes"]
    });
    let src = r#"
actor Echo {
  pub on measure(payload: str) -> int => payload.byte_len()
  pub on make_bytes(size: int) -> bytes => bytes::fill(size, 65)
}
"#;
    let project = TempProject::new("http-limits-e2e", manifest, src);
    let bundle = project.0.join("bundle");
    let build = project.run_wings(&["build-app", ".", "-o", bundle.to_str().unwrap()]);
    assert!(
        build.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let mut child = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--message-bytes",
            "524288",
            "--http-max-body-bytes",
            "131072",
            "--http-max-response-bytes",
            "262144",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let startup = read_startup_json(child.stdout.take().unwrap());
    let addr = startup["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://");

    // 80 KiB JSON string body exceeds the 64 KiB default, but succeeds under 128 KiB limit.
    let big_str = "a".repeat(80 * 1024);
    let body_ok = format!("[\"{big_str}\"]");
    assert_eq!(
        http_post_json(addr, "/measure", &body_ok),
        (200, json!({"reply": 80 * 1024}))
    );

    // 140 KiB body exceeds the configured 128 KiB limit -> 400 invalid or oversized Content-Length.
    let too_big = format!("[\"{}\"]", "b".repeat(140 * 1024));
    let (status_400, err_body) = http_request(addr, "POST", "/measure", &too_big);
    assert_eq!(status_400, 400);
    assert!(
        err_body.contains("oversized Content-Length"),
        "unexpected error body: {err_body}"
    );

    // 60 KiB bytes reply (~180 KiB JSON byte array) exceeds the 128 KiB default response limit,
    // but succeeds under --http-max-response-bytes 262144.
    let (status_ok, reply_ok) = http_post_json(addr, "/make_bytes", "[60000]");
    assert_eq!(status_ok, 200, "unexpected reply: {reply_ok}");
    assert_eq!(reply_ok["reply"]["bytes"].as_array().unwrap().len(), 60_000);

    // 100 KiB bytes reply (~300 KiB JSON byte array) exceeds 256 KiB configured response limit -> 500 JSON error.
    let (status_500, reply_err) = http_post_json(addr, "/make_bytes", "[100000]");
    assert_eq!(status_500, 500);
    assert!(
        reply_err["error"]
            .as_str()
            .unwrap()
            .contains("HTTP response size limit"),
        "unexpected error: {reply_err}"
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn stdlib_sha256_matches_sha2_crate_across_lengths_and_chunks() {
    use sha2::Digest as _;
    let mut buf = Vec::with_capacity(8192);
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..8192 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        buf.push((x >> 56) as u8);
    }
    let mut lengths: Vec<usize> = (0..=260).collect();
    lengths.extend([
        511, 512, 513, 1023, 1024, 1025, 4095, 4096, 4097, 8191, 8192,
    ]);
    for len in lengths {
        let input = &buf[..len];
        let reference: [u8; 32] = sha2::Sha256::digest(input).into();
        assert_eq!(
            wings_stdlib::crypto::Sha256::digest(input),
            reference,
            "one-shot len={len}"
        );
        let mut inc = wings_stdlib::crypto::Sha256::new();
        for chunk in input.chunks(256) {
            inc.update(chunk);
        }
        assert_eq!(inc.finalize(), reference, "256B chunked len={len}");
    }
}

#[test]
fn deferred_optional_record_reply_coerces_some_and_null() {
    let manifest = json!({
        "name": "rwr-deferred-opt",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main"
    });
    let src = r#"
struct Item { label: str, code: int }

actor Producer {
  state pending: ReplyTo<Item?>? = null

  pub on fetch(want_item: bool) -> Item? {
    let h = defer_reply()
    pending = h
    self.tell(complete(want_item))
    h
  }

  on complete(want_item: bool) {
    let h = pending else { return }
    pending = null
    if want_item {
      let item = Item("hello", 7)
      let _ = h.reply(item)
    } else {
      let _ = h.reply(null)
    }
  }
}

actor Main {
  state done: ReplyTo<bool>? = null
  state prod: pid<Producer>? = null
  state got_some = false
  state got_null = false

  pub on run -> bool {
    let h = defer_reply()
    done = h
    let p = spawn Producer()
    prod = p
    let _ = p.ask(fetch(true), timeout: 1s, then: on_first)
    h
  }

  on reply on_first(_id: req, res: Reply<Item?>) {
    got_some = match res {
      Reply::Ok(maybe) => match maybe {
        null => false,
        item => item.label == "hello" && item.code == 7,
      },
      _ => false,
    }
    if let p = prod {
      let _ = p.ask(fetch(false), timeout: 1s, then: on_second)
    }
  }

  on reply on_second(_id: req, res: Reply<Item?>) {
    got_null = match res {
      Reply::Ok(null) => true,
      _ => false,
    }
    if let h = done {
      done = null
      let _ = h.reply(got_some && got_null)
    }
  }
}

test "ReplyTo<Struct?> coerces both non-null struct and null values" {
  run_actor(Main)
}
"#;
    let project = TempProject::new("deferred-opt", manifest, src);
    let out = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn actor_calling_more_than_64_managed_functions_compiles_and_runs() {
    let manifest = json!({
        "name": "rwr-many-fns",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main"
    });
    let mut src = String::new();
    for i in 0..80 {
        src.push_str(&format!("fn f{i}(x: int) -> int => x + 1\n"));
    }
    src.push_str("actor Main {\n  pub on run -> bool {\n    var acc = 0\n");
    for i in 0..80 {
        src.push_str(&format!("    acc = f{i}(acc)\n"));
    }
    src.push_str(
        "    acc == 80\n  }\n}\n\ntest \"80 managed pure functions\" {\n  run_actor(Main)\n}\n",
    );
    let project = TempProject::new("many-fns", manifest, &src);
    let out = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}
