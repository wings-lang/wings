---
order: 3
---

# HTTP and TCP

`serve` accepts a single artifact or a bundle. Choose one transport per process.

## HTTP RPC

[Start a local HTTP service](../getting-started/http.md)

For `serve`, the JSON argument list follows the handler's source signature. A `struct` parameter consumes one JSON object, decoded by the field names in its declared schema; arbitrary flattened lists of struct fields are not accepted. Rebuild native artifacts when upgrading from manifest format 2 to 3.

Direct HTTP serving validates `Host` against the accepted socket's local IP/port (with `localhost` as an allowed name), rejects a present cross-origin `Origin`, and requires `application/json` for POST RPC requests (JSON parameters may include `charset=utf-8`). These checks reduce browser cross-site and DNS-rebinding exposure, but are not authentication: keep the listener on a trusted network boundary or put an authenticating reverse proxy in front of it. A proxy must preserve or rewrite `Host` to an authority accepted by the direct listener.

## TCP and standard input

```sh
wings-vm serve --trusted target/session-bundle --tcp 127.0.0.1:9000
```

Send a JSON object per line, for example `{"message":"boot","args":[]}`. Omit both network flags to use standard input.

`stdio` is a long-lived JSON Lines session. Malformed JSON, invalid or unknown handlers, backpressure, timeouts, and handler failures produce one `{"error": ...}` response for that input line, and processing continues with the next line; stdin/stdout I/O failures and local resource-setup failures still terminate the process.

## Reactor routing

- `wings-vm serve --trusted <dir> [--workers N] [--actors 1..=2097152] [--messages 1..=16384] [--requests 1..=16384] [--entry-instances 1..=workers] [--tcp ADDR | --http ADDR]`: Serves single-actor artifacts or multi-actor bundles (`bundle.json`) using a multi-reactor shard pool (`1..=16` native `kqueue` / `epoll` loops matching scheduler concurrency, generation-tagged connection slabs, read-cursor framing, zero-allocation borrowed `JsonScratch` arena decoding, `O(pending)` in-flight reply polling with one clock read per reactor cycle and per-shard targeted `ReplyTable` wakeups, and `sigaction` self-pipe), bounded connection/body limits, automatic JSON-to-`struct`/`str`/`bytes`/`[int]` marshaling, and streaming JSON-RPC responses. The scheduler actor slot table defaults to `256` slots (`--actors`, up to `2,097,152`, scaling tenant process/byte/message ceilings accordingly), the entry mailbox defaults to `256` slots (`--messages`), and the ingress request table defaults to `1024` (`--requests`; actor-level request admission follows `--requests`, and a full table is reported as `request_table_full` / HTTP 503). `--entry-instances` spawns multiple entry actors and permanently binds reactor shard `i` to instance `i % count`, letting TCP/HTTP entry work use more than one scheduler worker; instances own independent `state`, so the option is only appropriate for stateless or shardable handlers and must not exceed `--workers` or `--actors`.

[Limits](limits.md)
