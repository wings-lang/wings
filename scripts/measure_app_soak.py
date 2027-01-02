#!/usr/bin/env python3
"""Long-running application resource baseline soak harness (P1.2).

Aligns strictly with `crates/wings-runtime/src/telemetry.rs`:
  - Reads `allocator_requested_bytes`, `allocator_usable_bytes`, `allocator_slack_bytes`.
  - Separately tracks `ingress_replies_active`, `requests_active`, `requests_ready`,
    and `host_io_inflight`.
  - Records explicit `rss_source`, `pss_source`, and `connection_source` without
    silently treating missing metrics as 0.
  - Supports bounded business churn (`--workload rooms`) with response verification,
    single-endpoint probes (`--workload probe`), or external drivers (`--workload external`),
    and fails if a run has sampling only with zero completed business work.
  - Records bounded end-to-end latency histograms (samples, p50/p95/p99/max).
  - Polls `/metrics` after stopping load until actually drained (no fixed sleep).
  - Detects post-warmup memory drift and cross-round low-watermark growth so a single
    dip cannot mask sustained leaks.
  - Verifies `DrainReport` on process exit when managing the server or given `--drain-report`.
"""

import argparse
from bisect import bisect_left
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import threading
import time

import soak_gateway_workload as gw_soak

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


class BoundedLatencyHistogram:
    """Fixed-memory log-spaced latency histogram in milliseconds."""

    BOUNDS_MS = tuple(0.001 * (2 ** (step / 16)) for step in range(417))

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.samples = 0
        self.buckets = [0] * (len(self.BOUNDS_MS) + 1)
        self.max_ms = 0.0

    def record_seconds(self, elapsed_s: float) -> None:
        ms = max(elapsed_s * 1000.0, 0.0)
        idx = bisect_left(self.BOUNDS_MS, ms)
        with self._lock:
            self.samples += 1
            self.buckets[idx] += 1
            if ms > self.max_ms:
                self.max_ms = ms

    def percentile(self, fraction: float) -> float | None:
        if self.samples == 0:
            return None
        rank = max(1, math.ceil(self.samples * fraction))
        for bound, count in zip(self.BOUNDS_MS, self.buckets):
            rank -= count
            if rank <= 0:
                return round(min(bound, self.max_ms), 3)
        return round(self.max_ms, 3)

    def summary(self) -> dict:
        with self._lock:
            return {
                "samples": self.samples,
                "p50_ms": self.percentile(0.50),
                "p95_ms": self.percentile(0.95),
                "p99_ms": self.percentile(0.99),
                "max_ms": round(self.max_ms, 3) if self.samples > 0 else None,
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
    if not out:
        raise RuntimeError(f"unable to read RSS for pid {pid}")
    return int(out) * 1024


def read_pss_bytes(pid: int) -> tuple[int | None, str]:
    """Return proportional set size in bytes on Linux when available."""
    rollup = Path(f"/proc/{pid}/smaps_rollup")
    if rollup.is_file():
        try:
            for line in rollup.read_text().splitlines():
                if line.startswith("Pss:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1]) * 1024, "os:proc_smaps_rollup"
        except OSError:
            return None, "os:proc_smaps_unreadable"
    return None, "os:unavailable"


def read_open_fds(pid: int) -> tuple[int | None, str]:
    """Return total open file descriptor count and explicit measurement source."""
    fd_dir = Path(f"/proc/{pid}/fd")
    if fd_dir.is_dir():
        try:
            return sum(1 for _ in fd_dir.iterdir()), "os:proc_fd"
        except OSError:
            return None, "os:proc_fd_unreadable"
    if sys.platform == "darwin":
        res = subprocess.run(
            ["lsof", "-nP", "-p", str(pid)],
            text=True,
            capture_output=True,
            timeout=5,
        )
        if res.returncode == 0:
            lines = [ln for ln in res.stdout.splitlines()[1:] if ln.strip()]
            return len(lines), "os:lsof_fds"
        return None, "os:lsof_unavailable"
    return None, "os:unavailable"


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


def fetch_metrics(host: str, port: int, timeout: float = 5.0, token: str | None = None) -> dict:
    conn = HTTPConnection(host, port, timeout=timeout)
    try:
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        conn.request("GET", "/metrics", headers=headers)
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            raise RuntimeError(f"GET /metrics returned {resp.status}: {body!r}")
        return json.loads(body)
    finally:
        conn.close()


def fetch_info(host: str, port: int, timeout: float = 5.0, token: str | None = None) -> dict | None:
    conn = HTTPConnection(host, port, timeout=timeout)
    try:
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        conn.request("GET", "/info", headers=headers)
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            return None
        return json.loads(body)
    except Exception:
        return None
    finally:
        conn.close()


def require_int(metrics: dict, key: str) -> int:
    if key not in metrics or metrics[key] is None:
        raise ValueError(f"missing required runtime metric '{key}' (must not default to 0)")
    val = metrics[key]
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"metric '{key}' must be an integer, got {val!r}")
    return val


def optional_int(metrics: dict, key: str) -> int | None:
    if key not in metrics or metrics[key] is None:
        return None
    val = metrics[key]
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"metric '{key}' must be an integer, got {val!r}")
    return val


def extract_sample(
    metrics: dict,
    pid: int,
    timestamp_s: float,
    live_sessions: int | None = None,
) -> dict:
    for key in REQUIRED_METRICS:
        require_int(metrics, key)
    rss_bytes = metrics.get("process_rss_bytes")
    if rss_bytes is None:
        rss_bytes = read_rss_bytes(pid)
        rss_source = "os:ps_or_proc"
    else:
        rss_source = "runtime:process_rss_bytes"
    pss_bytes, pss_source = read_pss_bytes(pid)
    conn_count, conn_source = read_tcp_connections(pid)
    open_fds, fd_source = read_open_fds(pid)
    return {
        "t_s": round(timestamp_s, 3),
        "rss_bytes": int(rss_bytes),
        "rss_source": rss_source,
        "pss_bytes": pss_bytes,
        "pss_source": pss_source,
        "allocator_requested_bytes": require_int(metrics, "allocator_requested_bytes"),
        "allocator_usable_bytes": require_int(metrics, "allocator_usable_bytes"),
        "allocator_slack_bytes": require_int(metrics, "allocator_slack_bytes"),
        "live_actors": require_int(metrics, "live_actors"),
        "active_actors": require_int(metrics, "active_actors"),
        "queued_messages": require_int(metrics, "queued_messages"),
        "ingress_replies_active": optional_int(metrics, "ingress_replies_active"),
        "requests_active": require_int(metrics, "requests_active"),
        "requests_ready": require_int(metrics, "requests_ready"),
        "host_io_inflight": require_int(metrics, "host_io_inflight"),
        "timers_pending": require_int(metrics, "timers_pending"),
        "completed_messages": optional_int(metrics, "completed_messages"),
        "failed_messages": optional_int(metrics, "failed_messages"),
        "rejected_messages": optional_int(metrics, "rejected_messages"),
        "live_sessions": live_sessions,
        "active_connections": conn_count,
        "connection_source": conn_source,
        "open_fds": open_fds,
        "fd_source": fd_source,
    }


def wait_until_drained(
    admin_host: str,
    admin_port: int,
    pid: int,
    started: float,
    timeout_s: float = 10.0,
    admin_token: str | None = None,
    live_sessions: int | None = None,
    expected_idle_host_io: int = 0,
) -> dict:
    """Poll admin /metrics until runtime queues, requests, and host I/O are actually drained."""
    deadline = time.monotonic() + timeout_s
    last = None
    while time.monotonic() < deadline:
        sample = extract_sample(
            fetch_metrics(admin_host, admin_port, token=admin_token),
            pid,
            time.monotonic() - started,
            live_sessions=live_sessions,
        )
        last = sample
        ingress_idle = sample["ingress_replies_active"] in (None, 0)
        if (
            sample["queued_messages"] == 0
            and sample["requests_active"] <= expected_idle_host_io
            and sample["requests_ready"] == 0
            and sample["host_io_inflight"] <= expected_idle_host_io
            and sample["active_actors"] == 0
            and ingress_idle
        ):
            return sample
        time.sleep(0.02)
    raise TimeoutError(f"runtime did not drain within {timeout_s}s; last sample={last}")


def verify_drain_report(path: Path, expected_pending_timers: int = 0) -> dict:
    if not path.is_file():
        raise FileNotFoundError(f"missing DrainReport file at {path}")
    report = json.loads(path.read_text())
    required_bool = report.get("drained")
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
        if field == "remaining_timers":
            if report[field] > expected_pending_timers:
                raise AssertionError(
                    f"DrainReport remaining_timers={report[field]} exceeds expected {expected_pending_timers}: {report}"
                )
        elif report[field] != 0:
            raise AssertionError(f"DrainReport has non-zero {field}: {report}")
    if expected_pending_timers == 0 and required_bool is not True:
        raise AssertionError(f"DrainReport indicates incomplete drain: {report}")
    return report


def _linear_slope(values: list[int]) -> float:
    n = len(values)
    if n < 2:
        return 0.0
    mean_x = (n - 1) / 2.0
    mean_y = sum(values) / n
    num = sum((i - mean_x) * (v - mean_y) for i, v in enumerate(values))
    den = sum((i - mean_x) ** 2 for i in range(n))
    return (num / den) if den > 0 else 0.0


def analyze_memory_drift(
    drain_baselines: list[dict],
    memory_tolerance_ratio: float = 0.25,
) -> tuple[dict, list[str]]:
    """Analyze post-warmup memory trend and cross-round low-watermark drift."""
    issues: list[str] = []
    summary: dict[str, dict] = {}
    if len(drain_baselines) < 2:
        return summary, issues

    first = drain_baselines[0]
    last = drain_baselines[-1]
    for field in ("host_io_inflight", "queued_messages", "requests_active", "requests_ready"):
        if last[field] > first[field]:
            issues.append(f"{field} grew across drain rounds: {first[field]} -> {last[field]}")

    mem_fields = ["allocator_requested_bytes", "rss_bytes"]
    for optional_field in ("allocator_usable_bytes", "allocator_slack_bytes", "pss_bytes"):
        if all(b.get(optional_field) is not None for b in drain_baselines):
            mem_fields.append(optional_field)

    # Use post-warmup window (skip round 0 when >= 4 rounds exist) for trend & low-watermark.
    post_warmup = drain_baselines[1:] if len(drain_baselines) >= 4 else drain_baselines

    for mem_field in mem_fields:
        full_seq = [int(b[mem_field]) for b in drain_baselines]
        pw_seq = [int(b[mem_field]) for b in post_warmup]
        base = max(pw_seq[0], 1)
        net_growth = (pw_seq[-1] - pw_seq[0]) / base
        slope = _linear_slope(pw_seq)
        mid = max(1, len(pw_seq) // 2)
        early_low = min(pw_seq[:mid])
        late_low = min(pw_seq[mid:]) if len(pw_seq) > mid else pw_seq[-1]
        low_watermark_growth = (late_low - early_low) / max(early_low, 1)

        summary[mem_field] = {
            "first": full_seq[0],
            "post_warmup_first": pw_seq[0],
            "last": full_seq[-1],
            "min": min(full_seq),
            "max": max(full_seq),
            "post_warmup_net_growth_ratio": round(net_growth, 4),
            "low_watermark_early": early_low,
            "low_watermark_late": late_low,
            "low_watermark_growth_ratio": round(low_watermark_growth, 4),
            "slope_bytes_per_round": round(slope, 2),
        }

        if mem_field not in ("allocator_requested_bytes", "rss_bytes", "pss_bytes"):
            continue

        if len(full_seq) >= 3 and all(full_seq[i] < full_seq[i + 1] for i in range(len(full_seq) - 1)):
            full_growth = (full_seq[-1] - full_seq[0]) / max(full_seq[0], 1)
            if full_growth > memory_tolerance_ratio:
                issues.append(
                    f"{mem_field} grew monotonically by {full_growth:.1%}: {full_seq[0]} -> {full_seq[-1]}"
                )
                continue

        # Non-monotonic sustained growth: positive trend + net growth or rising low-watermark.
        if len(pw_seq) >= 3 and slope > 0 and net_growth > memory_tolerance_ratio:
            issues.append(
                f"{mem_field} post-warmup trend grew by {net_growth:.1%} "
                f"(slope={slope:.1f} B/round, {pw_seq[0]} -> {pw_seq[-1]})"
            )
        elif len(pw_seq) >= 4 and low_watermark_growth > memory_tolerance_ratio:
            issues.append(
                f"{mem_field} low-watermark rose by {low_watermark_growth:.1%} "
                f"across halves ({early_low} -> {late_low})"
            )

    if all(b.get("open_fds") is not None for b in drain_baselines):
        fd_seq = [int(b["open_fds"]) for b in drain_baselines]
        pw_fds = [int(b["open_fds"]) for b in post_warmup]
        fd_delta = pw_fds[-1] - pw_fds[0]
        fd_slope = _linear_slope(pw_fds)
        fd_tol = max(4, int(max(pw_fds[0], 1) * memory_tolerance_ratio))
        summary["open_fds"] = {
            "first": fd_seq[0],
            "post_warmup_first": pw_fds[0],
            "last": fd_seq[-1],
            "min": min(fd_seq),
            "max": max(fd_seq),
            "net_delta": fd_delta,
            "slope_fds_per_round": round(fd_slope, 2),
        }
        if len(fd_seq) >= 3 and all(fd_seq[i] < fd_seq[i + 1] for i in range(len(fd_seq) - 1)) and (fd_seq[-1] - fd_seq[0]) > fd_tol:
            issues.append(f"open_fds grew monotonically: {fd_seq[0]} -> {fd_seq[-1]}")
        elif len(pw_fds) >= 3 and fd_slope > 0 and fd_delta > fd_tol:
            issues.append(
                f"open_fds post-warmup trend grew by +{fd_delta} (slope={fd_slope:.2f}/round, {pw_fds[0]} -> {pw_fds[-1]})"
            )

    return summary, issues


def detect_monotonic_growth(drain_baselines: list[dict], memory_tolerance_ratio: float = 0.25) -> list[str]:
    _, issues = analyze_memory_drift(drain_baselines, memory_tolerance_ratio=memory_tolerance_ratio)
    return issues


def _post_json(conn: HTTPConnection, path: str, body_bytes: bytes) -> tuple[int, dict | None]:
    conn.request(
        "POST",
        path,
        body=body_bytes,
        headers={"Content-Type": "application/json", "Connection": "keep-alive"},
    )
    resp = conn.getresponse()
    raw = resp.read()
    if resp.status != 200:
        return resp.status, None
    try:
        return resp.status, json.loads(raw)
    except Exception:
        return resp.status, None


def run_probe_round(
    host: str,
    port: int,
    probe_path: str,
    probe_body: str,
    stop_event: threading.Event,
    concurrency: int,
    rate_rps: float,
) -> tuple[list[threading.Thread], dict, BoundedLatencyHistogram]:
    stats = {"sent": 0, "ok": 0, "business_ok": 0, "errors": 0}
    hist = BoundedLatencyHistogram()
    lock = threading.Lock()
    body_bytes = probe_body.encode()
    per_worker_interval = (concurrency / rate_rps) if rate_rps > 0 else 0.0

    def worker() -> None:
        conn = None
        next_t = time.monotonic()
        try:
            while not stop_event.is_set():
                if per_worker_interval > 0:
                    now = time.monotonic()
                    if next_t > now:
                        stop_event.wait(min(next_t - now, 0.05))
                        continue
                    next_t += per_worker_interval
                ok = False
                business_ok = False
                t0 = time.monotonic()
                try:
                    if conn is None:
                        conn = HTTPConnection(host, port, timeout=5.0)
                    status, payload = _post_json(conn, probe_path, body_bytes)
                    ok = status == 200
                    business_ok = ok and isinstance(payload, dict) and (
                        "reply" in payload or "accepted" in payload
                    )
                except Exception:
                    if conn is not None:
                        try:
                            conn.close()
                        except Exception:
                            pass
                        conn = None
                elapsed = time.monotonic() - t0
                if business_ok:
                    hist.record_seconds(elapsed)
                with lock:
                    stats["sent"] += 1
                    if business_ok:
                        stats["ok"] += 1
                        stats["business_ok"] += 1
                    else:
                        stats["errors"] += 1
        finally:
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass

    threads = [threading.Thread(target=worker, daemon=True) for _ in range(max(1, concurrency))]
    for t in threads:
        t.start()
    return threads, stats, hist


def prepare_rooms_workload(host: str, port: int, room_count: int, room_capacity: int) -> None:
    conn = HTTPConnection(host, port, timeout=5.0)
    try:
        for room_id in range(1, room_count + 1):
            status, payload = _post_json(conn, "/create", json.dumps([room_id, room_capacity]).encode())
            if status != 200 or not isinstance(payload, dict):
                raise RuntimeError(f"failed to create room {room_id}: status={status} payload={payload!r}")
            reply = payload.get("reply", {}).get("string")
            if reply not in ("created", "exists"):
                raise RuntimeError(f"unexpected create reply for room {room_id}: {payload!r}")
    finally:
        conn.close()


def run_rooms_round(
    host: str,
    port: int,
    stop_event: threading.Event,
    concurrency: int,
    rate_rps: float,
    room_count: int,
) -> tuple[list[threading.Thread], dict, BoundedLatencyHistogram]:
    """Bounded join -> members -> leave -> members churn with strict business verification."""
    stats = {"sent": 0, "ok": 0, "business_ok": 0, "errors": 0}
    hist = BoundedLatencyHistogram()
    lock = threading.Lock()
    # Each cycle issues 4 requests (join, members, leave, members).
    per_worker_interval = ((concurrency * 4) / rate_rps) if rate_rps > 0 else 0.0

    def worker(worker_idx: int) -> None:
        conn = None
        next_t = time.monotonic()
        seq = 0
        try:
            while not stop_event.is_set():
                if per_worker_interval > 0:
                    now = time.monotonic()
                    if next_t > now:
                        stop_event.wait(min(next_t - now, 0.05))
                        continue
                    next_t += per_worker_interval
                seq += 1
                room_id = ((worker_idx + seq) % room_count) + 1
                user_id = worker_idx * 1000 + (seq % 16) + 1
                steps = (
                    (f"/rooms/{room_id}/join", json.dumps([user_id]).encode(), "join"),
                    (f"/rooms/{room_id}/members", b"[]", "members_present"),
                    (f"/rooms/{room_id}/leave", json.dumps([user_id]).encode(), "leave"),
                    (f"/rooms/{room_id}/members", b"[]", "members_absent"),
                )
                for path, body, kind in steps:
                    if stop_event.is_set() and kind == "join":
                        break
                    ok = False
                    t0 = time.monotonic()
                    try:
                        if conn is None:
                            conn = HTTPConnection(host, port, timeout=5.0)
                        status, payload = _post_json(conn, path, body)
                        if status == 200 and isinstance(payload, dict):
                            reply = payload.get("reply")
                            if kind == "join":
                                ok = isinstance(reply, dict) and reply.get("string") in ("joined", "present")
                            elif kind == "leave":
                                ok = isinstance(reply, dict) and reply.get("string") in ("left", "absent")
                            elif kind == "members_present":
                                members = reply.get("int_list") if isinstance(reply, dict) else None
                                ok = isinstance(members, list) and user_id in members
                            elif kind == "members_absent":
                                members = reply.get("int_list") if isinstance(reply, dict) else None
                                ok = isinstance(members, list) and user_id not in members
                    except Exception:
                        if conn is not None:
                            try:
                                conn.close()
                            except Exception:
                                pass
                            conn = None
                    elapsed = time.monotonic() - t0
                    if ok:
                        hist.record_seconds(elapsed)
                    with lock:
                        stats["sent"] += 1
                        if ok:
                            stats["ok"] += 1
                            stats["business_ok"] += 1
                        else:
                            stats["errors"] += 1
        finally:
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass

    threads = [
        threading.Thread(target=worker, args=(idx,), daemon=True)
        for idx in range(max(1, concurrency))
    ]
    for t in threads:
        t.start()
    return threads, stats, hist


@contextmanager
def _local_agent_notes_service():
    """Minimal loopback HTTP notes CRUD service for `--workload agent`."""
    state = {"lock": threading.Lock(), "next_id": 1, "notes": {}}

    class NotesHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def _send_json(self, status: int, payload: dict) -> None:
            body = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _read_body(self) -> dict:
            length = int(self.headers.get("Content-Length") or 0)
            return json.loads(self.rfile.read(length).decode()) if length else {}

        def do_POST(self) -> None:
            if self.path != "/notes":
                self._send_json(404, {"error": "unknown path"})
                return
            payload = self._read_body()
            with state["lock"]:
                note_id = state["next_id"]
                state["next_id"] += 1
                note = {"id": note_id, "title": str(payload.get("title", "")), "done": False}
                state["notes"][note_id] = note
            self._send_json(201, note)

        def do_GET(self) -> None:
            try:
                note_id = int(self.path.removeprefix("/notes/"))
            except ValueError:
                self._send_json(404, {"error": "unknown path"})
                return
            with state["lock"]:
                note = state["notes"].get(note_id)
            if note is None:
                self._send_json(404, {"error": "missing"})
            else:
                self._send_json(200, note)

        def do_DELETE(self) -> None:
            try:
                note_id = int(self.path.removeprefix("/notes/"))
            except ValueError:
                self._send_json(404, {"error": "unknown path"})
                return
            with state["lock"]:
                note = state["notes"].pop(note_id, None)
            if note is None:
                self._send_json(404, {"error": "missing"})
            else:
                self._send_json(200, note)

    server = ThreadingHTTPServer(("127.0.0.1", 0), NotesHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        port = server.server_address[1]
        yield f"http://127.0.0.1:{port}", port
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def _agent_wait_result(conn: HTTPConnection, sid: int, req_id: int, timeout_s: float = 8.0) -> tuple[bool, dict | None]:
    deadline = time.monotonic() + timeout_s
    body = json.dumps([req_id]).encode()
    while time.monotonic() < deadline:
        status, payload = _post_json(conn, f"/sessions/{sid}/result", body)
        if status != 200 or not isinstance(payload, dict):
            return False, None
        reply = payload.get("reply")
        if not isinstance(reply, dict):
            return False, None
        outcome = reply.get("outcome", {}).get("string") if isinstance(reply.get("outcome"), dict) else None
        if outcome and outcome != "pending":
            return True, reply
        time.sleep(0.005)
    return False, None


def next_agent_session_slot(
    session_state: dict,
    max_cycles_per_session: int = 10,
    max_sid: int = 65535,
) -> tuple[int, int]:
    """Allocate a `(sid, req_base)` pair staying strictly within Agent's 32-key
    per-session deduplication limit (3 ops/cycle * 10 cycles = 30 keys <= 32)."""
    with session_state["lock"]:
        sid = session_state["current_sid"]
        cycle = session_state["current_cycle"]
        if sid == 0 or cycle >= max_cycles_per_session:
            sid = session_state["next_sid"]
            if sid > max_sid:
                raise RuntimeError(f"exhausted agent session ID space (>{max_sid})")
            session_state["next_sid"] = sid + 1
            session_state["current_sid"] = sid
            cycle = 0
        session_state["current_cycle"] = cycle + 1
        return sid, cycle * 10


def run_agent_round(
    host: str,
    port: int,
    service_url: str,
    stop_event: threading.Event,
    concurrency: int,
    rate_rps: float,
    session_pool: int,
    round_idx: int,
    agent_state: dict | None = None,
) -> tuple[list[threading.Thread], dict, BoundedLatencyHistogram]:
    """Bounded session open -> create/read/delete -> close churn with business verification."""
    stats = {"sent": 0, "ok": 0, "business_ok": 0, "errors": 0}
    hist = BoundedLatencyHistogram()
    lock = threading.Lock()
    # Each cycle performs 1 full session lifecycle (open, wait_ready, create, read, delete, close).
    per_worker_interval = (concurrency / rate_rps) if rate_rps > 0 else 0.0
    _ = (session_pool, round_idx)
    if agent_state is None:
        agent_state = {"next_sid": 1, "lock": threading.Lock()}

    def alloc_sid() -> int:
        with agent_state["lock"]:
            sid = agent_state["next_sid"]
            if sid > 65535:
                raise RuntimeError("exhausted agent session ID space (>65535)")
            agent_state["next_sid"] = sid + 1
            return sid

    def worker(worker_idx: int) -> None:
        conn = None
        next_t = time.monotonic()
        local_slot = {"current_sid": 0, "current_cycle": 0, "next_sid": 0, "lock": threading.Lock()}
        _ = worker_idx
        try:
            while not stop_event.is_set():
                if per_worker_interval > 0:
                    now = time.monotonic()
                    if next_t > now:
                        stop_event.wait(min(next_t - now, 0.05))
                        continue
                    next_t += per_worker_interval
                if local_slot["current_sid"] == 0 or local_slot["current_cycle"] >= 10:
                    local_slot["current_sid"] = alloc_sid()
                    local_slot["current_cycle"] = 0
                sid = local_slot["current_sid"]
                req_base = local_slot["current_cycle"] * 10
                local_slot["current_cycle"] += 1
                ok = False
                t0 = time.monotonic()
                try:
                    if conn is None:
                        conn = HTTPConnection(host, port, timeout=5.0)
                    st, p = _post_json(conn, "/open", json.dumps([sid, service_url, 3000]).encode())
                    opened = st == 200 and isinstance(p, dict) and p.get("reply", {}).get("string") in ("opened", "exists")
                    if opened:
                        st, p = _post_json(conn, f"/sessions/{sid}/wait_ready", b"[]")
                        ready = st == 200 and isinstance(p, dict) and p.get("reply") == 1
                    else:
                        ready = False
                    note_id = 0
                    if ready:
                        st, p = _post_json(
                            conn,
                            f"/sessions/{sid}/create",
                            json.dumps([req_base + 1, f"soak-{sid}-{req_base}"]).encode(),
                        )
                        if st == 200 and isinstance(p, dict) and p.get("reply", {}).get("string") == "inflight":
                            done, receipt = _agent_wait_result(conn, sid, req_base + 1)
                            if done and receipt and receipt.get("outcome", {}).get("string") == "completed" and receipt.get("status") == 201:
                                note_id = int(receipt.get("note_id", 0))
                    if note_id > 0:
                        st, p = _post_json(conn, f"/sessions/{sid}/read", json.dumps([req_base + 2, note_id]).encode())
                        read_ok = False
                        if st == 200 and isinstance(p, dict) and p.get("reply", {}).get("string") == "inflight":
                            done, receipt = _agent_wait_result(conn, sid, req_base + 2)
                            read_ok = bool(done and receipt and receipt.get("status") == 200 and receipt.get("note_id") == note_id)
                        del_ok = False
                        if read_ok:
                            st, p = _post_json(conn, f"/sessions/{sid}/delete", json.dumps([req_base + 3, note_id]).encode())
                            if st == 200 and isinstance(p, dict) and p.get("reply", {}).get("string") == "inflight":
                                done, receipt = _agent_wait_result(conn, sid, req_base + 3)
                                del_ok = bool(done and receipt and receipt.get("status") == 200)
                        if del_ok:
                            st, p = _post_json(conn, f"/sessions/{sid}/close", b"[]")
                            if st == 200 and isinstance(p, dict) and p.get("reply", {}).get("string") == "closing":
                                deadline = time.monotonic() + 5.0
                                while time.monotonic() < deadline:
                                    rst, _ = _post_json(conn, f"/sessions/{sid}/recovery", b"[]")
                                    if rst == 404:
                                        ok = True
                                        break
                                    time.sleep(0.01)
                except Exception:
                    if conn is not None:
                        try:
                            conn.close()
                        except Exception:
                            pass
                        conn = None
                elapsed = time.monotonic() - t0
                if ok:
                    hist.record_seconds(elapsed)
                with lock:
                    stats["sent"] += 1
                    if ok:
                        stats["ok"] += 1
                        stats["business_ok"] += 1
                    else:
                        stats["errors"] += 1
        finally:
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass

    threads = [
        threading.Thread(target=worker, args=(idx,), daemon=True)
        for idx in range(max(1, concurrency))
    ]
    for t in threads:
        t.start()
    return threads, stats, hist


def run_soak(
    host: str,
    port: int,
    pid: int,
    tier: str,
    probe_path: str | None,
    probe_body: str | None,
    drain_timeout_s: float = 10.0,
    admin_host: str | None = None,
    admin_port: int | None = None,
    admin_token: str | None = None,
    concurrency: int = 2,
    rate_rps: float = 20.0,
    workload: str = "probe",
    room_count: int = 8,
    room_capacity: int = 16,
    agent_service_url: str | None = None,
    gateway_port: int | None = None,
    gateway_secret: bytes | None = None,
    memory_tolerance_ratio: float = 0.25,
) -> dict:
    cfg = TIERS[tier]
    metrics_host = admin_host or host
    metrics_port = admin_port or port
    started = time.monotonic()

    live_sessions = room_count if workload == "rooms" else (0 if workload == "agent" else None)
    if workload == "rooms":
        prepare_rooms_workload(host, port, room_count, room_capacity)
    elif workload == "agent" and not agent_service_url:
        raise ValueError("--agent-service-url is required for agent workload when not managed")
    elif workload == "gateway":
        if gateway_port is None:
            gateway_port = gw_soak.prepare_gateway_workload(host, port)
        if gateway_secret is None:
            gateway_secret = b"whsec_soak_gateway_secret"

    time.sleep(cfg["warmup_s"])
    initial_metrics = fetch_metrics(metrics_host, metrics_port, token=admin_token)
    initial_completed = optional_int(initial_metrics, "completed_messages")

    samples = []
    drain_baselines = []
    load_rounds = []
    rounds = cfg["rounds"]
    per_round_s = max(cfg["duration_s"] / rounds, 0.2)
    agent_state = {"next_sid": 1, "lock": threading.Lock()}

    for round_idx in range(rounds):
        round_start = time.monotonic()
        round_end = round_start + per_round_s
        stop_load = threading.Event()
        workers: list[threading.Thread] = []
        stats: dict | None = None
        hist: BoundedLatencyHistogram | None = None
        if workload == "rooms":
            workers, stats, hist = run_rooms_round(
                host, port, stop_load, concurrency, rate_rps, room_count
            )
        elif workload == "agent":
            workers, stats, hist = run_agent_round(
                host,
                port,
                agent_service_url,
                stop_load,
                concurrency,
                rate_rps,
                room_count,
                round_idx,
                agent_state=agent_state,
            )
        elif workload == "gateway":
            workers, stats, hist = gw_soak.run_gateway_round(
                host,
                gateway_port,
                gateway_secret,
                stop_load,
                concurrency,
                rate_rps,
                BoundedLatencyHistogram,
            )
        elif workload == "probe" and probe_path:
            workers, stats, hist = run_probe_round(
                host, port, probe_path, probe_body or "[]", stop_load, concurrency, rate_rps
            )
        try:
            while time.monotonic() < round_end:
                metrics = fetch_metrics(metrics_host, metrics_port, token=admin_token)
                samples.append(
                    extract_sample(metrics, pid, time.monotonic() - started, live_sessions=live_sessions)
                )
                remaining = round_end - time.monotonic()
                if remaining > 0:
                    time.sleep(min(cfg["interval_s"], remaining))
        finally:
            stop_load.set()
            for w in workers:
                w.join(timeout=5.0)
        elapsed = max(time.monotonic() - round_start, 1e-6)
        if stats is not None and hist is not None:
            sent = stats["sent"]
            load_rounds.append({
                "round": round_idx + 1,
                "workload": workload,
                "concurrency": concurrency,
                "target_rps": rate_rps,
                "sent": sent,
                "ok": stats["ok"],
                "business_ok": stats["business_ok"],
                "errors": stats["errors"],
                "success_rate": round(stats["business_ok"] / sent, 4) if sent else 0.0,
                "achieved_rps": round(sent / elapsed, 2),
                "latency_ms": hist.summary(),
            })
        drain_baselines.append(
            wait_until_drained(
                metrics_host,
                metrics_port,
                pid,
                started,
                timeout_s=drain_timeout_s,
                admin_token=admin_token,
                live_sessions=live_sessions,
                expected_idle_host_io=1 if workload == "gateway" else 0,
            )
        )

    memory_drift, issues = analyze_memory_drift(
        drain_baselines, memory_tolerance_ratio=memory_tolerance_ratio
    )
    final_completed = drain_baselines[-1].get("completed_messages") if drain_baselines else None
    completed_delta = (
        final_completed - initial_completed
        if initial_completed is not None and final_completed is not None
        else None
    )

    total_business_ok = sum(r["business_ok"] for r in load_rounds)
    if workload != "external":
        if not load_rounds:
            issues.append(
                "no load generator ran (pass --workload rooms, --probe-path, or --workload external)"
            )
        elif total_business_ok == 0:
            issues.append("soak completed 0 verified business operations")
    elif completed_delta is not None and completed_delta <= 0:
        issues.append("external soak observed 0 completed_messages delta (sampling without business work)")

    for rnd in load_rounds:
        if rnd["sent"] == 0:
            issues.append(f"round {rnd['round']} sent 0 requests")
        elif rnd["errors"] > 0:
            issues.append(
                f"round {rnd['round']} had {rnd['errors']}/{rnd['sent']} failed requests "
                f"(success_rate={rnd['success_rate']:.4f})"
            )

    recent_faults = None
    if issues:
        info = fetch_info(metrics_host, metrics_port, token=admin_token)
        if isinstance(info, dict):
            recent_faults = info.get("recent_faults")

    return {
        "tier": tier,
        "workload": workload,
        "config": cfg,
        "load_config": {
            "concurrency": concurrency,
            "target_rps": rate_rps,
            "room_count": room_count if workload == "rooms" else None,
            "room_capacity": room_capacity if workload == "rooms" else None,
        },
        "completed_messages_delta": completed_delta,
        "load_rounds": load_rounds,
        "samples": samples,
        "drain_baselines": drain_baselines,
        "memory_drift": memory_drift,
        "recent_faults": recent_faults,
        "issues": issues,
        "passed": len(issues) == 0,
    }


def summarize_repeat_runs(reports: list[dict]) -> dict:
    """Compute fluctuation bands across repeated short soak runs."""
    p99s: list[float] = []
    error_rates: list[float] = []
    req_growths: list[float] = []
    rss_growths: list[float] = []
    for rep in reports:
        for rnd in rep.get("load_rounds", []):
            p99 = rnd.get("latency_ms", {}).get("p99_ms")
            if p99 is not None:
                p99s.append(p99)
            sent = rnd.get("sent", 0)
            if sent > 0:
                error_rates.append(rnd.get("errors", 0) / sent)
        drift = rep.get("memory_drift", {})
        if "allocator_requested_bytes" in drift:
            req_growths.append(drift["allocator_requested_bytes"]["post_warmup_net_growth_ratio"])
        if "rss_bytes" in drift:
            rss_growths.append(drift["rss_bytes"]["post_warmup_net_growth_ratio"])

    def band(vals: list[float]) -> dict | None:
        if not vals:
            return None
        return {
            "min": round(min(vals), 4),
            "median": round(statistics.median(vals), 4),
            "max": round(max(vals), 4),
        }

    return {
        "runs": len(reports),
        "all_passed": all(r.get("passed", False) for r in reports),
        "p99_ms_band": band(p99s),
        "error_rate_band": band(error_rates),
        "allocator_requested_growth_band": band(req_growths),
        "rss_growth_band": band(rss_growths),
    }


def _run_once(args: argparse.Namespace) -> dict:
    if args.managed_bundle is not None:
        with tempfile.TemporaryDirectory(prefix="wings-soak-") as tmp:
            drain_path = args.drain_report or (Path(tmp) / "drain_report.json")
            cmd = [
                str(args.runtime),
                "serve",
                "--trusted",
                str(args.managed_bundle),
                "--http",
                f"{args.host}:0",
                "--admin-http",
                f"{args.host}:0",
            ]
            if args.rpc:
                cmd.extend(["--rpc", args.rpc])
            if args.http_route:
                cmd.extend(["--http-route", args.http_route])
            if args.workers:
                cmd.extend(["--workers", str(args.workers)])
            service_ctx = (
                _local_agent_notes_service()
                if args.workload == "agent" and not args.agent_service_url
                else None
            )
            gateway_ctx = (
                gw_soak.local_gateway_backends()
                if args.workload == "gateway"
                else None
            )
            service_url = args.agent_service_url
            gateway_info = None
            env = dict(os.environ)
            env["WINGS_DRAIN_REPORT_PATH"] = str(drain_path)
            if service_ctx is not None:
                service_url, service_port = service_ctx.__enter__()
                store_dir = args.store_dir or (Path(tmp) / "store")
                store_dir.mkdir(parents=True, exist_ok=True)
                cmd.extend([
                    "--host-io", "io.tcp",
                    "--host-io", "clock.now_ms",
                    "--tcp-allow", f"127.0.0.1:{service_port}",
                    "--store-dir", str(store_dir),
                ])
            elif gateway_ctx is not None:
                gateway_info = gateway_ctx.__enter__()
                env["WEBHOOK_SECRET"] = gateway_info["secret"].decode("ascii")
                env["UPSTREAM_AI_URL"] = gateway_info["ai_url"]
                env["REDIS_ADDR"] = gateway_info["redis_addr"]
                env["REDIS_PASS"] = gateway_info["redis_pass"]
                cmd.extend([
                    "--drain-timeout-secs", "5",
                    "--config-env", "WEBHOOK_SECRET,UPSTREAM_AI_URL,REDIS_ADDR,REDIS_PASS",
                    "--host-io", "io.tcp,io.tcp.listen,clock.now_ms,clock.monotonic_ms,rand.bytes",
                    "--tcp-allow", f"127.0.0.1:{gateway_info['ai_port']},127.0.0.1:{gateway_info['redis_port']}",
                    "--heap-records", "2048",
                    "--spawn-heap", "EventHub=2048",
                    "--spawn-heap", "GatewayShard=2048",
                    "--spawn-heap", "TaskWorker=1024",
                    "--spawn-heap", "StreamClient=1024",
                    "--spawn-heap", "RedisClient=1024",
                ])
            elif args.store_dir:
                args.store_dir.mkdir(parents=True, exist_ok=True)
                cmd.extend(["--store-dir", str(args.store_dir)])
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
            rpc_host = None
            rpc_port = None
            try:
                line = proc.stdout.readline()
                if not line:
                    stderr = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"wings-runtime serve exited before announcing ports: {stderr}")
                announced = json.loads(line)
                addr = announced["listening"].removeprefix("http://")
                host, port_s = addr.rsplit(":", 1)
                rpc_host, rpc_port = host, int(port_s)
                admin_addr = announced["admin"].removeprefix("http://")
                admin_host, admin_port_s = admin_addr.rsplit(":", 1)
                report = run_soak(
                    host,
                    int(port_s),
                    proc.pid,
                    args.tier,
                    args.probe_path,
                    args.probe_body,
                    args.drain_timeout_s,
                    admin_host=admin_host,
                    admin_port=int(admin_port_s),
                    admin_token=args.admin_token,
                    concurrency=args.concurrency,
                    rate_rps=args.rate_rps,
                    workload=args.workload,
                    room_count=args.room_count,
                    room_capacity=args.room_capacity,
                    agent_service_url=service_url,
                    gateway_secret=gateway_info["secret"] if gateway_info else None,
                    memory_tolerance_ratio=args.memory_tolerance_ratio,
                )
            finally:
                if args.workload == "gateway" and rpc_host and rpc_port:
                    gw_soak.stop_gateway_workload(rpc_host, rpc_port)
                    time.sleep(0.1)
                proc.terminate()
                proc.wait(timeout=10)
                if service_ctx is not None:
                    service_ctx.__exit__(None, None, None)
                if gateway_ctx is not None:
                    gateway_ctx.__exit__(None, None, None)
            expected_timers = (
                args.expected_pending_timers
                if args.expected_pending_timers is not None
                else (args.room_count if args.workload == "rooms" else 0)
            )
            try:
                report["drain_report"] = verify_drain_report(
                    drain_path, expected_pending_timers=expected_timers
                )
            except Exception as exc:
                report["drain_report_error"] = str(exc)
                report["issues"].append(f"drain_report verification failed: {exc}")
                report["passed"] = False
            return report

    if args.port is None or args.pid is None:
        raise ValueError("--port and --pid are required unless --managed-bundle is given")
    report = run_soak(
        args.host,
        args.port,
        args.pid,
        args.tier,
        args.probe_path,
        args.probe_body,
        args.drain_timeout_s,
        admin_host=args.admin_host,
        admin_port=args.admin_port,
        admin_token=args.admin_token,
        concurrency=args.concurrency,
        rate_rps=args.rate_rps,
        workload=args.workload,
        room_count=args.room_count,
        room_capacity=args.room_capacity,
        agent_service_url=args.agent_service_url,
        memory_tolerance_ratio=args.memory_tolerance_ratio,
    )
    if args.drain_report is not None:
        expected_timers = (
            args.expected_pending_timers
            if args.expected_pending_timers is not None
            else (args.room_count if args.workload == "rooms" else 0)
        )
        try:
            report["drain_report"] = verify_drain_report(
                args.drain_report, expected_pending_timers=expected_timers
            )
        except Exception as exc:
            report["drain_report_error"] = str(exc)
            report["issues"].append(f"drain_report verification failed: {exc}")
            report["passed"] = False
    return report


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Application resource baseline soak harness (P1.2)")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=None)
    parser.add_argument("--admin-host", default=None)
    parser.add_argument("--admin-port", type=int, default=None)
    parser.add_argument("--admin-token", default=os.environ.get("WINGS_ADMIN_TOKEN"))
    parser.add_argument("--pid", type=int, default=None)
    parser.add_argument("--tier", choices=tuple(TIERS.keys()), default="smoke")
    parser.add_argument("--workload", choices=("probe", "rooms", "agent", "gateway", "external"), default="probe")
    parser.add_argument("--agent-service-url", default=None)
    parser.add_argument("--store-dir", type=Path, default=None)
    parser.add_argument("--probe-path", default=None)
    parser.add_argument("--probe-body", default="[]")
    parser.add_argument("--room-count", type=int, default=8)
    parser.add_argument("--room-capacity", type=int, default=16)
    parser.add_argument("--concurrency", type=int, default=2)
    parser.add_argument("--rate-rps", type=float, default=20.0)
    parser.add_argument("--memory-tolerance-ratio", type=float, default=0.25)
    parser.add_argument("--drain-timeout-s", type=float, default=10.0)
    parser.add_argument(
        "--expected-pending-timers",
        type=int,
        default=None,
        help="Max expected long-lived timers at shutdown (defaults to room_count for rooms workload, 0 otherwise)",
    )
    parser.add_argument("--drain-report", type=Path, default=None)
    parser.add_argument("--managed-bundle", type=Path, default=None, help="Launch wings-runtime serve for this bundle and verify DrainReport on exit")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--rpc", default=None)
    parser.add_argument("--http-route", default=None)
    parser.add_argument("--workers", type=int, default=None)
    parser.add_argument("--repeat", type=int, default=1, help="Repeat short runs to measure fluctuation bands")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args(argv)

    if args.repeat <= 1:
        result = _run_once(args)
        passed = result["passed"]
    else:
        runs = [_run_once(args) for _ in range(args.repeat)]
        band = summarize_repeat_runs(runs)
        result = {"repeat_summary": band, "runs": runs, "passed": band["all_passed"]}
        passed = result["passed"]

    encoded = json.dumps(result, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded + "\n")
    print(encoded)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
