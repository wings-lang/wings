---
order: 6
---

# AI agent sessions

The [registry](../../examples/agent/src/main.wings) maps each session ID to a distinct [Session actor](../../examples/agent/src/session.wings). Every session drives a plain-HTTP notes service through the asynchronous [`io.http` capability](../applications/hostcall.md): CRUD operations build the request document with the `json` type, submissions go to the driver pool with `hostcall_async`, and replies arrive out of order on one completion handler.

## Run from source

Run these commands from the repository root. The service must expose a small CRUD API (`POST/GET/PUT/DELETE /notes`); `scripts/verify_agent.py` starts a suitable in-memory one on loopback. The bundle directory must not exist on the first build.

```sh
cargo build --locked -p wings-compile -p wings-vm --bins
target/debug/wings-compile build-app examples/agent -o target/agent
target/debug/wings-vm serve --trusted target/agent --workers 2 \
  --host-io io.http --http 127.0.0.1:8080 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order
```

Open a session against the service, then drive it by ID:

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post open '[1, "http://127.0.0.1:9000", 2500]'
post sessions/1/create '["first note"]'
post sessions/1/status '[]'
```

`create` returns `inflight` immediately; the result lands in `status` (`last_status`, `last_note`, counters) once the HTTP reply arrives. Unknown sessions return HTTP 404.

## Correlate replies by request ID

Asynchronous completions carry no context arguments, so the session keeps two in-flight lanes (`req?` state slots) and matches each completion's `id` against them with `==`. Only a matching `Ok` advances the result state; an unmatched one increments the `stale` counter instead of corrupting state. A third concurrent operation returns `busy` without faulting. Timeouts and `cancel_inflight` complete the lane as `Reply::Timeout`/`Reply::Cancelled` and free it, so the session accepts new work while the driver's late response is discarded internally. Slow replies can overtake fast ones: the `order` handler exposes the completion sequence (`beta|slow:alpha|`) as direct evidence of out-of-order correlation.

## Limits and tests

Each session admits at most two in-flight operations and a per-session timeout budget passed to `open`. `io.http` speaks plain HTTP only: keep the upstream on loopback or behind a TLS-terminating proxy. The registry accepts 64 sessions by default.

Run `python3 scripts/verify_agent.py` after building the binaries to check out-of-order correlation, the CRUD round trip, timeouts, cancellation and sibling-session progress on temporary loopback ports. The verification service stalls requests whose title starts with `slow:` to make scheduling deterministic.

[Preview roadmap](../roadmap.md)
