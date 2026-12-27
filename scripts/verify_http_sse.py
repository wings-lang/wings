#!/usr/bin/env python3
"""End-to-end verification and broadcast delivery measurement for examples/http-sse-server.wings.

Verifies:
1. HTTP 200 JSON health check & 404 fallback.
2. Sequenced SSE broadcasts (`id: <seq>\ndata: <msg>\n\n`), tracking client-side
   delivery p50/p99 latency, missing, duplicate, and out-of-order events.
3. Disconnect & reconnect interleaving.
4. Sharded multi-actor SSE subscribers (`start_shards`) with concurrent connections
   and a slow-reader client reported separately.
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


def rpc(proc, message, args, allow_error=False):
    line = json.dumps({"message": message, "args": args}) + "\n"
    proc.stdin.write(line)
    proc.stdin.flush()
    out = proc.stdout.readline()
    if not out:
        err = proc.stderr.read()
        raise RuntimeError(f"wings-runtime exited unexpectedly: {err}")
    parsed = json.loads(out)
    if "error" in parsed and not allow_error:
        raise RuntimeError(f"RPC {message}({args}) failed: {parsed['error']}")
    return parsed


def http_oneshot(port, request_line):
    with socket.create_connection(("127.0.0.1", port), timeout=3.0) as s:
        s.sendall(f"{request_line} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".encode())
        chunks = []
        while True:
            data = s.recv(4096)
            if not data:
                break
            chunks.append(data)
        return b"".join(chunks).decode("utf-8", errors="replace")


def recv_until(sock, needle, timeout=3.0):
    sock.settimeout(timeout)
    buf = b""
    deadline = time.monotonic() + timeout
    while needle not in buf:
        if time.monotonic() > deadline:
            raise TimeoutError(f"did not receive {needle!r}; got {buf!r}")
        chunk = sock.recv(4096)
        if not chunk:
            raise EOFError(f"EOF before {needle!r}; got {buf!r}")
        buf += chunk
    return buf


def percentile(values, pct):
    if not values:
        return None
    s = sorted(values)
    idx = (len(s) - 1) * pct // 100
    return round(s[idx], 1)


def parse_sse_events(buf: bytes):
    """Split complete `\n\n`-delimited SSE events, returning (events, remainder)."""
    events = []
    while True:
        pos = buf.find(b"\n\n")
        if pos == -1:
            break
        block = buf[:pos]
        buf = buf[pos + 2:]
        ev_id = None
        ev_data = None
        for line in block.split(b"\n"):
            if line.startswith(b"id: "):
                ev_id = int(line[4:].strip())
            elif line.startswith(b"data: "):
                ev_data = line[6:].decode("utf-8", errors="replace")
        if ev_data is not None:
            events.append((ev_id, ev_data))
    return events, buf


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


def wait_stats(proc, shards, expected, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rpc(proc, 'sync_shards', [])
        time.sleep(0.01)
        stats = rpc(proc, 'stats', [])['reply']['int_list']
        if stats[7] == shards and stats[1] == expected and stats[6] == 0:
            return stats
    raise TimeoutError(f'expected {expected} subscribers on {shards} idle shards, got {stats}')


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
    of first-read timeout -> reconnect -> normal SSE handshake without restarting."""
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
            "--rpc", "start_shards,start_shards_with_timeout,shard_port,broadcast,sync_shards,stats,stop_server",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        port = start_shards(proc, 1, first_read_timeout_ms=read_timeout_ms)[0]
        for r in range(rounds):
            # Connect and send nothing; wait for server-side first-read timeout & close.
            silent = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            try:
                silent.settimeout(max(2.0, read_timeout_ms / 1000.0 + 2.0))
                eof = silent.recv(16)
                assert eof == b"", f"round {r}: expected EOF after first-read timeout, got {eof!r}"
            finally:
                silent.close()

            # Wait briefly for error accounting, then reconnect with the sole connection permit.
            stats = wait_stats(proc, 1, 0, timeout=5.0)
            assert stats[5] >= r + 1, f"round {r}: expected timeout error recorded, got {stats}"
            assert stats[6] == 0, f"round {r}: expected 0 pending bytes, got {stats}"

            # Normal SSE handshake + one broadcast must succeed on the recycled permit & slot.
            with socket.create_connection(("127.0.0.1", port), timeout=3.0) as client:
                client.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                init = recv_until(client, b": connected\n\n", timeout=3.0)
                assert b"Content-Type: text/event-stream" in init
                wait_stats(proc, 1, 1, timeout=5.0)
                seq = rpc(proc, "broadcast", [f"recovered-{r}"])["reply"]
                assert seq == r + 1, f"round {r}: expected seq {r + 1}, got {seq}"
                ev = recv_until(client, f"id: {seq}\ndata: recovered-{r}\n\n".encode(), timeout=3.0)
                assert f"id: {seq}\ndata: recovered-{r}\n\n".encode() in ev
            stats_after = wait_stats(proc, 1, 0, timeout=5.0)
            assert stats_after[1] == 0 and stats_after[6] == 0, stats_after
        rpc(proc, "stop_server", [])
        return {"rounds": rounds, "inbound_max_sockets": 2, "read_timeout_ms": read_timeout_ms}
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def verify_slow_subscriber_isolation(runtime_bin, artifact, same_shard: bool):
    """Acceptance test for item 2: verify actual backpressure occurs on a paused slow
    subscriber while a healthy subscriber (same-shard or cross-shard) continues receiving
    consecutive, duplicate-free events without blocking, and pending bytes/subs return to baseline."""
    shards = 1 if same_shard else 2
    proc = subprocess.Popen(
        [
            str(runtime_bin),
            "serve",
            "--trusted", str(artifact),
            "--actors", "64",
            "--messages", "4096",
            "--requests", "4096",
            "--inbound-max-sockets", "64",
            "--host-io", "io.tcp.listen",
            "--rpc", "start_shards,start_shards_with_timeout,shard_port,broadcast,sync_shards,stats,stop_server",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        ports = start_shards(proc, shards)
        fast_port = ports[0]
        slow_port = ports[0] if same_shard else ports[1]

        fast = socket.create_connection(("127.0.0.1", fast_port), timeout=5.0)
        fast.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        init_fast = recv_until(fast, b": connected\n\n", timeout=5.0)
        fast_buf = init_fast.split(b": connected\n\n", 1)[1]
        fast.setblocking(False)

        slow = socket.create_connection(("127.0.0.1", slow_port), timeout=5.0)
        slow.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        slow.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        recv_until(slow, b": connected\n\n", timeout=5.0)

        stats0 = wait_stats(proc, shards, 2, timeout=5.0)
        bp0 = stats0[4]

        # Broadcast 8 KiB events until backpressure is observed and slow subscriber is
        # paused/evicted, plus 8 more events to prove healthy client continues uninterrupted.
        payload = "p" * 8192
        sent_seqs = []
        fast_received = []
        broadcast_rejections = 0
        accept_wait_us = []
        delivery_us = []
        sel = selectors.DefaultSelector()
        sel.register(fast, selectors.EVENT_READ)
        saw_bp = False
        extra_after_bp = 0

        for step in range(400):
            first_try_ns = time.monotonic_ns()
            accepted = 0
            while True:
                accepted = rpc(proc, "broadcast", [f"iso-{step}-{payload}"])["reply"]
                if accepted > 0:
                    accept_wait_us.append((time.monotonic_ns() - first_try_ns) / 1000.0)
                    break
                broadcast_rejections += 1
                if time.monotonic_ns() - first_try_ns > 5_000_000_000:
                    raise TimeoutError(f"broadcast blocked at step {step}")
                time.sleep(0.001)
            sent_seqs.append(accepted)

            # Drain healthy subscriber for this sequence.
            deadline = time.monotonic() + 5.0
            got_seq = False
            while not got_seq and time.monotonic() < deadline:
                ready = sel.select(timeout=0.05)
                if not ready:
                    continue
                try:
                    data = fast.recv(65536)
                except BlockingIOError:
                    continue
                if not data:
                    raise EOFError("healthy subscriber disconnected")
                evs, fast_buf = parse_sse_events(fast_buf + data)
                for ev_id, _ev_data in evs:
                    fast_received.append(ev_id)
                    if ev_id == accepted:
                        delivery_us.append((time.monotonic_ns() - first_try_ns) / 1000.0)
                        got_seq = True
            assert got_seq, f"healthy subscriber missed event {accepted} (same_shard={same_shard})"

            if step % 8 == 7 or saw_bp:
                rpc(proc, "sync_shards", [])
                time.sleep(0.005)
                st = rpc(proc, "stats", [])["reply"]["int_list"]
                if st[4] > bp0:
                    saw_bp = True
                if saw_bp:
                    extra_after_bp += 1
                    if extra_after_bp >= 8:
                        break

        sel.close()
        assert saw_bp, f"expected actual backpressure (same_shard={same_shard})"
        assert fast_received == sent_seqs, (
            f"healthy subscriber sequence mismatch (same_shard={same_shard}): "
            f"got {len(fast_received)} vs {len(sent_seqs)}"
        )
        assert broadcast_rejections == 0, f"broadcast rejected {broadcast_rejections} times"

        slow.close()
        fast.close()
        final = wait_stats(proc, shards, 0, timeout=10.0)
        assert final[1] == 0 and final[6] == 0, f"expected baseline subs=0 pending=0, got {final}"
        rpc(proc, "stop_server", [])
        return {
            "mode": "same_shard" if same_shard else "cross_shard",
            "events_delivered": len(fast_received),
            "backpressure_events": final[4] - bp0,
            "broadcast_rejections": broadcast_rejections,
            "accept_wait_p99_us": percentile(accept_wait_us, 99),
            "client_delivery_p99_us": percentile(delivery_us, 99),
            "after_subs": final[1],
            "after_pending_bytes": final[6],
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def connect_shard(port, source_port, retries=8):
    last_err = None
    for attempt in range(retries):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.settimeout(5.0)
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            if hasattr(socket, 'SO_REUSEPORT'):
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
            bind_port = source_port if attempt == 0 else 0
            sock.bind(('127.0.0.1', bind_port))
            sock.connect(('127.0.0.1', port))
            return sock
        except OSError as exc:
            sock.close()
            last_err = exc
            if exc.errno not in (48, 49, 98, 99, 54, 104):
                raise
            time.sleep(0.01 * (attempt + 1))
    raise last_err


def planned_source_port(idx, shards, group, normal_socks, base_port=None):
    if base_port is not None:
        return base_port + (idx // shards)
    return normal_socks[-1].getsockname()[1] if (idx % shards) % group else 0


def measure_sharded_broadcast(
    proc,
    ports,
    conns_per_shard,
    messages,
    slow_clients,
    close_batch,
    slow_drain_pressure_bytes=0,
    source_port_base=None,
    admin_port=None,
):
    shards = len(ports)
    metrics_before = fetch_admin_metrics(admin_port)
    rss_before_kib = sample_rss_kib(proc.pid)
    connect_start = time.monotonic()

    # Open normal subscribers across shards + optional slow readers.
    normal_socks = []
    slow_socks = []
    buffers = {}
    received_seqs = {}
    latencies_us = []
    rpc_dispatch_us = []
    broadcast_accept_wait_us = []
    broadcast_rejections = 0
    drain_wall_us = []
    send_times_ns = {}

    total_conns = shards * conns_per_shard
    group = min(shards, (total_conns + 9999) // 10000)
    connect_resets = 0
    for idx in range(total_conns):
        port = ports[idx % shards]
        source_port = planned_source_port(idx, shards, group, normal_socks, source_port_base)
        try:
            s = connect_shard(port, source_port)
        except ConnectionResetError:
            connect_resets += 1
            s = connect_shard(port, 0)
        s.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        init = recv_until(s, b": connected\n\n", timeout=5.0)
        rem = init.split(b": connected\n\n", 1)[1]
        s.setblocking(False)
        normal_socks.append(s)
        buffers[s] = rem
        received_seqs[s] = []

    for idx in range(slow_clients):
        port = ports[idx % shards]
        s = socket.create_connection(("127.0.0.1", port), timeout=5.0)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        s.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        recv_until(s, b": connected\n\n", timeout=5.0)
        # Deliberately stop reading from slow_socks during broadcast.
        slow_socks.append(s)

    # Wait until all shards register all subscribers.
    expected_total_subs = total_conns + slow_clients
    stats = wait_stats(proc, shards, expected_total_subs)
    connect_seconds = time.monotonic() - connect_start

    sel = selectors.DefaultSelector()
    for s in normal_socks:
        sel.register(s, selectors.EVENT_READ)

    metrics_steady = fetch_admin_metrics(admin_port)
    rss_steady_kib = sample_rss_kib(proc.pid)
    base_seq = stats[8]
    cpu_before = thread_times(proc.pid)
    broadcast_start = time.monotonic()
    incorrect = 0
    polled_reads = 0
    client_read_cpu_ns = 0
    first_byte_us = []
    expected_seqs = []
    payload_pad = ("-" + ("p" * slow_drain_pressure_bytes)) if slow_drain_pressure_bytes > 0 else ""
    for m in range(messages):
        seq = base_seq + m + 1
        expected_seqs.append(seq)
        expected_body = f"msg-{seq}{payload_pad}"
        deadline = time.monotonic() + 5
        first_try_ns = time.monotonic_ns()
        while True:
            t_rpc = time.monotonic_ns()
            send_times_ns[seq] = first_try_ns
            accepted = rpc(proc, "broadcast", [expected_body])["reply"]
            if accepted == seq:
                now_ns = time.monotonic_ns()
                rpc_dispatch_us.append((now_ns - t_rpc) / 1000.0)
                broadcast_accept_wait_us.append((now_ns - first_try_ns) / 1000.0)
                break
            if accepted != 0 or time.monotonic() > deadline:
                raise RuntimeError(f'expected broadcast {seq}, got {accepted}')
            broadcast_rejections += 1
            time.sleep(0.001)
        # Drain available events between broadcasts so large batches don't overflow
        # kernel receive buffers on normal clients.
        remaining = set(normal_socks)
        saw_first = False
        drain_start_ns = time.monotonic_ns()
        drain_deadline = time.monotonic() + 10.0
        while time.monotonic() < drain_deadline:
            ready = sel.select(timeout=0.02)
            t_proc = time.process_time_ns()
            candidates = (key.fileobj for key, _ in ready) if ready else list(remaining)
            for sock in candidates:
                try:
                    data = sock.recv(65536)
                except BlockingIOError:
                    continue
                except ConnectionResetError as exc:
                    rpc(proc, 'sync_shards', [])
                    time.sleep(0.05)
                    raise RuntimeError(f'connection reset at sequence {seq}: {rpc(proc, "stats", [])}') from exc
                if not data:
                    raise EOFError('normal SSE client disconnected during broadcast')
                if not saw_first:
                    saw_first = True
                    first_byte_us.append((time.monotonic_ns() - send_times_ns[seq]) / 1000.0)
                if not ready:
                    polled_reads += 1
                evs, buffers[sock] = parse_sse_events(buffers[sock] + data)
                for ev_id, ev_data in evs:
                    received_seqs[sock].append(ev_id)
                    if ev_id not in send_times_ns or ev_data != f'msg-{ev_id}{payload_pad}':
                        incorrect += 1
                    else:
                        latencies_us.append((time.monotonic_ns() - send_times_ns[ev_id]) / 1000.0)
                    if ev_id == seq:
                        remaining.discard(sock)
            client_read_cpu_ns += time.process_time_ns() - t_proc
            if not remaining and (m + 1 < messages or not ready):
                break
        drain_wall_us.append((time.monotonic_ns() - drain_start_ns) / 1000.0)
        if remaining:
            rpc(proc, 'sync_shards', [])
            time.sleep(0.05)
            raise TimeoutError(
                f'{len(remaining)} clients missing event {seq} after 10 seconds; stats={rpc(proc, "stats", [])}'
            )

    broadcast_seconds = time.monotonic() - broadcast_start
    sel.close()
    cpu_ms = cpu_delta_ms(cpu_before, thread_times(proc.pid))

    missing = 0
    duplicates = 0
    out_of_order = 0
    for s in normal_socks:
        seqs = received_seqs[s]
        seen = set()
        prev = -1
        for seq in seqs:
            if seq in seen:
                duplicates += 1
            seen.add(seq)
            if seq is not None and seq < prev:
                out_of_order += 1
            if seq is not None:
                prev = seq
        for exp in expected_seqs:
            if exp not in seen:
                missing += 1

    # Now drain slow clients to verify recovery after sitting unread and measure backlog drain time.
    slow_received = []
    slow_errors = 0
    slow_drain_start = time.monotonic()
    expected_pairs = [(seq, f'msg-{seq}{payload_pad}') for seq in expected_seqs]
    for s in slow_socks:
        s.settimeout(0.5)
        buf = b""
        while True:
            evs, rem = parse_sse_events(buf)
            if len(evs) >= len(expected_seqs):
                break
            try:
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
            except socket.timeout:
                break
        evs, _ = parse_sse_events(buf)
        slow_received.append(len(evs))
        slow_errors += evs != expected_pairs
        s.close()
    slow_drain_ms = round((time.monotonic() - slow_drain_start) * 1000.0, 2) if slow_socks else 0.0

    close_start = time.monotonic()
    close_resets = 0
    for offset in range(0, total_conns, close_batch):
        batch = normal_socks[offset:offset + close_batch]
        for s in batch:
            try:
                s.shutdown(socket.SHUT_WR)
            except OSError:
                close_resets += 1
        for s in batch:
            s.settimeout(max(0.01, close_start + 30 - time.monotonic()))
            try:
                trailing = s.recv(4096)
            except ConnectionResetError:
                close_resets += 1
                trailing = b""
            if trailing:
                raise AssertionError(f'trailing {trailing!r} after {received_seqs[s]}, missing={missing}, duplicates={duplicates}')
            s.close()

    # Wait for disconnect accounting to settle.
    final_shard = wait_stats(proc, shards, 0)

    metrics_after = fetch_admin_metrics(admin_port)
    rss_after_kib = sample_rss_kib(proc.pid)
    rss_delta_per_conn = None
    if rss_before_kib is not None and rss_steady_kib is not None and expected_total_subs > 0:
        rss_delta_per_conn = round(((rss_steady_kib - rss_before_kib) * 1024) / expected_total_subs, 1)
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
        delta = round((s - b) / expected_total_subs, 1) if expected_total_subs > 0 else None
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
    total_deliveries = total_conns * messages

    return {
        "shards": shards,
        "normal_connections": total_conns,
        "slow_connections": slow_clients,
        "messages": messages,
        'connect_seconds': round(connect_seconds, 3),
        'broadcast_seconds': round(broadcast_seconds, 4),
        'broadcast_deliveries': total_deliveries,
        'broadcast_throughput_dps': round(total_deliveries / max(broadcast_seconds, 1e-6), 1),
        'disconnect_seconds': round(time.monotonic() - close_start, 3),
        'close_batch': close_batch,
        'connect_resets': connect_resets,
        'close_resets': close_resets,
        'connection_base_reservation_bytes': expected_total_subs * 4096,
        'thread_cpu_ms': cpu_ms,
        'writes': final_shard[2] - stats[2],
        'backpressure': final_shard[4] - stats[4],
        'operation_errors': final_shard[5],
        'incorrect': incorrect,
        'polled_reads': polled_reads,
        'rpc_dispatch_p50_us': percentile(rpc_dispatch_us, 50),
        'rpc_dispatch_p99_us': percentile(rpc_dispatch_us, 99),
        'broadcast_rejections': broadcast_rejections,
        'broadcast_accept_wait_p50_us': percentile(broadcast_accept_wait_us, 50),
        'broadcast_accept_wait_p99_us': percentile(broadcast_accept_wait_us, 99),
        'first_byte_p50_us': percentile(first_byte_us, 50),
        'first_byte_p99_us': percentile(first_byte_us, 99),
        'drain_wall_p50_us': percentile(drain_wall_us, 50),
        'drain_wall_p99_us': percentile(drain_wall_us, 99),
        'client_read_cpu_ms': round(client_read_cpu_ns / 1_000_000.0, 2),
        "delivery_p50_us": percentile(latencies_us, 50),
        "delivery_p99_us": percentile(latencies_us, 99),
        "missing": missing,
        "duplicates": duplicates,
        "out_of_order": out_of_order,
        "slow_received_counts": slow_received,
        'slow_errors': slow_errors,
        'slow_drain_ms': slow_drain_ms,
        'pending_bytes_after': final_shard[6],
        "after_disconnect_subs": final_shard[1] if final_shard else None,
        "total_disconnects": final_shard[3] - stats[3],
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
    parser.add_argument("--shards", type=int, default=2)
    parser.add_argument("--conns-per-shard", type=int, default=8)
    parser.add_argument("--messages", type=int, default=5)
    parser.add_argument("--slow-clients", type=int, default=1)
    parser.add_argument("--inbound-max-sockets", type=int, default=4096)
    parser.add_argument("--io-workers", type=int, choices=range(1, 9), default=1)
    parser.add_argument('--close-batch', type=int, default=1024)
    parser.add_argument('--reconnect-rounds', type=int, default=1,
                        help="Number of full connect -> broadcast -> disconnect rounds (tracks RSS trend)")
    parser.add_argument('--payload-bytes', type=int, default=0,
                        help="Extra payload bytes per broadcast message (for slow-reader pressure)")
    parser.add_argument('--source-port-base', type=int, default=20000,
                        help="Base client source port reused across shards (0 for ephemeral)")
    parser.add_argument('--skip-isolation-checks', action='store_true',
                        help="Skip standalone timeout-recovery and slow-subscriber isolation checks")
    args = parser.parse_args()
    if args.close_batch < 1 or args.reconnect_rounds < 1 or args.payload_bytes < 0:
        parser.error('close-batch and reconnect-rounds must be positive; payload-bytes must be non-negative')
    if args.source_port_base < 0 or args.source_port_base > 60000:
        parser.error('source-port-base must be in 0..60000')
    if not 1 <= args.shards <= 100 or min(args.conns_per_shard, args.messages) <= 0 or args.slow_clients < 0:
        parser.error('use 1..100 shards, positive connections and messages, nonnegative slow clients')
    if args.conns_per_shard + (args.slow_clients + args.shards - 1) // args.shards > 1024:
        parser.error('each shard holds at most 1024 connections including slow clients')
    if not (args.conns_per_shard + 1) * args.shards + args.slow_clients <= args.inbound_max_sockets <= 65536:
        parser.error('inbound socket budget must cover all listeners and clients and not exceed 65,536')

    profile = os.environ.get("WINGS_PROFILE", "release")
    wings_bin = ROOT / "target" / profile / "wings"
    runtime_bin = ROOT / "target" / profile / "wings-runtime"
    if not wings_bin.is_file() or not runtime_bin.is_file():
        print(f"missing {wings_bin} or {runtime_bin}", file=sys.stderr)
        sys.exit(2)

    with tempfile.TemporaryDirectory(prefix="wings-sse-verify-") as tmp:
        artifact = Path(tmp) / "http-sse-server"
        subprocess.run(
            [str(wings_bin), "build-app", str(ROOT / "examples" / "http-sse-server.wings"), "-o", str(artifact)],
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
                "--inbound-max-sockets", str(args.inbound_max_sockets),
                "--io-workers", str(args.io_workers),
                "--host-io", "io.tcp.listen",
                "--admin-http", f"127.0.0.1:{admin_port}",
                "--rpc", "start_shards,start_shards_with_timeout,shard_port,broadcast,sync_shards,stats,stop_server",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            ports = start_shards(proc, args.shards)
            port = ports[0]

            # 0. Unexposed pub-on shard callback (`update`) must be rejected over external RPC.
            denied = rpc(proc, "update", [0, 999, 0, {"subs": 0, "writes": 0, "disconnects": 0, "backpressure": 0, "errors": 0, "pending_bytes": 0}], allow_error=True)
            assert "error" in denied, f"expected unexposed pub on 'update' to be rejected, got {denied}"

            # 1. Real HTTP 200 + JSON header/body
            health = http_oneshot(port, "GET /health")
            assert health.startswith("HTTP/1.1 200 OK\r\n"), health
            assert "Content-Type: application/json" in health, health
            assert health.endswith('{"ok":true}'), health

            # 2. Real HTTP 404 (including prefix lookalike GET /events2)
            missing = http_oneshot(port, "GET /missing")
            assert missing.startswith("HTTP/1.1 404 Not Found\r\n"), missing
            assert missing.endswith("not found"), missing
            lookalike = http_oneshot(port, "GET /events2")
            assert lookalike.startswith("HTTP/1.1 404 Not Found\r\n"), lookalike
            assert lookalike.endswith("not found"), lookalike

            # 2b. Split request line: "GET /eve" then "nts " must buffer instead of 404
            with socket.create_connection(("127.0.0.1", port), timeout=3.0) as split_s:
                split_s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                split_s.sendall(b"GET /eve")
                time.sleep(0.03)
                split_s.sendall(b"nts HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                split_init = recv_until(split_s, b": connected\n\n")
                assert b"Content-Type: text/event-stream" in split_init, split_init
            wait_stats(proc, args.shards, 0)

            # 3. SSE subscribe + sequenced broadcast + first-event latency
            s1 = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            t0 = time.monotonic_ns()
            s1.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            init_data = recv_until(s1, b": connected\n\n")
            first_event_us = (time.monotonic_ns() - t0) / 1000.0
            assert b"Content-Type: text/event-stream" in init_data, init_data

            sent = rpc(proc, "broadcast", ["hello-room-1"])["reply"]
            assert sent == 1, f"expected 1 sent, got {sent}"
            ev1 = recv_until(s1, b"id: 1\ndata: hello-room-1\n\n")
            assert b"id: 1\ndata: hello-room-1\n\n" in ev1

            # 4. Disconnect + reconnect interleaving
            s1.close()
            stats = wait_stats(proc, args.shards, 0)
            assert stats[1] == 0, f"expected 0 subscribers after disconnect, got {stats}"
            assert stats[3] >= 1, f"expected disconnect count >= 1, got {stats}"

            s2 = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            s2.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            recv_until(s2, b": connected\n\n")
            sent2 = rpc(proc, "broadcast", ["after-reconnect"])["reply"]
            assert sent2 == 2, f"expected sequence 2 after reconnect, got {sent2}"
            ev2 = recv_until(s2, b"id: 2\ndata: after-reconnect\n\n")
            assert b"id: 2\ndata: after-reconnect\n\n" in ev2
            s2.close()
            wait_stats(proc, args.shards, 0)

            # 5. Sharded SSE broadcast delivery, slow-reader accounting, and multi-round reconnects
            rounds = []
            for round_idx in range(args.reconnect_rounds):
                base = (
                    args.source_port_base + round_idx * (args.conns_per_shard + 32)
                    if args.source_port_base > 0
                    else None
                )
                sharded = measure_sharded_broadcast(
                    proc,
                    ports,
                    args.conns_per_shard,
                    args.messages,
                    args.slow_clients,
                    args.close_batch,
                    slow_drain_pressure_bytes=args.payload_bytes,
                    source_port_base=base,
                    admin_port=admin_port,
                )
                assert sharded["missing"] == 0, sharded
                assert sharded["duplicates"] == 0, sharded
                assert sharded["out_of_order"] == 0, sharded
                assert sharded["after_disconnect_subs"] == 0, sharded
                assert sharded['incorrect'] == sharded['slow_errors'] == sharded['operation_errors'] == 0, sharded
                assert sharded['total_disconnects'] == args.shards * args.conns_per_shard + args.slow_clients, sharded
                sharded["round"] = round_idx + 1
                rounds.append(sharded)

            rpc(proc, "stop_server", [])
            final_stats = rpc(proc, "stats", [])["reply"]["int_list"]
            timeout_recovery = None
            isolation = None
            if not args.skip_isolation_checks:
                timeout_recovery = verify_first_read_timeout_recovery(runtime_bin, artifact)
                isolation = [
                    verify_slow_subscriber_isolation(runtime_bin, artifact, same_shard=True),
                    verify_slow_subscriber_isolation(runtime_bin, artifact, same_shard=False),
                ]
            print(json.dumps({
                "status": "ok",
                "port": port,
                "connected_comment_us": round(first_event_us, 1),
                "final_stats": {
                    "subscribers": final_stats[1],
                    "writes": final_stats[2],
                    "disconnects": final_stats[3],
                    "backpressures": final_stats[4],
                    "errors": final_stats[5],
                    "pending_bytes": final_stats[6],
                },
                "sharded": rounds[0],
                "rounds": rounds if len(rounds) > 1 else None,
                "rss_after_rounds_kib": [r["rss_after_kib"] for r in rounds],
                "first_read_timeout_recovery": timeout_recovery,
                "slow_subscriber_isolation": isolation,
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
