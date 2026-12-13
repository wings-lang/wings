from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time

import aot_support as aot


@contextmanager
def serve(vm, bundle, slots):
    command = [vm, "serve", "--trusted", bundle, "--http", "127.0.0.1:0", "--workers", "2",
               "--http-route", "rooms:Room:join,leave,members", "--requests", str(slots)]
    with subprocess.Popen(command, cwd=aot.ROOT, start_new_session=True, preexec_fn=aot.limit_child,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            address = aot.tcp_ready(child, timeout=10)["listening"].removeprefix("http://")
            yield address
        finally:
            child.terminate()
            try:
                _, errors = child.communicate(timeout=7)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise
        if child.returncode:
            raise AssertionError(f"Rooms exited with {child.returncode}: {errors!r}")


def post(client, path, args, status=200):
    client.request("POST", path, json.dumps(args), {"Content-Type": "application/json"})
    response = client.getresponse()
    body = json.loads(response.read())
    if response.status != status or (status != 200 and "error" not in body):
        raise AssertionError(f"{path} {args}: expected HTTP {status}, got {response.status}: {body}")
    return body.get("reply")


def expect(client, path, args, expected):
    reply = post(client, path, args)
    if isinstance(expected, str):
        expected = {"string": expected}
    else:
        expected = {"int_list": sorted(expected)}
        if isinstance(reply, dict) and "int_list" in reply:
            reply["int_list"].sort()
    if reply != expected:
        raise AssertionError(f"{path} {args}: expected {expected}, got {reply}")


def check_rooms(address):
    deadline = time.monotonic() + 20
    with closing(HTTPConnection(address, timeout=3)) as client:
        expect(client, "/create", [0], "invalid_id")
        expect(client, "/create", [1], "created")
        expect(client, "/create", [2], "created")
        expect(client, "/rooms/1/join", [7], "joined")
        expect(client, "/create", [1], "exists")
        expect(client, "/rooms/1/join", [7], "present")
        expect(client, "/rooms/1/members", [], [7])
        expect(client, "/rooms/2/members", [], [])
        post(client, "/rooms/3/join", [9], 404)
        post(client, "/rooms/invalid/join", [7], 400)
        post(client, "/rooms/1/join", ["invalid"], 400)
        post(client, "/rooms/1/create", [1], 404)
        post(client, "/rooms", [1], 404)
        post(client, "/", {"message": "rooms", "args": [1]}, 404)
        expect(client, "/rooms/1/leave", [7], "left")
        expect(client, "/rooms/1/leave", [7], "absent")
        expect(client, "/rooms/1/members", [], [])
        for user in range(1, 33):
            if time.monotonic() > deadline:
                raise TimeoutError("Rooms membership deadline exceeded")
            expect(client, "/rooms/1/join", [user], "joined")
        expect(client, "/rooms/1/join", [33], "full")
        expect(client, "/rooms/1/members", [], range(1, 33))
        expect(client, "/rooms/1/leave", [32], "left")
        expect(client, "/rooms/1/join", [33], "joined")
        expect(client, "/rooms/1/members", [], [*range(1, 32), 33])
        for room in range(3, 129):
            if time.monotonic() > deadline:
                raise TimeoutError("Rooms creation deadline exceeded")
            expect(client, "/create", [room], "created")
        expect(client, "/create", [129], "full")
        expect(client, "/rooms/2/members", [], [])


def check_concurrent(address):
    def join(room):
        with closing(HTTPConnection(address, timeout=3)) as client:
            expect(client, "/create", [room], "created")
            expect(client, f"/rooms/{room}/join", [room * 10], "joined")
            expect(client, f"/rooms/{room}/members", [], [room * 10])
            expect(client, "/rooms/1/join", [room], "joined")

    with closing(HTTPConnection(address, timeout=3)) as client:
        expect(client, "/create", [1], "created")
        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(join, range(2, 10)))
        expect(client, "/rooms/1/members", [], range(2, 10))


def check_pipeline(address):
    host, port = address.rsplit(":", 1)
    with socket.create_connection((host, int(port)), timeout=3) as client, client.makefile("rb") as reader:
        requests = [("/rooms/999/join", "[5]", 404), ("/rooms/2/join", "[", 400),
                    ("/rooms/2/join", "[5]", 200), ("/rooms/2/members", "[]", 200)]
        client.sendall("".join(
            f"POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n"
            f"Content-Length: {len(body)}\r\n\r\n{body}" for path, body, _ in requests
        ).encode())
        for path, _, status in requests:
            line = reader.readline()
            if not line.startswith(f"HTTP/1.1 {status} ".encode()):
                raise AssertionError(f"{path}: unexpected pipeline response: {line!r}")
            headers = dict(line.lower().split(b": ", 1) for line in iter(reader.readline, b"\r\n"))
            response = json.loads(reader.read(int(headers[b"content-length"])))
        if response != {"reply": {"int_list": [5]}}:
            raise AssertionError(f"pipeline lost the routed join: {response}")


def verify(compiler, vm, bundle):
    aot.command([compiler, "build-app", aot.ROOT / "examples/rooms", "-o", bundle])
    for invalid in ("create:Room:join", "rooms:Missing:join", "rooms:Room:missing", "rooms:Room"):
        result = aot.command([vm, "serve", "--trusted", bundle, "--http", "127.0.0.1:0",
                              "--http-route", invalid], expected=1)
        if result.stdout or not result.stderr:
            raise AssertionError(f"expected a startup diagnostic before listening: {invalid}")
    with serve(vm, bundle, 1) as address:
        check_rooms(address)
        check_pipeline(address)
    with serve(vm, bundle, 16) as address:
        check_concurrent(address)
    print("Rooms HTTP isolation, routing, capacity and concurrent requests passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="wings-rooms-") as temporary:
        verify(aot.COMPILER, aot.VM, Path(temporary) / "rooms")
