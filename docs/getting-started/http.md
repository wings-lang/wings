---
order: 5
---

# Start an HTTP service

Use the [session example](../examples/session-service.md) in the source tree. Build the bundle once in the repository root, then start the listener.

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

## Send a request from another terminal

```sh
url=http://127.0.0.1:8080
curl -s "$url/healthz"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/boot"
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"hello"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## Check the result

`boot` starts the worker. A `true` reply from `dispatch` means the request was submitted. Poll `status` until `last_reply.string` is `s42#1:hello`. Stop the server with Ctrl+C.

> `GET /healthz` reports whether the scheduler is draining. It does not check the entry actor or initialize the application.
