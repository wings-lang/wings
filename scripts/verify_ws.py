#!/usr/bin/env python3
"""End-to-end verification and sharded scale benchmark for examples/ws-echo-server.wings.

Covers:
1. WebSocket upgrade followed by OP_SUBSCRIBE.
2. Normal bidirectional text frames (including 126-byte extended length).
3. Fragmented TCP delivery (a single WS frame split across multiple TCP writes).
4. Coalesced TCP delivery (multiple WS frames delivered in a single TCP read).
5. Graceful close frame, abrupt disconnect, and reconnect cleanup.
6. Optional sharded scale probe (`--shards` × `--conns-per-shard`, up to 50,000+ steady
   connections) measuring echo throughput, p50/p99 echo latency, slow-reader recovery,
   disconnect cleanup, reconnect success rate, RSS delta, and per-thread CPU.
"""

from http.client import HTTPConnection
import argparse
import json
import os
from pathlib import Path
import selectors
import socket
import subprocess
import sys
import tempfile
import time

from measure_thread_cpu import cpu_delta_ms, thread_times

ROOT = Path(__file__).resolve().parent.parent


def rpc(proc, message, args):
    proc.stdin.write(json.dumps({"message": message, "args": args}) + "\n")
    proc.stdin.flush()
    out = proc.stdout.readline()
    if not out:
        raise RuntimeError(f"wings-runtime exited unexpectedly: {proc.stderr.read()}")
    parsed = json.loads(out)
    if "error" in parsed:
        raise RuntimeError(f"RPC {message}({args}) failed: {parsed['error']}")
    return parsed


def encode_client_text_frame(text: bytes, mask=b"\x12\x34\x56\x78") -> bytes:
    n = len(text)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(text))
    if n < 126:
        hdr = bytes([0x81, 0x80 | n])
    else:
        assert n < 65536
        hdr = bytes([0x81, 0x80 | 126, (n >> 8) & 0xFF, n & 0xFF])
    return hdr + mask + masked


def encode_client_close_frame(mask=b"\xaa\xbb\xcc\xdd") -> bytes:
    return bytes([0x88, 0x80]) + mask


def parse_server_text_frames(buf: bytes):
    """Parse complete unmasked server text frames (0x81), returning (payloads, remainder)."""
    frames = []
    offset = 0
    n = len(buf)
    while offset + 2 <= n:
        b0 = buf[offset]
        b1 = buf[offset + 1]
        if b0 != 0x81:
            raise AssertionError(f"expected server text frame 0x81, got 0x{b0:02x}")
        plen = b1 & 0x7F
        hdr = 2
        if plen == 126:
            if offset + 4 > n:
                break
            plen = (buf[offset + 2] << 8) | buf[offset + 3]
            hdr = 4
        elif plen == 127:
            raise AssertionError("unexpected 64-bit WS frame length in demo")
        if offset + hdr + plen > n:
            break
        frames.append(buf[offset + hdr:offset + hdr + plen])
        offset += hdr + plen
    return frames, buf[offset:]


def recv_exact(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError(f"EOF after {len(buf)}/{n} bytes")
        buf += chunk
    return buf


def recv_server_text_frame(sock):
    head = recv_exact(sock, 2)
    assert head[0] == 0x81, f"expected text frame 0x81, got {head!r}"
    plen = head[1] & 0x7F
    if plen == 126:
        ext = recv_exact(sock, 2)
        plen = (ext[0] << 8) | ext[1]
    return recv_exact(sock, plen)


def connect_shard(port, source_port=0, retries=8):
    last_err = None
    for attempt in range(retries):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.settimeout(5.0)
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            if hasattr(socket, "SO_REUSEPORT"):
                s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
            s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            bind_port = source_port if attempt == 0 else 0
            s.bind(("127.0.0.1", bind_port))
            s.connect(("127.0.0.1", port))
            return s
        except OSError as exc:
            s.close()
            last_err = exc
            if exc.errno not in (48, 49, 98, 99, 54, 104):
                raise
            time.sleep(0.01 * (attempt + 1))
    raise last_err


def ws_connect(port, source_port=0):
    s = connect_shard(port, source_port=source_port)
    s.sendall(
        b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
        b"Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        b"Sec-WebSocket-Version: 13\r\n\r\n"
    )
    hdr = b""
    while b"\r\n\r\n" not in hdr:
        chunk = s.recv(4096)
        if not chunk:
            raise EOFError(f"EOF during WS handshake: {hdr!r}")
        hdr += chunk
    assert hdr.startswith(b"HTTP/1.1 101 Switching Protocols\r\n"), hdr
    return s


def sample_rss_kib(pid):
    try:
        out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
        return int(out) if out else None
    except Exception:
        return None


def pick_free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def fetch_admin_metrics(admin_port):
    if admin_port is None:
        return None
    conn = HTTPConnection("127.0.0.1", admin_port, timeout=5.0)
    try:
        conn.request("GET", "/metrics")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            raise RuntimeError(f"GET /metrics returned {resp.status}: {body!r}")
        return json.loads(body)
    finally:
        conn.close()


def percentile(values, pct):
    if not values:
        return None
    s = sorted(values)
    idx = (len(s) - 1) * pct // 100
    return round(s[idx], 1)


def start_shards(proc, shards, first_read_timeout_ms=None):
    if first_read_timeout_ms is None:
        created = rpc(proc, "start_shards", [shards, "127.0.0.1:0"])["reply"]
    else:
        created = rpc(proc, "start_shards_with_timeout", [shards, "127.0.0.1:0", first_read_timeout_ms])["reply"]
    assert created == shards, f"expected {shards} shards, got {created}"
    ports = []
    for idx in range(shards):
        p = 0
        for _ in range(100):
            p = rpc(proc, "shard_port", [idx])["reply"]
            if p > 0:
                break
            time.sleep(0.02)
        assert p > 0, f"shard {idx} did not bind a port"
        ports.append(p)
    return ports


def verify_first_read_timeout_recovery(runtime_bin, artifact, rounds=3, read_timeout_ms=250):
    """Acceptance test for item 1: 1 listener + 1 connection permit across 3 rounds
    of first-read timeout -> reconnect -> normal WS handshake + echo without restarting."""
    proc = subprocess.Popen(
        [
            str(runtime_bin),
            "serve",
            "--trusted", str(artifact),
            "--actors", "32",
            "--messages", "512",
            "--requests", "512",
            "--inbound-max-sockets", "2",  # 1 listener + 1 connection
            "--host-io", "io.tcp.listen",
            "--rpc", "start,start_shards,start_shards_with_timeout,shard_port,sync_shards,stats,stop_server",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        port = start_shards(proc, 1, first_read_timeout_ms=read_timeout_ms)[0]
        for r in range(rounds):
            silent = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            try:
                silent.settimeout(max(2.0, read_timeout_ms / 1000.0 + 2.0))
                eof = silent.recv(16)
                assert eof == b"", f"round {r}: expected EOF after first-read timeout, got {eof!r}"
            finally:
                silent.close()

            stats = wait_open_sessions(proc, 1, 0, timeout=5.0)
            assert stats[5] >= r + 1, f"round {r}: expected timeout error recorded, got {stats}"

            with ws_connect(port) as client:
                msg = f"ws-recovered-{r}".encode()
                client.sendall(encode_client_text_frame(msg))
                assert recv_server_text_frame(client) == msg
                client.sendall(encode_client_close_frame())
                close_hdr = recv_exact(client, 2)
                assert close_hdr[0] == 0x88, close_hdr
            wait_open_sessions(proc, 1, 0, timeout=5.0)
        rpc(proc, "stop_server", [])
        return {"rounds": rounds, "inbound_max_sockets": 2, "read_timeout_ms": read_timeout_ms}
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def wait_open_sessions(proc, shards, expected, timeout=10.0):
    deadline = time.monotonic() + timeout
    stats = None
    while time.monotonic() < deadline:
        rpc(proc, "sync_shards", [])
        time.sleep(0.01)
        stats = rpc(proc, "stats", [])["reply"]["int_list"]
        if stats[6] == shards and stats[1] == expected:
            return stats
    raise AssertionError(f"expected {expected} open ws sessions across {shards} shards, got {stats}")


def run_protocol_checks(proc, port, shards):
    # 0. Split handshake request line ("GET /w" then "s HTTP/1.1...") and rejected prefix ("GET /ws2 ")
    with connect_shard(port) as bad_s:
        bad_s.sendall(b"GET /ws2 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        resp = b""
        while True:
            chunk = bad_s.recv(4096)
            if not chunk:
                break
            resp += chunk
        assert resp.startswith(b"HTTP/1.1 400 Bad Request\r\n"), resp

    with connect_shard(port) as split_ws:
        split_ws.sendall(b"GET /w")
        time.sleep(0.03)
        split_ws.sendall(
            b"s HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
            b"Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            b"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        hdr = b""
        while b"\r\n\r\n" not in hdr:
            chunk = split_ws.recv(4096)
            if not chunk:
                raise EOFError(f"EOF during split WS handshake: {hdr!r}")
            hdr += chunk
        assert hdr.startswith(b"HTTP/1.1 101 Switching Protocols\r\n"), hdr
        split_ws.sendall(encode_client_close_frame())
        close_hdr = recv_exact(split_ws, 2)
        assert close_hdr[0] == 0x88, close_hdr
    wait_open_sessions(proc, shards, 0)

    # 1. Normal frames + 125/126 boundary + extended-length + fragmented + coalesced
    with ws_connect(port) as s:
        for msg in [b"hello-ws", b"bidirectional-frame-2", b"a" * 125, b"b" * 126, b"x" * 180]:
            s.sendall(encode_client_text_frame(msg))
            assert recv_server_text_frame(s) == msg

        # Fragmented arrival: split a single WS frame into 3 separate TCP writes.
        frag_msg = b"fragmented-across-three-tcp-segments"
        frag_wire = encode_client_text_frame(frag_msg)
        s.sendall(frag_wire[:3])
        time.sleep(0.02)
        s.sendall(frag_wire[3:12])
        time.sleep(0.02)
        s.sendall(frag_wire[12:])
        assert recv_server_text_frame(s) == frag_msg

        # Coalesced arrival: pack 4 WS frames into one TCP sendall().
        batch = [b"coalesced-1", b"coalesced-2", b"coalesced-3", b"coalesced-4"]
        s.sendall(b"".join(encode_client_text_frame(m) for m in batch) + encode_client_close_frame())
        for expected in batch:
            assert recv_server_text_frame(s) == expected

        # Graceful close frame.
        close_hdr = recv_exact(s, 2)
        assert close_hdr[0] == 0x88, close_hdr

    stats = wait_open_sessions(proc, shards, 0)
    assert stats[2] == 10, f"expected 10 echoed frames, got {stats}"
    assert stats[3] >= 1, f"expected >=1 disconnects, got {stats}"

    # 2. Abrupt disconnect without close frame + reconnect recovery.
    s_abrupt = ws_connect(port)
    s_abrupt.sendall(encode_client_text_frame(b"before-abrupt-drop"))
    assert recv_server_text_frame(s_abrupt) == b"before-abrupt-drop"
    s_abrupt.close()
    stats = wait_open_sessions(proc, shards, 0)
    assert stats[3] >= 2, f"expected >=2 disconnects after abrupt drop, got {stats}"

    with ws_connect(port) as s_reconn:
        s_reconn.sendall(encode_client_text_frame(b"after-reconnect"))
        assert recv_server_text_frame(s_reconn) == b"after-reconnect"
        s_reconn.sendall(encode_client_close_frame())
        close_hdr = recv_exact(s_reconn, 2)
        assert close_hdr[0] == 0x88, close_hdr

    stats = wait_open_sessions(proc, shards, 0)
    assert stats[2] == 12, f"expected 12 total echoed frames, got {stats}"
    assert stats[3] >= 3, f"expected >=3 total disconnects, got {stats}"
    return stats


def measure_sharded_scale(
    proc,
    ports,
    conns_per_shard,
    active_conns,
    frames_per_active,
    slow_clients,
    close_batch,
    source_port_base,
    reconnect_sample,
    admin_port=None,
):
    shards = len(ports)
    total_conns = shards * conns_per_shard
    metrics_before = fetch_admin_metrics(admin_port)
    rss_before_kib = sample_rss_kib(proc.pid)
    connect_start = time.monotonic()

    socks = []
    for idx in range(total_conns):
        port = ports[idx % shards]
        src_port = source_port_base + (idx // shards) if source_port_base > 0 else 0
        s = ws_connect(port, source_port=src_port)
        s.setblocking(False)
        socks.append(s)

    slow_socks = []
    for idx in range(slow_clients):
        port = ports[idx % shards]
        s = ws_connect(port)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        slow_socks.append(s)

    expected_open = total_conns + slow_clients
    stats_before = wait_open_sessions(proc, shards, expected_open, timeout=20.0)
    connect_seconds = time.monotonic() - connect_start
    metrics_steady = fetch_admin_metrics(admin_port)
    rss_steady_kib = sample_rss_kib(proc.pid)

    # Pick active connections evenly spread across shards for bidirectional echo measurement.
    active_count = min(active_conns, total_conns)
    stride = max(1, total_conns // active_count)
    active = [socks[(i * stride) % total_conns] for i in range(active_count)]

    # Push slow clients' frames first without reading back yet.
    slow_payload = b"s" * 256
    slow_wire = encode_client_text_frame(slow_payload)
    slow_frames = 32
    for s in slow_socks:
        s.setblocking(True)
        for _ in range(slow_frames):
            s.sendall(slow_wire)

    sel = selectors.DefaultSelector()
    buffers = {}
    sent_ns = {}
    expected_msgs = {}
    received_counts = {}
    for idx, s in enumerate(active):
        sel.register(s, selectors.EVENT_READ)
        buffers[s] = b""
        received_counts[s] = 0

    cpu_before = thread_times(proc.pid)
    echo_start = time.monotonic()
    latencies_us = []
    mismatches = 0
    timeouts = 0

    for round_idx in range(frames_per_active):
        remaining = set(active)
        for idx, s in enumerate(active):
            msg = f"ws-{round_idx}-{idx}".encode()
            expected_msgs[s] = msg
            sent_ns[s] = time.monotonic_ns()
            s.sendall(encode_client_text_frame(msg))
        deadline = time.monotonic() + 10.0
        while remaining and time.monotonic() < deadline:
            ready = sel.select(timeout=0.02)
            candidates = (k.fileobj for k, _ in ready) if ready else list(remaining)
            for s in candidates:
                try:
                    chunk = s.recv(65536)
                except BlockingIOError:
                    continue
                if not chunk:
                    raise EOFError("active WS client disconnected during echo benchmark")
                frames, buffers[s] = parse_server_text_frames(buffers[s] + chunk)
                for payload in frames:
                    latencies_us.append((time.monotonic_ns() - sent_ns[s]) / 1000.0)
                    if payload != expected_msgs[s]:
                        mismatches += 1
                    received_counts[s] += 1
                    remaining.discard(s)
        if remaining:
            timeouts += len(remaining)
            break

    echo_seconds = time.monotonic() - echo_start
    cpu_ms = cpu_delta_ms(cpu_before, thread_times(proc.pid))
    sel.close()

    # Recover slow clients and measure backlog drain time.
    slow_drain_start = time.monotonic()
    slow_missing = 0
    for s in slow_socks:
        s.settimeout(2.0)
        buf = b""
        got = 0
        while got < slow_frames:
            try:
                chunk = s.recv(65536)
            except socket.timeout:
                break
            if not chunk:
                break
            frames, buf = parse_server_text_frames(buf + chunk)
            for payload in frames:
                if payload != slow_payload:
                    mismatches += 1
                got += 1
        slow_missing += max(0, slow_frames - got)
        s.close()
    slow_drain_ms = round((time.monotonic() - slow_drain_start) * 1000.0, 2) if slow_socks else 0.0

    # Batch disconnect all normal connections.
    close_start = time.monotonic()
    for offset in range(0, total_conns, close_batch):
        batch = socks[offset:offset + close_batch]
        for s in batch:
            try:
                s.shutdown(socket.SHUT_WR)
            except OSError:
                pass
        for s in batch:
            s.close()

    stats_after = wait_open_sessions(proc, shards, 0, timeout=20.0)
    disconnect_seconds = time.monotonic() - close_start

    # Reconnect sample across shards to verify full quota recovery & reconnect success rate.
    reconn_ok = 0
    reconn_target = min(reconnect_sample, shards * 4)
    for idx in range(reconn_target):
        try:
            with ws_connect(ports[idx % shards]) as s:
                s.sendall(encode_client_text_frame(b"reconn-ok"))
                if recv_server_text_frame(s) == b"reconn-ok":
                    reconn_ok += 1
        except Exception:
            pass
    stats_final = wait_open_sessions(proc, shards, 0, timeout=10.0)
    metrics_after = fetch_admin_metrics(admin_port)
    rss_after_kib = sample_rss_kib(proc.pid)

    total_echoed = sum(received_counts.values())
    missing = active_count * frames_per_active - total_echoed
    rss_delta_per_conn = None
    if rss_before_kib is not None and rss_steady_kib is not None and expected_open > 0:
        rss_delta_per_conn = round(((rss_steady_kib - rss_before_kib) * 1024) / expected_open, 1)
    rss_residual_kib = (
        rss_after_kib - rss_before_kib
        if rss_before_kib is not None and rss_after_kib is not None
        else None
    )

    def _heap_summary(key):
        if not (metrics_before and metrics_steady and metrics_after):
            return None, None, None, None, None
        b = metrics_before.get(key)
        s = metrics_steady.get(key)
        a = metrics_after.get(key)
        if b is None or s is None or a is None:
            return b, s, a, None, None
        delta = round((s - b) / expected_open, 1) if expected_open > 0 else None
        return b, s, a, delta, a - b

    (
        heap_usable_before,
        heap_usable_steady,
        heap_usable_after,
        heap_usable_delta_per_conn,
        heap_usable_residual,
    ) = _heap_summary("allocator_usable_bytes")
    (
        heap_requested_before,
        heap_requested_steady,
        heap_requested_after,
        heap_requested_delta_per_conn,
        heap_requested_residual,
    ) = _heap_summary("allocator_requested_bytes")

    return {
        "shards": shards,
        "steady_connections": total_conns,
        "slow_connections": slow_clients,
        "active_echo_connections": active_count,
        "frames_per_active": frames_per_active,
        "connect_seconds": round(connect_seconds, 3),
        "disconnect_seconds": round(disconnect_seconds, 3),
        "echo_frames": total_echoed,
        "echo_throughput_fps": round(total_echoed / max(echo_seconds, 1e-6), 1),
        "echo_p50_us": percentile(latencies_us, 50),
        "echo_p99_us": percentile(latencies_us, 99),
        "missing": missing,
        "mismatches": mismatches,
        "timeouts": timeouts,
        "backpressure": stats_after[4] - stats_before[4],
        "operation_errors": stats_final[5],
        "slow_missing": slow_missing,
        "slow_drain_ms": slow_drain_ms,
        "reconnect_attempted": reconn_target,
        "reconnect_ok": reconn_ok,
        "reconnect_success_rate": round(reconn_ok / max(reconn_target, 1), 4),
        "after_disconnect_open": stats_final[1],
        "thread_cpu_ms": cpu_ms,
        "host_io_inflight_steady": metrics_steady.get("host_io_inflight") if metrics_steady else None,
        "host_io_inflight_after": metrics_after.get("host_io_inflight") if metrics_after else None,
        "heap_usable_before_bytes": heap_usable_before,
        "heap_usable_steady_bytes": heap_usable_steady,
        "heap_usable_after_bytes": heap_usable_after,
        "heap_usable_delta_bytes_per_conn": heap_usable_delta_per_conn,
        "heap_usable_residual_bytes": heap_usable_residual,
        "heap_requested_before_bytes": heap_requested_before,
        "heap_requested_steady_bytes": heap_requested_steady,
        "heap_requested_after_bytes": heap_requested_after,
        "heap_requested_delta_bytes_per_conn": heap_requested_delta_per_conn,
        "heap_requested_residual_bytes": heap_requested_residual,
        "rss_before_kib": rss_before_kib,
        "rss_steady_kib": rss_steady_kib,
        "rss_after_kib": rss_after_kib,
        "rss_delta_bytes_per_conn": rss_delta_per_conn,
        "rss_residual_kib": rss_residual_kib,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shards", type=int, default=1)
    parser.add_argument("--conns-per-shard", type=int, default=0,
                        help="Steady connections per shard for scale mode (0 runs protocol checks only)")
    parser.add_argument("--active-conns", type=int, default=256,
                        help="Active connections exchanging bidirectional text frames during scale mode")
    parser.add_argument("--frames", type=int, default=10,
                        help="Echo rounds per active connection during scale mode")
    parser.add_argument("--slow-clients", type=int, default=4)
    parser.add_argument("--inbound-max-sockets", type=int, default=4096)
    parser.add_argument("--io-workers", type=int, choices=range(1, 9), default=1)
    parser.add_argument("--close-batch", type=int, default=1024)
    parser.add_argument("--source-port-base", type=int, default=25000)
    parser.add_argument("--reconnect-sample", type=int, default=64)
    parser.add_argument("--skip-timeout-recovery", action="store_true",
                        help="Skip standalone first-read timeout recovery check")
    args = parser.parse_args()

    if not 1 <= args.shards <= 100:
        parser.error("shards must be in 1..100")
    if args.conns_per_shard < 0 or args.conns_per_shard > 1000:
        parser.error("conns-per-shard must be in 0..1000")
    needed = (args.conns_per_shard + 1) * args.shards + args.slow_clients + 8
    inbound_limit = max(args.inbound_max_sockets, needed)
    if inbound_limit > 65536:
        parser.error("inbound socket budget cannot exceed 65,536")

    profile = os.environ.get("WINGS_PROFILE", "release")
    wings_bin = ROOT / "target" / profile / "wings"
    runtime_bin = ROOT / "target" / profile / "wings-runtime"
    if not wings_bin.is_file() or not runtime_bin.is_file():
        print(f"missing {wings_bin} or {runtime_bin}", file=sys.stderr)
        sys.exit(2)

    with tempfile.TemporaryDirectory(prefix="wings-ws-verify-") as tmp:
        artifact = Path(tmp) / "ws-echo-server"
        subprocess.run(
            [str(wings_bin), "build-app", str(ROOT / "examples" / "ws-echo-server.wings"), "-o", str(artifact)],
            check=True,
            capture_output=True,
        )
        heap_records = max(256, min(1024, (args.conns_per_shard + (args.slow_clients + args.shards - 1) // args.shards) * 2 + 64))
        admin_port = pick_free_port()
        proc = subprocess.Popen(
            [
                str(runtime_bin),
                "serve",
                "--trusted", str(artifact),
                "--actors", str(max(256, args.shards + 32)),
                "--heap-records", str(heap_records),
                "--messages", "4096",
                "--requests", "4096",
                "--inbound-max-sockets", str(inbound_limit),
                "--io-workers", str(args.io_workers),
                "--host-io", "io.tcp.listen",
                "--admin-http", f"127.0.0.1:{admin_port}",
                "--rpc", "start,start_shards,start_shards_with_timeout,shard_port,sync_shards,stats,stop_server",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            ports = start_shards(proc, args.shards)
            port = ports[0]
            stats = run_protocol_checks(proc, port, args.shards)

            scale = None
            if args.conns_per_shard > 0:
                scale = measure_sharded_scale(
                    proc,
                    ports,
                    args.conns_per_shard,
                    args.active_conns,
                    args.frames,
                    args.slow_clients,
                    args.close_batch,
                    args.source_port_base,
                    args.reconnect_sample,
                    admin_port=admin_port,
                )
                assert scale["missing"] == 0, scale
                assert scale["mismatches"] == 0, scale
                assert scale["timeouts"] == 0, scale
                assert scale["slow_missing"] == 0, scale
                assert scale["operation_errors"] == 0, scale
                assert scale["after_disconnect_open"] == 0, scale
                assert scale["reconnect_ok"] == scale["reconnect_attempted"], scale

            rpc(proc, "stop_server", [])
            timeout_recovery = None
            if not args.skip_timeout_recovery:
                timeout_recovery = verify_first_read_timeout_recovery(runtime_bin, artifact)
            print(json.dumps({
                "status": "ok",
                "port": port,
                "shards": args.shards,
                "frames_echoed": stats[2],
                "disconnects": stats[3],
                "cases": [
                    "handshake",
                    "extended_126_frame",
                    "fragmented_tcp_segments",
                    "coalesced_multi_frame_read",
                    "graceful_close",
                    "abrupt_disconnect_and_reconnect",
                ],
                "scale": scale,
                "first_read_timeout_recovery": timeout_recovery,
            }, indent=2))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    main()
