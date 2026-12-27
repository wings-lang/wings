---
order: 8
---

# Deploy Rooms and Agent behind one gateway

The [example gateway](https://github.com/wings-lang/wings-examples/blob/main/examples/gateway/server.mjs) serves trusted HTTP clients on loopback. It uses Node.js 22 or later with no npm packages. Each application runs in its own runtime process. You can run either one alone; a request to a stopped backend returns 502.

## Run the checks first

Run the following from the [wings-examples](https://github.com/wings-lang/wings-examples) checkout with matching [tools](../getting-started/install.md) `wings` and `wings-runtime` on each terminal's `PATH`.

```sh
mkdir -p target
python3 scripts/verify_gateway.py --clients 4 --rounds 2
```

Each run builds fresh bundles and uses temporary ports, storage and logs. It checks authentication, reconnects, backend shutdown, restart and log lookup. Rooms starts empty after restart. Agent reopens the journal and returns the original receipt without another upstream POST.

Each concurrent client owns a room and a session. A round checks join, list, leave and list again, then note creation, a duplicate submission, read, update and delete. Both options accept `1..8`; eight rounds use all 32 operation IDs per session. The JSON summary reports HTTP throughput including setup and polling, and p50/p95 milliseconds per complete business cycle, including waits. These are local checks, not performance thresholds. `python3 scripts/verify_examples.py` runs two clients for one round.

## Start the backends

For manual use, build the desired bundles once into new directories. Keep the Agent journal outside the build tree and give it a single writer.

```sh
wings build-app examples/rooms -o target/rooms
wings build-app examples/agent --frozen -o target/agent
mkdir -p -m 700 "$HOME/.wings/agent-journal"
```

Run each service in a separate terminal. The last command starts a development-only notes fixture. It loses notes on exit, so keep it running across Agent restarts or use a persistent notes service.

```sh
wings-runtime serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8081 --http-route rooms:Room:join,leave,members
```

```sh
wings-runtime serve --trusted target/agent --workers 2 \
  --host-io io.tcp,clock.now_ms --tcp-allow 127.0.0.1:9000 --store-dir "$HOME/.wings/agent-store" --http 127.0.0.1:8082 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result
```

```sh
python3 scripts/verify_agent.py --notes-port 9000
```

## Start the gateway and send requests

Run the following in one shell. Wait for the `listening` line. To change ports, set `WINGS_GATEWAY_PORT` (8080), `WINGS_ROOMS_PORT` (8081), `WINGS_AGENT_PORT` (8082) or `WINGS_NOTES_PORT` (9000) to match the listeners.

```sh
export WINGS_GATEWAY_TOKEN="$(openssl rand -hex 32)"
export WINGS_ACCESS_LOG="$PWD/target/access.jsonl"
node examples/gateway/server.mjs &
gateway_pid=$!
```

```sh
api() { curl -si -H "Authorization: Bearer $WINGS_GATEWAY_TOKEN" "http://127.0.0.1:8080/$1" "${@:2}"; }
post() { api "$1" -H 'Content-Type: application/json' -d "$2"; }
api rooms/readyz
post rooms/create '[1, 32]'
post rooms/1/join '[7]'
post rooms/1/members '[]'
api agent/readyz
post agent/open '[1]'
post agent/1/recovery '[]'
```

Wait for `ready` from `recovery`, then poll `result` until the outcome is no longer `pending`:

```sh
post agent/1/create '[101,"first note"]'
post agent/1/result '[101]'
```

Use `POST /rooms/<id>/<handler>` for [room operations](../examples/rooms.md) and `POST /agent/<id>/<handler>` for [session operations](../examples/agent.md). Only `/agent/open` changes the argument list: send just the session ID. The gateway sets the loopback notes URL and a 2500 ms budget. Each prefix also exposes `GET healthz` and `GET readyz`. Runtime metrics and faults stay private. The gateway forwards runtime status codes and never retries writes. A 504 after 31 seconds does not undo a submitted operation.

The gateway reuses up to 128 connections per backend, keeping at most 32 idle. It verifies the full reply before forwarding it. A redirect, truncated response or body over 1 MiB returns HTTP 502.

## Look up a request

For complete backend replies, `upstream_ms` measures the time from starting the relay through reading the full response, including any connection-pool wait. `duration_ms` covers the gateway request until the client connection or response closes, before writing the access log. Neither measures backend CPU time. Set `WINGS_GATEWAY_TIMING=1` to print cumulative synchronous log write time and count on clean shutdown.

Every gateway response has a fresh `X-Request-ID`. Use that value for a single HTTP call, or the pair of session ID and operation ID for Agent submissions, retries and result polls:

```sh
node examples/gateway/lookup.mjs "$WINGS_ACCESS_LOG" '<X-Request-ID>'
node examples/gateway/lookup.mjs "$WINGS_ACCESS_LOG" 1 101
kill "$gateway_pid"
```

Lookup streams JSON Lines and exits 1 on no match. Logs contain time, request ID, method, HTTP status, duration and matched route identifiers, not credentials, raw URLs or bodies. A 200 records HTTP success, not durable completion. The access log is separate from the recovery journal.

The gateway accepts JSON arrays up to 4096 bytes with `Content-Length`, rejects `Origin` and requires a shared bearer token. It provides no user isolation or TLS. Keep the runtime and fixture ports private; direct connections bypass authentication. For external use, add TLS, per-user authorization, rate limits and log rotation. Stop the gateway before shutting down the two runtime processes.
