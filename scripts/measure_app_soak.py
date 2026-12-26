#!/usr/bin/env python3
"""Long-running application resource baseline soak harness (P1.2).

Aligns strictly with `crates/wings-runtime/src/telemetry.rs`:
  - Reads `allocator_requested_bytes` (plus usable/slack bytes).
  - Separately tracks `requests_active`, `requests_ready`, and `host_io_inflight`.
  - Records explicit `connection_source` without silently treating missing metrics as 0.
  - Polls `/metrics` after stopping load until actually drained (no fixed sleep).
  - Verifies `DrainReport` on process exit when managing the server or given `--drain-report`.
"""

import argparse
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent

TIERS = {
    "smoke": {"warmup_s": 1, "duration_s": 4, "interval_s": 1, "rounds": 3},
    "30m": {"warmup_s": 60, "duration_s": 1800, "interval_s": 60, "rounds": 5},
    "2h": {"warmup_s": 120, "duration_s": 7200, "interval_s": 60, "rounds": 8},
    "8h": {"warmup_s": 180, "duration_s": 28800, "interval_s": 60, "rounds": 12},
}

REQUIRED_METRICS = (
    "allocator_requested_bytes",
    "allocator_usable_bytes",
    "allocator_slack_bytes",
    "live_actors",
    "active_actors",
    "queued_messages",
    "requests_active",
    "requests_ready",
    "host_io_inflight",
    "timers_pending",
)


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
    if not out:
        raise RuntimeError(f"unable to read RSS for pid {pid}")
    return int(out) * 1024


def read_tcp_connections(pid: int) -> tuple[int | None, str]:
    """Return established/open TCP socket count and explicit measurement source."""
    if sys.platform == "darwin":
        res = subprocess.run(
            ["lsof", "-nP", "-a", "-p", str(pid), "-iTCP"],
            text=True,
            capture_output=True,
            timeout=5,
        )
        if res.returncode == 0:
            lines = [ln for ln in res.stdout.splitlines()[1:] if "ESTABLISHED" in ln]
            return len(lines), "os:lsof_tcp_established"
        return None, "os:lsof_unavailable"
    fd_dir = Path(f"/proc/{pid}/fd")
    if fd_dir.is_dir():
        sockets = sum(1 for entry in fd_dir.iterdir() if "socket:" in str(entry.resolve(strict=False)))
        return sockets, "os:proc_fd_sockets"
    return None, "os:unavailable"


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


def require_int(metrics: dict, key: str) -> int:
    if key not in metrics or metrics[key] is None:
        raise ValueError(f"missing required runtime metric '{key}' (must not default to 0)")
    val = metrics[key]
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"metric '{key}' must be an integer, got {val!r}")
    return val


def extract_sample(metrics: dict, pid: int, timestamp_s: float) -> dict:
    for key in REQUIRED_METRICS:
        require_int(metrics, key)
    rss_bytes = metrics.get("process_rss_bytes")
    if rss_bytes is None:
        rss_bytes = read_rss_bytes(pid)
        rss_source = "os:ps_or_proc"
    else:
        rss_source = "runtime:process_rss_bytes"
    conn_count, conn_source = read_tcp_connections(pid)
    return {
        "t_s": round(timestamp_s, 3),
        "rss_bytes": int(rss_bytes),
        "rss_source": rss_source,
        "allocator_requested_bytes": require_int(metrics, "allocator_requested_bytes"),
        "allocator_usable_bytes": require_int(metrics, "allocator_usable_bytes"),
        "allocator_slack_bytes": require_int(metrics, "allocator_slack_bytes"),
        "live_actors": require_int(metrics, "live_actors"),
        "active_actors": require_int(metrics, "active_actors"),
        "queued_messages": require_int(metrics, "queued_messages"),
        "requests_active": require_int(metrics, "requests_active"),
        "requests_ready": require_int(metrics, "requests_ready"),
        "host_io_inflight": require_int(metrics, "host_io_inflight"),
        "timers_pending": require_int(metrics, "timers_pending"),
        "active_connections": conn_count,
        "connection_source": conn_source,
    }


def wait_until_drained(host: str, port: int, pid: int, started: float, timeout_s: float = 10.0) -> dict:
    """Poll /metrics until runtime queues, requests, and host I/O are actually drained."""
    deadline = time.monotonic() + timeout_s
    last = None
    while time.monotonic() < deadline:
        sample = extract_sample(fetch_metrics(host, port), pid, time.monotonic() - started)
        last = sample
        if (
            sample["queued_messages"] == 0
            and sample["requests_active"] == 0
            and sample["requests_ready"] == 0
            and sample["host_io_inflight"] == 0
            and sample["active_actors"] == 0
        ):
            return sample
        time.sleep(0.02)
    raise TimeoutError(f"runtime did not drain within {timeout_s}s; last sample={last}")


def verify_drain_report(path: Path) -> dict:
    if not path.is_file():
        raise FileNotFoundError(f"missing DrainReport file at {path}")
    report = json.loads(path.read_text())
    required_bool = report.get("drained")
    if required_bool is not True:
        raise AssertionError(f"DrainReport indicates incomplete drain: {report}")
    for field in (
        "remaining_active",
        "remaining_queued",
        "remaining_timers",
        "remaining_requests",
        "remaining_host_io",
        "remaining_deferred_replies",
        "remaining_monitor_notifications",
    ):
        if field not in report:
            raise ValueError(f"DrainReport missing field '{field}'")
        if report[field] != 0:
            raise AssertionError(f"DrainReport has non-zero {field}: {report}")
    return report


def detect_monotonic_growth(drain_baselines: list[dict], memory_tolerance_ratio: float = 0.25) -> list[str]:
    issues = []
    if len(drain_baselines) < 2:
        return issues
    first = drain_baselines[0]
    last = drain_baselines[-1]
    for field in ("host_io_inflight", "queued_messages", "requests_active", "requests_ready"):
        if last[field] > first[field]:
            issues.append(f"{field} grew across drain rounds: {first[field]} -> {last[field]}")
    if len(drain_baselines) >= 3:
        for mem_field in ("allocator_requested_bytes", "rss_bytes"):
            seq = [b[mem_field] for b in drain_baselines]
            if all(seq[i] < seq[i + 1] for i in range(len(seq) - 1)):
                base = max(seq[0], 1)
                growth = (seq[-1] - seq[0]) / base
                if growth > memory_tolerance_ratio:
                    issues.append(f"{mem_field} grew monotonically by {growth:.1%}: {seq[0]} -> {seq[-1]}")
    return issues


def run_soak(
    host: str,
    port: int,
    pid: int,
    tier: str,
    probe_path: str | None,
    probe_body: str | None,
    drain_timeout_s: float = 10.0,
) -> dict:
    cfg = TIERS[tier]
    started = time.monotonic()
    time.sleep(cfg["warmup_s"])
    samples = []
    drain_baselines = []
    rounds = cfg["rounds"]
    per_round_s = max(cfg["duration_s"] / rounds, 0.2)

    for _ in range(rounds):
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
            samples.append(extract_sample(metrics, pid, time.monotonic() - started))
            remaining = round_end - time.monotonic()
            if remaining > 0:
                time.sleep(min(cfg["interval_s"], remaining))
        # Stop sending load and actively confirm actual drain.
        drain_baselines.append(wait_until_drained(host, port, pid, started, timeout_s=drain_timeout_s))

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
    parser.add_argument("--port", type=int, default=None)
    parser.add_argument("--pid", type=int, default=None)
    parser.add_argument("--tier", choices=tuple(TIERS.keys()), default="smoke")
    parser.add_argument("--probe-path", default=None)
    parser.add_argument("--probe-body", default="[]")
    parser.add_argument("--drain-timeout-s", type=float, default=10.0)
    parser.add_argument("--drain-report", type=Path, default=None)
    parser.add_argument("--managed-bundle", type=Path, default=None, help="Launch wings-runtime serve for this bundle and verify DrainReport on exit")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--rpc", default=None)
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    if args.managed_bundle is not None:
        with tempfile.TemporaryDirectory(prefix="wings-soak-") as tmp:
            drain_path = args.drain_report or (Path(tmp) / "drain_report.json")
            cmd = [str(args.runtime), "serve", "--trusted", str(args.managed_bundle), "--http", f"{args.host}:0"]
            if args.rpc:
                cmd.extend(["--rpc", args.rpc])
            env = dict(os.environ)
            env["WINGS_DRAIN_REPORT_PATH"] = str(drain_path)
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
            try:
                line = proc.stdout.readline()
                addr = json.loads(line)["listening"].removeprefix("http://")
                host, port_s = addr.rsplit(":", 1)
                report = run_soak(
                    host, int(port_s), proc.pid, args.tier, args.probe_path, args.probe_body, args.drain_timeout_s
                )
            finally:
                proc.terminate()
                proc.wait(timeout=10)
            report["drain_report"] = verify_drain_report(drain_path)
    else:
        if args.port is None or args.pid is None:
            parser.error("--port and --pid are required unless --managed-bundle is given")
        report = run_soak(
            args.host, args.port, args.pid, args.tier, args.probe_path, args.probe_body, args.drain_timeout_s
        )
        if args.drain_report is not None:
            report["drain_report"] = verify_drain_report(args.drain_report)

    encoded = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
