---
order: 5
---

# Host capabilities

Actors invoke explicitly granted host capabilities via `hostcall(capability, payload, timeout_ms) -> bytes` (`EFFECT_HOSTCALL`). The runtime checks payload and response limits and returns managed `bytes` on the caller's `AotHeap`. Native callbacks (including `clock.now_ms`) run inline on an actor worker outside the scheduler lock. Register only bounded, nonblocking callbacks; blocking I/O would stall other actors on that worker. Deadline and cancellation checks before and after invocation, and cooperative checks inside the callback, cannot interrupt native code or roll back host side effects. Use a separate service and asynchronous messages for operations that wait.

## Grant a capability

Use literal names for both hostcall forms. The compiler derives capabilities from each actor's source; there is no manifest declaration list. Three views cover different scopes:

- **Package audit (`wings fetch --add/--update`)**: scans `.wings` sources inside each resolved package (including unreachable actors and tests, skipping `vendor`, `target`, `.git`, and nested packages with their own `wings.json`), and flags non-literal or invalid capability expressions as `<unknown>` / `<invalid>` instead of omitting them.
- **Package check (`wings check --capabilities`)**: prints host capabilities derived from actors owned by the selected package (including declared library `exports`, excluding dependency packages).
- **Build artifact (`build`, `build-app`, `build-exe`, `--explain`)**: reports only the capabilities and linked drivers of retained actors after reachability pruning, together with retention paths.

Derived requirements grant nothing: the runtime still requires an explicit grant.

Before spawning, register the driver and set the scheduler policy. The CLI checks every bundled actor before serving. Spawn and restart bind only the target actor's requirements. Use `--host-io clock.now_ms` with `serve`, `wings run . --` or a standalone binary. The scalar `wings-runtime run` command has no driver grants.

```rust
handle.grant_default_capability("clock.now_ms");
handle.validate_capabilities(&module)?;
```

```wings
on now -> int => hostcall("clock.now_ms", b"", 1000).i64_at(0)
```

The built-in clock returns eight big-endian bytes. Register custom capabilities with `register_host_capability` before granting them. `--trusted` alone does not grant a capability.

## Time and structured logs

`clock.now_ms` returns Unix wall time in milliseconds. It can jump. Use `clock.monotonic_ms` for elapsed time, subtracting two readings from the same host registry. The monotonic origin resets when that registry is recreated. Each capability requires its own grant, an empty payload and an eight-byte response allowance. Decode both with `.i64_at(0)`.

The pure [UTC library](../../examples/standard/datetime.wings) converts a Gregorian date to midnight milliseconds with `utc_midnight(year, month, day)` and formats milliseconds with `utc_text(ms)`. Years 1 through 9999 are supported. Invalid dates and out-of-range timestamps return `null`. No local time zones or leap seconds are applied.

Run [the logger](../../examples/structured-log.wings) with `wings run examples/structured-log.wings -- --host-io clock.now_ms,clock.monotonic_ms,log.json`. The application chooses fields and uses `json::encode`. Submit a single UTF-8 JSON object (at most 4,096 bytes, no raw CR or LF) to `hostcall_async("log.json", line, 1s, then: written)`. The bounded async pool writes one line to stderr and replies with empty bytes on success. A timeout cannot retract an already written line. There is no delivery ordering guarantee across requests. Embedded hosts register `LogCapability` as an async driver before granting it.

## Randomness and read-only configuration

`rand.bytes` is a synchronous capability granted via `--host-io rand.bytes` (linked as the `random` driver by `build-exe`). Pass a 2-byte big-endian length in `1..=1,024` (`<<16:u16be>>`); the runtime allocates the reply through `Process -> Tenant -> Runtime` quotas and fills it from the OS-backed CSPRNG (`aws-lc-rs`). Under deterministic `wings test` seeds (`--seed` / virtual time), `rand.bytes` switches to a seeded PRNG so tests remain reproducible. Use [uuid_v4](../../examples/standard/uuid.wings) in pure Wings to format 16 random bytes into an RFC 4122 v4 UUID string.

`config.get` is a synchronous read-only capability for injecting deployment configuration and secrets without exposing the whole process environment (linked as the `config` driver by `build-exe`). Populate its immutable startup snapshot with `--config-env NAME` (repeatable, reads specific environment variables) and/or `--secrets-dir DIR` (loads regular non-hidden files from a mounted directory, stripping one trailing `\n` or `\r\n`, and rejecting symlinks). Providing at least one `--config-env` or `--secrets-dir` flag grants `config.get`; `WINGS_ADMIN_TOKEN` and any `WINGS_ADMIN_*` key are always rejected, keys must match `[A-Za-z0-9._-]` (1–128 bytes), duplicate keys across sources fail startup, and the snapshot is bounded to 256 keys, 16 KiB per value, and 256 KiB total with zeroization on drop. Call `hostcall("config.get", key.bytes(), 1s)`: the reply is `<<0:u8>>` when absent or `<<1:u8, value...>>` when present.

## Asynchronous I/O

`serve --io-workers N` (`SchedulerConfig::io_workers`, default 1, range 1–8) sets worker threads for the shared TCP driver pool used on demand by `io.tcp` and `io.tcp.listen`. Each additional worker reserves 2 MiB of stack quota at scheduler startup when at least one TCP driver is linked. Outbound and inbound capabilities still keep independent grants and connection limits. This does not grant capabilities, change socket or in-flight limits, or tune the JSON-RPC listener's `--reactors`.

Blocking operations belong on the asynchronous driver pool, never inline on an actor worker. Actors submit jobs with `hostcall_async(capability, payload, timeout_ms, then: handler)` or `hostcall_async(capability, payload, timeout_ms, then: handler(ctx1, ...))` (`EFFECT_ASYNC_HOSTCALL`), which returns a `req` capability immediately and never suspends the caller longer than the submission itself:

```wings
actor Agent {
  state pending: req? = null

  on ask(conn: int, text: str) {
    pending = hostcall_async("port.echo", text.bytes(), 30_000, then: io_done(conn))
  }

  on reply io_done(id: req, conn: int, res: Reply<bytes>) {
    match res {
      Reply::Ok(body) => { /* response bytes */ },
      Reply::Timeout => { /* the request exceeded timeout_ms */ },
      Reply::Cancelled => { /* id.cancel() fired first */ },
      _ => { /* driver rejection, panic, or quota failure */ }
    }
  }
}
```

The `then:` handler must be an `on reply` completion handler `(id: req, ctx..., res: Reply<bytes>)`, using the same callback-context mechanism as `.ask`: response bytes arrive as the `Ok` payload, while captured context arguments (`int`, `bool`, `pid`, `str`, `bytes`, `json`) are delivered on success, timeout, cancellation, and failure alike so cleanup can correlate back to the original handle. Timeout and cancellation share the request-table machinery with `.ask`: hub maintenance expires the request at `timeout_ms` even when the native job is still running, and `id.cancel()` completes it as `Reply::Cancelled` immediately. In both cases the driver's late completion is discarded, so every accepted submission delivers exactly one completion. If submission itself is rejected (for example, unauthorized capability or exhausted request quota), no completion callback fires. The native job itself is not interruptible: cooperative capabilities observe the actor's cancellation token and deadline through their `HostcallContext`, and a capability that never returns leaks its request slot just like an unresponsive `.ask` target.

Rust hosts register implementations with `handle.register_async_capability(...)` and can submit jobs directly through `handle.submit_async_io(pid, callback, capability, payload, timeout, max_steps)`, which returns the encoded request capability. Registered capabilities are still per-actor grants: an actor calling an unregistered or ungranted capability faults with `HostcallRejected` at the submission boundary and no completion is delivered.

## Native functions and process ports

Use `native alias(link, header)` inside an actor to bind a trusted system library. The declaration below includes `<math.h>` and links `-lm`. The compiler derives the `native.<alias>` requirement from `native_async` calls; only aliases used by calls are linked. Aliases, library names, header stems and symbols must be simple ASCII identifiers starting with a letter. Declarations sharing an alias must match across the application.

```wings
actor Calculator {
  native numbers(m, math) {
    fn power(float, float) -> float = pow
  }
  state result = "idle"
  on start { native_async(numbers::power(2.0, 3.0), 5s, then: done); }
  on reply done(id: req, reply: Reply<bytes>) {
    result = match reply { Reply::Ok(data) => data.to_str(), _ => "failed" }
  }
  on status -> str => result
}
```

`wings run examples/native.wings -- --native numbers --native strings` runs the two-library example. Send `{"message":"start","args":[]}` then poll `{"message":"status","args":[]}` for `5`. Builds require a host C compiler, development headers and linkable libraries. Deploy the generated `native-port` alongside directory artifacts. `build-exe` links the entry point into the executable and starts another instance of it. System shared libraries must still be available on the target.

| Declaration | Meaning |
|---|---|
| `int`, `i32`, `float`, `str`, `bytes` | Wings arguments: signed 64-bit integer, range-checked signed 32-bit integer, finite double, NUL-free UTF-8 or raw buffer. Buffers live only during the call. |
| `len`, `config`, `nil`, `constant<NAME>` | Implicit arguments: byte length of the preceding string or buffer, deployment text from `--native alias=value` (empty if omitted), null pointer or header constant. Configuration is visible in process arguments; do not put secrets there. |
| `resource<T>`, `out<T>`, `borrow<T>`, `take<T>` | Declare one empty pointer slot per C typedef. Pass its address to initialize it, borrow the live pointer, or consume it in a release call. No raw pointers enter Wings. The package must declare the correct lifetime and release operation. |
| `tail` | Supply a `const char **` end pointer for a string parser. Non-whitespace remainder fails the call and closes the session. |
| Results | `Reply<bytes>` carries an eight-byte big-endian `int`, decimal `float`, NUL-terminated `str` without the terminator, `bytes<size_fn>` using the same non-consuming arguments for the size function, or empty `void`. |

For an existing trusted executable, declare `port.echo`, invoke `hostcall_async("port.echo", payload, 5s, then: done)` and grant `--port echo=/absolute/program`. The program receives stdin/stdout frames with a four-byte unsigned big-endian length followed by at most 64 KiB of data in each direction. No shell is involved. The same frame limit includes encoding overhead for generated native calls.

Ports run on the async driver pool. Each actor has a separate lazy child per alias. Serialize calls to that child: concurrent calls may fail. An interrupted, malformed or disconnected exchange discards the session; reopen resources after failure. Cancellation cannot undo committed side effects. Actor exit releases the session. Each registration admits up to 32 children, reserving 2 MiB per child against the actor account. This reservation is not an OS memory limit. Only build and run trusted code: the compiler checks declarations, not foreign ABI correctness or behavior. A subprocess is not a security sandbox. General callbacks, arbitrary pointer arithmetic and custom compiler flags are not supported.

## Outbound TCP: `io.tcp`

`--host-io io.tcp` allows declaring actors to open outbound TCP connections. It does not open a listener. Granting `io.tcp` always requires an explicit destination policy via `--tcp-allow <rule,...>` (for example `--tcp-allow public-only,api.example.com:443,*.internal.test:8080,10.0.0.0/8:9000` or `[::1/128]:9001`); unrestricted outbound access must also be opted into explicitly with `--tcp-allow '*'`. Startup fails if `io.tcp` is granted without a policy. For every new connection, the runtime resolves DNS first, validates every resolved IP against the host/CIDR/port rules (and rejects private, loopback, link-local, or IPv4-mapped private ranges when `public-only` is set), dials only validated socket addresses, and increments `outbound_tcp_denied` on policy blocks. Rust hosts use `handle.grant_default_capability("io.tcp")` together with `handle.set_outbound_tcp_policy(...)` (fixed for the lifetime of the scheduler), and may narrow individual modules with `ActorSpawnPolicy::outbound_tcp_policy` (always intersected with the deployment ceiling on spawn and supervisor restart). Each scheduler starts a network event loop on demand. Connecting, reading and writing do not occupy the blocking driver pool. DNS uses bounded blocking workers.

The `hostcall_async` payload starts with two bytes: an actor-local lane (0 to 255) and an operation. Operations `1` (connect) and `2` (allow reuse) take an eight-byte big-endian address length, UTF-8 `host:port`, and bytes to send, returning one read of up to 16 KiB after writing. Operation `0` reads more (`[lane, 0]` or `[lane, 0, cap:u32be]` with `cap` in `1..=65,536`, default `16,384`); empty means EOF. Operation `3` closes the lane. Operation `6` (`WRITE_ONLY`: `[lane, 6, data...]`) writes to an already open lane without performing a read and returns empty bytes; Operation `7` (`OPEN_WRITE`: `[lane, 7, flags:u8, addr_len:u64be, addr, data...]`, where bit 0 selects TLS and bit 1 enables pool reuse) opens or reuses a lane and writes without reading, returning empty bytes so callers can stream multi-chunk requests (such as large HTTP bodies, Redis commands, or PostgreSQL frames) before reading with operation `0`. Allow one operation per lane. Cancellation, timeout, actor exit or 30 seconds of inactivity release the connection. Each scheduler defaults to 1024 outbound connections. Cancellation cannot retract sent bytes.

The same explicit `--host-io io.tcp` grant allows TLS. Use operation `4` to connect with TLS, operation `5` to reuse a TLS connection to the same endpoint, or operation `8` (`TLS_UPGRADE`: `[lane, 8]`) to perform an in-place STARTTLS upgrade on an existing plaintext lane (for example PostgreSQL `SSLRequest`). The address and payload layout for `4` and `5` is unchanged. The host verifies the certificate chain against bundled Web PKI roots and checks the DNS name or IP address before sending application bytes. There is no plaintext fallback. A TLS socket reserves 256 KiB against the actor, tenant and runtime (operation `8` reserves the `252 KiB` delta above plaintext before starting the handshake and rolls it back on failure). The original deadline and cancellation cover connect, handshake, write and read. A failed handshake drops the socket; a timeout after writing cannot establish whether the peer processed the request.

The [Agent example](../examples/agent.md) handles HTTP/1.1 over plain TCP or TLS, connection reuse, Content-Length, chunked and EOF-delimited responses. Limits: 2048 URL bytes, 8 KiB response headers, 48 KiB bodies and 64 KiB total wire data. No automatic redirects or retries.

## Inbound TCP: `io.tcp.listen`

`--host-io io.tcp.listen` grants declaring actors explicit inbound TCP listening without mixing business protocols into the runtime scheduler. Raw file descriptors are never exposed: the runtime tracks actor-scoped listener and connection handles with generation checks, bounds per-connection write queues (64 KiB), and refunds permits and byte reservations on close, cancellation, or actor exit.

Operations encoded in the first payload byte:

- `1` (bind): 8-byte big-endian address length + UTF-8 `ip:port`; returns 8-byte listener handle + 2-byte big-endian bound port.
- `2` (accept): 8-byte listener handle; returns 8-byte connection handle.
- `3` (read): 8-byte connection handle + optional 4-byte max chunk (up to 16 KiB); reserves the read buffer (`read_cap + 9` bytes) through `Process -> Tenant -> Runtime` before allocating or reading from the socket, hands the reservation directly to the reply on success without double charging, and refunds it on timeout, cancellation, EOF, or actor exit. Returns 1-byte status (`0` OK, `1` disconnected) + 8-byte handle + bytes.
- `4` (write): 8-byte connection handle + bytes; returns 1-byte status (`0` OK, `1` disconnected, `2` write queue full / backpressure) + 8-byte handle.
- `5` (wait writable) / `6` (wait close): 8-byte connection handle; notifies when write pressure drops below the low watermark or when the peer disconnects.
- `7` (close connection) / `8` (close listener): 8-byte handle; closes the resource and bumps its slot generation so stale handles cannot write into a reused slot.
- `9` (subscribe): 8-byte connection handle + UTF-8 one-way handler name (`on handler(frame: bytes)`). Returns immediately (`[0, handle]`) and releases its request-table slot right away while a lightweight background reader pushes incoming chunks (`[0, handle, data...]`) and disconnect notices (`[1, handle]`) directly to the actor's mailbox, allowing subscribed connections to exceed the scheduler's 16,384-entry request table without pinning request slots.

Operation timeout or cancellation only ends that pending operation; it does not implicitly close the connection. Application logic decides when to issue operation `7` (for example, closing the handle on first-read handshake timeout via `then: on_read(conn)`). Duplicate closes and late callbacks against a recycled slot generation are ignored.

An accepted write may still be queued. The driver drains it on readiness even without another write, then releases the queue buffer and its reservation. Status `2` accepts none of that write. Wait for operation `5` and retry the same data. A successful write is not a client delivery receipt.

`examples/http-sse-server.wings` shards subscribers by listener, keeps bounded per-connection (`32 KiB`) and per-shard (`256 KiB`) pending buffers with up to eight concurrent writes per shard, pauses only connections that hit status `2`, and disconnects slow consumers that exceed those bounds so healthy subscribers are never blocked. `examples/ws-echo-server.wings` closes timed-out or failed handshakes via callback context, subscribes after the upgrade, and reassembles masked text frames up to 4 KiB across TCP chunks. Its fixed handshake response is for the [local probes](../benchmarks/profiling.md), not a complete WebSocket implementation.

## Local atomic store: `io.store`

`serve --store-dir DIR` enables this asynchronous capability for actors that require it. Use an existing, private local directory per trusted application. A second server cannot lock the same directory. `--trusted` and `--host-io io.tcp` alone do not grant storage access. Rust hosts can register `StoreCapability::open(path)` and grant `io.store` separately.

Send JSON bytes with `hostcall_async`. Actors select a key number (`1..=65535`), never a filesystem path.

- Read `{"key":1}`. A missing key returns `{"revision":0,"value":null}`.
- Conditional replace `{"key":1,"expected":0,"value":{"total":2}}`. `expected` must match the stored revision and `value` must be non-null. A successful write increments the revision by one and replies with the bytes `ok`.

Each stored record holds at most 64 KiB of JSON including its envelope. Higher-level event journals, snapshots, or compaction policies belong in user-space libraries on top of `io.store`. The driver serializes updates across 64 key-lock shards, writes and syncs a per-key checksummed temporary file, renames it over the record file, and syncs the directory. A revision conflict, invalid file, or exceeded limit fails the call. A lost acknowledgment or timeout does not establish whether the write committed; reload before continuing. Do not delete record files manually: a missing file means revision 0. Cancelling an in-flight `hostcall_async` request signals its per-request cancellation token so queued jobs skip execution and cooperative capabilities exit early.

The [AI agent sessions](../examples/agent.md) example uses both capabilities.

