---
order: 5
---

# Start an HTTP service

Use the [session example](../examples/session-service.md) in the source tree. Build the bundle once in the repository root, then start the listener.

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

| Flag | Meaning |
|---|---|
| `--trusted` | Confirms the native bundle was built from trusted code. |
| `--workers 2` | Starts 2 scheduler worker threads for actor execution. |
| `--http 127.0.0.1:8080` | Listens for HTTP JSON-RPC requests on loopback port `8080`. |
| `--rpc boot,dispatch,status` | Explicitly allowlists which `pub on` entry handlers are reachable (all handlers are closed by default). |

## Send a request from another terminal

Each allowed handler is exposed at `POST /<handler>` with a JSON array of positional arguments (`[]` for zero arguments, and JSON objects for `struct` parameters):

```sh
url=http://127.0.0.1:8080
curl -s "$url/healthz"
curl -s "$url/readyz"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/boot"
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"hello"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## Check the result

`boot` starts the worker. A `true` reply from `dispatch` means the request was submitted. Poll `status` until `last_reply.string` is `s42#1:hello`. Stop the server with Ctrl+C.

## Common HTTP status codes

- `200 OK`: Handler completed and returned a JSON reply (or `/healthz` / `/readyz` succeeded).
- `400 Bad Request`: Invalid JSON, missing `Content-Type: application/json`, or argument count/type mismatch.
- `404 Not Found`: Handler is not in the `--rpc` allowlist or route target was not found.
- `500 Internal Server Error`: Handler failed with a managed fault.
- `503 Service Unavailable`: Server is draining, entry actor is unavailable, or request/mailbox quota is exhausted.

> `GET /healthz` reports whether the scheduler is draining. `GET /readyz` checks that every entry instance is live and not draining. For live metrics and fault inspection, start `serve` with `--admin-http 127.0.0.1:9090` and run `wings-runtime inspect 127.0.0.1:9090` (see [Metrics and diagnostics](../applications/observability.md)).

## Next steps

- Configure routing, partitioning, and persistent connections in [HTTP and TCP](../applications/serve.md).
- Package a single binary with the runtime embedded in [Build and bundle](../applications/build.md).
- Explore a full multi-actor service in [Wings Rooms](../examples/rooms.md).
