---
order: 3
---

# HTTP and TCP

> **Deployment trust model**: Wings Runtime executes native machine code for the host and is **not a security sandbox**. W^X module mapping, ABI checks, and Actor/Tenant/Runtime resource quotas protect against accidental runaway usage and accounting leaks, not arbitrary malicious native code. Run untrusted modules inside an OS sandbox (container, microVM, seccomp/seatbelt) and isolate distinct trust domains in separate `wings-runtime` processes.

`serve` accepts a single artifact or a bundle. Choose one transport per process.

Only entry handlers declared with `pub on` can be exposed over external RPC (`--http`, `--tcp`, or `stdio`), and they are closed by default. Pass `--rpc handler1,handler2` at startup or declare `"rpc": ["handler1", "handler2"]` in `wings.json` to allow specific public entry handlers. When a bundle embeds an `rpc` list, `--rpc` may only narrow it. System handlers (`on reply`, `on down`, `on stop`) and private `on` handlers can never be exposed.

## HTTP RPC

[Start a local HTTP service](../getting-started/http.md)

For `serve`, the JSON argument list follows the handler's source signature. A `struct` parameter consumes one JSON object, decoded by the field names in its declared schema; arbitrary flattened lists of struct fields are not accepted. Rebuild native artifacts when the manifest format changes.

Direct HTTP serving validates `Host` against the accepted socket's local IP/port (with `localhost` as an allowed name), rejects a present cross-origin `Origin`, and requires `application/json` for POST RPC requests (JSON parameters may include `charset=utf-8`). These checks reduce browser cross-site and DNS-rebinding exposure, but are not authentication: keep the listener on a trusted network boundary or put an authenticating reverse proxy in front of it. A proxy must preserve or rewrite `Host` to an authority accepted by the direct listener.

## Route by business ID

`--http-route lookup:Actor:handler,other` enables `POST /lookup/<integer>/<handler>`. For example, [Wings Rooms](../examples/rooms.md) uses `rooms:Room:join,leave,members`. A POST to `/rooms/42/join` with `[7]` calls `rooms(42)` on the entry actor, then `join(7)` on the resolved `Room`. The client receives the second reply directly. Other entry methods keep their normal paths.

In a bundle, route targets are public names from the application entry file. The entry actor is exported automatically. To expose another actor, declare it with `pub` or use `pub import "./room" { Room }`. With `Room as ChatRoom`, use `ChatRoom` in the route. Ordinary imports do not expose a target. The lookup must return `pid<T>` or `pid<T>?` for the selected actor. A mismatch fails before the server listens. Rebuild older bundles and standalone binaries for bundle format 10.

Declare `"http_route": "rooms:Room:join,leave,members"` in an app's `wings.json` to compile the lookup and handler indices into its bundle. With `--http`, this table is the default and `--http-route` may only narrow it. The table does not enable a listener, authorize callers or hide other entry methods. `--route-messages` works with either form.

With multiple entries, PID routing requires `--http-partition first-int`. You can also use partitioning without PID routes. Set `--entry-instances N` with `N >= 2`. Each request selects entry `key.rem_euclid(N)`, even on a reused connection. For example, `-1` selects entry `N - 1`.

- PID routes use the path key, not the target's arguments. In `/rooms/42/join` the key is `42`, not user `7`.
- Direct entry calls, including JSON envelopes, require a first parameter declared as `int` and a signed 64-bit integer argument. Missing or invalid keys return HTTP 400. `POST /create` with `[42, 32]` reaches the same entry as `/rooms/42/join`.

An unavailable partition returns 503 without falling back to another entry. Changing `N` remaps keys and does not migrate state. This selects an actor, not a CPU: the scheduler can move work between workers, and requests to the same actor still run serially.

The lookup takes one `int` and returns a PID (`null` means HTTP 404). The lookup itself is hidden from direct HTTP calls. Only listed request handlers are reachable on the target. The runtime checks the PID generation and target module before delivery. Keep the lookup read-only: the target arguments are decoded after lookup.

Both stages use nonblocking requests with one 30-second deadline. For a zero-argument target and an empty body, `[]` or `{}`, the lookup worker can submit the second message directly using the same request slot. The lookup still runs on every request. Each actor needs its own message quota. A timeout does not undo a delivered message. This is an HTTP feature; it does not change the language's `ask` or automatic reply rules.

Use `--route-messages 128` with `--http-route` to set a per-instance message limit for children spawned with the target actor type, including messages not sent through HTTP. The range is 1–16,384. Without this flag, children inherit at most 16 messages from their parent. `--messages` controls the entry actor; `--requests` controls the shared ingress table.

`--spin-us 0..=1500` caps adaptive idle polling by scheduler workers after processing work. The default ceiling is 8 µs for HTTP and 1,500 µs for TCP and standard input. `0` skips the spin loop. A smaller ceiling can save CPU between bursts but increase wake-up latency. Compare CPU per successful request and P99 at the same arrival rate. This is neither a CPU quota nor a request timeout.

Budget for the running message as well as timers and monitors. For example, a `Room` needs at least three slots during `start` and retains two for its monitor and idle timer. A larger queue can absorb bursts but may increase tail latency. It does not raise the tenant or runtime limit.

## Readiness, restart and overload

`GET /healthz` checks the HTTP listener. `GET /readyz` returns HTTP 200 and `{"ready":true}` only when every entry instance is live and the scheduler is not draining. Otherwise it returns HTTP 503 and `{"ready":false}`. Readiness does not guarantee mailbox space. Detailed diagnostics (`/metrics`, `/faults`, `/info`) are not served on the business `--http` listener; enable `--admin-http <ip:port>` (with `--admin-token` / `WINGS_ADMIN_TOKEN` required for non-loopback bindings) as documented in [metrics and diagnostics](observability.md).

`--drain-timeout-secs <1..=300>` (default `5`, requires `--http` or `--tcp`) configures the graceful shutdown window after the first `SIGINT` or `SIGTERM`. On the first signal, listeners stop accepting new connections, `/readyz` flips to `503`, and reactors keep serving in-flight requests until they finish or the timeout elapses. Sending a second `SIGINT` or `SIGTERM` during drain exits immediately without waiting for remaining requests.

TCP and HTTP restart each failed entry at most three times in a rolling 60-second window. Existing connections use the replacement on subsequent calls. A restart creates fresh state and does not replay requests. If restart fails or the limit is exceeded, that instance stays unavailable until the service restarts. Other instances continue serving. Standard input does not use this supervisor.

HTTP rejects work with 503 for an unavailable actor (`actor_unavailable`), a full request table (`request_table_full`) or exhausted quota (`resource_exhausted`, including mailbox limits). Timers and monitors also reserve message quota. A handler failure returns 500; check the effect of the original call before retrying a write.

## TCP and standard input

```sh
wings-runtime serve --trusted target/session-bundle --tcp 127.0.0.1:9000 --rpc boot,status,dispatch
```

Send a JSON object per line, for example `{"message":"boot","args":[]}`. Omit both network flags to use standard input.

`stdio` is a long-lived JSON Lines session. Malformed JSON, invalid or unknown handlers, backpressure, timeouts, and handler failures produce one `{"error": ...}` response for that input line, and processing continues with the next line; stdin/stdout I/O failures and local resource-setup failures still terminate the process.

## Local storage and configuration

Use `--store-dir DIR` to grant [local atomic store access](hostcall.md) to all actors. The application must explicitly load and replay its persisted state, as in [AI agent sessions](../examples/agent.md). Entry supervision alone does not recover business data.

Use `--config-env NAME` and/or `--secrets-dir DIR` to grant read-only [`config.get`](hostcall.md) access to allowlisted environment variables and secret files.

## Persistent connections and payload limits

For `wings-runtime serve` and standalone executables built with a listener, pass `--max-connections 65536 --idle-timeout-secs 300` at startup to set the defaults explicitly. These options require `--http` or `--tcp`. For `--http`, `--http-max-body-bytes` (default 64 KiB, up to 4 MiB) and `--http-max-response-bytes` (default 128 KiB, up to 4 MiB) raise the HTTP request body and JSON response limits; connection buffers grow lazily for large payloads and shrink back to 8 KiB after each request so idle memory stays flat. Pair large payloads with `--message-bytes` when requests or replies carry large values. All reactors share the connection limit. At capacity the listener attempts to send `server_busy` (HTTP 503) and closes the new socket. Idle connections do not occupy `--requests` slots or `--messages` mailbox capacity.

The idle timer starts at accept and resets on successful I/O. It applies while waiting for the first or next frame. An incomplete frame or a write with no progress still has a 30-second timeout; request deadlines are unchanged. Each reactor checks due sockets in batches of up to 128. Expiration can lag the deadline by a timer tick (250 ms) or longer under load. See [configuration and limits](limits.md) for resource requirements.

Each reactor can retain full I/O state for up to 1,024 recently activated idle sockets. Other idle sockets keep the same descriptor, connection ticket and last activity time without retaining request buffers. Partial frames, pending requests and unsent replies keep their state until handled or timed out. Returning to compact storage never reconnects the socket or resets the idle deadline.

When a compact socket becomes active, its reactor may reuse the charged buffer capacity of an idle socket. The connection ticket, descriptor and timeout stay with their original socket. Each HTTP reactor can retain one validated POST request head of up to 512 bytes for a simple handler path. Reuse requires an exact match of the local address and all header bytes, including the request line. Requests with queries, Origin, cookies, authorization or unrecognized fields skip this cache. Each request body is parsed separately.

## Reactor routing

TCP and HTTP use native `kqueue` / `epoll` loops. `--reactors N` sets the network shard count, defaulting to the scheduler worker count. Use `1 <= entry-instances <= reactors <= workers <= 16`. For example, `--workers 2 --reactors 1` keeps two workers for actor execution but handles all connections on one network thread. This can reduce wakeups, but a busy network thread can increase P99. Compare both at the same arrival rate using [Rooms](../examples/rooms.md).

HTTP defaults to `--http-mode split`: network threads run separately from actor workers. With `--http-mode local`, each worker also polls its own sockets. This mode defaults to one worker and one entry. Set `--workers N` to start `N` such threads. Omit `--spin-us` and either omit `--reactors` or set it to `N`. All workers share one scheduler and request table. The deadline thread and asynchronous host drivers remain separate. This is not a process-wide CPU limit.

When a local request wakes an idle actor, the scheduler prefers the submitting worker. A direct route forward uses the same preference unless the lookup actor is still busy. Other workers can steal queued work. This does not pin actors to threads or change which entry owns a key.

Local execution returns to I/O after at most 64 scheduler turns or when it observes 100 µs elapsed between turns. A turn can exceed that time; preemption still uses the normal slice budget and safepoints. The poll wait accounts for the next timer and external work wakes the network loop. Mailboxes, resource checks, routing and supervisor restarts are unchanged. Try local execution for short handlers with little parallel work; compare split execution for CPU-heavy handlers or many independently busy actors.

Connections are assigned round-robin. Without `--http-partition`, shard `i` uses entry actor `i % count`. These actors have independent `state`, so use multiple instances only for stateless or shardable handlers. The count cannot exceed `--actors`. Each shard uses generation-tagged connection slots, read-cursor framing, borrowed `JsonScratch` decoding and targeted `ReplyTable` wakeups. It polls pending replies in `O(pending)` time with one clock reading per cycle.

Single-actor artifacts and application bundles support bounded connections and request bodies, JSON arguments for `struct`, `str`, `bytes` and `[int]`, and streaming JSON-RPC responses. `--host-io io.tcp` grants the [outbound TCP capability](hostcall.md) only to actors that require it. Defaults are `256` actor slots (`--actors`, up to `2,097,152`, scaling tenant process/byte/message ceilings), `256` entry mailbox slots (`--messages`) and `1024` ingress requests (`--requests`, also used for actor-level request admission). A full request table returns `request_table_full` / HTTP 503.

[Limits](limits.md)
