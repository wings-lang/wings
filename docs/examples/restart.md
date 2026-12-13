---
order: 4
---

# Supervision and restart

Start the [HTTP example](../getting-started/http.md) and wait until `alive` is true. Keep the server running for both steps.

## Trigger a managed failure

```sh
url=http://127.0.0.1:8080
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"boom"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

## Verify the new worker

Poll `status` until `restarts` is 1. The manager creates a fresh worker in `on down`.

```sh
curl -s -H 'Content-Type: application/json' -d '[{"session_id":42,"prompt":"again"}]' "$url/dispatch"
curl -s -H 'Content-Type: application/json' -d '[]' "$url/status"
```

Look for `s42#1:again` after completion. The worker count starts over, while the surviving manager retains its own count.
