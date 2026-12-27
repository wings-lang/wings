---
order: 6
---

# Common errors and quick reference

This page collects the most common compiler, runtime, and HTTP serving errors new Wings developers hit, along with a compact CLI cheat sheet.

## Compiler and syntax errors

| Symptom | Cause | Fix |
|---|---|---|
| Type mismatch in a one-way `on` handler or `while` body | A handler without `-> T` returns `()`, so a final expression without `;` is treated as a return value. | Add a trailing `;` to the last statement (for example `count = 0;`). |
| Output directory already exists (`wings build` / `build-app` / `build-exe`) | Native build commands refuse to overwrite an existing output directory or binary. | Choose a new path or remove the previous output first. |
| Cannot compare or pass a `map` / `req` / closure | `map` does not support `==`/`!=`; `req` handles cannot cross actor boundaries or live in structs; closures cannot be stored in actor `state` or sent. | Compare map entries explicitly, keep `req` in local state/lists/maps, and pass data rather than closures between actors. |
| Missing `llvm-config` or LLVM version mismatch | `wings-compiler` requires LLVM 23.1 development files on `PATH` or via `LLVM_SYS_231_PREFIX`. | Export `LLVM_SYS_231_PREFIX="$(brew --prefix llvm)"` on macOS or install LLVM 23 on Linux (see [Installation](install.md)). |

## Runtime and HTTP errors

| Symptom | Cause | Fix |
|---|---|---|
| HTTP `404 Not Found` on a valid `pub on` handler | External RPC handlers are closed by default. | Pass `--rpc handler1,handler2` to `wings-runtime serve` (or declare `"rpc"` in `wings.json`). |
| HTTP `400 Bad Request` when calling a handler | Missing `Content-Type: application/json`, wrong argument count, or flattened struct fields instead of a JSON object. | Send `-H 'Content-Type: application/json'` and pass positional args as a JSON array (`[]` for zero args, `[{"field":1}]` for a struct). |
| HTTP `503 Service Unavailable` | The server is draining, an entry actor failed, the request table (`--requests`) is full, or an actor mailbox (`--messages`) is full. | Check `GET /readyz` and inspect `rejections` via `wings-runtime inspect` on `--admin-http` (see [Metrics and diagnostics](../applications/observability.md)). |
| `HostcallRejected` or startup failure with `io.tcp` | Capabilities derived from source are never granted automatically, and `io.tcp` always requires an explicit destination policy. | Pass `--host-io <cap>` (and `--tcp-allow <rule>` or `--tcp-allow '*'` for `io.tcp`) or `--store-dir <dir>` for `io.store`. |
| `GET /metrics` or `/faults` returns `404` on the business port | Diagnostics are isolated from the business `--http` listener. | Start `serve` with `--admin-http 127.0.0.1:9090` (plus `--admin-token` for non-loopback bindings) and query port `9090`. |

## CLI quick reference

```sh
# Create and check a project
wings init demo
wings check demo
wings fmt demo
wings test demo

# Run a single actor or project over JSON Lines
echo '{"message":"inc","args":[3]}' | wings run demo

# Build a multi-actor bundle or standalone executable
wings build-app examples/session-service.wings -o target/session-bundle
wings build-exe examples/counter.wings -o target/counter

# Serve HTTP JSON-RPC with isolated admin diagnostics
wings-runtime serve --trusted target/session-bundle \
  --http 127.0.0.1:8080 --admin-http 127.0.0.1:9090 \
  --rpc boot,dispatch,status

# Inspect live runtime metrics and recent faults
wings-runtime inspect 127.0.0.1:9090
```

## Next steps

- Review full language boundaries in [Known limits](../contributing/limitations.md).
- Learn how to diagnose latency and faults in [Metrics and diagnostics](../applications/observability.md).
- Check capacity flags in [Configuration and limits](../applications/limits.md).
