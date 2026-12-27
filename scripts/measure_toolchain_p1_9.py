#!/usr/bin/env python3
"""Post-migration toolchain, runtime & host I/O measurement harness (P1.9).

Measures empirical baselines before deciding on runtime or incremental-sema
refactors:
  1. Compile & native artifact cache scaling across 10, 100, 500 modules
     (cold check, leaf edit check, public signature edit check, cold vs warm build-app).
  2. LSP save-to-diagnostic latency on multi-module projects & cross-file boundary check.
  3. Runtime HTTP mixed slow/short request p99 baseline.
  4. Runtime actor exit cleanup cost vs unrelated inflight requests.
  5. Host I/O `io.store` sequential vs concurrent write latency (directory lock + fsync).
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int((len(ordered) - 1) * pct)))
    return ordered[idx]


def generate_module_graph(root: Path, count: int) -> tuple[Path, Path, Path]:
    """Generate a chain + fan-out project of `count` modules."""
    src = root / "src"
    src.mkdir(parents=True, exist_ok=True)
    manifest = {
        "name": f"bench_{count}",
        "kind": "app",
        "wings": "0.0.6",
        "entry": "src/main.wings",
        "start": "Main",
    }
    (root / "wings.json").write_text(json.dumps(manifest, indent=2) + "\n")

    shared = src / "shared.wings"
    shared.write_text("pub const BASE = 1\npub fn base(x: int) -> int => x + BASE\n")

    imports = []
    calls = []
    leaf_path = shared
    for i in range(1, count):
        mod = src / f"m{i}.wings"
        if i <= 8:
            mod.write_text(
                f'import "./shared" {{ base }}\npub fn f{i}(x: int) -> int => base(x) + {i}\n'
            )
            imports.append(f'import "./m{i}" {{ f{i} }}')
            calls.append(f"f{i}(v)")
        else:
            mod.write_text(
                f'import "./shared" {{ BASE }}\npub const C{i} = BASE + {i}\n'
            )
            imports.append(f'import "./m{i}" {{ C{i} }}')
        leaf_path = mod

    body = " + ".join(calls[:8]) if calls else "v"
    main_path = src / "main.wings"
    main_src = "\n".join(imports) + f"\nactor Main {{\n  pub on run(v: int) -> int => {body}\n}}\n"
    main_path.write_text(main_src)
    return shared, leaf_path, main_path


def time_cmd(cmd: list, *, env=None) -> float:
    t0 = time.monotonic()
    res = subprocess.run([str(x) for x in cmd], env=env, text=True, capture_output=True)
    elapsed = (time.monotonic() - t0) * 1000.0
    if res.returncode != 0:
        raise RuntimeError(f"{cmd} failed: {res.stderr}")
    return round(elapsed, 2)


def measure_compile_scaling(wings: Path, counts: list[int]) -> list[dict]:
    rows = []
    for count in counts:
        with tempfile.TemporaryDirectory(prefix=f"wings-scale-{count}-") as tmp:
            tmp_path = Path(tmp)
            proj = tmp_path / "app"
            cache_dir = tmp_path / "cache"
            env = dict(os.environ)
            env["WINGS_CACHE_DIR"] = str(cache_dir)
            shared, leaf, _ = generate_module_graph(proj, count)

            cold_check_ms = time_cmd([wings, "check", proj], env=env)
            cold_build_ms = time_cmd([wings, "build-app", proj, "-o", tmp_path / "b1"], env=env)
            warm_build_ms = time_cmd([wings, "build-app", proj, "-o", tmp_path / "b2"], env=env)

            leaf.write_text(leaf.read_text() + "// leaf logic comment\n")
            leaf_check_ms = time_cmd([wings, "check", proj], env=env)
            leaf_build_ms = time_cmd([wings, "build-app", proj, "-o", tmp_path / "b3"], env=env)

            # Change public signature/constant in shared module.
            shared.write_text("pub const BASE = 2\npub fn base(x: int) -> int => x + BASE\n")
            pub_check_ms = time_cmd([wings, "check", proj], env=env)
            pub_build_ms = time_cmd([wings, "build-app", proj, "-o", tmp_path / "b4"], env=env)

            rows.append(
                {
                    "modules": count,
                    "cold_check_ms": cold_check_ms,
                    "leaf_edit_check_ms": leaf_check_ms,
                    "public_edit_check_ms": pub_check_ms,
                    "cold_build_ms": cold_build_ms,
                    "warm_cache_build_ms": warm_build_ms,
                    "leaf_edit_build_ms": leaf_build_ms,
                    "public_edit_build_ms": pub_build_ms,
                }
            )
    return rows


def _lsp_send(stdin, payload: dict) -> None:
    raw = json.dumps(payload).encode("utf-8")
    stdin.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    stdin.flush()


def _lsp_read(stdout) -> dict:
    length = 0
    while True:
        line = stdout.readline()
        if not line:
            raise EOFError("wings-lsp closed stdout")
        if line in (b"\r\n", b"\n"):
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1].strip())
    body = stdout.read(length)
    return json.loads(body.decode("utf-8"))


def measure_lsp_latency(lsp: Path, module_count: int) -> dict:
    """Measure didOpen/didChange diagnostic latency and verify single-file analysis boundary."""
    with tempfile.TemporaryDirectory(prefix="wings-lsp-bench-") as tmp:
        proj = Path(tmp) / "app"
        shared, leaf, _ = generate_module_graph(proj, module_count)
        leaf_uri = leaf.resolve().as_uri()
        leaf_text = leaf.read_text()
        proc = subprocess.Popen(
            [str(lsp)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        try:
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            _lsp_read(proc.stdout)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "method": "initialized", "params": {}})

            t0 = time.monotonic()
            _lsp_send(
                proc.stdin,
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {"textDocument": {"uri": leaf_uri, "languageId": "wings", "version": 1, "text": leaf_text}},
                },
            )
            while True:
                msg = _lsp_read(proc.stdout)
                if msg.get("method") == "textDocument/publishDiagnostics":
                    break
            open_ms = round((time.monotonic() - t0) * 1000.0, 2)

            # Break shared.wings on disk and trigger didChange on leaf to verify cross-file behavior.
            shared.write_text("pub const BASE = \"broken\"\npub fn base(x: str) -> int => 1\n")
            t1 = time.monotonic()
            _lsp_send(
                proc.stdin,
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": {"uri": leaf_uri, "version": 2},
                        "contentChanges": [{"text": leaf_text + "// edit\n"}],
                    },
                },
            )
            diag_count = 0
            while True:
                msg = _lsp_read(proc.stdout)
                if msg.get("method") == "textDocument/publishDiagnostics":
                    diag_count = len(msg.get("params", {}).get("diagnostics", []))
                    break
            change_ms = round((time.monotonic() - t1) * 1000.0, 2)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": None})
            _lsp_read(proc.stdout)
            _lsp_send(proc.stdin, {"jsonrpc": "2.0", "method": "exit", "params": None})
            return {
                "modules": module_count,
                "did_open_diag_ms": open_ms,
                "did_change_diag_ms": change_ms,
                "cross_file_type_error_seen": diag_count > 0,
                "analysis_scope": "cross_file" if diag_count > 0 else "single_file_only",
            }
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def measure_runtime_mixed_http_and_exit(wings: Path, runtime: Path) -> dict:
    """Measure short-request p99 alongside slow requests + actor exit cleanup cost."""
    with tempfile.TemporaryDirectory(prefix="wings-rt-p19-") as tmp:
        tmp_path = Path(tmp)
        src = tmp_path / "rt_probe.wings"
        src.write_text(
            '''actor Ephemeral {
  pub on work(n: int) -> int => n + 1
  pub on quit { self.stop() }
}

actor SlowWorker {
  state pending: map<int, ReplyTo<int>> = #{}
  state seq = 0
  pub on sleep_ms(ms: int) -> int {
    seq += 1
    let id = seq
    let h = defer_reply()
    pending = pending.set(id, h)
    self.send_after(duration::from_ms(ms), done(id))
    h
  }
  on done(id: int) {
    if let h = pending.get(id) {
      pending = pending.remove(id)
      let _ = h.reply(id)
    }
  }
}

pub actor Main {
  state slow: pid<SlowWorker>? = null
  state waiters: map<int, ReplyTo<int>> = #{}
  state next_id = 0
  state exit_waiter: ReplyTo<int>? = null
  state exit_remaining = 0
  state exit_total = 0

  pub on fast(v: int) -> int => v + 1

  pub on slow_req(ms: int) -> int {
    let w = slow ?? spawn SlowWorker()
    slow = w
    next_id += 1
    let cid = next_id
    let h = defer_reply()
    waiters = waiters.set(cid, h)
    let _ = w.ask(sleep_ms(ms), timeout: 500ms, then: slow_done(cid))
    h
  }

  on reply slow_done(_id: req, cid: int, res: Reply<int>) {
    if let h = waiters.get(cid) {
      waiters = waiters.remove(cid)
      let v = match res { Reply::Ok(x) => x, _ => -1 }
      let _ = h.reply(v)
    }
  }

  pub on spawn_and_stop(count: int) -> int {
    if count <= 0 { return 0 }
    let h = defer_reply()
    exit_waiter = h
    exit_remaining = count
    exit_total = count
    var i = 0
    while i < count {
      let e = spawn Ephemeral()
      let _ = e.monitor(ephemeral_down)
      e.tell(quit)
      i += 1
    }
    h
  }

  on down ephemeral_down(_dead: pid<Ephemeral>, _reason: ExitReason) {
    if exit_remaining > 0 {
      exit_remaining -= 1
      if exit_remaining == 0 {
        if let h = exit_waiter {
          exit_waiter = null
          let _ = h.reply(exit_total)
        }
      }
    }
  }
}
'''
        )
        bundle = tmp_path / "bundle"
        time_cmd([wings, "build-app", src, "-o", bundle])
        drain_path = tmp_path / "drain_report.json"
        env = dict(os.environ)
        env["WINGS_DRAIN_REPORT_PATH"] = str(drain_path)
        proc = subprocess.Popen(
            [
                str(runtime),
                "serve",
                "--trusted",
                str(bundle),
                "--http",
                "127.0.0.1:0",
                "--admin-http",
                "127.0.0.1:0",
                "--workers",
                "2",
                "--requests",
                "128",
                "--rpc",
                "fast,slow_req,spawn_and_stop",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        try:
            announced = json.loads(proc.stdout.readline())
            addr = announced["listening"].removeprefix("http://")
            host, port_s = addr.rsplit(":", 1)
            port = int(port_s)
            admin_addr = announced["admin"].removeprefix("http://")
            admin_host, admin_port_s = admin_addr.rsplit(":", 1)
            admin_port = int(admin_port_s)

            def post(path, args):
                with closing(HTTPConnection(host, port, timeout=5)) as c:
                    c.request("POST", path, json.dumps(args), {"Content-Type": "application/json"})
                    r = c.getresponse()
                    return json.loads(r.read())

            def get_metrics():
                with closing(HTTPConnection(admin_host, admin_port, timeout=5)) as c:
                    c.request("GET", "/metrics")
                    r = c.getresponse()
                    return json.loads(r.read())

            # Baseline short request p99 without slow requests.
            short_only = []
            for i in range(40):
                t0 = time.monotonic()
                assert post("/fast", [i]) == {"reply": i + 1}
                short_only.append((time.monotonic() - t0) * 1000.0)

            # Mixed: 16 concurrent 80ms slow requests while firing 40 short requests.
            short_mixed = []
            with ThreadPoolExecutor(max_workers=20) as pool:
                slow_futs = [pool.submit(post, "/slow_req", [80]) for _ in range(16)]
                time.sleep(0.01)
                for i in range(40):
                    t0 = time.monotonic()
                    assert post("/fast", [i]) == {"reply": i + 1}
                    short_mixed.append((time.monotonic() - t0) * 1000.0)
                for f in slow_futs:
                    f.result()

            # Actor exit cleanup burst with real monitor/down completion barrier.
            before_exit = get_metrics()
            t_exit = time.monotonic()
            assert post("/spawn_and_stop", [200]) == {"reply": 200}
            exit_ms = round((time.monotonic() - t_exit) * 1000.0, 2)
            after_exit = get_metrics()
            accounting_refund_verified = (
                after_exit.get("live_actors") == before_exit.get("live_actors")
                and after_exit.get("requests_active", -1) == 0
                and after_exit.get("queued_messages", -1) == 0
                and after_exit.get("timers_pending", -1) == 0
            )
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        drain_report = json.loads(drain_path.read_text()) if drain_path.is_file() else None
        return {
            "short_only_p99_ms": round(percentile(short_only, 0.99), 3),
            "short_mixed_with_16_slow_p99_ms": round(percentile(short_mixed, 0.99), 3),
            "spawn_and_stop_200_actors_ms": exit_ms,
            "live_actors_before_exit_burst": before_exit["live_actors"],
            "live_actors_after_exit_burst": after_exit["live_actors"],
            "exit_barrier_verified": after_exit["live_actors"] == before_exit["live_actors"],
            "accounting_refund_verified": accounting_refund_verified,
            "drain_report": drain_report,
        }


def measure_store_io(wings: Path, runtime: Path) -> dict:
    """Measure io.store write latency (single-writer vs 8-way concurrent lock contention)."""
    with tempfile.TemporaryDirectory(prefix="wings-store-p19-") as tmp:
        tmp_path = Path(tmp)
        store_dir = tmp_path / "store"
        store_dir.mkdir()
        src = tmp_path / "store_probe.wings"
        src.write_text(
            '''pub actor Main {
  state waiters: map<int, ReplyTo<bool>> = #{}
  state seq = 0

  pub on put(key: int, expected: int, val: int) -> bool {
    seq += 1
    let id = seq
    let h = defer_reply()
    waiters = waiters.set(id, h)
    let body = json::object().set("key", json::int(key)).set("expected", json::int(expected)).set("value", json::int(val)).render().bytes()
    let _ = hostcall_async("io.store", body, 2s, then: done(id))
    h
  }

  on reply done(_id: req, cid: int, res: Reply<bytes>) {
    if let h = waiters.get(cid) {
      waiters = waiters.remove(cid)
      let ok = match res { Reply::Ok(_) => true, _ => false }
      let _ = h.reply(ok)
    }
  }
}
'''
        )
        bundle = tmp_path / "bundle"
        time_cmd([wings, "build-app", src, "-o", bundle])
        proc = subprocess.Popen(
            [
                str(runtime),
                "serve",
                "--trusted",
                str(bundle),
                "--http",
                "127.0.0.1:0",
                "--admin-http",
                "127.0.0.1:0",
                "--workers",
                "2",
                "--store-dir",
                str(store_dir),
                "--rpc",
                "put",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            addr = json.loads(proc.stdout.readline())["listening"].removeprefix("http://")
            host, port_s = addr.rsplit(":", 1)
            port = int(port_s)

            def do_put(key: int, expected: int, val: int) -> float:
                t0 = time.monotonic()
                with closing(HTTPConnection(host, port, timeout=5)) as c:
                    c.request("POST", "/put", json.dumps([key, expected, val]), {"Content-Type": "application/json"})
                    r = c.getresponse()
                    body = json.loads(r.read())
                    assert body == {"reply": True}, body
                return (time.monotonic() - t0) * 1000.0

            seq_lat = [do_put(1, i, i) for i in range(16)]
            # Concurrent writes on 8 distinct keys (keys 11..18, each doing 3 sequential revisions).
            def key_worker(key: int) -> list[float]:
                return [do_put(key, rev, rev) for rev in range(3)]
            with ThreadPoolExecutor(max_workers=8) as pool:
                conc_lat = [lat for sub in pool.map(key_worker, range(11, 19)) for lat in sub]
            return {
                "sequential_writes": len(seq_lat),
                "sequential_p50_ms": round(percentile(seq_lat, 0.50), 3),
                "sequential_p99_ms": round(percentile(seq_lat, 0.99), 3),
                "concurrent_8_keys_writes": len(conc_lat),
                "concurrent_8_keys_p50_ms": round(percentile(conc_lat, 0.50), 3),
                "concurrent_8_keys_p99_ms": round(percentile(conc_lat, 0.99), 3),
            }
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def validate_p1_9_report(report: dict) -> list[str]:
    issues: list[str] = []
    rt = report.get("runtime_mixed_and_exit")
    if isinstance(rt, dict):
        if rt.get("exit_barrier_verified") is not True:
            issues.append("runtime_mixed_and_exit: exit_barrier_verified is not true")
        if rt.get("live_actors_after_exit_burst") != rt.get("live_actors_before_exit_burst"):
            issues.append(
                "runtime_mixed_and_exit: live_actors did not return to baseline "
                f"({rt.get('live_actors_before_exit_burst')} -> {rt.get('live_actors_after_exit_burst')})"
            )
        if rt.get("accounting_refund_verified") is not True:
            issues.append("runtime_mixed_and_exit: accounting_refund_verified is not true")
        drain = rt.get("drain_report")
        if not isinstance(drain, dict):
            issues.append("runtime_mixed_and_exit: missing drain_report")
        else:
            if drain.get("drained") is not True:
                issues.append(f"runtime_mixed_and_exit: drain_report.drained is {drain.get('drained')!r}")
            for field in (
                "remaining_active",
                "remaining_queued",
                "remaining_timers",
                "remaining_requests",
                "remaining_host_io",
                "remaining_deferred_replies",
                "remaining_monitor_notifications",
            ):
                if field not in drain:
                    issues.append(f"runtime_mixed_and_exit: drain_report missing '{field}'")
                elif drain[field] != 0:
                    issues.append(f"runtime_mixed_and_exit: drain_report.{field} is {drain[field]} (expected 0)")
    return issues


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Post-migration toolchain & runtime measurements (P1.9)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--lsp", type=Path, default=ROOT / "target/debug/wings-lsp")
    parser.add_argument("--counts", default="10,100,500")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    counts = [int(x.strip()) for x in args.counts.split(",") if x.strip()]
    report: dict = {
        "compile_scaling": measure_compile_scaling(args.wings, counts),
    }
    if args.lsp.is_file():
        report["lsp_latency"] = [measure_lsp_latency(args.lsp, c) for c in counts]
    if args.runtime.is_file():
        report["runtime_mixed_and_exit"] = measure_runtime_mixed_http_and_exit(args.wings, args.runtime)
        report["host_io_store"] = measure_store_io(args.wings, args.runtime)
    issues = validate_p1_9_report(report)
    report["validation_issues"] = issues
    report["passed"] = len(issues) == 0
    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0 if not issues else 1


if __name__ == "__main__":
    sys.exit(main())
