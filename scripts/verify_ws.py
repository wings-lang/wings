#!/usr/bin/env python3
"""End-to-end verification for examples/ws-echo-server.wings over io.tcp.listen."""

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
    proc.stdin.write(json.dumps({"message": message, "args": args}) + "\n")
    proc.stdin.flush()
    out = proc.stdout.readline()
    if not out:
        raise RuntimeError(f"wings-vm exited unexpectedly: {proc.stderr.read()}")
    return json.loads(out)


def encode_client_text_frame(text: bytes, mask=b"\x12\x34\x56\x78") -> bytes:
    assert len(text) < 126
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(text))
    return bytes([0x81, 0x80 | len(text)]) + mask + masked


def encode_client_close_frame(mask=b"\xaa\xbb\xcc\xdd") -> bytes:
    return bytes([0x88, 0x80]) + mask


def recv_exact(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError(f"EOF after {len(buf)}/{n} bytes")
        buf += chunk
    return buf


def main():
    profile = os.environ.get("WINGS_PROFILE", "release")
    wings_bin = ROOT / "target" / profile / "wings"
    vm_bin = ROOT / "target" / profile / "wings-vm"

    with tempfile.TemporaryDirectory(prefix="wings-ws-verify-") as tmp:
        artifact = Path(tmp) / "ws-echo-server"
        subprocess.run(
            [str(wings_bin), "build", str(ROOT / "examples" / "ws-echo-server.wings"), "-o", str(artifact)],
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
            assert port > 0, "ws server did not bind a port"

            with socket.create_connection(("127.0.0.1", port), timeout=3.0) as s:
                s.sendall(
                    b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
                    b"Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
                    b"Sec-WebSocket-Version: 13\r\n\r\n"
                )
                hdr = b""
                while b"\r\n\r\n" not in hdr:
                    hdr += s.recv(4096)
                assert hdr.startswith(b"HTTP/1.1 101 Switching Protocols\r\n"), hdr

                for msg in [b"hello-ws", b"bidirectional-frame-2"]:
                    s.sendall(encode_client_text_frame(msg))
                    head = recv_exact(s, 2)
                    assert head[0] == 0x81, head
                    body = recv_exact(s, head[1])
                    assert body == msg, (body, msg)

                s.sendall(encode_client_close_frame())
                close_hdr = recv_exact(s, 2)
                assert close_hdr[0] == 0x88, close_hdr

            for _ in range(50):
                stats = rpc(proc, "stats", [])["reply"]["int_list"]
                if stats[1] == 0:
                    break
                time.sleep(0.02)
            assert stats[1] == 0, f"expected 0 open ws sessions, got {stats}"
            assert stats[2] == 2, f"expected 2 echoed frames, got {stats}"
            assert stats[3] >= 1, f"expected >=1 disconnects, got {stats}"
            rpc(proc, "stop_server", [])
            print(json.dumps({"status": "ok", "port": port, "frames_echoed": stats[2], "disconnects": stats[3]}))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    main()
