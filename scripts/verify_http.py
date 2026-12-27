from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
import subprocess
import time

import aot_support as aot


PROBE = aot.ROOT / "examples/ingress-probe.wings"


@contextmanager
def serve(runtime, bundle, slots, *options, route=None, rpc=None, workers=2, admin=False):
    command = [runtime] if bundle is None else [runtime, "serve", "--trusted", bundle]
    command.extend(["--http", "127.0.0.1:0", "--workers", str(workers), "--requests", str(slots), *options])
    if admin:
        command.extend(["--admin-http", "127.0.0.1:0"])
    if route:
        command.extend(["--http-route", route])
    if rpc:
        command.extend(["--rpc", rpc])
    with subprocess.Popen(command, cwd=aot.ROOT, start_new_session=True, preexec_fn=aot.limit_child,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            ready_info = aot.tcp_ready(child, timeout=10)
            addr = ready_info["listening"].removeprefix("http://")
            if admin:
                yield addr, ready_info["admin"].removeprefix("http://")
            else:
                yield addr
        finally:
            if child.poll() is None:
                child.terminate()
            try:
                _, errors = child.communicate(timeout=7)
            except subprocess.TimeoutExpired:
                aot.kill_group(child)
                child.wait()
                raise
        if child.returncode != 0:
            raise AssertionError(f"{command[0]} exited with {child.returncode}: {errors!r}")


def get(client, path, status=200):
    client.request("GET", path)
    response = client.getresponse()
    body = json.loads(response.read())
    if response.status not in (status if isinstance(status, tuple) else (status,)):
        raise AssertionError(f"{path}: expected HTTP {status}, got {response.status}: {body}")
    return body


def post(client, path, args, status=200):
    client.request("POST", path, json.dumps(args), {"Content-Type": "application/json"})
    response = client.getresponse()
    body = json.loads(response.read())
    allowed = status if isinstance(status, tuple) else (status,)
    if response.status not in allowed or (response.status != 200 and "error" not in body):
        raise AssertionError(f"{path} {args}: expected HTTP {status}, got {response.status}: {body}")
    return body.get("reply") if response.status == 200 else body["error"]


def ready(client):
    return get(client, "/readyz", (200, 503)) == {"ready": True}


def wait_for(description, condition, timeout=4):
    deadline = time.monotonic() + timeout
    while not condition():
        if time.monotonic() >= deadline:
            raise TimeoutError(f"deadline exceeded: {description}")
        time.sleep(0.025)


def check_message_quota(runtime, artifact, option):
    with serve(runtime, artifact, 8, option, "1", route="lookup:Probe:next", rpc="occupy", admin=True) as (address, admin_addr), \
            closing(HTTPConnection(address, timeout=3)) as client, \
            closing(HTTPConnection(admin_addr, timeout=3)) as admin_client:
        post(client, "/occupy", [])
        error = post(client, "/lookup/1/next", [], 503)
        if not error.startswith("resource_exhausted at Process account"):
            raise AssertionError(f"unexpected busy reason: {error}")
        metrics = get(admin_client, "/metrics")
        if metrics["rejected_messages"] != 1:
            raise AssertionError("expected exactly one rejected ingress submission")
        if metrics["rejections"]["process_quota"] != 1:
            raise AssertionError(f"expected process_quota rejection breakdown, got: {metrics['rejections']}")

        def recovered():
            result = post(client, "/lookup/1/next", [], (200, 503))
            if result == error:
                return False
            if result != 1:
                raise AssertionError(f"unexpected reply after backpressure: {result}")
            return True

        wait_for("message quota refund", recovered)


def check_reliability(compiler, runtime, parent):
    artifact = parent / "probe"
    aot.command([compiler, "build", PROBE, "-o", artifact])
    with serve(runtime, artifact, 8, "--entry-instances", "3", "--http-partition", "first-int", "--http-mode", "local",
               rpc="next,bump,reset", workers=3) as address, closing(HTTPConnection(address, timeout=3)) as client, \
            closing(HTTPConnection(address, timeout=3)) as peer:
        post(client, "/next", [], 400)
        for connection, key, expected in [(client, -1, 1), (peer, 2, 2), (client, -(2**63), 1),
                                          (peer, 1, 2), (peer, 0, 1)]:
            if post(connection, "/bump", [key]) != expected:
                raise AssertionError(f"unexpected partition for {key}")
        post(peer, "/reset", [-1], 500)
        wait_for("keyed entry replacement", lambda: ready(client))
        if post(client, "/bump", [2]) != 1 or post(peer, "/bump", [1]) != 3:
            raise AssertionError("restart affected the wrong partition")
    for option in ("--messages", "--route-messages"):
        check_message_quota(runtime, artifact, option)
    with serve(runtime, artifact, 8, "--messages", "1", "--route-messages", "2", route="lookup:Probe:next", rpc="occupy") as address, \
            closing(HTTPConnection(address, timeout=3)) as client:
        post(client, "/occupy", [])
        if post(client, "/lookup/1/next", []) != 1:
            raise AssertionError("target quota should admit a call alongside the timer")
    with serve(runtime, artifact, 8, "--entry-instances", "2", "--reactors", "2", rpc="next,crash", workers=3) as address, \
            closing(HTTPConnection(address, timeout=3)) as client, \
            closing(HTTPConnection(address, timeout=3)) as peer:
        if get(client, "/readyz") != {"ready": True} or post(peer, "/next", []) != 1:
            raise AssertionError("entries not ready")
        for attempt in range(4):
            if post(client, "/next", []) != 1:
                raise AssertionError("entry did not start with fresh state")
            post(client, "/crash", [], 500)
            if attempt < 3:
                wait_for("entry replacement", lambda: ready(peer))
        if get(peer, "/readyz", 503) != {"ready": False} or get(client, "/healthz") != {"ok": True}:
            raise AssertionError("readiness must reflect all entries independently of liveness")
        if post(client, "/next", [], 503) != "actor_unavailable" or post(peer, "/next", []) != 2:
            raise AssertionError("restart limit must isolate only the failed entry")
