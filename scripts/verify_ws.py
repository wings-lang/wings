#!/usr/bin/env python3
"""End-to-end verification for examples/ws-echo-server.wings over io.tcp.listen.

Covers:
1. WebSocket upgrade followed by OP_SUBSCRIBE.
2. Normal bidirectional text frames (including 126-byte extended length).
3. Fragmented TCP delivery (a single WS frame split across multiple TCP writes).
4. Coalesced TCP delivery (multiple WS frames delivered in a single TCP read).
5. Graceful close frame, abrupt disconnect, and reconnect cleanup.
"""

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


def ws_connect(port):
    s = socket.create_connection(("127.0.0.1", port), timeout=3.0)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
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


def wait_open_sessions(proc, expected, timeout=3.0):
    deadline = time.monotonic() + timeout
    stats = None
    while time.monotonic() < deadline:
        stats = rpc(proc, "stats", [])["reply"]["int_list"]
        if stats[1] == expected:
            return stats
        time.sleep(0.02)
    raise AssertionError(f"expected {expected} open ws sessions, got {stats}")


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

            # 1. Normal frames + extended-length frame + fragmented frame + coalesced frames
            with ws_connect(port) as s:
                for msg in [b"hello-ws", b"bidirectional-frame-2", b"x" * 180]:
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
                s.sendall(b"".join(encode_client_text_frame(m) for m in batch))
                for expected in batch:
                    assert recv_server_text_frame(s) == expected

                # Graceful close frame.
                s.sendall(encode_client_close_frame())
                close_hdr = recv_exact(s, 2)
                assert close_hdr[0] == 0x88, close_hdr

            stats = wait_open_sessions(proc, 0)
            assert stats[2] == 8, f"expected 8 echoed frames, got {stats}"
            assert stats[3] >= 1, f"expected >=1 disconnects, got {stats}"

            # 2. Abrupt disconnect without close frame + reconnect recovery.
            s_abrupt = ws_connect(port)
            s_abrupt.sendall(encode_client_text_frame(b"before-abrupt-drop"))
            assert recv_server_text_frame(s_abrupt) == b"before-abrupt-drop"
            s_abrupt.close()
            stats = wait_open_sessions(proc, 0)
            assert stats[3] >= 2, f"expected >=2 disconnects after abrupt drop, got {stats}"

            with ws_connect(port) as s_reconn:
                s_reconn.sendall(encode_client_text_frame(b"after-reconnect"))
                assert recv_server_text_frame(s_reconn) == b"after-reconnect"
                s_reconn.sendall(encode_client_close_frame())
                close_hdr = recv_exact(s_reconn, 2)
                assert close_hdr[0] == 0x88, close_hdr

            stats = wait_open_sessions(proc, 0)
            assert stats[2] == 10, f"expected 10 total echoed frames, got {stats}"
            assert stats[3] >= 3, f"expected >=3 total disconnects, got {stats}"

            rpc(proc, "stop_server", [])
            print(json.dumps({
                "status": "ok",
                "port": port,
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
