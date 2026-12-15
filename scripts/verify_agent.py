"""End-to-end verification for the AI agent example (milestone 0.0.7).

Spins up a stateful plain-HTTP notes CRUD service on loopback and serves
`examples/agent` with the `io.http` capability granted. The checks cover
out-of-order reply correlation, CRUD round trips, timeouts, cancellation and
the progress of a sibling session while another is disrupted.
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import tempfile
import threading
import time
from pathlib import Path

import aot_support as aot
import verify_rooms
from verify_rooms import expect, get, post, serve, wait_for

SLOW_DELAY = 1.2
ROUTE = "sessions:Session:create,read,update,delete,cancel_inflight,status,order"


class NotesHandler(BaseHTTPRequestHandler):
    """In-memory notes CRUD service; titles starting with `slow:` stall."""

    protocol_version = "HTTP/1.1"
    notes = {}
    next_id = 1
    lock = threading.Lock()

    def log_message(self, *args):
        pass

    def send_json(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def read_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        if not length:
            return {}
        return json.loads(self.rfile.read(length).decode())

    def note_id(self):
        try:
            return int(self.path.removeprefix("/notes/"))
        except ValueError:
            return None

    def stall_if_slow(self, payload):
        if str(payload.get("title", "")).startswith("slow:"):
            time.sleep(SLOW_DELAY)

    def do_POST(self):
        if self.path != "/notes":
            self.send_json(404, {"error": "unknown path"})
            return
        payload = self.read_body()
        self.stall_if_slow(payload)
        with NotesHandler.lock:
            NotesHandler.next_id += 1
            note_id = NotesHandler.next_id
        note = {"id": note_id, "title": str(payload.get("title", "")), "done": False}
        with NotesHandler.lock:
            NotesHandler.notes[note_id] = note
        self.send_json(201, note)

    def do_GET(self):
        note_id = self.note_id()
        if note_id is None:
            self.send_json(404, {"error": "unknown path"})
            return
        with NotesHandler.lock:
            note = NotesHandler.notes.get(note_id)
        if note is None:
            self.send_json(404, {"error": "missing"})
        else:
            self.send_json(200, note)

    def do_PUT(self):
        note_id = self.note_id()
        if note_id is None:
            self.send_json(404, {"error": "unknown path"})
            return
        payload = self.read_body()
        self.stall_if_slow(payload)
        with NotesHandler.lock:
            if note_id not in NotesHandler.notes:
                self.send_json(404, {"error": "missing"})
                return
            NotesHandler.notes[note_id] = {
                "id": note_id, "title": str(payload.get("title", "")), "done": bool(payload.get("done", False))
            }
            note = NotesHandler.notes[note_id]
        self.send_json(200, note)

    def do_DELETE(self):
        note_id = self.note_id()
        if note_id is None:
            self.send_json(404, {"error": "unknown path"})
            return
        with NotesHandler.lock:
            note = NotesHandler.notes.pop(note_id, None)
        if note is None:
            self.send_json(404, {"error": "missing"})
        else:
            self.send_json(200, note)


@contextmanager
def notes_service():
    server = ThreadingHTTPServer(("127.0.0.1", 0), NotesHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def status(client, session):
    return post(client, f"/sessions/{session}/status", [])


def wait_completed(client, session, count, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        snapshot = status(client, session)
        if snapshot["completed"] >= count:
            return snapshot
        time.sleep(0.05)
    raise TimeoutError(f"session {session} did not complete {count} operations: {snapshot}")


def check_out_of_order(client):
    expect(client, "/sessions/1/create", ["slow:alpha"], "inflight")
    expect(client, "/sessions/1/create", ["beta"], "inflight")
    # Both lanes are busy now; a third submission is rejected without a fault.
    expect(client, "/sessions/1/create", ["overflow"], "busy")
    snapshot = wait_completed(client, 1, 2)
    order = post(client, "/sessions/1/order", [])["string"]
    if order != "beta|slow:alpha|":
        raise AssertionError(f"out-of-order correlation lost: {order!r}")
    if snapshot["stale"] or snapshot["failed"] or snapshot["timed_out"] or snapshot["cancelled"]:
        raise AssertionError(f"clean run polluted the counters: {snapshot}")
    if snapshot["last_status"] != 201:
        raise AssertionError(f"unexpected last status: {snapshot}")


def check_crud(client):
    expect(client, "/sessions/2/create", ["gamma"], "inflight")
    created = wait_completed(client, 2, 1)
    note_id = created["last_note"]
    if note_id <= 0 or created["last_status"] != 201:
        raise AssertionError(f"creation did not report the note: {created}")

    expect(client, "/sessions/2/read", [note_id], "inflight")
    read = wait_completed(client, 2, 2)
    if read["last_status"] != 200 or read["last_note"] != note_id:
        raise AssertionError(f"read did not round-trip the note: {read}")

    expect(client, "/sessions/2/update", [note_id, "delta"], "inflight")
    updated = wait_completed(client, 2, 3)
    if updated["last_status"] != 200:
        raise AssertionError(f"update failed: {updated}")

    expect(client, "/sessions/2/delete", [note_id], "inflight")
    deleted = wait_completed(client, 2, 4)
    if deleted["last_status"] != 200 or deleted["last_note"] != note_id:
        raise AssertionError(f"delete failed: {deleted}")

    expect(client, "/sessions/2/read", [note_id], "inflight")
    missing = wait_completed(client, 2, 5)
    if missing["last_status"] != 404:
        raise AssertionError(f"deleted note still readable: {missing}")


def check_timeout(client):
    expect(client, "/sessions/3/create", ["slow:timeout"], "inflight")
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        snapshot = status(client, 3)
        if snapshot["timed_out"] >= 1:
            break
        time.sleep(0.05)
    else:
        raise AssertionError(f"timeout never arrived: {snapshot}")
    if snapshot["completed"] or snapshot["failed"]:
        raise AssertionError(f"timeout polluted the counters: {snapshot}")
    # The lane was freed by the completion; the session keeps working while the
    # driver's late response is discarded internally.
    expect(client, "/sessions/3/create", ["zeta"], "inflight")
    recovered = wait_completed(client, 3, 1)
    if recovered["last_status"] != 201:
        raise AssertionError(f"session did not recover after a timeout: {recovered}")


def check_cancellation(client):
    expect(client, "/sessions/4/create", ["slow:cancelled"], "inflight")
    expect(client, "/sessions/4/cancel_inflight", [], "cancelling")
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        snapshot = status(client, 4)
        if snapshot["cancelled"] >= 1:
            break
        time.sleep(0.05)
    else:
        raise AssertionError(f"cancellation never arrived: {snapshot}")
    if snapshot["completed"]:
        raise AssertionError(f"a cancelled request still completed: {snapshot}")
    # The sibling session makes progress while session 4 is disrupted.
    expect(client, "/sessions/2/create", ["sibling"], "inflight")
    sibling = wait_completed(client, 2, 6)
    if sibling["last_status"] != 201:
        raise AssertionError(f"sibling session stalled: {sibling}")
    # Session 4 itself accepts new work immediately after cancelling.
    expect(client, "/sessions/4/create", ["eta"], "inflight")
    recovered = wait_completed(client, 4, 1)
    if recovered["last_status"] != 201:
        raise AssertionError(f"cancelled session did not recover: {recovered}")


def check_routing(client):
    expect(client, "/open", [1, "http://127.0.0.1:1", 1000], "exists")
    expect(client, "/open", [0, "http://127.0.0.1:1", 1000], "invalid_id")
    expect(client, "/open", [5, "http://127.0.0.1:1", 0], "invalid_budget")
    post(client, "/sessions/99/status", [], 404)


def verify(compiler, vm, bundle):
    aot.command([compiler, "build-app", aot.ROOT / "examples/agent", "-o", bundle])
    with notes_service() as service:
        with serve(vm, bundle, 64, "--host-io", "io.http", route=ROUTE) as address:
            with closing(HTTPConnection(address, timeout=5)) as client:
                expect(client, "/open", [1, service, 2500], "opened")
                expect(client, "/open", [2, service, 2500], "opened")
                expect(client, "/open", [3, service, 600], "opened")
                expect(client, "/open", [4, service, 2500], "opened")
                check_out_of_order(client)
                check_crud(client)
                check_timeout(client)
                check_cancellation(client)
                check_routing(client)
    print("Agent HTTP I/O correlation, CRUD, timeout and cancellation passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="wings-agent-") as temporary:
        verify(aot.COMPILER, aot.VM, Path(temporary) / "agent")
