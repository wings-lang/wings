#!/usr/bin/env python3
"""Step-by-step reference model conformance verifier (P1.4).

Connects independent state-machine models to REAL compiled implementations:
  1. KeyedGroup: bounded BFS + seeded walk against compiled `examples/standard/keyed_group.wings`.
  2. Rooms: bounded BFS + seeded walk against compiled `wings-examples/examples/rooms`.
  3. Agent: step-by-step conformance + restart recovery & dedup against compiled `wings-examples/examples/agent`.
  4. Injected-divergence check: verifies first diverging action and replayable sequence.

Explicitly distinguishes:
  - exhausted_space: entire bounded state space checked with no divergence
  - counterexample: first divergence found
  - budget_exhausted: step/state budget reached before full exploration
"""

from collections import deque
from contextlib import closing
from dataclasses import dataclass, field
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
import json
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SIBLINGS = ROOT.parent


@dataclass(frozen=True)
class ConformanceResult:
    status: str  # "exhausted_space" | "counterexample" | "budget_exhausted"
    states_visited: int
    transitions_checked: int
    sequence: list = field(default_factory=list)
    diverging_action: object = None
    expected: object = None
    actual: object = None


def _close_sut(sut):
    close_fn = getattr(sut, "close", None)
    if callable(close_fn):
        close_fn()


def check_bfs_conformance(model_factory, sut_factory, *, max_depth=3, max_states=200, max_transitions=500):
    """Bounded BFS comparing an independent reference model against a real SUT."""
    init_model = model_factory()
    init_key = init_model.state_key()
    visited = {init_key}
    queue = deque([(init_model, [])])
    transitions = 0

    while queue:
        model, path = queue.popleft()
        if len(path) >= max_depth:
            continue
        for action in model.legal_actions():
            if transitions >= max_transitions:
                return ConformanceResult("budget_exhausted", len(visited), transitions)
            transitions += 1
            next_model, exp_out = model.step(action)
            inv_err = next_model.check_invariants()
            if inv_err:
                return ConformanceResult(
                    "counterexample",
                    len(visited),
                    transitions,
                    sequence=path + [action],
                    diverging_action=action,
                    expected="invariants_hold",
                    actual=inv_err,
                )
            sut = sut_factory()
            try:
                for prev in path:
                    sut.step(prev)
                act_out = sut.step(action)
            finally:
                _close_sut(sut)
            if act_out != exp_out:
                return ConformanceResult(
                    "counterexample",
                    len(visited),
                    transitions,
                    sequence=path + [action],
                    diverging_action=action,
                    expected=exp_out,
                    actual=act_out,
                )
            key = next_model.state_key()
            if key not in visited:
                if len(visited) >= max_states:
                    return ConformanceResult("budget_exhausted", len(visited), transitions)
                visited.add(key)
                queue.append((next_model, path + [action]))

    return ConformanceResult("exhausted_space", len(visited), transitions)


def check_random_walk_conformance(model_factory, sut_factory, *, seed=42, steps=40):
    """Seeded longer-run sequence check comparing model and real SUT step-by-step."""
    rng = random.Random(seed)
    model = model_factory()
    sut = sut_factory()
    history = []
    try:
        for _ in range(steps):
            actions = model.legal_actions()
            if not actions:
                break
            action = rng.choice(actions)
            history.append(action)
            model, exp_out = model.step(action)
            act_out = sut.step(action)
            if act_out != exp_out:
                return ConformanceResult(
                    "counterexample",
                    len(history),
                    len(history),
                    sequence=history,
                    diverging_action=action,
                    expected=exp_out,
                    actual=act_out,
                )
    finally:
        _close_sut(sut)
    return ConformanceResult("exhausted_space", len(history), len(history))


# --- Independent Reference Model 1: KeyedGroup ---
class KeyedGroupModel:
    def __init__(self, max_concurrency=2, max_pending=3):
        self.max_concurrency = max_concurrency
        self.max_pending = max_pending
        self.group_id = 0
        self.phase = "Idle"
        self.keys = []
        self.active = set()
        self.results = {}
        self.total = 0
        self.dispatched = 0
        self.succeeded = 0
        self.failed = 0
        self.failed_key = None

    def clone(self):
        c = KeyedGroupModel(self.max_concurrency, self.max_pending)
        c.group_id = self.group_id
        c.phase = self.phase
        c.keys = list(self.keys)
        c.active = set(self.active)
        c.results = dict(self.results)
        c.total = self.total
        c.dispatched = self.dispatched
        c.succeeded = self.succeeded
        c.failed = self.failed
        c.failed_key = self.failed_key
        return c

    def state_key(self):
        return (
            self.group_id,
            self.phase,
            tuple(self.keys),
            tuple(sorted(self.active)),
            tuple(sorted(self.results.items())),
            self.failed_key,
        )

    def legal_actions(self):
        actions = [
            ("submit", (1, 2)),
            ("submit", (1, 1)),
            ("submit", (1, 2, 3, 4)),
            ("next", ()),
            ("cancel", ()),
            ("expire", (self.group_id,)),
        ]
        for k in sorted(self.active):
            actions.append(("reply_ok", (self.group_id, k, k * 10)))
            actions.append(("reply_fail", (self.group_id, k)))
        actions.append(("reply_ok", (max(0, self.group_id - 1), 1, 99)))
        return actions

    def check_invariants(self):
        if len(self.active) > self.max_concurrency:
            return "active_exceeds_max_concurrency"
        if self.dispatched > self.total:
            return "dispatched_exceeds_total"
        if self.succeeded + self.failed > self.dispatched:
            return "completed_exceeds_dispatched"
        return None

    def observable(self, tag):
        return {
            "tag": tag,
            "group_id": self.group_id,
            "phase": self.phase,
            "inflight": len(self.active),
            "succeeded": self.succeeded,
            "failed": self.failed,
        }

    def step(self, action):
        m = self.clone()
        kind, arg = action
        if kind == "submit":
            keys = list(arg)
            if m.phase == "Running":
                return m, m.observable("RejectedBusy")
            if len(keys) == 0 or len(set(keys)) != len(keys):
                return m, m.observable("RejectedInvalid")
            if len(keys) > m.max_pending:
                return m, m.observable("RejectedFull")
            m.group_id += 1
            m.phase = "Running"
            m.total = len(keys)
            m.dispatched = 0
            m.succeeded = 0
            m.failed = 0
            m.failed_key = None
            m.keys = keys
            m.active = set()
            m.results = {}
            return m, m.observable("Admitted")
        if kind == "next":
            if m.phase != "Running" or len(m.active) >= m.max_concurrency or not m.keys:
                return m, m.observable("Empty")
            key = m.keys.pop(0)
            m.dispatched += 1
            m.active.add(key)
            return m, m.observable(f"Ready:{key}")
        if kind in ("reply_ok", "reply_fail"):
            gid, key = arg[0], arg[1]
            if m.phase != "Running" or gid != m.group_id or key not in m.active:
                return m, m.observable("Stale")
            m.active.remove(key)
            if kind == "reply_fail":
                m.phase = "Failed"
                m.failed += 1
                m.failed_key = key
                return m, m.observable("Failed")
            m.results[key] = arg[2]
            m.succeeded += 1
            if m.succeeded >= m.total:
                m.phase = "Succeeded"
                return m, m.observable("Completed")
            return m, m.observable("Pending")
        if kind == "cancel":
            if m.phase != "Running":
                return m, m.observable("Stale")
            m.phase = "Cancelled"
            return m, m.observable("Cancelled")
        if kind == "expire":
            gid = arg[0]
            if m.phase != "Running" or gid != m.group_id:
                return m, m.observable("Stale")
            m.phase = "Failed"
            return m, m.observable("Failed")
        raise ValueError(f"unknown action {action}")


class RealKeyedGroupSut:
    """Executes real compiled `examples/standard/keyed_group.wings` via wings-runtime."""

    def __init__(self, runtime: Path, bundle: Path, *, inject_bug: bool = False):
        self.inject_bug = inject_bug
        self.proc = subprocess.Popen(
            [str(runtime), "serve", "--trusted", str(bundle), "--rpc", "submit,next,reply,cancel,expire"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def _call(self, message, args):
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps({"message": message, "args": args}) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"runtime closed stdout: {self.proc.stderr.read()}")
        return json.loads(json.loads(line)["reply"]["string"])

    def step(self, action):
        kind, arg = action
        if kind == "submit":
            out = self._call("submit", [list(arg)])
        elif kind == "next":
            out = self._call("next", [])
        elif kind == "reply_ok":
            out = self._call("reply", [arg[0], arg[1], True, arg[2]])
        elif kind == "reply_fail":
            out = self._call("reply", [arg[0], arg[1], False, 0])
        elif kind == "cancel":
            out = self._call("cancel", [])
        elif kind == "expire":
            out = self._call("expire", [arg[0]])
        else:
            raise ValueError(action)
        if self.inject_bug and kind == "cancel" and out["tag"] == "Cancelled":
            out = dict(out, tag="InjectedDivergence")
        return out

    def close(self):
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=5)


def build_keyed_sut_bundle(wings: Path, work_dir: Path) -> Path:
    src = work_dir / "keyed_sut.wings"
    keyed_path = (ROOT / "examples/standard/keyed_group.wings").resolve()
    req_path = (ROOT / "examples/standard/request_group.wings").resolve()
    src.write_text(f'''import "{req_path}" {{ GroupPhase, group_limits }}
import "{keyed_path}" {{
  KeyedGroup, KeyedSubmit, NextKey, KeyedEvent,
  new_keyed_group, begin_all_keyed, next_keyed, on_keyed_reply, cancel_keyed, expire_keyed
}}

fn phase_name(p: GroupPhase) -> str {{
  match p {{
    GroupPhase::Idle => "Idle",
    GroupPhase::Running => "Running",
    GroupPhase::Succeeded => "Succeeded",
    GroupPhase::Failed => "Failed",
    GroupPhase::Cancelled => "Cancelled",
  }}
}}

fn snap(g: KeyedGroup, tag: str) -> str {{
  let o1 = json::object().set("tag", json::str(tag)).set("group_id", json::int(g.group_id))
  let o2 = o1.set("phase", json::str(phase_name(g.phase))).set("inflight", json::int(g.inflight))
  o2.set("succeeded", json::int(g.succeeded)).set("failed", json::int(g.failed)).render()
}}

pub actor KeyedSut {{
  state g: KeyedGroup = new_keyed_group(group_limits(2, 3, 500ms))

  pub on submit(keys: [int]) -> str {{
    match begin_all_keyed(g, keys) {{
      KeyedSubmit::Admitted(next) => {{ g = next; snap(g, "Admitted") }}
      KeyedSubmit::RejectedBusy => snap(g, "RejectedBusy")
      KeyedSubmit::RejectedFull => snap(g, "RejectedFull")
      KeyedSubmit::RejectedInvalid => snap(g, "RejectedInvalid")
    }}
  }}

  pub on next -> str {{
    match next_keyed(g) {{
      NextKey::Ready(next, k) => {{ g = next; snap(g, f"Ready:{{k}}") }}
      NextKey::Empty => snap(g, "Empty")
    }}
  }}

  pub on reply(gid: int, key: int, ok: bool, val: int) -> str {{
    match on_keyed_reply(g, gid, key, ok, val) {{
      KeyedEvent::Pending(next) => {{ g = next; snap(g, "Pending") }}
      KeyedEvent::Completed(next) => {{ g = next; snap(g, "Completed") }}
      KeyedEvent::Failed(next) => {{ g = next; snap(g, "Failed") }}
      KeyedEvent::Cancelled(next) => {{ g = next; snap(g, "Cancelled") }}
      KeyedEvent::Stale(next) => {{ g = next; snap(g, "Stale") }}
    }}
  }}

  pub on cancel -> str {{
    match cancel_keyed(g) {{
      KeyedEvent::Cancelled(next) => {{ g = next; snap(g, "Cancelled") }}
      KeyedEvent::Stale(next) => {{ g = next; snap(g, "Stale") }}
      KeyedEvent::Pending(next) => {{ g = next; snap(g, "Pending") }}
      KeyedEvent::Completed(next) => {{ g = next; snap(g, "Completed") }}
      KeyedEvent::Failed(next) => {{ g = next; snap(g, "Failed") }}
    }}
  }}

  pub on expire(gid: int) -> str {{
    match expire_keyed(g, gid) {{
      KeyedEvent::Failed(next) => {{ g = next; snap(g, "Failed") }}
      KeyedEvent::Stale(next) => {{ g = next; snap(g, "Stale") }}
      KeyedEvent::Pending(next) => {{ g = next; snap(g, "Pending") }}
      KeyedEvent::Completed(next) => {{ g = next; snap(g, "Completed") }}
      KeyedEvent::Cancelled(next) => {{ g = next; snap(g, "Cancelled") }}
    }}
  }}
}}
''')
    bundle = work_dir / "keyed_sut_bundle"
    res = subprocess.run([str(wings), "build-app", str(src), "-o", str(bundle)], text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(f"build keyed_sut failed: {res.stderr}")
    return bundle


# --- Independent Reference Model 2: Rooms (capacity, dedup, isolation) ---
class RoomsModel:
    def __init__(self, capacity=2):
        self.capacity = capacity
        self.rooms = {1: set(), 2: set()}

    def clone(self):
        c = RoomsModel(self.capacity)
        c.rooms = {k: set(v) for k, v in self.rooms.items()}
        return c

    def state_key(self):
        return tuple((k, tuple(sorted(v))) for k, v in sorted(self.rooms.items()))

    def legal_actions(self):
        return [
            ("join", (1, 10)),
            ("join", (1, 20)),
            ("join", (1, 30)),
            ("leave", (1, 10)),
            ("join", (2, 10)),
            ("leave", (2, 10)),
        ]

    def check_invariants(self):
        for rid, members in self.rooms.items():
            if len(members) > self.capacity:
                return f"room_{rid}_over_capacity"
        return None

    def step(self, action):
        m = self.clone()
        kind, (rid, user) = action
        members = m.rooms[rid]
        if kind == "join":
            if user in members:
                tag = "present"
            elif len(members) >= m.capacity:
                tag = "full"
            else:
                members.add(user)
                tag = "joined"
            return m, (tag, sorted(m.rooms[1]), sorted(m.rooms[2]))
        if kind == "leave":
            if user in members:
                members.remove(user)
                tag = "left"
            else:
                tag = "absent"
            return m, (tag, sorted(m.rooms[1]), sorted(m.rooms[2]))
        raise ValueError(action)


class RealRoomsSut:
    """Drives the real compiled `wings-examples/examples/rooms` over HTTP."""

    def __init__(self, runtime: Path, bundle: Path, capacity: int = 2):
        self.proc = subprocess.Popen(
            [
                str(runtime),
                "serve",
                "--trusted",
                str(bundle),
                "--http",
                "127.0.0.1:0",
                "--workers",
                "1",
                "--http-route",
                "rooms:Room:join,leave,members",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        line = self.proc.stdout.readline()
        addr = json.loads(line)["listening"].removeprefix("http://")
        host, port_s = addr.rsplit(":", 1)
        self.conn = HTTPConnection(host, int(port_s), timeout=5)
        assert self._post("/create", [1, capacity]) == {"string": "created"}
        assert self._post("/create", [2, capacity]) == {"string": "created"}

    def _post(self, path: str, args: list):
        self.conn.request("POST", path, json.dumps(args), {"Content-Type": "application/json"})
        resp = self.conn.getresponse()
        body = json.loads(resp.read())
        if resp.status != 200:
            raise RuntimeError(f"HTTP {resp.status} on {path}: {body}")
        return body["reply"]

    def step(self, action):
        kind, (rid, user) = action
        tag = self._post(f"/rooms/{rid}/{kind}", [user])["string"]
        m1 = sorted(self._post("/rooms/1/members", [])["int_list"])
        m2 = sorted(self._post("/rooms/2/members", [])["int_list"])
        return (tag, m1, m2)

    def close(self):
        try:
            self.conn.close()
        finally:
            self.proc.terminate()
            self.proc.wait(timeout=5)


# --- Independent Reference Model 3: Agent (timeout re-read, recovery, dedup) ---
class _MockNotesHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    notes = {}
    next_id = 0
    posts = 0
    lock = threading.Lock()

    def log_message(self, *args):
        pass

    def _send(self, code, payload):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        payload = json.loads(self.rfile.read(length).decode()) if length else {}
        title = str(payload.get("title", ""))
        if title.startswith("slow:"):
            time.sleep(0.45)
        with _MockNotesHandler.lock:
            _MockNotesHandler.posts += 1
            _MockNotesHandler.next_id += 1
            nid = _MockNotesHandler.next_id
            note = {"id": nid, "title": title, "done": False}
            _MockNotesHandler.notes[nid] = note
        self._send(201, note)


class AgentModel:
    def __init__(self):
        self.completed = {}  # req_id -> title
        self.timed_out = 0
        self.upstream_posts = 0

    def clone(self):
        c = AgentModel()
        c.completed = dict(self.completed)
        c.timed_out = self.timed_out
        c.upstream_posts = self.upstream_posts
        return c

    def step(self, action):
        m = self.clone()
        kind, req_id, title = action
        if kind == "create":
            if req_id in m.completed:
                if m.completed[req_id] == title:
                    return m, ("completed", m.upstream_posts)
                return m, ("conflict", m.upstream_posts)
            m.upstream_posts += 1
            m.completed[req_id] = title
            return m, ("completed_new", m.upstream_posts)
        if kind == "timeout_reread":
            m.timed_out += 1
            return m, ("timed_out", m.timed_out)
        if kind == "restart":
            return m, ("recovered", len(m.completed))
        raise ValueError(action)


class RealAgentSut:
    """Drives real compiled `wings-examples/examples/agent` with store-dir restart & dedup."""

    ROUTE = "sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result,close,wait_ready"

    def __init__(self, runtime: Path, bundle: Path, store_dir: Path, service_url: str):
        self.runtime = runtime
        self.bundle = bundle
        self.store_dir = store_dir
        self.service_url = service_url
        self.proc = None
        self.conn = None
        self._start_server()

    def _start_server(self):
        self.proc = subprocess.Popen(
            [
                str(self.runtime),
                "serve",
                "--trusted",
                str(self.bundle),
                "--http",
                "127.0.0.1:0",
                "--workers",
                "1",
                "--host-io",
                "io.tcp,clock.now_ms",
                "--tcp-allow",
                "127.0.0.1",
                "--store-dir",
                str(self.store_dir),
                "--http-route",
                self.ROUTE,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        line = self.proc.stdout.readline()
        addr = json.loads(line)["listening"].removeprefix("http://")
        host, port_s = addr.rsplit(":", 1)
        self.conn = HTTPConnection(host, int(port_s), timeout=5)
        assert self._post("/open", [1, self.service_url, 200]) == {"string": "opened"}
        assert self._post("/sessions/1/wait_ready", []) == 1

    def _stop_server(self):
        if self.conn:
            self.conn.close()
            self.conn = None
        if self.proc:
            self.proc.terminate()
            self.proc.wait(timeout=5)
            self.proc = None

    def _post(self, path: str, args: list):
        self.conn.request("POST", path, json.dumps(args), {"Content-Type": "application/json"})
        resp = self.conn.getresponse()
        body = json.loads(resp.read())
        if resp.status != 200:
            raise RuntimeError(f"HTTP {resp.status} on {path}: {body}")
        return body["reply"]

    def step(self, action):
        kind, req_id, title = action
        if kind == "create":
            before = self._post("/sessions/1/status", [])["completed"]
            resp = self._post("/sessions/1/create", [req_id, title])["string"]
            if resp in ("completed", "conflict"):
                return (resp, _MockNotesHandler.posts)
            if resp != "inflight":
                return (resp, _MockNotesHandler.posts)
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                st = self._post("/sessions/1/status", [])
                if st["completed"] > before:
                    return ("completed_new", _MockNotesHandler.posts)
                time.sleep(0.02)
            raise TimeoutError("agent create did not complete")
        if kind == "timeout_reread":
            before_to = self._post("/sessions/1/status", [])["timed_out"]
            resp = self._post("/sessions/1/create", [req_id, title])["string"]
            assert resp == "inflight", resp
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                st = self._post("/sessions/1/status", [])
                if st["timed_out"] > before_to:
                    return ("timed_out", st["timed_out"])
                time.sleep(0.02)
            raise TimeoutError("agent timeout did not fire")
        if kind == "restart":
            self._stop_server()
            self._start_server()
            st = self._post("/sessions/1/status", [])
            return ("recovered", st["completed"])
        raise ValueError(action)

    def close(self):
        self._stop_server()


def run_real_agent_conformance(runtime: Path, agent_bundle: Path, work_dir: Path) -> ConformanceResult:
    _MockNotesHandler.notes.clear()
    _MockNotesHandler.next_id = 0
    _MockNotesHandler.posts = 0
    server = ThreadingHTTPServer(("127.0.0.1", 0), _MockNotesHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    store_dir = work_dir / "agent-store"
    store_dir.mkdir(parents=True)
    sequence = [
        ("create", 1, "alpha"),
        ("create", 1, "alpha"),      # dedup completed before restart
        ("create", 1, "other"),      # conflict on same req_id
        ("timeout_reread", 2, "slow:delay"),
        ("restart", 0, ""),          # real process restart + store recovery
        ("create", 1, "alpha"),      # dedup completed after restart (no new POST)
        ("create", 3, "beta"),       # normal progress after recovery
    ]
    model = AgentModel()
    sut = RealAgentSut(runtime, agent_bundle, store_dir, f"http://127.0.0.1:{server.server_address[1]}")
    history = []
    try:
        for action in sequence:
            history.append(action)
            model, exp = model.step(action)
            act = sut.step(action)
            if act != exp:
                return ConformanceResult(
                    "counterexample",
                    len(history),
                    len(history),
                    sequence=history,
                    diverging_action=action,
                    expected=exp,
                    actual=act,
                )
        return ConformanceResult("exhausted_space", len(history), len(history))
    finally:
        sut.close()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Step-by-step model conformance verifier (P1.4)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--siblings-dir", type=Path, default=DEFAULT_SIBLINGS)
    parser.add_argument("--seed", type=int, default=42)
    args = parser.parse_args(argv)

    results = {}
    with tempfile.TemporaryDirectory(prefix="wings-conform-") as tmp:
        work_dir = Path(tmp)
        # 1. KeyedGroup: bounded BFS (real compiled SUT) + budget_exhausted distinction + seeded walk + injected divergence
        keyed_bundle = build_keyed_sut_bundle(args.wings, work_dir)
        results["keyed_group_live_bfs"] = check_bfs_conformance(
            KeyedGroupModel,
            lambda: RealKeyedGroupSut(args.runtime, keyed_bundle),
            max_depth=2,
            max_states=64,
            max_transitions=120,
        ).__dict__
        results["keyed_group_budget_check"] = check_bfs_conformance(
            KeyedGroupModel,
            lambda: RealKeyedGroupSut(args.runtime, keyed_bundle),
            max_depth=4,
            max_states=64,
            max_transitions=5,
        ).__dict__
        results["keyed_group_live_walk"] = check_random_walk_conformance(
            KeyedGroupModel,
            lambda: RealKeyedGroupSut(args.runtime, keyed_bundle),
            seed=args.seed,
            steps=40,
        ).__dict__
        results["injected_divergence_replay"] = check_bfs_conformance(
            KeyedGroupModel,
            lambda: RealKeyedGroupSut(args.runtime, keyed_bundle, inject_bug=True),
            max_depth=3,
            max_states=64,
            max_transitions=120,
        ).__dict__

        # 2. Rooms: real compiled wings-examples/examples/rooms
        examples_dir = args.siblings_dir / "wings-examples"
        rooms_src = examples_dir / "examples/rooms"
        if rooms_src.is_dir():
            rooms_bundle = work_dir / "rooms_bundle"
            b = subprocess.run([str(args.wings), "build-app", str(rooms_src), "-o", str(rooms_bundle)], text=True, capture_output=True)
            if b.returncode != 0:
                raise RuntimeError(f"build rooms failed: {b.stderr}")
            results["rooms_live_bfs"] = check_bfs_conformance(
                RoomsModel,
                lambda: RealRoomsSut(args.runtime, rooms_bundle, capacity=2),
                max_depth=2,
                max_states=40,
                max_transitions=50,
            ).__dict__
            results["rooms_live_walk"] = check_random_walk_conformance(
                RoomsModel,
                lambda: RealRoomsSut(args.runtime, rooms_bundle, capacity=2),
                seed=args.seed,
                steps=25,
            ).__dict__
        else:
            results["rooms_live_bfs"] = {"status": "missing", "detail": str(rooms_src)}

        # 3. Agent: real compiled wings-examples/examples/agent
        agent_src = examples_dir / "examples/agent"
        if agent_src.is_dir():
            agent_bundle = work_dir / "agent_bundle"
            b = subprocess.run([str(args.wings), "build-app", str(agent_src), "--frozen", "-o", str(agent_bundle)], text=True, capture_output=True)
            if b.returncode != 0:
                raise RuntimeError(f"build agent failed: {b.stderr}")
            results["agent_live_conformance"] = run_real_agent_conformance(
                args.runtime, agent_bundle, work_dir
            ).__dict__
        else:
            results["agent_live_conformance"] = {"status": "missing", "detail": str(agent_src)}

    print(json.dumps(results, indent=2, default=str))
    ok = (
        results["keyed_group_live_bfs"]["status"] in ("exhausted_space", "budget_exhausted")
        and results["keyed_group_budget_check"]["status"] == "budget_exhausted"
        and results["keyed_group_live_walk"]["status"] == "exhausted_space"
        and results["injected_divergence_replay"]["status"] == "counterexample"
        and results["rooms_live_bfs"].get("status") in ("exhausted_space", "budget_exhausted")
        and results.get("rooms_live_walk", {}).get("status") == "exhausted_space"
        and results["agent_live_conformance"].get("status") == "exhausted_space"
    )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
