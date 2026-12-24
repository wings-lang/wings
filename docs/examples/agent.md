---
order: 6
---

# AI agent sessions

The [registry](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/main.wings) maps each session ID to a distinct [Session actor](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/session.wings). The example pins and vendors `wings-http` 0.0.1 and uses its protocol functions over [`io.tcp`](../applications/hostcall.md). The unused client actor is omitted from the bundle. Each session has two independent lanes that reuse connections and can finish out of order. `clock.now_ms` tracks the remaining time across reads.

For a fixed upstream, access logs and concurrent tests, see [gateway deployment](../applications/gateway.md). Only trusted clients should use the direct endpoint below: `open` accepts a caller-supplied service URL.

## Run from source

Run the following from the [wings-examples](https://github.com/wings-lang/wings-examples) checkout with matching [tools](../getting-started/install.md) `wings` and `wings-runtime` on each terminal's `PATH`. Run `python3 scripts/verify_agent.py --notes-port 9000` in a separate terminal for an in-memory notes service. The bundle directory must not exist on the first build.

```sh
mkdir -p target
wings build-app examples/agent --frozen -o target/agent
mkdir -p target/agent-journal
wings-runtime serve --trusted target/agent --workers 2 \
  --host-io io.tcp,clock.now_ms --journal-dir target/agent-journal --http 127.0.0.1:8080 \
  --http-route sessions:Session:create,read,update,delete,cancel_inflight,status,order,recovery,result
```

Open a session against the service, then drive it by ID:

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post open '[1, "http://127.0.0.1:9000", 2500]'
post sessions/1/recovery '[]'
```

`opened` means the registry created a session. Wait for `recovery` to change from `recovering` to `ready` before submitting work or reading counters. Unknown sessions return HTTP 404.

```sh
post sessions/1/create '[101, "first note"]'
post sessions/1/result '[101]'
post sessions/1/status '[]'
```

`create` returns `inflight` on admission, not a durable acknowledgment. Poll `result` for the request's outcome, HTTP status and note ID. `status` shows session totals and the latest result. All four methods take a positive request ID first: `create(id, title)`, `read(id, note_id)`, `update(id, note_id, title)` and `delete(id, note_id)`.

## Restart and retry

Stop the runtime, repeat the `serve` command with the same directory, then repeat `open` with the same session ID and notes service. Once ready, retry `create` with `[101, "first note"]`. If the original result was committed, the reply is `completed` and `result` returns the original note ID without another POST. A different operation or argument under that ID returns `conflict`. Another session has its own ID space.

The session appends an intent to [`io.journal`](../applications/hostcall.md) before sending HTTP and commits the outcome before publishing it. [wings-journal](https://github.com/wings-lang/wings-journal) encodes conditional writes and validates the replay record. Each append after four events includes a snapshot of the previous state. [Recovery](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/src/history.wings) reads typed fields with [wings-json](https://github.com/wings-lang/wings-json) and applies only the events after that snapshot. It never replays HTTP calls or restores PIDs, request handles or live lanes. The [manifest](https://github.com/wings-lang/wings-examples/blob/main/examples/agent/wings.json) pins all three libraries by commit and SHA-256. Their archives are included for offline builds.

- `pending` means the request still occupies a lane. `missing` means the session has no record of it.
- `uncertain` means recovery found an intent without an outcome. The upstream may have committed. Reconcile there before issuing a fresh ID. Timeouts, cancellations and failures also do not undo external effects. Retrying their IDs returns `timed_out`, `cancelled` or `failed` without resending.
- `unavailable` blocks submissions after a journal error. Check the directory and restore damaged data before restarting. Keep the directory outside disposable build output for real deployments. Deleting it loses deduplication history.

## Correlate replies by request ID

The two `req?` slots correlate HTTP callbacks within a process. The client request ID survives restarts. HTTP calls can finish out of order (`order` can show `beta|slow:alpha|`), but journal writes are serialized. A third concurrent operation returns `busy`. `cancel_inflight` also covers requests still waiting for their intent to commit. The session releases a lane after recording the outcome. Unmatched callbacks only increment the process-local `stale` counter.

## Limits and tests

The registry accepts 64 sessions with IDs `1..=65535`. Each session retains 32 distinct requests, then returns `full` instead of evicting deduplication keys. The encoded intent must fit in 384 bytes (`too_large`); `order` omits response titles whose JSON strings exceed 384 bytes. `open` sets the HTTP timeout in milliseconds. Keep the plain HTTP service on loopback or behind a TLS-terminating proxy.

Run `python3 scripts/verify_agent.py` after building the binaries. It checks CRUD, out-of-order replies, timeouts and cancellation on loopback, kills the runtime after an upstream write, reopens sessions, counts upstream calls on retries and verifies that a corrupt journal affects only its own session.

Run `python3 scripts/soak_agent.py --seconds 10 --output target/agent-soak.json` for mixed CRUD across sessions. It covers deduplication, conflicts, timeouts, cancellation and injected upstream failures, then repeats the kill-and-recover and corrupt-journal isolation checks.

The script rejects workloads above 2,048 operations (64 sessions × 32 request IDs). At the default `--rate 20`, `--seconds 100` fits but `--seconds 120` does not. Lower the rate to extend the window within this limit.

**TODO: Rotate sessions for [multi-hour runs](../benchmarks/memory.md).** Drain pending work before retiring a session, reclaim its slot and open a new session without restarting the runtime. Verify that retries after recovery still respect the original session's deduplication history.

[Preview roadmap](../roadmap.md)
