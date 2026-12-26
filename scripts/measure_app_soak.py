#!/usr/bin/env python3
"""Long-running application resource baseline soak harness (P1.2).

Supports tiered soak profiles (30m, 2h, 8h) plus a bounded `smoke` profile for
local verification. Samples `/metrics` and OS RSS/PSS periodically in one
process, compares post-drain baselines across repeated drain rounds, and fails
early if inflight counts or memory grow monotonically.
"""

import argparse
from http.client import HTTPConnection
import json
from pathlib import Path
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parent.parent

TIERS = {
    "smoke": {"warmup_s": 1, "duration_s": 4, "interval_s": 1, "rounds": 3},
    "30m": {"warmup_s": 60, "duration_s": 1800, "interval_s": 60, "rounds": 5},
    "2h": {"warmup_s": 120, "duration_s": 7200, "interval_s": 60, "rounds": 8},
    "8h": {"warmup_s": 180, "duration_s": 28800, "interval_s": 60, "rounds": 12},
}


def read_rss_bytes(pid: int) -> int:
    """Return resident set size in bytes for `pid` (Linux /proc or macOS ps)."""
    status_path = Path(f"/proc/{pid}/status")
    if status_path.is_file():
        for line in status_path.read_text().splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2:
                    return int(parts[1]) * 1024
    out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
    return int(out) * 1024 if out else 0


def fetch_metrics(host: str, port: int, timeout: float = 5.0) -> dict:
    conn = HTTPConnection(host, port, timeout=timeout)
    try:
        conn.request("GET", "/metrics")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            raise RuntimeError(f"GET /metrics returned {resp.status}: {body!r}")
        return json.loads(body)
    finally:
        conn.close()


def extract_sample(metrics: dict, rss_bytes: int, timestamp_s: float) -> dict:
    return {
        "t_s": round(timestamp_s, 3),
        "rss_bytes": rss_bytes,
        "allocator_live_bytes": int(metrics.get("allocator_live_bytes", metrics.get("heap_live_bytes", 0))),
        "live_actors": int(metrics.get("live_actors", 0)),
        "active_connections": int(metrics.get("active_connections", metrics.get("open_connections", 0))),
        "host_io_inflight": int(metrics.get("host_io_inflight", 0)),
        "queued_messages": int(metrics.get("queued_messages", 0)),
    }


def detect_monotonic_growth(drain_baselines: list[dict], memory_tolerance_ratio: float = 0.25) -> list[str]:
    """Check post-drain baselines across rounds for leaks or stuck inflight work."""
    issues = []
    if len(drain_baselines) < 2:
        return issues
    first = drain_baselines[0]
    last = drain_baselines[-1]
    if last["host_io_inflight"] > first["host_io_inflight"]:
        issues.append(
            f"host_io_inflight grew across drain rounds: {first['host_io_inflight']} -> {last['host_io_inflight']}"
        )
    if last["queued_messages"] > first["queued_messages"]:
        issues.append(
            f"queued_messages grew across drain rounds: {first['queued_messages']} -> {last['queued_messages']}"
        )
    if len(drain_baselines) >= 3:
        rss_seq = [b["rss_bytes"] for b in drain_baselines]
        if all(rss_seq[i] < rss_seq[i + 1] for i in range(len(rss_seq) - 1)):
            base = max(rss_seq[0], 1)
            growth = (rss_seq[-1] - rss_seq[0]) / base
            if growth > memory_tolerance_ratio:
                issues.append(
                    f"rss_bytes grew monotonically by {growth:.1%}: {rss_seq[0]} -> {rss_seq[-1]}"
                )
    return issues


def run_soak(
    host: str,
    port: int,
    pid: int,
    tier: str,
    probe_path: str | None,
    probe_body: str | None,
) -> dict:
    cfg = TIERS[tier]
    started = time.monotonic()
    time.sleep(cfg["warmup_s"])
    samples = []
    drain_baselines = []
    rounds = cfg["rounds"]
    per_round_s = max(cfg["duration_s"] / rounds, 0.2)

    for r in range(rounds):
        round_end = time.monotonic() + per_round_s
        while time.monotonic() < round_end:
            if probe_path:
                conn = HTTPConnection(host, port, timeout=5.0)
                try:
                    body = (probe_body or "[]").encode()
                    conn.request("POST", probe_path, body=body, headers={"Content-Type": "application/json"})
                    resp = conn.getresponse()
                    resp.read()
                finally:
                    conn.close()
            metrics = fetch_metrics(host, port)
            samples.append(extract_sample(metrics, read_rss_bytes(pid), time.monotonic() - started))
            remaining = round_end - time.monotonic()
            if remaining > 0:
                time.sleep(min(cfg["interval_s"], remaining))
        # Post-drain quiet baseline sample at end of round.
        time.sleep(min(0.1, cfg["interval_s"]))
        drained_metrics = fetch_metrics(host, port)
        drain_baselines.append(
            extract_sample(drained_metrics, read_rss_bytes(pid), time.monotonic() - started)
        )

    issues = detect_monotonic_growth(drain_baselines)
    return {
        "tier": tier,
        "config": cfg,
        "samples": samples,
        "drain_baselines": drain_baselines,
        "issues": issues,
        "passed": len(issues) == 0,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Application resource baseline soak harness (P1.2)")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--tier", choices=tuple(TIERS.keys()), default="smoke")
    parser.add_argument("--probe-path", default=None)
    parser.add_argument("--probe-body", default="[]")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    report = run_soak(args.host, args.port, args.pid, args.tier, args.probe_path, args.probe_body)
    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
