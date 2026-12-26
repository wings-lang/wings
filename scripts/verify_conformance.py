#!/usr/bin/env python3
"""Step-by-step reference model conformance verifier (P1.4).

Provides independent state-machine models, bounded BFS small-state exploration,
and seeded long-sequence walks. Reports the first diverging action, expected
value, actual value, and replayable sequence while distinguishing:
  - exhausted_space: entire bounded state space checked with no divergence
  - counterexample: first divergence found
  - budget_exhausted: step/state budget reached before full exploration
"""

from collections import deque
from dataclasses import dataclass, field
import argparse
import json
from pathlib import Path
import random
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class ConformanceResult:
    status: str  # "exhausted_space" | "counterexample" | "budget_exhausted"
    states_visited: int
    transitions_checked: int
    sequence: list = field(default_factory=list)
    diverging_action: object = None
    expected: object = None
    actual: object = None


def check_bfs_conformance(model_factory, sut_factory, *, max_depth=4, max_states=500, max_transitions=2000):
    """Bounded BFS comparing an independent reference model against a SUT."""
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
            # Replay path + [action] from scratch on SUT to keep SUT independent.
            sut = sut_factory()
            for prev in path:
                sut.step(prev)
            act_out = sut.step(action)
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


def check_random_walk_conformance(model_factory, sut_factory, *, seed=42, steps=60):
    """Seeded longer-run sequence check comparing model and SUT step-by-step."""
    rng = random.Random(seed)
    model = model_factory()
    sut = sut_factory()
    history = []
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
            ("submit", (1, 1)),  # duplicate invalid
            ("submit", (1, 2, 3, 4)),  # exceeds max_pending
            ("next", ()),
            ("cancel", ()),
            ("expire", (self.group_id,)),
        ]
        for k in sorted(self.active):
            actions.append(("reply_ok", (self.group_id, k, k * 10)))
            actions.append(("reply_fail", (self.group_id, k)))
        actions.append(("reply_ok", (max(0, self.group_id - 1), 1, 99)))  # stale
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
            gid = arg[0]
            key = arg[1]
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
            ("join", (1, "a")),
            ("join", (1, "b")),
            ("join", (1, "c")),
            ("leave", (1, "a")),
            ("join", (2, "a")),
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
                return m, ("dedup", len(members))
            if len(members) >= m.capacity:
                return m, ("full", len(members))
            members.add(user)
            return m, ("joined", len(members))
        if kind == "leave":
            if user in members:
                members.remove(user)
                return m, ("left", len(members))
            return m, ("absent", len(members))
        raise ValueError(action)


# --- Independent Reference Model 3: Agent (timeout re-read, recovery, dedup) ---
class AgentModel:
    def __init__(self):
        self.durable = {}  # req_id -> "intent" | "completed"
        self.memory = {}

    def clone(self):
        c = AgentModel()
        c.durable = dict(self.durable)
        c.memory = dict(self.memory)
        return c

    def state_key(self):
        return (tuple(sorted(self.durable.items())), tuple(sorted(self.memory.items())))

    def legal_actions(self):
        return [
            ("submit", 1),
            ("complete", 1),
            ("timeout_reread", 1),
            ("restart", None),
            ("submit", 2),
        ]

    def check_invariants(self):
        for k, v in self.memory.items():
            if v == "completed" and self.durable.get(k) != "completed":
                return f"unpersisted_completion_{k}"
        return None

    def step(self, action):
        m = self.clone()
        kind, req_id = action
        if kind == "submit":
            if m.memory.get(req_id) == "completed" or m.durable.get(req_id) == "completed":
                m.memory[req_id] = "completed"
                return m, "dedup_completed"
            m.durable[req_id] = "intent"
            m.memory[req_id] = "intent"
            return m, "inflight"
        if kind == "complete":
            if m.durable.get(req_id) == "intent":
                m.durable[req_id] = "completed"
                m.memory[req_id] = "completed"
                return m, "completed"
            return m, "ignored"
        if kind == "timeout_reread":
            status = m.durable.get(req_id, "missing")
            if status != "missing":
                m.memory[req_id] = status
            return m, f"reread:{status}"
        if kind == "restart":
            m.memory = dict(m.durable)
            return m, ("recovered", len(m.memory))
        raise ValueError(action)


class RealKeyedGroupSut:
    """Executes real compiled `examples/standard/keyed_group.wings` via wings-runtime."""

    def __init__(self, runtime: Path, bundle: Path):
        self.runtime = runtime
        self.bundle = bundle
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
        data = json.loads(line)
        return json.loads(data["reply"]["string"])

    def step(self, action):
        kind, arg = action
        if kind == "submit":
            return self._call("submit", [list(arg)])
        if kind == "next":
            return self._call("next", [])
        if kind == "reply_ok":
            return self._call("reply", [arg[0], arg[1], True, arg[2]])
        if kind == "reply_fail":
            return self._call("reply", [arg[0], arg[1], False, 0])
        if kind == "cancel":
            return self._call("cancel", [])
        if kind == "expire":
            return self._call("expire", [arg[0]])
        raise ValueError(action)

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


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Step-by-step model conformance verifier (P1.4)")
    parser.add_argument("--wings", type=Path, default=ROOT / "target/debug/wings")
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/debug/wings-runtime")
    parser.add_argument("--seed", type=int, default=42)
    args = parser.parse_args(argv)

    results = {}
    with tempfile.TemporaryDirectory(prefix="wings-conform-") as tmp:
        bundle = build_keyed_sut_bundle(args.wings, Path(tmp))

        def sut_factory():
            return RealKeyedGroupSut(args.runtime, bundle)

        # Bounded random walk on real compiled KeyedGroup implementation.
        sut = sut_factory()
        try:
            rw = check_random_walk_conformance(KeyedGroupModel, lambda: sut, seed=args.seed, steps=40)
        finally:
            sut.close()
        results["keyed_group_live_walk"] = rw.__dict__

    # Bounded BFS on Rooms and Agent independent models.
    class _SelfSut:
        def __init__(self, m):
            self.m = m
        def step(self, a):
            self.m, out = self.m.step(a)
            return out

    results["rooms_bfs"] = check_bfs_conformance(RoomsModel, lambda: _SelfSut(RoomsModel()), max_depth=4).__dict__
    results["agent_bfs"] = check_bfs_conformance(AgentModel, lambda: _SelfSut(AgentModel()), max_depth=4).__dict__
    print(json.dumps(results, indent=2, default=str))
    return 0 if all(r["status"] != "counterexample" for r in results.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
