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
    line = json.dumps({"message": message, "args": args}) + "\n"
    proc.stdin.write(line)
    proc.stdin.flush()
    out = proc.stdout.readline()
    if not out:
        err = proc.stderr.read()
        raise RuntimeError(f"wings-vm exited unexpectedly: {err}")
    parsed = json.loads(out)
    if "error" in parsed:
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


def wait_stats(proc, shards, expected, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rpc(proc, 'sync_shards', [])
        time.sleep(0.01)
        stats = rpc(proc, 'stats', [])['reply']['int_list']
        if stats[7] == shards and stats[1] == expected and stats[6] == 0:
            return stats
    raise TimeoutError(f'expected {expected} subscribers on {shards} idle shards, got {stats}')


def start_shards(proc, shards):
    created = rpc(proc, "start_shards", [shards, "127.0.0.1:0"])["reply"]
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


def connect_shard(port, source_port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.settimeout(5.0)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        if hasattr(socket, 'SO_REUSEPORT'):
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
        sock.bind(('127.0.0.1', source_port))
        sock.connect(('127.0.0.1', port))
        return sock
    except OSError:
        sock.close()
        raise


def measure_sharded_broadcast(proc, ports, conns_per_shard, messages, slow_clients, close_batch):
    shards = len(ports)
    rss_before_kib = sample_rss_kib(proc.pid)
    connect_start = time.monotonic()

    # Open normal subscribers across shards + optional slow readers.
    normal_socks = []
    slow_socks = []
    buffers = {}
    received_seqs = {}
    latencies_us = []
    send_times_ns = {}

    total_conns = shards * conns_per_shard
    group = min(shards, (total_conns + 9999) // 10000)
    for idx in range(total_conns):
        port = ports[idx % shards]
        source_port = normal_socks[-1].getsockname()[1] if (idx % shards) % group else 0
        s = connect_shard(port, source_port)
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

    rss_steady_kib = sample_rss_kib(proc.pid)
    base_seq = stats[8]
    cpu_before = thread_times(proc.pid)
    incorrect = 0
    polled_reads = 0
    expected_seqs = []
    for m in range(messages):
        seq = base_seq + m + 1
        expected_seqs.append(seq)
        deadline = time.monotonic() + 5
        while True:
            send_times_ns[seq] = time.monotonic_ns()
            accepted = rpc(proc, "broadcast", [f"msg-{seq}"])["reply"]
            if accepted == seq:
                break
            if accepted != 0 or time.monotonic() > deadline:
                raise RuntimeError(f'expected broadcast {seq}, got {accepted}')
            time.sleep(0.001)
        # Drain available events between broadcasts so large batches don't overflow
        # kernel receive buffers on normal clients.
        remaining = set(normal_socks)
        drain_deadline = time.monotonic() + 10.0
        while time.monotonic() < drain_deadline:
            ready = sel.select(timeout=0.02)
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
                if not ready:
                    polled_reads += 1
                evs, buffers[sock] = parse_sse_events(buffers[sock] + data)
                for ev_id, ev_data in evs:
                    received_seqs[sock].append(ev_id)
                    if ev_id not in send_times_ns or ev_data != f'msg-{ev_id}':
                        incorrect += 1
                    else:
                        latencies_us.append((time.monotonic_ns() - send_times_ns[ev_id]) / 1000.0)
                    if ev_id == seq:
                        remaining.discard(sock)
            if not remaining and (m + 1 < messages or not ready):
                break
        if remaining:
            raise TimeoutError(f'{len(remaining)} clients missing event {seq} after 10 seconds')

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

    # Now drain slow clients to verify recovery after sitting unread.
    slow_received = []
    slow_errors = 0
    for s in slow_socks:
        s.settimeout(0.5)
        buf = b""
        while True:
            try:
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
            except socket.timeout:
                break
        evs, _ = parse_sse_events(buf)
        slow_received.append(len(evs))
        slow_errors += evs != [(seq, f'msg-{seq}') for seq in expected_seqs]
        s.close()

    close_start = time.monotonic()
    for offset in range(0, total_conns, close_batch):
        batch = normal_socks[offset:offset + close_batch]
        for s in batch:
            s.shutdown(socket.SHUT_WR)
        for s in batch:
            s.settimeout(max(0.01, close_start + 30 - time.monotonic()))
            trailing = s.recv(4096)
            if trailing:
                raise AssertionError(f'trailing {trailing!r} after {received_seqs[s]}, missing={missing}, duplicates={duplicates}')
            s.close()

    # Wait for disconnect accounting to settle.
    final_shard = wait_stats(proc, shards, 0)

    rss_after_kib = sample_rss_kib(proc.pid)
    rss_delta_per_conn = None
    if rss_before_kib is not None and rss_steady_kib is not None and expected_total_subs > 0:
        rss_delta_per_conn = round(((rss_steady_kib - rss_before_kib) * 1024) / expected_total_subs, 1)

    return {
        "shards": shards,
        "normal_connections": total_conns,
        "slow_connections": slow_clients,
        "messages": messages,
        'connect_seconds': round(connect_seconds, 3),
        'disconnect_seconds': round(time.monotonic() - close_start, 3),
        'close_batch': close_batch,
        'connection_base_reservation_bytes': expected_total_subs * 4096,
        'thread_cpu_ms': cpu_ms,
        'writes': final_shard[2] - stats[2],
        'backpressure': final_shard[4] - stats[4],
        'operation_errors': final_shard[5],
        'incorrect': incorrect,
        'polled_reads': polled_reads,
        "delivery_p50_us": percentile(latencies_us, 50),
        "delivery_p99_us": percentile(latencies_us, 99),
        "missing": missing,
        "duplicates": duplicates,
        "out_of_order": out_of_order,
        "slow_received_counts": slow_received,
        'slow_errors': slow_errors,
        "after_disconnect_subs": final_shard[1] if final_shard else None,
        "total_disconnects": final_shard[3] - stats[3],
        "rss_before_kib": rss_before_kib,
        "rss_steady_kib": rss_steady_kib,
        "rss_after_kib": rss_after_kib,
        "rss_delta_bytes_per_conn": rss_delta_per_conn,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shards", type=int, default=2)
    parser.add_argument("--conns-per-shard", type=int, default=8)
    parser.add_argument("--messages", type=int, default=5)
    parser.add_argument("--slow-clients", type=int, default=1)
    parser.add_argument("--inbound-max-sockets", type=int, default=4096)
    parser.add_argument('--close-batch', type=int, default=1024)
    args = parser.parse_args()
    if args.close_batch < 1:
        parser.error('close-batch must be positive')
    if not 1 <= args.shards <= 100 or min(args.conns_per_shard, args.messages) <= 0 or args.slow_clients < 0:
        parser.error('use 1..100 shards, positive connections and messages, nonnegative slow clients')
    if args.conns_per_shard + (args.slow_clients + args.shards - 1) // args.shards > 1024:
        parser.error('each shard holds at most 1024 connections including slow clients')
    if not (args.conns_per_shard + 1) * args.shards + args.slow_clients <= args.inbound_max_sockets <= 65536:
        parser.error('inbound socket budget must cover all listeners and clients and not exceed 65,536')

    profile = os.environ.get("WINGS_PROFILE", "release")
    wings_bin = ROOT / "target" / profile / "wings"
    vm_bin = ROOT / "target" / profile / "wings-vm"
    if not wings_bin.is_file() or not vm_bin.is_file():
        print(f"missing {wings_bin} or {vm_bin}", file=sys.stderr)
        sys.exit(2)

    with tempfile.TemporaryDirectory(prefix="wings-sse-verify-") as tmp:
        artifact = Path(tmp) / "http-sse-server"
        subprocess.run(
            [str(wings_bin), "build-app", str(ROOT / "examples" / "http-sse-server.wings"), "-o", str(artifact)],
            check=True,
            capture_output=True,
        )
        proc = subprocess.Popen(
            [
                str(vm_bin),
                "serve",
                "--trusted", str(artifact),
                "--actors", str(max(256, args.shards + 32)),
                "--messages", "4096",
                "--requests", "4096",
                "--inbound-max-sockets", str(args.inbound_max_sockets),
                "--host-io", "io.tcp.listen",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            ports = start_shards(proc, args.shards)
            port = ports[0]

            # 1. Real HTTP 200 + JSON header/body
            health = http_oneshot(port, "GET /health")
            assert health.startswith("HTTP/1.1 200 OK\r\n"), health
            assert "Content-Type: application/json" in health, health
            assert health.endswith('{"ok":true}'), health

            # 2. Real HTTP 404
            missing = http_oneshot(port, "GET /missing")
            assert missing.startswith("HTTP/1.1 404 Not Found\r\n"), missing
            assert missing.endswith("not found"), missing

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

            # 5. Sharded SSE broadcast delivery & slow-reader accounting
            sharded = measure_sharded_broadcast(
                proc,
                ports,
                args.conns_per_shard,
                args.messages,
                args.slow_clients,
                args.close_batch,
            )
            assert sharded["missing"] == 0, sharded
            assert sharded["duplicates"] == 0, sharded
            assert sharded["out_of_order"] == 0, sharded
            assert sharded["after_disconnect_subs"] == 0, sharded
            assert sharded['incorrect'] == sharded['slow_errors'] == sharded['operation_errors'] == 0, sharded
            assert sharded['total_disconnects'] == args.shards * args.conns_per_shard + args.slow_clients, sharded

            rpc(proc, "stop_server", [])
            final_stats = rpc(proc, "stats", [])["reply"]["int_list"]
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
                },
                "sharded": sharded,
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
