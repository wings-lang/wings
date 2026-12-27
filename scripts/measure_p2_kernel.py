#!/usr/bin/env python3
"""Data-driven P2 kernel profiler covering:
1. Mailbox cohort re-measurement (100k & 1,000,000 actors: cold, burst-then-idle, re-wake p99, throughput)
2. HTTP pending scan cause breakdown (/pending-stats) + short-request p99 under mixed slow/timeout load
3. io.store lock-wait vs persist breakdown (profile_p2_store)
4. GC pause distribution, allocator fragmentation & heap-actor / app footprint
5. Multi-worker scaling harness (supports 1..16 workers, optional CPU affinity, alternating pairs)
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, round((len(s) - 1) * pct))
    return s[idx]


def run_json_cmd(cmd: list[str], cwd: Path = REPO, timeout: int = 600) -> dict:
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=True,
    )
    return json.loads(proc.stdout)


def ensure_artifact(wings: Path, src: Path, out: Path, mode: str = "build") -> Path:
    if out.exists():
        shutil.rmtree(out)
    subprocess.run([str(wings), mode, str(src), "-o", str(out)], check=True, cwd=REPO)
    return out


def measure_http_pending(wings: Path, runtime: Path) -> dict:
    """Measure HTTP reactor pending scan causes under short + slow + timeout mixed load."""
    with tempfile.TemporaryDirectory(prefix="wings-p2-pending-") as tmp:
        tmp_path = Path(tmp)
        src = tmp_path / "pending_probe.wings"
        src.write_text(
            """pub actor Main {
  state count = 0

  pub on fast() -> int {
    count += 1
    count
  }

  pub on slow(iters: int) -> int {
    var acc = 0
    var i = 0
    while i < iters {
      acc += i
      i += 1
    }
    acc
  }
}
"""
        )
        bundle = tmp_path / "bundle"
        subprocess.run([str(wings), "build-app", str(src), "-o", str(bundle)], check=True, cwd=REPO)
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
                "--rpc",
                "fast,slow",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            info = json.loads(proc.stdout.readline())
            addr = info["listening"].removeprefix("http://")
            admin = info["admin"].removeprefix("http://")
            host, port_s = addr.rsplit(":", 1)
            port = int(port_s)
            ahost, aport_s = admin.rsplit(":", 1)
            aport = int(aport_s)

            def get_json(h: str, p: int, path: str) -> dict:
                with closing(HTTPConnection(h, p, timeout=5)) as c:
                    c.request("GET", path)
                    r = c.getresponse()
                    assert r.status == 200, (path, r.status)
                    return json.loads(r.read())

            def post_fast() -> float:
                t0 = time.monotonic()
                with closing(HTTPConnection(host, port, timeout=5)) as c:
                    c.request("POST", "/fast", "[]", {"Content-Type": "application/json"})
                    r = c.getresponse()
                    assert r.status == 200
                    r.read()
                return (time.monotonic() - t0) * 1_000_000.0

            def post_slow(iters: int) -> int:
                with closing(HTTPConnection(host, port, timeout=5)) as c:
                    c.request("POST", "/slow", json.dumps([iters]), {"Content-Type": "application/json"})
                    r = c.getresponse()
                    r.read()
                    return r.status

            before = get_json(ahost, aport, "/pending-stats")
            fast_lats: list[float] = []
            with ThreadPoolExecutor(max_workers=12) as pool:
                slow_futs = [pool.submit(post_slow, 80_000) for _ in range(16)]
                fast_futs = [pool.submit(post_fast) for _ in range(400)]
                for f in fast_futs:
                    fast_lats.append(f.result())
                slow_statuses = [f.result() for f in slow_futs]
            after = get_json(ahost, aport, "/pending-stats")
            metrics = get_json(ahost, aport, "/metrics")
            delta = {k: after[k] - before[k] for k in after}
            total_full_scans = (
                delta["full_scan_draining"]
                + delta["full_scan_no_wake"]
                + delta["full_scan_deadline"]
                + delta["full_scan_overflow"]
            )
            return {
                "fast_requests": len(fast_lats),
                "fast_p50_us": round(percentile(fast_lats, 0.50), 1),
                "fast_p99_us": round(percentile(fast_lats, 0.99), 1),
                "slow_requests": len(slow_statuses),
                "slow_ok": sum(1 for s in slow_statuses if s == 200),
                "pending_scan_delta": delta,
                "total_full_scans": total_full_scans,
                "deadline_scan_share": (
                    round(delta["full_scan_deadline"] / total_full_scans, 4)
                    if total_full_scans > 0
                    else 0.0
                ),
                "gc_pause": metrics["latencies"]["gc_pause"],
                "allocator_slack_bytes": metrics["allocator_slack_bytes"],
            }
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def measure_worker_scaling(
    counter_dir: Path,
    workers_list: list[int],
    actors: int,
    per_actor: int,
    reps: int,
    producers: int,
    pairs: int,
    taskset_cpus: str | None,
) -> dict:
    """Run alternating worker-scaling pairs via scheduler_throughput (mixed mode)."""
    bin_path = REPO / "target/release/examples/scheduler_throughput"
    per_worker: dict[int, list[dict]] = {w: [] for w in workers_list}
    for pair_idx in range(pairs):
        order = workers_list if pair_idx % 2 == 0 else list(reversed(workers_list))
        for w in order:
            cmd = [
                str(bin_path),
                "--trusted",
                str(counter_dir),
                str(w),
                str(actors),
                str(per_actor),
                str(reps),
                str(producers),
                "mixed",
            ]
            if taskset_cpus and sys.platform.startswith("linux"):
                cmd = ["taskset", "-c", taskset_cpus] + cmd
            per_worker[w].append(run_json_cmd(cmd))
    summary = []
    for w in workers_list:
        rows = per_worker[w]
        summary.append(
            {
                "workers": w,
                "pairs": len(rows),
                "send_per_sec_median": round(statistics.median(r["send_per_second_median"] for r in rows), 1),
                "messages_per_sec_median": round(
                    statistics.median(r["messages_per_second_median"] for r in rows), 1
                ),
                "heartbeat_p99_us_median": round(
                    statistics.median((r["heartbeat_p99_ns"] or 0) / 1000.0 for r in rows), 2
                ),
                "migrations_median": round(statistics.median(r["migrations_median"] for r in rows), 1),
            }
        )
    return {
        "config": {
            "actors": actors,
            "per_actor": per_actor,
            "reps": reps,
            "producers": producers,
            "pairs": pairs,
            "taskset_cpus": taskset_cpus,
        },
        "results": summary,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Run data-driven P2 kernel probes")
    parser.add_argument("--mailbox-actors", type=int, nargs="+", default=[100_000, 1_000_000])
    parser.add_argument("--mailbox-rounds", type=int, default=1)
    parser.add_argument("--workers", type=int, nargs="+", default=[1, 2, 4, 8])
    parser.add_argument("--worker-pairs", type=int, default=3)
    parser.add_argument("--worker-reps", type=int, default=5)
    parser.add_argument("--taskset-cpus", type=str, default=None)
    parser.add_argument("--skip-million", action="store_true")
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args()

    wings = REPO / "target/release/wings"
    runtime = REPO / "target/release/wings-runtime"
    counter_dir = ensure_artifact(wings, REPO / "examples/counter.wings", REPO / "target/counter")
    heap_dir = ensure_artifact(
        wings, REPO / "examples/heap-actor-probe.wings", REPO / "target/heap-actor-probe"
    )

    report: dict = {}

    # 1. Mailbox cohorts
    actor_counts = [c for c in args.mailbox_actors if not (args.skip_million and c >= 1_000_000)]
    mailbox_results = []
    for count in actor_counts:
        res = run_json_cmd(
            [
                str(REPO / "target/release/examples/profile_kernel_hotspots"),
                "--mailbox-only",
                "--rounds",
                str(args.mailbox_rounds),
                str(counter_dir),
                str(count),
            ],
            timeout=600,
        )
        mailbox_results.append(res["mailbox_cohorts"])
    report["mailbox_cohorts"] = mailbox_results

    # 2. HTTP pending scan breakdown
    report["http_pending"] = measure_http_pending(wings, runtime)

    # 3. io.store lock wait vs persist
    report["io_store"] = run_json_cmd([str(REPO / "target/release/examples/profile_p2_store")])

    # 4. GC pause distribution & fragmentation
    report["gc_and_heap"] = run_json_cmd(
        [
            str(REPO / "target/release/examples/scheduler_heap_memory"),
            "--trusted",
            str(heap_dir),
            "4096",
            "8",
            "3",
        ]
    )

    # 5. Multi-worker scaling
    report["worker_scaling"] = measure_worker_scaling(
        counter_dir=counter_dir,
        workers_list=args.workers,
        actors=256,
        per_actor=2000,
        reps=args.worker_reps,
        producers=4,
        pairs=args.worker_pairs,
        taskset_cpus=args.taskset_cpus,
    )

    text = json.dumps(report, indent=2)
    if args.out:
        args.out.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
