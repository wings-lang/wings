#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use wings_runtime::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    assert!(
        arguments.len() == 3 && arguments[0] == "--trusted",
        "usage: mvp_runtime --trusted <bundle_dir> <wings_runtime_bin>"
    );
    let bundle_dir = Path::new(&arguments[1]);
    let runtime_bin = Path::new(&arguments[2]);

    verify_scheduler_and_serve_tcp_http(bundle_dir, runtime_bin);
    println!(
        "MVP runtime verified: nullable pid state, send_after, monitor restart, multi-worker bundle, and TCP/HTTP serve"
    );
}

fn verify_scheduler_and_serve_tcp_http(bundle_dir: &Path, runtime_bin: &Path) {
    let limits = Resources {
        bytes: 128 << 20,
        processes: 64,
        messages: 256,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
    let bootstrap = runtime.used();
    {
        let tenant = runtime.tenant_accounted(limits).unwrap();
        // SAFETY: `bundle_dir` is a trusted Wings multi-actor bundle passed via
        // `--trusted` and remains unchanged while loaded into `runtime`.
        let (modules, entry_idx) =
            unsafe { ScalarModule::load_bundle_accounted(bundle_dir, &runtime) }.unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 32,
                requests: 32,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        handle.register_modules(&modules).unwrap();
        let entry_mod = &modules[entry_idx];
        let manager = handle.spawn_with_heap(entry_mod, limits, 64).unwrap();
        let mut boot = handle
            .request(
                manager,
                &entry_mod.handler("boot").unwrap(),
                &[],
                100_000,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            boot.wait(Duration::from_secs(2)).unwrap(),
            Some(RequestOutcome::Reply(1))
        );
    }
    assert_eq!(runtime.used(), bootstrap);

    let mut http_child = ChildGuard(
        Command::new(runtime_bin)
            .args([
                "serve",
                "--trusted",
                bundle_dir.to_str().unwrap(),
                "--workers",
                "2",
                "--http",
                "127.0.0.1:0",
                "--admin-http",
                "127.0.0.1:0",
                "--rpc",
                "boot,status,dispatch",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (http_addr, admin_addr) = read_listening_and_admin(&mut http_child.0, "http://");
    let (code, health) = http_request(&http_addr, "GET", "/healthz", "");
    assert_eq!(code, 200);
    assert_eq!(health["ok"], Value::Bool(true));

    let (code, boot_resp) = http_request(&http_addr, "POST", "/boot", "");
    assert_eq!(code, 200);
    assert_eq!(boot_resp["reply"], Value::Bool(true));

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (code, st) = http_request(&http_addr, "POST", "/status", "[]");
        if code != 200 {
            let (_, m) = http_request(&admin_addr, "GET", "/metrics", "");
            panic!("status {code}: {st}; metrics: {m}");
        }
        if st["reply"]["alive"] == true && st["reply"]["ticks"] == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for boot/tick: {st}"
        );
        thread::sleep(Duration::from_millis(5));
    }

    let (code, disp1) = http_request(
        &http_addr,
        "POST",
        "/dispatch",
        r#"[{"session_id":42,"prompt":"first"}]"#,
    );
    assert_eq!(code, 200);
    assert_eq!(disp1["reply"], true);

    wait_for_http_status(&http_addr, |reply| {
        reply["turns"] == 1 && reply["last_reply"]["string"] == "s42#1:first"
    });

    let (code, _) = http_request(
        &http_addr,
        "POST",
        "/",
        r#"{"message":"dispatch","args":[{"session_id":42,"prompt":"boom"}]}"#,
    );
    assert_eq!(code, 200);

    wait_for_http_status(&http_addr, |reply| {
        reply["restarts"] == 1 && reply["alive"] == true
    });

    let (code, _) = http_request(
        &http_addr,
        "POST",
        "/dispatch",
        r#"{"args":[{"session_id":42,"prompt":"after_restart"}]}"#,
    );
    assert_eq!(code, 200);

    wait_for_http_status(&http_addr, |reply| {
        reply["turns"] == 2
            && reply["restarts"] == 1
            && reply["last_reply"]["string"] == "s42#1:after_restart"
    });

    drop(http_child);

    let mut tcp_child = ChildGuard(
        Command::new(runtime_bin)
            .args([
                "serve",
                "--trusted",
                bundle_dir.to_str().unwrap(),
                "--tcp",
                "127.0.0.1:0",
                "--rpc",
                "boot,status,dispatch",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let tcp_addr = read_listening_addr(&mut tcp_child.0, "tcp://");
    let mut stream = TcpStream::connect(&tcp_addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());

    writeln!(stream, r#"{{"message":"boot","args":[]}}"#).unwrap();
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).unwrap();
    let parsed: Value = serde_json::from_str(&resp_line).unwrap();
    assert_eq!(parsed["reply"], true);

    writeln!(
        stream,
        r#"{{"message":"dispatch","args":[{{"session_id":100,"prompt":"over_tcp"}}]}}"#
    )
    .unwrap();
    resp_line.clear();
    reader.read_line(&mut resp_line).unwrap();
    let parsed: Value = serde_json::from_str(&resp_line).unwrap();
    assert_eq!(parsed["reply"], true);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        writeln!(stream, r#"{{"message":"status"}}"#).unwrap();
        resp_line.clear();
        reader.read_line(&mut resp_line).unwrap();
        let st: Value = serde_json::from_str(&resp_line).unwrap();
        if st["reply"]["last_reply"]["string"] == "s100#1:over_tcp" {
            break;
        }
        assert!(Instant::now() < deadline, "TCP status timeout: {st}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn read_listening_and_admin(child: &mut Child, prefix: &str) -> (String, String) {
    let stdout = child.stdout.as_mut().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let val: Value = serde_json::from_str(&line)
        .unwrap_or_else(|e| panic!("expected listening JSON line, got {line:?}: {e}"));
    let url = val["listening"].as_str().unwrap();
    let admin = val["admin"].as_str().unwrap();
    (
        url.strip_prefix(prefix).unwrap().to_string(),
        admin.strip_prefix("http://").unwrap().to_string(),
    )
}

fn read_listening_addr(child: &mut Child, prefix: &str) -> String {
    let stdout = child.stdout.as_mut().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let val: Value = serde_json::from_str(&line)
        .unwrap_or_else(|e| panic!("expected listening JSON line, got {line:?}: {e}"));
    let url = val["listening"].as_str().unwrap();
    url.strip_prefix(prefix).unwrap().to_string()
}

fn http_request(addr: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    stream.flush().unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, json_body) = raw.split_once("\r\n\r\n").unwrap();
    let status_line = head.lines().next().unwrap();
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let val: Value = serde_json::from_str(json_body).unwrap();
    (code, val)
}

fn wait_for_http_status(addr: &str, predicate: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (code, resp) = http_request(addr, "POST", "/status", "");
        assert_eq!(code, 200);
        if predicate(&resp["reply"]) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "status predicate timed out: {resp}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}
