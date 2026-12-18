#!/usr/bin/env python3
"""End-to-end verification for examples/http-sse-server.wings over io.tcp.listen."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent


def rpc(proc, message, args):
    line = json.dumps({"message": message, "args": args}) + "\n"
    proc.stdin.write(line)
    proc.stdin.flush()
    out = proc.stdout.readline()
    if not out:
        err = proc.stderr.read()
        raise RuntimeError(f"wings-vm exited unexpectedly: {err}")
    return json.loads(out)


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


def main():
    profile = os.environ.get("WINGS_PROFILE", "release")
    wings_bin = ROOT / "target" / profile / "wings"
    vm_bin = ROOT / "target" / profile / "wings-vm"
    if not wings_bin.is_file() or not vm_bin.is_file():
        print(f"missing {wings_bin} or {vm_bin}", file=sys.stderr)
        sys.exit(2)

    with tempfile.TemporaryDirectory(prefix="wings-sse-verify-") as tmp:
        artifact = Path(tmp) / "http-sse-server"
        subprocess.run(
            [str(wings_bin), "build", str(ROOT / "examples" / "http-sse-server.wings"), "-o", str(artifact)],
            check=True,
            capture_output=True,
        )
        proc = subprocess.Popen(
            [str(vm_bin), "serve", "--trusted", str(artifact), "--host-io", "io.tcp.listen"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            rpc(proc, "start", ["127.0.0.1:0"])
            port = 0
            for _ in range(50):
                stats = rpc(proc, "stats", [])["reply"]["int_list"]
                if stats[0] > 0:
                    port = stats[0]
                    break
                time.sleep(0.02)
            assert port > 0, "server did not bind a port"

            # 1. Real HTTP 200 + JSON header/body
            health = http_oneshot(port, "GET /health")
            assert health.startswith("HTTP/1.1 200 OK\r\n"), health
            assert "Content-Type: application/json" in health, health
            assert health.endswith('{"ok":true}'), health

            # 2. Real HTTP 404
            missing = http_oneshot(port, "GET /missing")
            assert missing.startswith("HTTP/1.1 404 Not Found\r\n"), missing
            assert missing.endswith("not found"), missing

            # 3. SSE subscribe + broadcast + first-event latency
            s1 = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            t0 = time.monotonic_ns()
            s1.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            init_data = recv_until(s1, b": connected\n\n")
            first_event_us = (time.monotonic_ns() - t0) / 1000.0
            assert b"Content-Type: text/event-stream" in init_data, init_data

            sent = rpc(proc, "broadcast", ["hello-room-1"])["reply"]
            assert sent == 1, f"expected 1 sent, got {sent}"
            ev1 = recv_until(s1, b"data: hello-room-1\n\n")
            assert b"data: hello-room-1\n\n" in ev1

            # 4. Disconnect + reconnect interleaving
            s1.close()
            for _ in range(50):
                stats = rpc(proc, "stats", [])["reply"]["int_list"]
                if stats[1] == 0:
                    break
                time.sleep(0.02)
            assert stats[1] == 0, f"expected 0 subscribers after disconnect, got {stats}"
            assert stats[3] >= 1, f"expected disconnect count >= 1, got {stats}"

            s2 = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            s2.sendall(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            recv_until(s2, b": connected\n\n")
            sent2 = rpc(proc, "broadcast", ["after-reconnect"])["reply"]
            assert sent2 == 1, f"expected 1 sent after reconnect, got {sent2}"
            ev2 = recv_until(s2, b"data: after-reconnect\n\n")
            assert b"data: after-reconnect\n\n" in ev2
            s2.close()

            rpc(proc, "stop_server", [])
            final_stats = rpc(proc, "stats", [])["reply"]["int_list"]
            print(json.dumps({
                "status": "ok",
                "port": port,
                "first_event_us": round(first_event_us, 1),
                "final_stats": {
                    "subscribers": final_stats[1],
                    "events_sent": final_stats[2],
                    "disconnects": final_stats[3],
                    "backpressures": final_stats[4],
                    "requests": final_stats[5],
                },
            }))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    main()
