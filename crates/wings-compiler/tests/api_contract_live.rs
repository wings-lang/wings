use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn wings_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wings"))
}

fn runtime_bin() -> PathBuf {
    wings_bin().with_file_name("wings-runtime")
}

fn http_post(addr: &str, path: &str, body: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).expect("connect to wings-runtime");
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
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
    let json_body: Value = serde_json::from_str(payload.trim()).unwrap();
    (status, json_body)
}

fn export_contract(input: &Path) -> Value {
    let out = Command::new(wings_bin())
        .args(["api", input.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "wings api --format json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn contract_matches_live_http_calls_narrowing_routes_and_signature_diff() {
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("rooms_api");
    fs::create_dir_all(&app_dir).unwrap();

    // App combining check, add (ordered params), private handler, unexposed public handler,
    // and by-ID http_route (rooms:Room:join,members).
    let manifest = json!({
        "name": "rooms_api",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Registry",
        "rpc": ["check", "add", "create"],
        "http_route": "rooms:Room:join,members"
    });
    fs::write(
        app_dir.join("wings.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let src_v1 = r#"pub actor Room {
  state members: [int] = []

  pub on join(user_id: int) -> str {
    members = [user_id, ..members]
    "joined"
  }

  pub on members -> [int] => members
}

actor Registry {
  state directory: map<int, pid<Room>> = #{}

  on internal_secret -> bool => true

  pub on unexposed_admin -> bool => true

  pub on check -> bool => true

  pub on add(left: int, right: int) -> int => left - right

  pub on create(room_id: int) -> str {
    let r = spawn Room()
    directory = directory.set(room_id, r)
    "created"
  }

  pub on rooms(room_id: int) -> pid<Room>? => directory.get(room_id)
}
"#;
    fs::write(app_dir.join("main.wings"), src_v1).unwrap();

    // 1. Export JSON contract and verify source_public vs rpc_allowlisted vs unexposed_public.
    let contract_v1 = export_contract(&app_dir);
    let source_public: Vec<&str> = contract_v1["exposure"]["source_public"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(source_public.contains(&"check"));
    assert!(source_public.contains(&"add"));
    assert!(source_public.contains(&"unexposed_admin"));
    assert!(!source_public.contains(&"internal_secret"));

    let unexposed: Vec<&str> = contract_v1["exposure"]["unexposed_public"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(unexposed.contains(&"unexposed_admin"));

    let rpc_entries = contract_v1["rpc"].as_array().unwrap();
    let add_entry = rpc_entries
        .iter()
        .find(|e| e["handler"] == "add")
        .expect("add in rpc contract");
    assert_eq!(add_entry["http_path"], "/add");
    assert_eq!(add_entry["parameters"][0]["name"], "left");
    assert_eq!(add_entry["parameters"][0]["position"], 0);
    assert_eq!(add_entry["parameters"][1]["name"], "right");
    assert_eq!(add_entry["parameters"][1]["position"], 1);
    assert_eq!(add_entry["reply"]["kind"], "int");

    let route_entries = contract_v1["http_routes"].as_array().unwrap();
    let join_entry = route_entries
        .iter()
        .find(|e| e["handler"] == "join")
        .expect("join in http_routes");
    assert_eq!(join_entry["http_path"], "/rooms/{id}/join");

    // 2. Build and launch with deployment-time narrowing (`--rpc check,add,create` vs narrowed `--rpc add`).
    let bundle = temp.path().join("bundle");
    let build = Command::new(wings_bin())
        .args([
            "build-app",
            app_dir.to_str().unwrap(),
            "-o",
            bundle.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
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
            "--http-route",
            "rooms:Room:join,members",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let listen: Value = serde_json::from_str(&line).unwrap();
    let addr = listen["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://");

    // Verify check, ordered params on add(20, 22) => -2, private & unexposed denied (404), and /rooms/{id}/join.
    assert_eq!(
        http_post(addr, "/check", "[]"),
        (200, json!({"reply": true}))
    );
    assert_eq!(
        http_post(addr, "/add", "[20,22]"),
        (200, json!({"reply": -2}))
    );
    assert_eq!(
        http_post(addr, "/add", "[22,20]"),
        (200, json!({"reply": 2}))
    );
    assert_eq!(http_post(addr, "/add", "[20]").0, 400);
    assert_eq!(http_post(addr, "/internal_secret", "[]").0, 404);
    assert_eq!(http_post(addr, "/unexposed_admin", "[]").0, 404);
    assert_eq!(
        http_post(addr, "/create", "[1]"),
        (200, json!({"reply": {"string": "created"}}))
    );
    assert_eq!(
        http_post(addr, "/rooms/1/join", "[7]"),
        (200, json!({"reply": {"string": "joined"}}))
    );
    assert_eq!(
        http_post(addr, "/rooms/1/members", "[]"),
        (200, json!({"reply": {"int_list": [7]}}))
    );
    assert_eq!(http_post(addr, "/rooms/99/join", "[7]").0, 404);

    let _ = child.kill();
    let _ = child.wait();

    // 3. Deployment-time narrowing: `--rpc add` hides `check` even though manifest allows it.
    let mut narrowed = Command::new(runtime_bin())
        .args([
            "serve",
            "--trusted",
            bundle.to_str().unwrap(),
            "--http",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--rpc",
            "add",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut n_reader = BufReader::new(narrowed.stdout.take().unwrap());
    let mut n_line = String::new();
    n_reader.read_line(&mut n_line).unwrap();
    let n_listen: Value = serde_json::from_str(&n_line).unwrap();
    let n_addr = n_listen["listening"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://");
    assert_eq!(
        http_post(n_addr, "/add", "[10,3]"),
        (200, json!({"reply": 7}))
    );
    assert_eq!(http_post(n_addr, "/check", "[]").0, 404);
    let _ = narrowed.kill();
    let _ = narrowed.wait();

    // 4. Modify only handler signature (`add(left: int, right: int, bonus: int)` -> contract changes).
    let src_v2 = src_v1.replace(
        "pub on add(left: int, right: int) -> int => left - right",
        "pub on add(left: int, right: int, bonus: int) -> int => left - right + bonus",
    );
    fs::write(app_dir.join("main.wings"), src_v2).unwrap();
    let contract_v2 = export_contract(&app_dir);
    assert_ne!(
        contract_v1, contract_v2,
        "signature change must alter exported JSON contract"
    );
    let add_v2 = contract_v2["rpc"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["handler"] == "add")
        .unwrap();
    assert_eq!(add_v2["parameters"].as_array().unwrap().len(), 3);
}
