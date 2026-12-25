---
order: 5
---

# Wings Rooms

The [registry](https://github.com/wings-lang/wings-examples/blob/main/examples/rooms/src/main.wings) maps each room ID to a distinct [Room actor](https://github.com/wings-lang/wings-examples/blob/main/examples/rooms/src/room.wings). Only that actor owns the membership map. The HTTP caller gets the room's reply on the original request.

For authenticated access, request logs and concurrent tests, see [gateway deployment](../applications/gateway.md).

## Run from source

Run the following from the [wings-examples](https://github.com/wings-lang/wings-examples) checkout with matching [tools](../getting-started/install.md) `wings` and `wings-runtime` on each terminal's `PATH`. Version `0.0.6` supports [HTTP routing by ID](../applications/serve.md). The bundle directory must not exist on the first build. Reuse it when restarting the service.

```sh
mkdir -p target
wings build-app examples/rooms -o target/rooms
wings-runtime serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

## Check isolation

In a second terminal, create two rooms and add user 7 to room 1 only:

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post create '[1, 2]'
post create '[2, 32]'
post rooms/1/join '[7]'
post rooms/1/members '[]'
post rooms/2/members '[]'
post rooms/1/leave '[7]'
post rooms/1/members '[]'
```

The three `reply.int_list` values should be `[7]`, `[]`, and `[]`. Member order is unspecified. `create`, `join`, and `leave` return `created`, `joined`, and `left` in `reply.string`. Repeating them returns `exists`, `present`, and `absent` without changing state. An unknown room returns HTTP 404.

Each room caches its immutable member list until a successful join or leave. Reads still mark the room active and serialize the current list for each response. The registry does not cache replies or share membership across actors.

## Reconnect and expire rooms

Close the connection after `join`, then request `/rooms/1/members` on a new connection. The registry routes by room ID, not by socket. The membership survives a disconnect; joining again returns `present`.

Each room checks for activity every five minutes. A full window without a positive-ID `join` or `leave`, or a `members` call, ends the room via [`self.stop()`](../actors/monitor.md), even if it has members. This normally takes five to ten minutes after the last activity. The registry removes the matching PID on `down`. After removal, lookup returns 404 and `create` can reuse the ID for an empty room.

Rooms monitor the registry too. When it exits, its rooms stop. Restarting the service or entry actor clears in-memory state. See [readiness and restart limits](../applications/serve.md).

## Limits and tests

`verify_rooms.py` reserves the last message slot with a timer. A routed HTTP 503 with `stage: "target"` leaves other rooms reachable; `stage: "entry"` blocks every room on that registry until the slot is released. A second registry isolates a different shard. Count these responses separately from shared quota failures, HTTP 504 timeouts and the HTTP 200 business reply `full`. A timed-out write may already have run.

`create(room_id, capacity)` takes a positive room ID and a limit of 1 to 32 members. An invalid limit returns `invalid_capacity` without allocating a room. Repeating `create` with a different valid limit returns `exists` and leaves the original limit intact. Nonpositive room or user IDs in the JSON body return `invalid_id`.

Each registry holds up to 128 rooms. `full` on `create` means the registry is full; `full` on `join` means the room is full. The room checks membership first, so a retry still returns `present`. A successful `leave` frees a seat. Only one new member can take the last seat. The ceiling of 32 leaves heap space to build the list reply with `[user_id, ..result]`.

To split the registry by room ID, use two entries and two local workers:

```sh
wings-runtime serve --trusted target/rooms --http 127.0.0.1:8080 --http-mode local --workers 2 \
  --entry-instances 2 --http-partition first-int --actors 512 \
  --http-route rooms:Room:join,leave,members --route-messages 128
```

Even IDs use registry 0, odd IDs registry 1. Each registry holds at most 128 rooms and restarts independently. `--actors` must cover the registries and their rooms together. Keys concentrated on one partition can fill it while the other is empty. A single busy room still has one mailbox.

Run `python3 scripts/verify_rooms.py` after building the binaries. With one and two entries in both HTTP modes, eight clients race to create one room and then race for its last seat. The script checks the live actor count, replies and final roster. It also covers isolation, pipelining, reconnects and idle cleanup. Only the test copy uses a shorter idle window.

Run `python3 scripts/soak_rooms.py --seconds 10 --output target/rooms-soak.json` to check mixed membership operations against a reference model. The script also tests an entry-actor crash, an abrupt runtime restart and idle-room expiry under concurrent activity.

The driver estimates P50, P95 and P99 with a fixed-size histogram and tracks the observed maximum. It samples runtime allocator bytes every 200 ms, keeping the first value and peak separately from the Python process's peak RSS. These values alone do not establish [multi-hour stability](../benchmarks/memory.md).

## Compare HTTP paths

`vm.gauges` compares live allocator bytes, request slots and queued messages after warmup and after the recovery probe. These are samples, not cumulative allocation counts or peak RSS.

Use the [release compiler and runtime archive](../applications/build.md). For the one-stage control, compile the same Room actor as the entry. Install `oha` with JSON success statistics and Python `psutil`. The Node reference and the [gateway](../applications/gateway.md) require Node.js 22 or newer.

```sh
wings build-exe examples/rooms --listen http -o target/rooms-server
cp examples/rooms/src/room.wings target/room.wings
wings build-exe target/room.wings --listen http -o target/room-entry
python3 scripts/benchmark_rooms.py --concurrency 1 8 14 --repeat 3
python3 scripts/benchmark_rooms.py --mode entry --concurrency 14
python3 scripts/benchmark_rooms.py --mode node --concurrency 14
python3 scripts/benchmark_rooms.py --mode gateway --concurrency 14
python3 scripts/benchmark_rooms.py --members 32 --concurrency 14 --workers 1
python3 scripts/benchmark_rooms.py --http-mode split --workers 1 --concurrency 14 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --http-mode local --concurrency 14 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --http-mode local --workers 2 --partitions 2 --rooms 8 --concurrency 64 --route-messages 128 --repeat 3
python3 scripts/benchmark_rooms.py --workers 2 --reactors 1 --concurrency 14 --qps 50000 --repeat 3
python3 scripts/benchmark_rooms.py --workers 2 --reactors 2 --concurrency 14 --qps 50000 --repeat 3
python3 scripts/benchmark_rooms.py --concurrency 64 --route-messages 128
python3 scripts/benchmark_rooms.py --concurrency 64 --rooms 8
python3 scripts/benchmark_rooms.py --concurrency 14 --qps 5000 --spin-us 8 --seconds 30
```

Each point starts fresh processes, warms up for 0.5 seconds, then runs for 3 seconds by default (1 to 60). HTTP/1.1 keep-alive clients post `[]` to `/rooms/1/members`. `entry` posts to `/members` without registry lookup, monitoring or expiry. The Node reference only serves reads from preloaded rooms. Both implementations reuse the member list and serialize each reply. Eight-room runs randomize the room ID. `--qps` sets an aggregate target with latency correction; compare the achieved rate too.

Compare medians at the same concurrency, membership and error rate. `ok_qps` counts 200s only. Report success P99, all statuses and transport errors together. Lists are checked before and after load, not on every response. `recovery_probe_ms` measures a fresh read after the driver finishes outstanding requests, including any 503 retries. No write is retried. Larger queues can trade rejections for longer waits.

`cpu_us_per_ok` includes all server threads and the gateway when enabled. Peak RSS is sampled about every 50 ms and summed across servers; shared pages can count twice. Runtime deltas include the recovery probe. Handler and GC timings are elapsed time, not CPU. Gateway timing covers its entire lifetime including warmup. On Linux, `--cpu-quota-us 20000 --cpu-period-us 10000` checks an existing dedicated cgroup v2 budget for the entire job including the load generator. Worker counts alone do not equalize CPU budgets. These local reads do not measure TLS, arbitrary proxies or Agent recovery.

[Preview roadmap](../roadmap.md)
