#!/usr/bin/env python3
"""Live wings-runtime overload protection benchmark (P1.3).

Compares fixed caller windows against `examples/standard/admission.wings`
(`AskWindow`) on the same real compiled Wings application, same arrival rate,
same worker CPU load, and same deadline. Measures:
  - on-time completions (goodput)
  - early rejection rate
  - timeout rate
  - drain duration after load stops
  - peer-tenant p99 latency on the same runtime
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
import threading
import time

ROOT = Path(__file__).resolve().parent.parent


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int((len(ordered) - 1) * pct)))
    return ordered[idx]


def build_overload_probe(wings: Path, work_dir: Path) -> Path:
    admission_path = (ROOT / "examples/standard/admission.wings").resolve()
    src = work_dir / "overload_probe.wings"
    src.write_text(
        f'''import "{admission_path}" {{ AskWindow, ask_window, try_admit, finish_ask }}

actor Worker {{
  state completed = 0
  pub on compute(iters: int) -> int {{
    var acc = 1
    for i in 0..iters {{
      acc = (acc * 31 + i) & 65535
    }}
    completed += 1
    acc
  }}
  pub on stats -> int => completed
}}

actor PeerTenant {{
  pub on ping(seq: int) -> int => seq + 1
}}

pub actor Gateway {{
  state worker: pid<Worker>? = null
  state peer: pid<PeerTenant>? = null
  state adaptive = false
  state fixed_limit = 16
  state fixed_pending = 0
  state window: AskWindow = ask_window(4, 32)
  state deadline_ms = 25
  state service_ms = 4
  state next_id = 0
  state waiters: map<int, ReplyTo<str>> = #{{}}
  state peer_waiters: map<int, ReplyTo<int>> = #{{}}

  pub on configure(use_adaptive: bool, initial_limit: int, ceiling: int, deadline: int, est_service: int) -> bool {{
    adaptive = use_adaptive
    fixed_limit = initial_limit
    fixed_pending = 0
    window = ask_window(initial_limit, ceiling)
    deadline_ms = deadline
    service_ms = est_service
    if worker == null {{ worker = spawn Worker() }}
    if peer == null {{ peer = spawn PeerTenant() }}
    true
  }}

  pub on submit(iters: int) -> str {{
    if adaptive {{
      let next_w = try_admit(window, deadline_ms, service_ms) else {{ return "rejected" }}
      window = next_w
    }} else {{
      if fixed_pending >= fixed_limit {{ return "rejected" }}
      fixed_pending += 1
    }}
    let target = worker ?? spawn Worker()
    worker = target
    next_id += 1
    let cid = next_id
    let handle = defer_reply()
    waiters = waiters.set(cid, handle)
    let _ = target.ask(compute(iters), timeout: duration::from_ms(deadline_ms), then: done(cid))
    handle
  }}

  on reply done(_id: req, cid: int, result: Reply<int>) {{
    let ok = match result {{ Reply::Ok(_) => true, _ => false }}
    if adaptive {{
      if window.pending > 0 {{
        window = finish_ask(window, ok)
      }}
    }} else if fixed_pending > 0 {{
      fixed_pending -= 1
    }}
    let tag = match result {{
      Reply::Ok(_) => "ok",
      Reply::Timeout => "timeout",
      _ => "error",
    }}
    if let handle = waiters.get(cid) {{
      waiters = waiters.remove(cid)
      let _ = handle.reply(tag)
    }}
  }}

  pub on peer_ping(seq: int) -> int {{
    let target = peer ?? spawn PeerTenant()
    peer = target
    let handle = defer_reply()
    next_id += 1
    let cid = next_id
    peer_waiters = peer_waiters.set(cid, handle)
    let _ = target.ask(ping(seq), timeout: 500ms, then: peer_done(cid))
    handle
  }}

  on reply peer_done(_id: req, cid: int, result: Reply<int>) {{
    if let handle = peer_waiters.get(cid) {{
      peer_waiters = peer_waiters.remove(cid)
      match result {{
        Reply::Ok(v) => {{ let _ = handle.reply(v) }}
        _ => {{ let _ = handle.reply(-1) }}
      }}
    }}
  }}

  pub on pending -> int => if adaptive {{ window.pending }} else {{ fixed_pending }}

  pub on worker_completed -> int {{
    let target = worker else {{ return 0 }}
    let handle = defer_reply()
    next_id += 1
    let cid = next_id
    peer_waiters = peer_waiters.set(cid, handle)
    let _ = target.ask(stats, timeout: 1000ms, then: peer_done(cid))
    handle
  }}
}}
'''
    )
    bundle = work_dir / "overload_probe_bundle"
    res = subprocess.run([str(wings), "build-app", str(src), "-o", str(bundle)], text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(f"build overload probe failed: {res.stderr}")
    return bundle


def http_post_json(host: str, port: int, path: str, payload: list, timeout: float = 10.0) -> dict:
    with closing(HTTPConnection(host, port, timeout=timeout)) as conn:
        conn.request("POST", path, json.dumps(payload), {"Content-Type": "application/json"})
        resp = conn.getresponse()
        body = resp.read()
        return json.loads(body)


def http_get_json(host: str, port: int, path: str, timeout: float = 5.0) -> dict:
    with closing(HTTPConnection(host, port, timeout=timeout)) as conn:
        conn.request("GET", path)
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            raise RuntimeError(f"GET {path} returned {resp.status}: {body!r}")
        return json.loads(body)


def run_live_policy(
    runtime: Path,
    bundle: Path,
    *,
    label: str,
    adaptive: bool,
    initial_limit: int,
    ceiling: int,
    jobs: int,
    work_iters: int,
    arrival_ms: float,
    deadline_ms: int,
    est_service_ms: int,
) -> dict:
    with tempfile.TemporaryDirectory(prefix="wings-overload-drain-") as drain_tmp:
        drain_path = Path(drain_tmp) / "drain_report.json"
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
                "1",
                "--requests",
                "256",
                "--max-steps",
                "5000000",
                "--rpc",
                "configure,submit,peer_ping,pending,worker_completed",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        try:
            line = proc.stdout.readline()
            announced = json.loads(line)
            addr = announced["listening"].removeprefix("http://")
            host, port_s = addr.rsplit(":", 1)
            port = int(port_s)
            admin_addr = announced["admin"].removeprefix("http://")
            admin_host, admin_port_s = admin_addr.rsplit(":", 1)
            admin_port = int(admin_port_s)

            cfg = http_post_json(
                host, port, "/configure", [adaptive, initial_limit, ceiling, deadline_ms, est_service_ms]
            )
            if cfg != {"reply": True}:
                raise RuntimeError(f"configure failed: {cfg}")

            peer_latencies_ms: list[float] = []
            stop_peer = threading.Event()

            def peer_loop():
                seq = 0
                while not stop_peer.is_set():
                    t0 = time.monotonic()
                    try:
                        res = http_post_json(host, port, "/peer_ping", [seq], timeout=2.0)
                        if res.get("reply") == seq + 1:
                            peer_latencies_ms.append((time.monotonic() - t0) * 1000.0)
                    except Exception:
                        pass
                    seq += 1
                    time.sleep(0.005)

            peer_thread = threading.Thread(target=peer_loop, daemon=True)
            peer_thread.start()

            outcomes = {"ok": 0, "rejected": 0, "timeout": 0, "error": 0}
            lock = threading.Lock()

            def send_one():
                try:
                    res = http_post_json(host, port, "/submit", [work_iters], timeout=5.0)
                    tag = (res.get("reply") or {}).get("string", "error") if isinstance(res.get("reply"), dict) else "error"
                except Exception:
                    tag = "error"
                with lock:
                    outcomes[tag if tag in outcomes else "error"] += 1

            with ThreadPoolExecutor(max_workers=64) as pool:
                futures = []
                start = time.monotonic()
                for i in range(jobs):
                    target_t = start + (i * arrival_ms / 1000.0)
                    wait = target_t - time.monotonic()
                    if wait > 0:
                        time.sleep(wait)
                    futures.append(pool.submit(send_one))
                load_end = time.monotonic()
                for fut in futures:
                    fut.result()

            stop_peer.set()
            peer_thread.join(timeout=2.0)

            # Poll until gateway pending == 0 AND scheduler queues/requests/actors are drained.
            drain_deadline = time.monotonic() + 10.0
            drained_metrics = None
            while time.monotonic() < drain_deadline:
                pend = http_post_json(host, port, "/pending", [])
                metrics = http_get_json(admin_host, admin_port, "/metrics")
                if (
                    pend.get("reply") == 0
                    and metrics.get("requests_active") == 0
                    and metrics.get("queued_messages") == 0
                    and metrics.get("active_actors") == 0
                ):
                    drained_metrics = metrics
                    break
                time.sleep(0.005)
            drain_ms = (time.monotonic() - load_end) * 1000.0
            worker_done = http_post_json(host, port, "/worker_completed", []).get("reply", 0)
            completed_after_timeout = max(0, int(worker_done) - outcomes["ok"])
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        drain_report = json.loads(drain_path.read_text()) if drain_path.is_file() else None
        total = max(jobs, 1)
        return {
            "policy": label,
            "total": jobs,
            "on_time": outcomes["ok"],
            "early_rejected": outcomes["rejected"],
            "timed_out": outcomes["timeout"],
            "errors": outcomes["error"],
            "worker_completed": int(worker_done),
            "completed_after_timeout": completed_after_timeout,
            "reject_rate": round(outcomes["rejected"] / total, 4),
            "timeout_rate": round(outcomes["timeout"] / total, 4),
            "drain_ms": round(drain_ms, 2),
            "scheduler_drained": drained_metrics is not None,
            "drain_report": drain_report,
            "peer_samples": len(peer_latencies_ms),
            "peer_p99_ms": round(percentile(peer_latencies_ms, 0.99), 3),
        }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Live wings-runtime overload goodput benchmark (P1.3)")
    parser.add_argument("--jobs", type=int, default=80)
    parser.add_argument("--work-iters", type=int, default=12000)
    parser.add_argument("--arrival-ms", type=float, default=1.5)
    parser.add_argument("--deadline-ms", type=int, default=20)
    parser.add_argument("--est-service-ms", type=int, default=4)
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    with tempfile.TemporaryDirectory(prefix="wings-overload-") as tmp:
        bundle = build_overload_probe(args.wings, Path(tmp))
        rows = []
        for fixed_w in (48, 16, 8):
            rows.append(
                run_live_policy(
                    args.runtime,
                    bundle,
                    label=f"fixed({fixed_w})",
                    adaptive=False,
                    initial_limit=fixed_w,
                    ceiling=fixed_w,
                    jobs=args.jobs,
                    work_iters=args.work_iters,
                    arrival_ms=args.arrival_ms,
                    deadline_ms=args.deadline_ms,
                    est_service_ms=args.est_service_ms,
                )
            )
        rows.append(
            run_live_policy(
                args.runtime,
                bundle,
                label="AskWindow(init=8,ceiling=32)",
                adaptive=True,
                initial_limit=8,
                ceiling=32,
                jobs=args.jobs,
                work_iters=args.work_iters,
                arrival_ms=args.arrival_ms,
                deadline_ms=args.deadline_ms,
                est_service_ms=args.est_service_ms,
            )
        )

    report = {
        "mode": "live_wings_runtime",
        "jobs": args.jobs,
        "work_iters": args.work_iters,
        "arrival_ms": args.arrival_ms,
        "deadline_ms": args.deadline_ms,
        "est_service_ms": args.est_service_ms,
        "rows": rows,
    }
    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
