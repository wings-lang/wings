#!/usr/bin/env python3
"""Streaming + security + Redis mixed soak workload (`--workload gateway`, P2.1 scenario 3).

Drives `webhook-gateway` with:
- Constant-time HMAC-SHA256 webhook verification (valid + rejected requests)
- `config.get` secret/endpoint injection & `rand.bytes` task IDs
- Outbound `wings-http` SSE consumption & `wings-redis` RESP3 persistence
- Periodic inbound `io.tcp.listen` SSE client connects/disconnects and evictions
"""

from contextlib import contextmanager
import hashlib
import hmac
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import socket
import threading
import time


def _read_line(sock, buf):
    while b"\r\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            return None, buf
        buf.extend(chunk)
    idx = buf.index(b"\r\n")
    line = bytes(buf[:idx])
    del buf[: idx + 2]
    return line, buf


def _read_exact(sock, buf, n):
    while len(buf) < n:
        chunk = sock.recv(65536)
        if not chunk:
            return None, buf
        buf.extend(chunk)
    out = bytes(buf[:n])
    del buf[:n]
    return out, buf


def _read_resp_cmd(sock, buf):
    line, buf = _read_line(sock, buf)
    if line is None or not line.startswith(b"*"):
        return None, buf
    count = int(line[1:])
    parts = []
    for _ in range(count):
        hdr, buf = _read_line(sock, buf)
        if hdr is None or not hdr.startswith(b"$"):
            return None, buf
        n = int(hdr[1:])
        data, buf = _read_exact(sock, buf, n + 2)
        if data is None:
            return None, buf
        parts.append(data[:-2])
    return parts, buf


class _MockRedis:
    def __init__(self, password: str = "soak-redis-pass") -> None:
        self.password = password
        self.lock = threading.Lock()
        self.kv: dict[str, bytes] = {}
        self.stop_event = threading.Event()
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.sock.listen(16)
        self.sock.settimeout(0.2)
        self.thread = threading.Thread(target=self._accept_loop, daemon=True)

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.stop_event.set()
        try:
            self.sock.close()
        except OSError:
            pass
        self.thread.join(timeout=3)

    def _accept_loop(self) -> None:
        while not self.stop_event.is_set():
            try:
                conn, _ = self.sock.accept()
            except OSError:
                continue
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn: socket.socket) -> None:
        buf = bytearray()
        authed = False
        try:
            while not self.stop_event.is_set():
                cmd, buf = _read_resp_cmd(conn, buf)
                if cmd is None:
                    break
                op = cmd[0].decode().upper()
                if op == "HELLO":
                    if len(cmd) >= 5 and cmd[2].upper() == b"AUTH" and cmd[4].decode() == self.password:
                        authed = True
                    conn.sendall(b"%2\r\n$6\r\nserver\r\n$5\r\nredis\r\n$5\r\nproto\r\n:3\r\n")
                elif op == "SELECT":
                    conn.sendall(b"+OK\r\n")
                elif not authed:
                    conn.sendall(b"-NOAUTH\r\n")
                elif op == "SET":
                    with self.lock:
                        # Bound mock memory for long 2h/8h soak runs.
                        if len(self.kv) > 2048:
                            self.kv.clear()
                        self.kv[cmd[1].decode("utf-8", errors="replace")] = cmd[2]
                    conn.sendall(b"+OK\r\n")
                elif op == "GET":
                    with self.lock:
                        val = self.kv.get(cmd[1].decode("utf-8", errors="replace"))
                    if val is None:
                        conn.sendall(b"_\r\n")
                    else:
                        conn.sendall(f"${len(val)}\r\n".encode() + val + b"\r\n")
                else:
                    conn.sendall(b"+OK\r\n")
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass


@contextmanager
def local_gateway_backends():
    """Start local mock RESP3 Redis + streaming SSE AI upstream for `--workload gateway`."""
    redis_srv = _MockRedis()
    redis_srv.start()

    class AiHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length) if length else b"{}"
            try:
                payload = json.loads(raw.decode("utf-8"))
            except Exception:
                payload = {}
            tokens = payload.get("tokens") or ["soak-", "ok"]
            body = b"".join(f"data: {t}\n\n".encode("utf-8") for t in tokens) + b"data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

    ai_server = ThreadingHTTPServer(("127.0.0.1", 0), AiHandler)
    ai_port = ai_server.server_address[1]
    ai_thread = threading.Thread(target=ai_server.serve_forever, daemon=True)
    ai_thread.start()
    try:
        yield {
            "secret": b"whsec_soak_gateway_secret",
            "ai_port": ai_port,
            "ai_url": f"http://127.0.0.1:{ai_port}/v1/chat/stream",
            "redis_port": redis_srv.port,
            "redis_addr": f"127.0.0.1:{redis_srv.port}",
            "redis_pass": redis_srv.password,
        }
    finally:
        ai_server.shutdown()
        ai_server.server_close()
        ai_thread.join(timeout=3)
        redis_srv.stop()


def _rpc_post(host: str, port: int, path: str, args: list) -> object:
    conn = HTTPConnection(host, port, timeout=5.0)
    try:
        conn.request(
            "POST",
            path,
            body=json.dumps(args).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        resp = conn.getresponse()
        raw = resp.read()
        if resp.status != 200:
            raise RuntimeError(f"gateway RPC {path} returned {resp.status}: {raw!r}")
        parsed = json.loads(raw)
        if "error" in parsed:
            raise RuntimeError(f"gateway RPC {path} failed: {parsed}")
        return parsed.get("reply")
    finally:
        conn.close()


def prepare_gateway_workload(rpc_host: str, rpc_port: int) -> int:
    started = _rpc_post(rpc_host, rpc_port, "/start_with_config", ["127.0.0.1:0", 5000, 384])
    if started is not True:
        raise RuntimeError(f"gateway start_with_config failed: {started!r}")
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        port = _rpc_post(rpc_host, rpc_port, "/port", [])
        if isinstance(port, int) and port > 0:
            return port
        time.sleep(0.02)
    raise TimeoutError("timed out waiting for webhook-gateway listener port")


def stop_gateway_workload(rpc_host: str, rpc_port: int) -> None:
    try:
        _rpc_post(rpc_host, rpc_port, "/stop", [])
    except Exception:
        pass


def _raw_http(host: str, port: int, method: str, path: str, headers: dict | None = None, body: bytes = b"") -> tuple[int, str]:
    hdrs = {"Host": f"{host}:{port}"}
    if headers:
        hdrs.update(headers)
    if method == "POST":
        hdrs.setdefault("Content-Type", "application/json")
        hdrs["Content-Length"] = str(len(body))
    lines = [f"{method} {path} HTTP/1.1"] + [f"{k}: {v}" for k, v in hdrs.items()]
    req = ("\r\n".join(lines) + "\r\n\r\n").encode("utf-8") + body
    with socket.create_connection((host, port), timeout=5.0) as sock:
        sock.settimeout(5.0)
        sock.sendall(req)
        buf = bytearray()
        while True:
            try:
                chunk = sock.recv(8192)
            except socket.timeout:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raw = bytes(buf)
    if b"\r\n\r\n" not in raw:
        return 0, ""
    head, resp_body = raw.split(b"\r\n\r\n", 1)
    first = head.decode("utf-8", errors="replace").split("\r\n")[0]
    parts = first.split(" ", 2)
    return (int(parts[1]) if len(parts) >= 2 else 0), resp_body.decode("utf-8", errors="replace")


def _sign_hex(secret: bytes, body: bytes) -> str:
    return "sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest()


def run_gateway_round(
    gw_host: str,
    gw_port: int,
    secret: bytes,
    stop_event: threading.Event,
    concurrency: int,
    rate_rps: float,
    histogram_cls,
):
    stats = {"sent": 0, "ok": 0, "business_ok": 0, "errors": 0}
    hist = histogram_cls()
    lock = threading.Lock()
    per_worker_interval = (concurrency / rate_rps) if rate_rps > 0 else 0.0

    def worker(worker_idx: int) -> None:
        next_t = time.monotonic()
        seq = 0
        while not stop_event.is_set():
            if per_worker_interval > 0:
                now = time.monotonic()
                if next_t > now:
                    stop_event.wait(min(next_t - now, 0.05))
                    continue
                next_t += per_worker_interval
            seq += 1
            ok = False
            t0 = time.monotonic()
            try:
                # Periodically churn slow/short-lived SSE subscribers to exercise FD & slot cleanup.
                if seq % 5 == 0:
                    try:
                        sse = socket.create_connection((gw_host, gw_port), timeout=2.0)
                        sse.settimeout(0.2)
                        sse.sendall(
                            f"GET /events HTTP/1.1\r\nHost: {gw_host}:{gw_port}\r\nAccept: text/event-stream\r\n\r\n".encode("utf-8")
                        )
                        try:
                            sse.recv(256)
                        except socket.timeout:
                            pass
                        sse.close()
                    except OSError:
                        pass

                # Periodically exercise constant-time signature rejection path (401).
                if seq % 4 == 0:
                    bad_body = b"{\"prompt\":\"unauthorized\"}"
                    st, _ = _raw_http(
                        gw_host,
                        gw_port,
                        "POST",
                        "/webhooks/acme",
                        headers={"X-Webhook-Signature": "sha256=deadbeef"},
                        body=bad_body,
                    )
                    ok = st == 401
                else:
                    payload = json.dumps({"tokens": ["soak-", f"w{worker_idx}-{seq}"]}).encode("utf-8")
                    st, body = _raw_http(
                        gw_host,
                        gw_port,
                        "POST",
                        "/webhooks/acme",
                        headers={
                            "X-Webhook-Signature": _sign_hex(secret, payload),
                            "X-Delivery-Id": f"soak-w{worker_idx}-{seq}-{int(t0 * 1000)}",
                        },
                        body=payload,
                    )
                    if st == 202:
                        task_id = json.loads(body).get("task_id", "")
                        deadline = time.monotonic() + 5.0
                        while time.monotonic() < deadline:
                            tst, tbody = _raw_http(gw_host, gw_port, "GET", f"/tasks/{task_id}")
                            if tst == 200:
                                view = json.loads(tbody)
                                if view.get("status") == "done" and view.get("output") == f"soak-w{worker_idx}-{seq}":
                                    ok = True
                                    break
                                if view.get("status") == "failed":
                                    break
                            time.sleep(0.01)
            except Exception:
                ok = False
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

    threads = [
        threading.Thread(target=worker, args=(idx,), daemon=True)
        for idx in range(max(1, concurrency))
    ]
    for t in threads:
        t.start()
    return threads, stats, hist
