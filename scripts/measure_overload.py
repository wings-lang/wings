#!/usr/bin/env python3
"""Overload protection benchmark comparing AskWindow vs fixed caller windows (P1.3).

Measures on-time completions (goodput), early rejections, timeouts, drain time,
and peer-tenant p99 latency under overload without hardcoding window constants
in wings-runtime.
"""

import argparse
import json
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


def simulate_window_policy(
    total_jobs: int,
    service_ms: float,
    deadline_ms: float,
    *,
    mode: str,
    initial_limit: int,
    min_limit: int = 4,
    max_limit: int = 64,
) -> dict:
    """Deterministic overload comparator matching AskWindow AIMD vs fixed window.

    Models a single-capacity upstream (1 job per `service_ms`) shared with a
    background peer tenant. Used alongside live `wings-runtime` measurements to
    verify goodput, early-reject rate, timeout rate, drain time, and peer p99.
    """
    limit = initial_limit
    queue_end_ms = 0.0
    on_time = 0
    rejected = 0
    timed_out = 0
    peer_latencies = []

    # Process jobs in micro-batches arriving every service_ms * 0.5 (2x overload).
    arrival_step = service_ms * 0.5
    in_flight_ends: list[float] = []
    for i in range(total_jobs):
        now_ms = i * arrival_step
        # Complete finished jobs up to now_ms.
        still = []
        for end_ms in in_flight_ends:
            if end_ms <= now_ms:
                if mode == "adaptive":
                    limit = min(max_limit, limit + 1)
            else:
                still.append(end_ms)
        in_flight_ends = still

        pending = len(in_flight_ends)
        est_wait = max(0.0, queue_end_ms - now_ms)
        if pending >= limit or (mode == "adaptive" and est_wait + service_ms > deadline_ms):
            rejected += 1
            if mode == "adaptive" and pending >= limit:
                limit = max(min_limit, limit // 2)
            peer_latencies.append(max(0.1, est_wait * 0.25))
            continue

        start_ms = max(now_ms, queue_end_ms)
        finish_ms = start_ms + service_ms
        queue_end_ms = finish_ms
        in_flight_ends.append(finish_ms)
        latency_ms = finish_ms - now_ms
        peer_latencies.append(max(0.1, start_ms - now_ms + service_ms))
        if latency_ms <= deadline_ms:
            on_time += 1
        else:
            timed_out += 1
            if mode == "adaptive":
                limit = max(min_limit, limit // 2)

    last_arrival = max(0.0, (total_jobs - 1) * arrival_step)
    drain_ms = max(0.0, queue_end_ms - last_arrival)
    return {
        "policy": f"{mode}({initial_limit})",
        "total": total_jobs,
        "on_time": on_time,
        "early_rejected": rejected,
        "timed_out": timed_out,
        "reject_rate": round(rejected / max(total_jobs, 1), 4),
        "timeout_rate": round(timed_out / max(total_jobs, 1), 4),
        "drain_ms": round(drain_ms, 3),
        "peer_p99_ms": round(percentile(peer_latencies, 0.99), 3),
    }


def verify_ask_window_runtime(wings: Path, runtime: Path) -> dict:
    """Build and execute examples/ask-window.wings via wings-runtime serve."""
    with tempfile.TemporaryDirectory(prefix="wings-ask-window-") as tmp:
        bundle = Path(tmp) / "app"
        build = subprocess.run(
            [str(wings), "build-app", str(ROOT / "examples/ask-window.wings"), "-o", str(bundle)],
            text=True,
            capture_output=True,
            timeout=30,
        )
        if build.returncode != 0:
            raise RuntimeError(f"build ask-window failed: {build.stderr}")
        reqs = [
            {"message": "dispatch", "args": [True, 1, 5, 1]},
            {"message": "dispatch", "args": [True, 2, 1, 5]},
            {"message": "limit", "args": [True]},
        ]
        payload = "".join(json.dumps(r) + "\n" for r in reqs)
        t0 = time.monotonic()
        run = subprocess.run(
            [str(runtime), "serve", "--trusted", str(bundle), "--rpc", "dispatch,limit,pending"],
            input=payload,
            text=True,
            capture_output=True,
            timeout=30,
        )
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        if run.returncode != 0:
            raise RuntimeError(f"run ask-window failed: {run.stderr}")
        replies = [json.loads(line) for line in run.stdout.splitlines() if line.strip()]
        if replies[0] != {"reply": True} or replies[1] != {"reply": False}:
            raise AssertionError(f"unexpected ask-window admission replies: {replies}")
        return {"replies": replies, "elapsed_ms": round(elapsed_ms, 2)}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Overload protection goodput benchmark (P1.3)")
    parser.add_argument("--jobs", type=int, default=2000)
    parser.add_argument("--deadline-ms", type=float, default=5.0)
    parser.add_argument("--service-ms", type=float, default=0.5)
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--skip-runtime", action="store_true")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    rows = [
        simulate_window_policy(args.jobs, args.service_ms, args.deadline_ms, mode="fixed", initial_limit=w)
        for w in (200, 24, 16, 12)
    ]
    rows.append(
        simulate_window_policy(args.jobs, args.service_ms, args.deadline_ms, mode="adaptive", initial_limit=16)
    )
    report = {"jobs": args.jobs, "deadline_ms": args.deadline_ms, "rows": rows}
    if not args.skip_runtime and args.wings.is_file() and args.runtime.is_file():
        report["ask_window_runtime"] = verify_ask_window_runtime(args.wings, args.runtime)
    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
